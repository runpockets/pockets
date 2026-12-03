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

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::backup_v2::{self, BackupScope};
use crate::builder::{self, BuildProgressHandle};
use crate::compose::{self, CompileMode};
use crate::engine::{self, EngineKind, PocketRuntimeBinding, RuntimeOverview};
use crate::manifest::{BackupPolicy, VolumeType};
use crate::orchestrator;
use crate::pocket::{self, Target};
use crate::projects::Project;
use crate::runtime;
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PodmanMachineSettings {
    pub name: String,
    pub cpus: Option<u32>,
    pub memory_mib: Option<u64>,
    pub disk_size_gib: Option<u64>,
    pub rootful: bool,
    pub user_mode_networking: Option<bool>,
}

#[derive(Deserialize)]
struct RawMachineInspect {
    #[serde(rename = "Name", default)]
    name: String,
    #[serde(rename = "Resources", default)]
    resources: Option<RawMachineResources>,
    #[serde(rename = "Rootful", default)]
    rootful: bool,
    #[serde(rename = "UserModeNetworking", default)]
    user_mode_networking: Option<bool>,
}

#[derive(Deserialize)]
struct RawMachineResources {
    #[serde(rename = "CPUs", default)]
    cpus: Option<u32>,
    #[serde(rename = "Memory", default)]
    memory: Option<u64>,
    #[serde(rename = "DiskSize", default)]
    disk_size: Option<u64>,
}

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

