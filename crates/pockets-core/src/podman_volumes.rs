//! Guided macOS Podman Machine `/Volumes` (external drives & NAS) enablement.
//!
//! Podman's macOS VM only shares `/Users`, `/private`, `/var/folders`, and
//! `$HOME/.config/containers` unless `/Volumes:/Volumes` was included at
//! `podman machine init` time, and `podman machine set` cannot add new virtiofs
//! mounts to an existing VM.
//!
//! This module provides:
//! - [`inspect_podman_external_drives_plan`]: fast, read-only preview of what
//!   enabling `/Volumes` will migrate (and whether any unrelated non-Pockets
//!   containers or volumes exist inside the VM).
//! - [`enable_podman_external_drives`]: safely backs up all installed Podman
//!   Pockets' managed volumes to the host, recreates the Podman VM with the
//!   same CPU/RAM/disk/rootful settings plus `-v /Volumes:/Volumes`, updates
//!   runtime bindings, rebuilds/re-pulls images, and restores every backup.
//!   Never silently deletes non-Pockets workloads and never touches host files
//!   or external folders.

#[cfg(target_os = "macos")]
use std::collections::BTreeMap;
#[cfg(target_os = "macos")]
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::time::Duration;

#[cfg(any(target_os = "macos", test))]
use serde::Deserialize;
use serde::Serialize;

#[cfg(target_os = "macos")]
use crate::backup_v2::{self, BackupScope};
#[cfg(target_os = "macos")]
use crate::builder::{self, BuildProgressHandle};
#[cfg(target_os = "macos")]
use crate::compose::{self, CompileMode};
#[cfg(target_os = "macos")]
use crate::engine::PocketRuntimeBinding;
use crate::engine::{self, EngineKind, RuntimeOverview};
#[cfg(target_os = "macos")]
use crate::manifest::{BackupPolicy, VolumeType};
#[cfg(target_os = "macos")]
use crate::nas_mount;
#[cfg(target_os = "macos")]
use crate::orchestrator;
#[cfg(target_os = "macos")]
use crate::pocket::{self, PocketState, Target};
use crate::projects::Project;
use crate::runtime;
use crate::runtime_settings::Environment;
use crate::storage_grants::{GrantKind, StorageGrantStore};
use crate::AppContext;

/// Read-only preview returned before recreating a macOS Podman VM to share `/Volumes`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PodmanExternalDrivesPlan {
    /// True on macOS when Podman is installed and ready.
    pub supported: bool,
    /// True when the active Podman VM already mounts `/Volumes`.
    pub already_enabled: bool,
    /// Active Podman machine name (e.g. `podman-machine-default`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine_name: Option<String>,
    /// Display names of installed Podman Pockets whose managed volumes & images
    /// will be automatically backed up and restored.
    pub migrated_pockets: Vec<String>,
    /// Display names of installed Podman Pockets that currently have a host
    /// folder grant under `/Volumes` (relevant when disabling `/Volumes`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes_grant_pockets: Vec<String>,
    /// Names of non-Pockets containers detected in the Podman VM.
    pub other_containers: Vec<String>,
    /// Names of non-Pockets volumes detected in the Podman VM.
    pub other_volumes: Vec<String>,
}

/// Outcome of [`enable_podman_external_drives`].
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnableExternalDrivesResult {
    pub already_enabled: bool,
    pub overview: RuntimeOverview,
    pub migrated_pockets: Vec<String>,
    pub warnings: Vec<String>,
}

#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PodmanMachineSettings {
    pub name: String,
    pub cpus: Option<u32>,
    pub memory_mib: Option<u64>,
    pub disk_size_gib: Option<u64>,
    pub rootful: bool,
    pub user_mode_networking: Option<bool>,
}

#[cfg(any(target_os = "macos", test))]
#[derive(Deserialize)]
struct RawMachineInspect {
    #[serde(rename = "Name", default)]
    name: String,
    #[cfg(target_os = "macos")]
    #[serde(rename = "State", default)]
    state: String,
    #[serde(rename = "Resources", default)]
    resources: Option<RawMachineResources>,
    #[serde(rename = "Rootful", default)]
    rootful: bool,
    #[serde(rename = "UserModeNetworking", default)]
    user_mode_networking: Option<bool>,
}