pub(crate) fn build_podman_reinit_args(
    settings: &PodmanMachineSettings,
    home: Option<&str>,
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
    args.extend(runtime::macos_podman_init_volume_args(home, true));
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
    let migrated_pockets = installed_podman_projects(store.list()?)
        .into_iter()
        .map(|p| p.manifest.metadata.name)
        .collect();

    let inventory = rt.inventory_pockets_resources().await;

    Ok(PodmanExternalDrivesPlan {
        supported: machine_name.is_some(),
        already_enabled,
        machine_name,
        migrated_pockets,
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
        return Err(
            "Enabling /Volumes on Podman Machine is only needed on macOS; Linux Podman can mount host directories directly."
                .to_owned(),
        );
    }

    #[cfg(target_os = "macos")]
    enable_podman_external_drives_macos(ctx).await
}

#[cfg(target_os = "macos")]
async fn enable_podman_external_drives_macos(
    ctx: &AppContext,
) -> Result<EnableExternalDrivesResult, String> {
    let _settings_guard = ctx.runtime_settings.0.lock().await;
    let _lifecycle_guard = ctx.controller.lifecycle_guard().await;
    let Some(_build_guard) = ctx.build_jobs.try_claim() else {
        return Err(
            "Cannot reconfigure the Podman VM while a build or update is in progress. Wait for it to finish and try again."
                .to_owned(),
        );
    };

    engine::invalidate_engine_probe_cache();
    let (rt, detection) = engine::resolve_runtime(EngineKind::Podman).await?;
    if detection.capabilities.external_drives_shared == Some(true) {
        let overview = engine::detect_overview(ctx.data_dir()).await;
        return Ok(EnableExternalDrivesResult {
            already_enabled: true,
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
        .unwrap_or(PodmanMachineSettings {
            name: machine_name.clone(),
            cpus: None,
            memory_mib: None,
            disk_size_gib: None,
            rootful: false,
            user_mode_networking: None,
        });

    let store = ctx.store();
    let staging_dir = ctx.staging_dir()?;
    let projects = installed_podman_projects(store.list()?);

    // Stop any active live previews before recreating the VM.
    for project in &projects {
        let _ = crate::project_preview::stop_owned(ctx, &project.id).await;
    }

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
        let _ = std::fs::set_permissions(&migration_dir, std::fs::Permissions::from_mode(0o700));
    }

    struct MigratedEntry {
        project: Project,
        is_v2: bool,
        backup_archive: Option<PathBuf>,
    }

    let mut backed_up: Vec<MigratedEntry> = Vec::with_capacity(projects.len());
    for project in projects {
        let is_v2 = project.installed_manifest().is_v2();
        let backup_archive = if is_v2 {
            let snapshot_dir = store.source_path(&project.id)?;
            let plan = compose::compile_app_plan(
                project.installed_manifest(),
                &snapshot_dir,
                &BTreeMap::new(),
                CompileMode::StaticValidation,
            )?;
            let _ = orchestrator::stop_plan(&rt, &project.id, &plan).await;

            // Only export when at least one Auto/Manual managed volume actually exists.
            let mut has_any_volume = false;
            for (vol_name, vol_plan) in &plan.volumes {
                if vol_plan.volume_type == VolumeType::Managed
                    && matches!(
                        vol_plan.backup_policy,
                        BackupPolicy::Auto | BackupPolicy::Manual
                    )
                {
                    let engine_vol = orchestrator::service_volume_name(&project.id, vol_name);
                    let filter = format!("^{engine_vol}$");
                    if rt
                        .volume_list(Some(&filter))
                        .await?
                        .iter()
                        .any(|v| v == &engine_vol)
                    {
                        has_any_volume = true;
                        break;
                    }
                }
            }
            if has_any_volume {
                let archive = migration_dir.join(format!("{}.pockets-backup.tar", project.id));
                backup_v2::export_plan_backup(
                    &rt,
                    &project.id,
                    &plan,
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
            let _ = pocket::stop_target_with_runtime(&rt, &target).await;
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
                Some(archive)
            } else {
                None
            }
        };

        backed_up.push(MigratedEntry {
            project,
            is_v2,
            backup_archive,
        });
    }

    // Phase 2: Stop, remove, re-initialize with `/Volumes:/Volumes`, and start Podman VM.
    let _ = runtime::run_detached_with_timeout(
        &podman_bin,
        &["machine", "stop", &machine_settings.name],
        Duration::from_secs(60),
    )
    .await;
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
    let init_args_owned = build_podman_reinit_args(&machine_settings, home.as_deref());
    let init_args: Vec<&str> = init_args_owned.iter().map(String::as_str).collect();
    runtime::run_detached_with_timeout(&podman_bin, &init_args, Duration::from_secs(300))
        .await
        .map_err(|e| {
            format!(
                "Could not initialize Podman machine with /Volumes: {e}. Your backups are safely preserved at {}.",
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
            "Podman machine was recreated with /Volumes, but failed to start: {e}. Your backups are safely preserved at {}.",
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
    let build_out_root =
        staging_dir.join(format!("podman-migrate-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&build_out_root)
        .map_err(|e| format!("Could not create migration build directory: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&build_out_root, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("Could not secure migration build directory: {e}"))?;
    }

    for mut entry in backed_up {
        let pocket_name = entry.project.manifest.metadata.name.clone();
        let build_out_dir = build_out_root.join(&entry.project.id);
        let _ = std::fs::create_dir_all(&build_out_dir);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ =
                std::fs::set_permissions(&build_out_dir, std::fs::Permissions::from_mode(0o700));
        }
        let snapshot_dir = match store.source_path(&entry.project.id) {
            Ok(p) => p,
            Err(err) => {
                warnings.push(format!(
                    "Could not locate saved source for {pocket_name:?}: {err}"
                ));
                continue;
            }
        };

        entry.project.runtime_binding = Some(new_binding.clone());
        entry.project.desired_running = false;
        let progress = BuildProgressHandle::new();

        if entry.is_v2 {
            let plan = match compose::compile_app_plan(
                entry.project.installed_manifest(),
                &snapshot_dir,
                &BTreeMap::new(),
                CompileMode::StaticValidation,
            ) {
                Ok(p) => p,
                Err(err) => {
                    warnings.push(format!(
                        "Could not compile {pocket_name:?} after VM reset: {err}"
                    ));
                    continue;
                }
            };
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
            let new_image_id = match builder::build_image_with_runtime(
                &new_rt,
                &snapshot_dir,
                &build_out_dir,
                &entry.project.id,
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
                let target = Target::managed(
                    entry.project.installed_manifest(),
                    &entry.project.id,
                    &new_image_id,
                )?
                .with_network_mode(entry.project.network_mode);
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

    let _ = std::fs::remove_dir_all(&build_out_root);
    if warnings.is_empty() {
        let _ = std::fs::remove_dir_all(&migration_dir);
    }

    if new_detection.capabilities.external_drives_shared != Some(true) {
        warnings.push(
            "Podman machine restarted, but /Volumes did not appear in VM mounts yet. Refresh runtime status or verify Podman machine mounts."
                .to_owned(),
        );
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

        let args = build_podman_reinit_args(&settings, Some("/Users/alice"));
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
    }
}