#[cfg(any(target_os = "macos", test))]
#[derive(Deserialize)]
struct RawMachineResources {
    #[serde(rename = "CPUs", default)]
    cpus: Option<u32>,
    #[serde(rename = "Memory", default)]
    memory: Option<u64>,
    #[serde(rename = "DiskSize", default)]
    disk_size: Option<u64>,
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn parse_podman_machine_inspect(
    stdout: &[u8],
    fallback_name: &str,
) -> Option<PodmanMachineSettings> {
    let entries: Vec<RawMachineInspect> = serde_json::from_slice(stdout).ok()?;
    let chosen = entries
        .iter()
        .find(|e| e.name == fallback_name)
        .or_else(|| entries.first())?;
    let name = if chosen.name.trim().is_empty() {
        fallback_name.to_owned()
    } else {
        chosen.name.trim().to_owned()
    };
    Some(PodmanMachineSettings {
        name,
        cpus: chosen
            .resources
            .as_ref()
            .and_then(|r| r.cpus)
            .filter(|&v| v > 0),
        memory_mib: chosen
            .resources
            .as_ref()
            .and_then(|r| r.memory)
            .filter(|&v| v > 0),
        disk_size_gib: chosen
            .resources
            .as_ref()
            .and_then(|r| r.disk_size)
            .filter(|&v| v > 0),
        rootful: chosen.rootful,
        user_mode_networking: chosen.user_mode_networking,
    })
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn build_podman_reinit_args(
    settings: &PodmanMachineSettings,
    home: Option<&str>,
    share_volumes: bool,
) -> Vec<String> {
    let mut args = vec!["machine".to_owned(), "init".to_owned()];
    if let Some(cpus) = settings.cpus {
        args.push("--cpus".to_owned());
        args.push(cpus.to_string());
    }
    if let Some(mem) = settings.memory_mib {
        args.push("--memory".to_owned());
        args.push(mem.to_string());
    }
    if let Some(disk) = settings.disk_size_gib {
        args.push("--disk-size".to_owned());
        args.push(disk.to_string());
    }
    if settings.rootful {
        args.push("--rootful".to_owned());
    }
    if let Some(umn) = settings.user_mode_networking {
        args.push(format!("--user-mode-networking={umn}"));
    }
    args.extend(runtime::macos_podman_init_volume_args(home, share_volumes));
    args.push(settings.name.clone());
    args
}

fn installed_podman_projects(projects: Vec<Project>) -> Vec<Project> {
    projects
        .into_iter()
        .filter(|p| {
            p.built_image_id.is_some()
                && p.runtime_binding
                    .as_ref()
                    .map_or(EngineKind::Podman, |b| b.engine)
                    == EngineKind::Podman
        })
        .collect()
}

/// Inspects the current macOS Podman VM and lists which installed Pockets would
/// be migrated (and whether any unrelated non-Pockets workloads exist).
pub async fn inspect_podman_external_drives_plan(
    ctx: &AppContext,
) -> Result<PodmanExternalDrivesPlan, String> {
    if !cfg!(target_os = "macos") {
        return Ok(PodmanExternalDrivesPlan {
            supported: false,
            already_enabled: false,
            machine_name: None,
            migrated_pockets: Vec::new(),
            volumes_grant_pockets: Vec::new(),
            other_containers: Vec::new(),
            other_volumes: Vec::new(),
        });
    }

    let Ok((rt, detection)) = engine::resolve_runtime(EngineKind::Podman).await else {
        return Ok(PodmanExternalDrivesPlan {
            supported: false,
            already_enabled: false,
            machine_name: None,
            migrated_pockets: Vec::new(),
            volumes_grant_pockets: Vec::new(),
            other_containers: Vec::new(),
            other_volumes: Vec::new(),
        });
    };

    let machine_name = detection
        .identity
        .as_ref()
        .and_then(|id| id.context.clone());
    let already_enabled = detection.capabilities.external_drives_shared == Some(true);

    let store = ctx.store();
    let grant_store = StorageGrantStore::new(ctx.data_dir().to_path_buf());
    let podman_projects = installed_podman_projects(store.list()?);
    let mut volumes_grant_pockets = Vec::new();
    for project in &podman_projects {
        let mut uses_volumes = false;
        for env in [Environment::Installed, Environment::Preview] {
            if let Ok(grants) = grant_store.load(&project.id, env) {
                if grants.iter().any(|g| {
                    g.kind != GrantKind::NetworkShare && g.host_path.starts_with("/Volumes")
                }) {
                    uses_volumes = true;
                    break;
                }
            }
        }
        if uses_volumes {
            volumes_grant_pockets.push(project.manifest.metadata.name.clone());
        }
    }
    let migrated_pockets = podman_projects
        .into_iter()
        .map(|p| p.manifest.metadata.name)
        .collect();

    let inventory = rt.inventory_pockets_resources().await;
    if !inventory.engine_reachable {
        return Err(
            "Cannot verify all Podman containers and volumes. Check the runtime and retry.".into(),
        );
    }

    Ok(PodmanExternalDrivesPlan {
        supported: machine_name.is_some(),
        already_enabled,
        machine_name,
        migrated_pockets,
        volumes_grant_pockets,
        other_containers: inventory.other_containers,
        other_volumes: inventory.other_volumes,
    })
}

/// Safely enables `/Volumes` sharing on the macOS Podman Machine by backing up
/// all installed Podman Pockets' managed volumes, recreating the Podman VM with
/// `-v /Volumes:/Volumes` (preserving CPU, memory, disk, and rootful settings),
/// re-binding/rebuilding their images, and restoring every backup.
pub async fn enable_podman_external_drives(
    ctx: &AppContext,
) -> Result<EnableExternalDrivesResult, String> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = ctx;
        Err(
            "Enabling /Volumes on Podman Machine is only needed on macOS; Linux Podman can mount host directories directly."
                .to_owned(),
        )
    }

    #[cfg(target_os = "macos")]
    reconfigure_podman_external_drives_macos(ctx, true).await
}

/// Safely disables `/Volumes` sharing on the macOS Podman Machine by backing up
/// all installed Podman Pockets' managed volumes, recreating the Podman VM
/// without `/Volumes` (preserving CPU, memory, disk, and rootful settings),
/// re-binding/rebuilding their images, and restoring every backup.
pub async fn disable_podman_external_drives(
    ctx: &AppContext,
) -> Result<EnableExternalDrivesResult, String> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = ctx;
        Err(
            "Disabling /Volumes on Podman Machine is only applicable on macOS Podman Machine."
                .to_owned(),
        )
    }

    #[cfg(target_os = "macos")]
    reconfigure_podman_external_drives_macos(ctx, false).await
}

#[cfg(target_os = "macos")]
async fn is_podman_machine_stopped(podman_bin: &Path, machine_name: &str) -> bool {
    let Ok(out) = runtime::run_with_timeout(
        podman_bin,
        &["machine", "inspect", machine_name],
        Duration::from_secs(10),
    )
    .await
    else {
        return false;
    };
    let Ok(entries) = serde_json::from_slice::<Vec<RawMachineInspect>>(&out.stdout) else {
        return false;
    };
    entries
        .iter()
        .find(|e| e.name == machine_name)
        .or_else(|| entries.first())
        .is_some_and(|e| e.state.eq_ignore_ascii_case("stopped"))
}

/// Stops any active Podman previews and running installed Pockets cleanly before
/// stopping or restarting the Podman VM. Returns the project IDs of installed
/// Pockets that were running so callers can bring them back up automatically.
#[cfg(target_os = "macos")]
async fn stop_running_podman_pockets(
    ctx: &AppContext,
    rt: &engine::ContainerRuntime,
) -> Vec<String> {
    let mut previously_running = Vec::new();
    let store = ctx.store();
    let Ok(all_projects) = store.list() else {
        return previously_running;
    };
    for project in &all_projects {
        let _ = crate::project_preview::stop_owned(ctx, &project.id).await;
    }

    for project in installed_podman_projects(all_projects) {
        let is_running = if project.installed_manifest().is_v2() {
            let Ok(snapshot_dir) = store.source_path(&project.id) else {
                continue;
            };
            let Ok(plan) = compose::compile_app_plan(
                project.installed_manifest(),
                &snapshot_dir,
                &BTreeMap::new(),
                CompileMode::StaticValidation,
            ) else {
                continue;
            };
            let was_running = orchestrator::inspect_plan(rt, &project.id, &plan)
                .await
                .is_ok_and(|s| s.status.state == PocketState::Running);
            if was_running {
                let _ = orchestrator::stop_plan(rt, &project.id, &plan).await;
            }
            was_running
        } else if let Some(image_id) = project.built_image_id.as_deref() {
            let Ok(target) = Target::managed(project.installed_manifest(), &project.id, image_id)
                .map(|t| t.with_network_mode(project.network_mode))
            else {
                continue;
            };
            let was_running = pocket::inspect_target_with_runtime(rt, &target)
                .await
                .is_ok_and(|s| s.state == PocketState::Running);
            if was_running {
                let _ = pocket::stop_target_with_runtime(rt, &target).await;
            }
            was_running
        } else {
            false
        };
        if is_running {
            previously_running.push(project.id);
        }
    }
    previously_running
}

/// Unmounts any Pockets CIFS/SMB mounts inside the Podman VM and stops the VM
/// gracefully, tolerating an already-stopped VM or a stop that finishes right
/// as the timeout fires.
#[cfg(target_os = "macos")]
async fn stop_podman_machine_gracefully(
    podman_bin: &Path,
    machine_name: &str,
) -> Result<(), String> {
    if is_podman_machine_stopped(podman_bin, machine_name).await {
        return Ok(());
    }
    // Unmount active CIFS/SMB shares first so Linux systemd shutdown inside the
    // Podman VM never stalls waiting for network mounts to drain.
    nas_mount::unmount_all_network_shares(podman_bin).await;

    match runtime::run_detached_with_timeout(
        podman_bin,
        &["machine", "stop", machine_name],
        Duration::from_secs(120),
    )
    .await
    {
        Ok(_) => Ok(()),
        Err(err) => {
            let lower = err.to_ascii_lowercase();
            if lower.contains("not running")
                || lower.contains("already stopped")
                || is_podman_machine_stopped(podman_bin, machine_name).await
            {
                return Ok(());
            }
            Err(format!(
                "Could not stop Podman machine {machine_name:?}: {err}"
            ))
        }
    }
}

/// Locates an initialized local Podman machine even when the VM is currently
/// stopped (so VM memory resizing can recover cleanly after a stop/retry).
#[cfg(target_os = "macos")]
async fn discover_stopped_podman_machine() -> Option<(PathBuf, String)> {
    #[derive(Deserialize)]
    struct MachineListEntry {
        #[serde(rename = "Name", default)]
        name: String,
        #[serde(rename = "Default", default)]
        default: bool,
    }
    for bin in runtime::find_all_podman() {
        let Ok(out) = runtime::run_with_timeout(
            &bin,
            &["machine", "ls", "--format", "json"],
            Duration::from_secs(10),
        )
        .await
        else {
            continue;
        };
        let Ok(entries) = serde_json::from_slice::<Vec<MachineListEntry>>(&out.stdout) else {
            continue;
        };
        let chosen = entries
            .iter()
            .find(|e| e.default && !e.name.trim().is_empty())
            .or_else(|| entries.iter().find(|e| !e.name.trim().is_empty()));
        if let Some(entry) = chosen {
            let clean = entry.name.trim().trim_end_matches('*').to_owned();
            if !clean.is_empty() {
                return Some((bin, clean));
            }
        }
    }
    None
}

/// Freeze only verified installed bytes before any VM changes. Legacy
/// projects without an archive can use the working copy only on a digest match.
pub(crate) fn stage_installed_source(
    store: &crate::projects::Store,
    project: &Project,
    output: &std::path::Path,
) -> Result<std::path::PathBuf, String> {
    let installed = project
        .installed
        .as_ref()
        .ok_or("Missing installed revision.")?;
    if let Some(rev) = &installed.revision_id {
        let files = crate::revisions::revision_files(store, &project.id, rev)?;
        if crate::source::snapshot_digest(&files) != installed.source_digest {
            return Err(
                "Archived source differs from the installed revision. Nothing was changed.".into(),
            );
        }
        let context = output.join("installed");
        std::fs::create_dir(&context).map_err(|e| format!("Cannot stage installed source: {e}"))?;
        crate::source::write_snapshot(&context, &files)?;
        return Ok(context);
    }
    if project.has_pending_changes() || installed.manifest != project.manifest {
        return Err(format!(
            "Cannot verify the installed source for {:?}. Its working copy has pending edits and no installed archive is available.",
            installed.manifest.metadata.name
        ));
    }
    crate::source::prepare_build_context(store, project, output)
}

/// Points `plan` at the image references the installed version was built from.
pub(crate) fn pin_image_sources(
    plan: &mut crate::app_plan::AppPlan,
    installed: &crate::projects::InstalledRevision,
) -> Result<(), String> {
    for (service, image) in &installed.image_sources {
        let Some(crate::app_plan::ServiceImageSource::Prebuilt { image: source }) =
            plan.services.get_mut(service).map(|s| &mut s.source)
        else {
            return Err(format!(
                "Missing installed image source for {service}. Nothing was changed."
            ));
        };
        source.clone_from(image);
    }
    Ok(())
}

#[cfg(any(target_os = "macos", test))]
fn verify_migration_inventory(
    inventory: &engine::EngineInventory,
    transferred: &std::collections::BTreeSet<String>,
) -> Result<(), String> {
    if !inventory.engine_reachable || inventory.has_other_workloads() {
        return Err(
            "The Podman inventory changed or could not be verified. VM migration cancelled.".into(),
        );
    }
    let live: std::collections::BTreeSet<_> = inventory.pockets_volumes.iter().cloned().collect();
    if live != *transferred {
        return Err(format!(
            "Cannot account for every Podman volume before VM recreation. Check these volumes: {}.",
            live.symmetric_difference(transferred)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
async fn reconfigure_podman_external_drives_macos(
    ctx: &AppContext,
    share_volumes: bool,
) -> Result<EnableExternalDrivesResult, String> {
    let _settings_guard = ctx.runtime_settings.0.lock().await;
    let _lifecycle_guard = ctx.controller.lifecycle_guard().await?;
    let Some(_build_guard) = ctx.build_jobs.try_claim() else {
        return Err(
            "Cannot reconfigure the Podman VM while a build or update is in progress. Wait for it to finish and try again."
                .to_owned(),
        );
    };

    engine::invalidate_engine_probe_cache();
    let (rt, detection) = engine::resolve_runtime(EngineKind::Podman).await?;
    let currently_enabled = detection.capabilities.external_drives_shared == Some(true);
    if currently_enabled == share_volumes {
        let overview = engine::detect_overview(ctx.data_dir()).await;
        return Ok(EnableExternalDrivesResult {
            already_enabled: share_volumes,
            overview,
            migrated_pockets: Vec::new(),
            warnings: Vec::new(),
        });
    }

    let identity = detection
        .identity
        .as_ref()
        .ok_or_else(|| "Podman did not report an active local machine identity.".to_owned())?;
    let machine_name = identity
        .context
        .clone()
        .ok_or_else(|| "Could not determine the active Podman machine name.".to_owned())?;
    let podman_bin = identity.binary_path.clone();

    // Refuse cleanly if unrelated non-Pockets containers or volumes live in the VM.
    let inventory = rt.inventory_pockets_resources().await;
    if !inventory.engine_reachable {
        return Err(format!(
            "Could not inspect Podman machine {machine_name:?} before migration; refusing to recreate the VM."
        ));
    }
    if !inventory.other_containers.is_empty() || !inventory.other_volumes.is_empty() {
        let mut items = Vec::new();
        if !inventory.other_containers.is_empty() {
            items.push(format!(
                "containers: {}",
                inventory.other_containers.join(", ")
            ));
        }
        if !inventory.other_volumes.is_empty() {
            items.push(format!("volumes: {}", inventory.other_volumes.join(", ")));
        }
        return Err(format!(
            "Podman machine {machine_name:?} contains non-Pockets workloads ({}). \
             Pockets will not recreate the VM automatically while unrelated workloads exist. \
             Back them up or switch Pockets to Docker instead.",
            items.join("; ")
        ));
    }

    // Preserve existing machine sizing & rootful settings.
    let inspect_out = runtime::run_with_timeout(
        &podman_bin,
        &["machine", "inspect", &machine_name],
        Duration::from_secs(15),
    )
    .await?;
    let machine_settings = parse_podman_machine_inspect(&inspect_out.stdout, &machine_name)
        .filter(|settings| settings.name == machine_name)
        .ok_or("Cannot verify the Podman machine settings. VM migration cancelled.")?;

    let store = ctx.store();
    let staging_dir = ctx.staging_dir()?;
    let all_projects = store.list()?;
    let projects = installed_podman_projects(all_projects.clone());

    // Phase 1: Export all installed Podman Pockets' managed volumes to the host
    // BEFORE modifying the Podman VM. Any error here leaves the VM 100% untouched.
    let migration_dir = ctx
        .data_dir()
        .join("migrations")
        .join(format!("podman-volumes-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&migration_dir)
        .map_err(|e| format!("Could not create migration backup directory: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&migration_dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("Cannot secure migration backups: {e}"))?;
    }

    struct MigratedEntry {
        project: Project,
        snapshot_dir: PathBuf,
        plan: Option<crate::app_plan::AppPlan>,
        backup_archive: Option<PathBuf>,
    }
    let build_out_root =
        staging_dir.join(format!("podman-migrate-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir(&build_out_root).map_err(|e| format!("Cannot stage migration: {e}"))?;
    struct StagingGuard(PathBuf);
    impl Drop for StagingGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _guard = StagingGuard(build_out_root.clone());
    let mut backed_up = Vec::with_capacity(projects.len());
    for project in projects {
        project
            .effective_runtime_binding()
            .verify_against(identity)?;
        backup_v2::require_recovered(&store, &project.id)?;
        let output = build_out_root.join(&project.id);
        std::fs::create_dir(&output).map_err(|e| format!("Cannot stage Pocket: {e}"))?;
        let snapshot_dir = stage_installed_source(&store, &project, &output)?;
        let plan = if project.installed_manifest().is_v2() {
            let mut plan = compose::compile_app_plan(
                project.installed_manifest(),
                &snapshot_dir,
                &BTreeMap::new(),
                CompileMode::StaticValidation,
            )?;
            if let Some(installed) = &project.installed {
                pin_image_sources(&mut plan, installed)?;
            }
            // This private transfer replaces the entire VM. Even cache volumes
            // excluded from ordinary backups must survive the move.
            for volume in plan
                .volumes
                .values_mut()
                .filter(|v| v.volume_type == VolumeType::Managed)
            {
                volume.backup_policy = BackupPolicy::Manual;
            }
            Some(plan)
        } else {
            None
        };
        backed_up.push(MigratedEntry {
            project,
            snapshot_dir,
            plan,
            backup_archive: None,
        });
    }
    for project in &all_projects {
        crate::project_preview::stop_owned(ctx, &project.id).await?;
    }
    let mut transferred = std::collections::BTreeSet::new();
    for entry in &mut backed_up {
        let project = &entry.project;
        entry.backup_archive = if let Some(plan) = &entry.plan {
            orchestrator::stop_plan(&rt, &project.id, plan).await?;
            let mut managed = plan
                .volumes
                .iter()
                .filter(|(_, v)| v.volume_type == VolumeType::Managed)
                .map(|(name, _)| orchestrator::service_volume_name(&project.id, name));
            if managed.any(|name| inventory.pockets_volumes.contains(&name)) {
                let archive = migration_dir.join(format!("{}.pockets-backup.tar", project.id));
                let manifest = backup_v2::export_plan_backup(
                    &rt,
                    &project.id,
                    plan,
                    &archive,
                    &staging_dir,
                    BackupScope::ManualFull,
                    None,
                )
                .await
                .map_err(|e| {
                    format!(
                        "Aborted before touching Podman VM: could not back up Pocket {:?}: {e}",
                        project.manifest.metadata.name
                    )
                })?;
                // Prove the exported archive can pass the actual restore checks
                // while the original VM and its data still exist.
                backup_v2::stage_restore(plan, &archive, &staging_dir)?;
                transferred.extend(
                    manifest
                        .volumes
                        .iter()
                        .map(|v| orchestrator::service_volume_name(&project.id, &v.name)),
                );
                Some(archive)
            } else {
                None
            }
        } else {
            let image_id = project
                .built_image_id
                .as_deref()
                .ok_or_else(|| format!("Pocket {:?} has no built image.", project.id))?;
            let target = Target::managed(project.installed_manifest(), &project.id, image_id)?
                .with_network_mode(project.network_mode);
            pocket::stop_target_with_runtime(&rt, &target).await?;
            if pocket::has_owned_volume_with_runtime(&rt, &target).await? {
                let archive = migration_dir.join(format!("{}.tar", project.id));
                pocket::export_volume_with_runtime(&rt, &target, &archive)
                    .await
                    .map_err(|e| {
                        format!(
                            "Aborted before touching Podman VM: could not back up Pocket {:?}: {e}",
                            project.manifest.metadata.name
                        )
                    })?;
                pocket::validate_tar_backup(&archive)?;
                transferred.insert(orchestrator::service_volume_name(&project.id, "data"));
                Some(archive)
            } else {
                None
            }
        };
    }
    // Repeat the scan immediately before destruction. Untracked, newly
    // created and accidentally omitted volumes all cancel the operation.
    verify_migration_inventory(&rt.inventory_pockets_resources().await, &transferred)?;

    // Phase 2: Stop cleanly (unmounting CIFS shares first), remove, re-initialize
    // with or without `/Volumes:/Volumes`, and start Podman VM.
    stop_podman_machine_gracefully(&podman_bin, &machine_settings.name).await?;
    runtime::run_detached_with_timeout(
        &podman_bin,
        &["machine", "rm", "-f", &machine_settings.name],
        Duration::from_secs(60),
    )
    .await
    .map_err(|e| {
        format!(
            "Could not remove old Podman machine {:?}: {e}. Your backups are safely preserved at {}.",
            machine_settings.name,
            migration_dir.display()
        )
    })?;

    let home = std::env::var_os("HOME").and_then(|h| h.into_string().ok());
    let init_args_owned =
        build_podman_reinit_args(&machine_settings, home.as_deref(), share_volumes);
    let init_args: Vec<&str> = init_args_owned.iter().map(String::as_str).collect();
    let mode_label = if share_volumes {
        "with /Volumes"
    } else {
        "without /Volumes"
    };
    runtime::run_detached_with_timeout(&podman_bin, &init_args, Duration::from_secs(300))
        .await
        .map_err(|e| {
            format!(
                "Could not initialize Podman machine {mode_label}: {e}. Your backups are safely preserved at {}.",
                migration_dir.display()
            )
        })?;

    runtime::run_detached_with_timeout(
        &podman_bin,
        &["machine", "start", &machine_settings.name],
        Duration::from_secs(120),
    )
    .await
    .map_err(|e| {
        format!(
            "Podman machine was recreated {mode_label}, but failed to start: {e}. Your backups are safely preserved at {}.",
            migration_dir.display()
        )
    })?;

    engine::invalidate_engine_probe_cache();
    let (new_rt, new_detection) = engine::resolve_runtime(EngineKind::Podman)
        .await
        .map_err(|e| {
            format!(
                "Recreated Podman machine is not ready yet: {e}. Your backups are safely preserved at {}.",
                migration_dir.display()
            )
        })?;
    let new_identity = new_detection.identity.as_ref().ok_or_else(|| {
        format!(
            "Recreated Podman machine did not report an identity. Backups are at {}.",
            migration_dir.display()
        )
    })?;
    let new_binding = PocketRuntimeBinding::from_identity(new_identity);

    // Phase 3: Re-bind each Pocket, rebuild/re-pull its image(s), and restore its data volume(s).
    let mut migrated_names = Vec::new();
    let mut warnings = Vec::new();

    for mut entry in backed_up {
        let pocket_name = entry.project.installed_manifest().metadata.name.clone();
        let build_out_dir = build_out_root.join(&entry.project.id);
        let snapshot_dir = entry.snapshot_dir;

        entry.project.runtime_binding = Some(new_binding.clone());
        entry.project.desired_running = false;
        let progress = BuildProgressHandle::new();

        if let Some(plan) = entry.plan {
            match orchestrator::prepare_plan_images(
                &new_rt,
                &entry.project.id,
                &plan,
                &snapshot_dir,
                &build_out_dir,
                &progress,
            )
            .await
            {
                Ok((primary_id, service_images)) => {
                    entry.project.built_image_id = Some(primary_id.clone());
                    if let Some(inst) = entry.project.installed.as_mut() {
                        inst.image_id = primary_id;
                        inst.service_images = service_images;
                    }
                    if let Err(err) = store.save(&entry.project) {
                        warnings.push(format!("Could not save {pocket_name:?} metadata: {err}"));
                        continue;
                    }
                }
                Err(err) => {
                    let _ = store.save(&entry.project);
                    warnings.push(format!(
                        "Could not re-prepare images for {pocket_name:?} ({err}). Its backup is preserved at {}.",
                        entry
                            .backup_archive
                            .as_deref()
                            .map(Path::display)
                            .map(|d| d.to_string())
                            .unwrap_or_else(|| migration_dir.display().to_string())
                    ));
                    continue;
                }
            }

            if let Some(archive) = &entry.backup_archive {
                if let Err(err) = backup_v2::restore_plan_backup(
                    &store,
                    &new_rt,
                    &entry.project.id,
                    &plan,
                    archive,
                    &staging_dir,
                )
                .await
                {
                    warnings.push(format!(
                        "Could not restore data for {pocket_name:?} ({err}). Restore manually from {}.",
                        archive.display()
                    ));
                    continue;
                }
            }
        } else {
            let source_build_args = entry.project.installed_manifest().source_build_args();
            let new_image_id = match builder::build_image_with_runtime_and_args(
                &new_rt,
                &snapshot_dir,
                &build_out_dir,
                &entry.project.id,
                &source_build_args,
                &progress,
            )
            .await
            {
                Ok(img) => img,
                Err(err) => {
                    let _ = store.save(&entry.project);
                    warnings.push(format!(
                        "Could not rebuild {pocket_name:?} ({err}). Its backup is preserved at {}.",
                        entry
                            .backup_archive
                            .as_deref()
                            .map(Path::display)
                            .map(|d| d.to_string())
                            .unwrap_or_else(|| migration_dir.display().to_string())
                    ));
                    continue;
                }
            };

            entry.project.built_image_id = Some(new_image_id.clone());
            if let Some(inst) = entry.project.installed.as_mut() {
                inst.image_id = new_image_id.clone();
            }
            if let Err(err) = store.save(&entry.project) {
                warnings.push(format!("Could not save {pocket_name:?} metadata: {err}"));
                continue;
            }

            if let Some(archive) = &entry.backup_archive {
                let target = match Target::managed(
                    entry.project.installed_manifest(),
                    &entry.project.id,
                    &new_image_id,
                ) {
                    Ok(t) => t.with_network_mode(entry.project.network_mode),
                    Err(err) => {
                        warnings.push(format!(
                            "Could not prepare restore target for {pocket_name:?} ({err}). Restore manually from {}.",
                            archive.display()
                        ));
                        continue;
                    }
                };
                if let Err(err) =
                    pocket::restore_volume_with_runtime(&new_rt, &target, archive, &staging_dir)
                        .await
                {
                    warnings.push(format!(
                        "Could not restore data for {pocket_name:?} ({err}). Restore manually from {}.",
                        archive.display()
                    ));
                    continue;
                }
            }
        }

        migrated_names.push(pocket_name);
    }

    if warnings.is_empty() {
        let _ = std::fs::remove_dir_all(&migration_dir);
    }

    if new_detection.capabilities.external_drives_shared != Some(share_volumes) {
        let msg = if share_volumes {
            "Podman machine restarted, but /Volumes did not appear in VM mounts yet. Refresh runtime status or verify Podman machine mounts."
        } else {
            "Podman machine restarted, but /Volumes still appears in VM mounts. Refresh runtime status or verify Podman machine mounts."
        };
        warnings.push(msg.to_owned());
    }

    engine::invalidate_engine_probe_cache();
    let overview = engine::detect_overview(ctx.data_dir()).await;

    Ok(EnableExternalDrivesResult {
        already_enabled: false,
        overview,
        migrated_pockets: migrated_names,
        warnings,
    })
}

const MIN_PODMAN_VM_MEMORY_MIB: u64 = 1024;
const MAX_PODMAN_VM_MEMORY_MIB: u64 = 65536;

/// Validates a requested macOS Podman VM memory allocation in MiB against both
/// Pockets' safe bounds (1 GiB ..= 64 GiB) and host physical RAM (at most 75%).
pub(crate) fn validate_podman_vm_memory_mib(
    memory_mib: u64,
    host_memory_bytes: Option<u64>,
) -> Result<(), String> {
    if !(MIN_PODMAN_VM_MEMORY_MIB..=MAX_PODMAN_VM_MEMORY_MIB).contains(&memory_mib) {
        return Err(format!(
            "Podman VM memory must be between 1 GiB (1024 MiB) and 64 GiB (65536 MiB); got {memory_mib} MiB."
        ));
    }
    if let Some(host_bytes) = host_memory_bytes {
        let max_safe_mib = ((host_bytes / (1024 * 1024)) * 3) / 4;
        if max_safe_mib >= MIN_PODMAN_VM_MEMORY_MIB && memory_mib > max_safe_mib {
            let host_gib = host_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
            let max_gib = max_safe_mib as f64 / 1024.0;
            return Err(format!(
                "Requested VM memory ({:.1} GiB) exceeds 75% of this Mac's {:.0} GiB RAM. Choose at most {:.1} GiB.",
                memory_mib as f64 / 1024.0,
                host_gib,
                max_gib
            ));
        }
    }
    Ok(())
}

/// Resizes the active macOS Podman Machine's RAM via `podman machine set --memory`
/// (restarting the VM in place without recreating it or losing any Pocket data).
pub async fn set_podman_machine_memory(
    ctx: &AppContext,
    memory_mib: u64,
) -> Result<RuntimeOverview, String> {
    validate_podman_vm_memory_mib(memory_mib, runtime::host_memory_bytes())?;

    #[cfg(not(target_os = "macos"))]
    {
        let _ = ctx;
        Err(
            "Podman VM memory resizing is only applicable on macOS Podman Machine; Linux Podman shares host RAM directly."
                .to_owned(),
        )
    }

    #[cfg(target_os = "macos")]
    {
        let settings_guard = ctx.runtime_settings.0.lock().await;
        let lifecycle_guard = ctx.controller.lifecycle_guard().await?;
        let Some(build_guard) = ctx.build_jobs.try_claim() else {
            return Err(
                "Cannot resize Podman VM memory while a build or update is in progress. Wait for it to finish and try again."
                    .to_owned(),
            );
        };

        engine::invalidate_engine_probe_cache();
        let (podman_bin, machine_name, previously_running) =
            match engine::resolve_runtime(EngineKind::Podman).await {
                Ok((rt, detection)) => {
                    let identity = detection.identity.as_ref().ok_or_else(|| {
                        "Podman did not report an active local machine identity.".to_owned()
                    })?;
                    let machine_name = identity.context.clone().ok_or_else(|| {
                        "Could not determine the active Podman machine name.".to_owned()
                    })?;
                    let podman_bin = identity.binary_path.clone();
                    // Stop running Pockets and previews first so open container handles
                    // and CIFS mounts don't stall `podman machine stop`.
                    let running_ids = stop_running_podman_pockets(ctx, &rt).await;
                    (podman_bin, machine_name, running_ids)
                }
                Err(resolve_err) => {
                    // Recover cleanly when the Podman VM is already stopped (e.g. after
                    // a previous timeout or manual stop).
                    let (podman_bin, machine_name) =
                        discover_stopped_podman_machine().await.ok_or(resolve_err)?;
                    (podman_bin, machine_name, Vec::new())
                }
            };

        stop_podman_machine_gracefully(&podman_bin, &machine_name).await?;

        let mem_str = memory_mib.to_string();
        let set_res = runtime::run_with_timeout(
            &podman_bin,
            &["machine", "set", "--memory", &mem_str, &machine_name],
            Duration::from_secs(30),
        )
        .await;

        // Always attempt to start the machine back up even if `set` failed.
        let start_res = runtime::run_detached_with_timeout(
            &podman_bin,
            &["machine", "start", &machine_name],
            Duration::from_secs(120),
        )
        .await;

        if let Err(err) = set_res {
            return Err(format!(
                "Could not update Podman machine memory to {memory_mib} MiB: {err}"
            ));
        }
        start_res.map_err(|e| {
            format!("Updated Podman machine memory to {memory_mib} MiB, but restarting the VM failed: {e}")
        })?;

        engine::invalidate_engine_probe_cache();
        drop(build_guard);
        drop(lifecycle_guard);
        drop(settings_guard);

        // Automatically bring back any Pockets that were running before the VM
        // restart (which also re-mounts their NAS shares cleanly).
        for id in previously_running {
            let _ = crate::project_lifecycle::start_project(ctx, id).await;
        }

        Ok(engine::detect_overview(ctx.data_dir()).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_podman_machine_inspect_and_builds_reinit_args_with_volumes() {
        let raw = br#"[
          {
            "Name": "podman-machine-default",
            "Resources": { "CPUs": 9, "DiskSize": 100, "Memory": 2048 },
            "Rootful": false,
            "UserModeNetworking": true
          }
        ]"#;
        let settings =
            parse_podman_machine_inspect(raw, "podman-machine-default").expect("should parse");
        assert_eq!(settings.name, "podman-machine-default");
        assert_eq!(settings.cpus, Some(9));
        assert_eq!(settings.memory_mib, Some(2048));
        assert_eq!(settings.disk_size_gib, Some(100));
        assert!(!settings.rootful);
        assert_eq!(settings.user_mode_networking, Some(true));

        let args = build_podman_reinit_args(&settings, Some("/Users/alice"), true);
        assert!(args.windows(2).any(|w| w == ["--cpus", "9"]));
        assert!(args.windows(2).any(|w| w == ["--memory", "2048"]));
        assert!(args.windows(2).any(|w| w == ["--disk-size", "100"]));
        assert!(args.contains(&"--user-mode-networking=true".to_owned()));
        assert!(args.windows(2).any(|w| w == ["-v", "/Users:/Users"]));
        assert!(args.windows(2).any(|w| w == ["-v", "/private:/private"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["-v", "/var/folders:/var/folders"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["-v", "/Users/alice/.config/containers:/etc/containers"]));
        assert!(args.windows(2).any(|w| w == ["-v", "/Volumes:/Volumes"]));
        assert_eq!(
            args.last().map(String::as_str),
            Some("podman-machine-default")
        );

        let args_without = build_podman_reinit_args(&settings, Some("/Users/alice"), false);
        assert!(args_without
            .windows(2)
            .any(|w| w == ["-v", "/Users:/Users"]));
        assert!(!args_without
            .windows(2)
            .any(|w| w == ["-v", "/Volumes:/Volumes"]));
    }

    #[test]
    fn validate_podman_vm_memory_mib_enforces_bounds_and_host_cap() {
        let host_16g = Some(16 * 1024 * 1024 * 1024);
        assert!(validate_podman_vm_memory_mib(4096, host_16g).is_ok());
        assert!(validate_podman_vm_memory_mib(12288, host_16g).is_ok());
        assert!(validate_podman_vm_memory_mib(16384, host_16g).is_err());
        assert!(validate_podman_vm_memory_mib(512, host_16g).is_err());
        assert!(validate_podman_vm_memory_mib(32768, Some(64 * 1024 * 1024 * 1024)).is_ok());
        assert!(validate_podman_vm_memory_mib(49152, Some(64 * 1024 * 1024 * 1024)).is_ok());
        assert!(validate_podman_vm_memory_mib(65536, Some(64 * 1024 * 1024 * 1024)).is_err());
        assert!(validate_podman_vm_memory_mib(65536, Some(128 * 1024 * 1024 * 1024)).is_ok());
        assert!(validate_podman_vm_memory_mib(81920, Some(128 * 1024 * 1024 * 1024)).is_err());
    }
    #[test]
    fn migration_requires_exact_volume_inventory() {
        let mut inventory = engine::EngineInventory {
            engine_reachable: true,
            pockets_volumes: vec!["data".into()],
            ..Default::default()
        };
        let copied = std::collections::BTreeSet::from(["data".to_string()]);
        assert!(verify_migration_inventory(&inventory, &copied).is_ok());
        inventory.engine_reachable = false;
        assert!(verify_migration_inventory(&inventory, &copied).is_err());
        inventory.engine_reachable = true;
        inventory.pockets_volumes.push("omitted".into());
        assert!(verify_migration_inventory(&inventory, &copied).is_err());
    }
    #[test]
    fn migration_stages_installed_revision_and_refuses_unverified_pending_source() {
        use crate::projects::{Phase, Store};
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::new(tmp.path().join("store"));
        let src = tmp.path().join("source");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(
            src.join("pocket.yaml"),
            include_str!("../../../examples/hello-pocket/pocket.yaml"),
        )
        .unwrap();
        std::fs::write(src.join("Containerfile"), "FROM scratch").unwrap();
        std::fs::write(src.join("code"), "installed").unwrap();
        let mut project = crate::source::import_project(&store, &src).unwrap();
        let rev = crate::revisions::archive_current(&store, &project.id, "Installed").unwrap();
        project.built_image_id = Some(format!("sha256:{}", "a".repeat(64)));
        project.phase = Phase::Installed;
        store.save(&project).unwrap();
        std::fs::write(src.join("code"), "unpublished").unwrap();
        let mut edited =
            crate::revisions::publish_working(&store, &project.id, &src, "Edit").unwrap();
        assert!(edited.has_pending_changes());
        assert!(stage_installed_source(&store, &edited, tmp.path()).is_err());
        edited.installed.as_mut().unwrap().revision_id = Some(rev.id);
        let stage = stage_installed_source(&store, &edited, tmp.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(stage.join("code")).unwrap(),
            "installed"
        );
    }
}
