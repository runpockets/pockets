//! Moves an installed Pocket onto a container engine it was not installed on,
//! for example after copying Pockets' data folder to a new computer or
//! recreating the Podman machine.
//!
//! A Pocket stays locked to its recorded engine, because starting it elsewhere
//! would silently give it empty volumes. Recovery is the one deliberate way
//! past that lock: it rebuilds the installed version's images, puts the data
//! back, and only then records the new engine. If it fails or is killed, the
//! Pocket is still locked and recovery can be run again.

use std::future::Future;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::app_plan::AppPlan;
use crate::backup_v2;
use crate::builder::BuildProgressHandle;
use crate::compose::CompileMode;
use crate::engine::{ContainerRuntime, PocketRuntimeBinding, RuntimeIdentity};
use crate::manifest::{BackupPolicy, VolumeType};
use crate::project_lifecycle::{compile_installed_plan, managed_target, restore_data_with_runtime};
use crate::projects::{Project, Store};

/// Where a recovered Pocket's data comes from.
pub(crate) enum RecoverySource {
    /// A backup, plus volumes that did not exist when it was saved.
    Archive { path: PathBuf, absent: Vec<String> },
    /// Whatever is already on this engine. With `allow_empty`, volumes that
    /// are missing start out empty.
    Current { allow_empty: bool },
}

/// Whether the current engine already holds a Pocket's data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DataState {
    /// Every volume that a backup would cover is here.
    Found,
    /// At least one is missing, or was left partial by a killed recovery.
    Missing,
    /// The Pocket saves nothing.
    None,
}

#[derive(Debug)]
pub(crate) struct Recovered {
    pub project: Project,
    pub skipped_volumes: Vec<String>,
    /// Volumes with no data, which start out empty.
    pub missing_volumes: Vec<String>,
    pub undo_saved: bool,
}

/// Removes the staged source and build output when recovery ends.
struct Staging(PathBuf);

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn create_private_dir(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(dir)
        .map_err(|err| format!("Could not prepare the recovery folder: {err}"))
}

fn no_saved_data(missing: &[String]) -> String {
    format!(
        "There is no saved data for {} here. Choose a backup, or choose to start without it.",
        missing.join(", ")
    )
}

fn installed_plan(store: &Store, project: &Project) -> Result<Option<AppPlan>, String> {
    if !project.installed_manifest().is_v2() {
        return Ok(None);
    }
    compile_installed_plan(
        store,
        project,
        &Default::default(),
        CompileMode::StaticValidation,
    )
    .map(Some)
}

/// The Pocket's data volumes as (display name, engine name).
fn data_volumes(
    project: &Project,
    plan: Option<&AppPlan>,
) -> Result<Vec<(String, String)>, String> {
    let Some(plan) = plan else {
        let image = project
            .built_image_id
            .as_deref()
            .ok_or("Only an installed Pocket can be recovered.")?;
        let volume = managed_target(project, image)?.volume();
        return Ok(vec![("data".to_owned(), volume)]);
    };
    Ok(plan
        .volumes
        .iter()
        .filter(|(_, volume)| {
            volume.volume_type == VolumeType::Managed
                && matches!(
                    volume.backup_policy,
                    BackupPolicy::Auto | BackupPolicy::Manual
                )
        })
        .map(|(name, _)| {
            let volume = crate::orchestrator::service_volume_name(&project.id, name);
            (name.clone(), volume)
        })
        .collect())
}

async fn missing_volumes(
    rt: &ContainerRuntime,
    volumes: &[(String, String)],
) -> Result<Vec<String>, String> {
    let mut missing = Vec::new();
    for (name, volume) in volumes {
        let found = rt.volume_list(Some(&format!("^{volume}$"))).await?;
        if !found.contains(volume) {
            missing.push(name.clone());
        }
    }
    Ok(missing)
}

/// How much data a backup of this Pocket would copy, if its engine can tell.
pub(crate) async fn data_bytes(
    store: &Store,
    rt: &ContainerRuntime,
    project: &Project,
) -> Option<u64> {
    let plan = installed_plan(store, project).ok()?;
    let volumes = data_volumes(project, plan.as_ref()).ok()?;
    let sizes = rt.volume_sizes().await.ok()?;
    let known = volumes.iter().filter_map(|(_, volume)| sizes.get(volume));
    Some(known.sum())
}

/// Machine-local record of initialized volumes. An explicit reset, undo
/// or recovery may legitimately change which names should exist.
pub(crate) struct VolumeCounts {
    pub expected: usize,
    pub present: usize,
    pub lost: Vec<String>,
}

impl VolumeCounts {
    pub fn require_intact(&self) -> Result<(), String> {
        if self.lost.is_empty() {
            return Ok(());
        }
        Err(format!(
            "Saved data is missing for {}. Recover this Pocket before continuing.",
            self.lost.join(", ")
        ))
    }
}

fn inventory_path(store: &Store, id: &str) -> Result<PathBuf, String> {
    crate::projects::validate_project_id(id)?;
    Ok(store.root().join(id).join("initialized-volumes.json"))
}

pub(crate) async fn record_restored_volumes(
    store: &Store,
    rt: &ContainerRuntime,
    project: &Project,
) -> Result<Vec<String>, String> {
    let plan = installed_plan(store, project)?;
    let volumes = data_volumes(project, plan.as_ref())?;
    let missing = missing_volumes(rt, &volumes).await?;
    record_volumes(store, project, &missing)?;
    Ok(missing)
}

pub(crate) fn record_volumes(
    store: &Store,
    project: &Project,
    missing: &[String],
) -> Result<(), String> {
    let plan = installed_plan(store, project)?;
    let names: Vec<_> = data_volumes(project, plan.as_ref())?
        .into_iter()
        .map(|(name, _)| name)
        .filter(|name| !missing.contains(name))
        .collect();
    save_inventory(store, project, &names)
}

/// Until the installation record commits, a crash can return us to the
/// previous version. Keep both sets of names. The next inventory check
/// considers only the installed plan and retires unused names.
pub(crate) fn record_update_volumes(
    store: &Store,
    previous: &Project,
    next: &Project,
) -> Result<(), String> {
    let mut names = Vec::new();
    for version in [previous, next] {
        let plan = installed_plan(store, version)?;
        names.extend(
            data_volumes(version, plan.as_ref())?
                .into_iter()
                .map(|(name, _)| name),
        );
    }
    names.sort();
    names.dedup();
    save_inventory(store, next, &names)
}

pub(crate) fn save_inventory(
    store: &Store,
    project: &Project,
    names: &[String],
) -> Result<(), String> {
    let path = inventory_path(store, &project.id)?;
    let json = serde_json::to_vec(names).map_err(|err| err.to_string())?;
    crate::projects::write_project_file(&path, &json)
}

pub(crate) async fn volume_counts(
    store: &Store,
    rt: &ContainerRuntime,
    project: &Project,
    remember: bool,
) -> Result<VolumeCounts, String> {
    let plan = installed_plan(store, project)?;
    let volumes = data_volumes(project, plan.as_ref())?;
    let missing = missing_volumes(rt, &volumes).await?;
    let previous: Vec<String> = match std::fs::read(inventory_path(store, &project.id)?) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).map_err(|_| "Cannot read the saved volume inventory.")?
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Records predating the inventory have only these launch signals.
            if project.desired_running || project.previewed {
                volumes.iter().map(|(name, _)| name.clone()).collect()
            } else {
                Vec::new()
            }
        }
        Err(e) => return Err(format!("Cannot check saved volumes: {e}")),
    };
    let lost: Vec<_> = missing
        .iter()
        .filter(|name| previous.contains(name))
        .cloned()
        .collect();
    if remember && lost.is_empty() {
        let present: Vec<_> = volumes
            .iter()
            .map(|(name, _)| name.clone())
            .filter(|name| !missing.contains(name))
            .collect();
        if previous != present {
            save_inventory(store, project, &present)?;
        }
    }
    Ok(VolumeCounts {
        expected: volumes.len(),
        present: volumes.len() - missing.len(),
        lost,
    })
}

pub(crate) async fn data_state(
    identity: &RuntimeIdentity,
    store: &Store,
    rt: &ContainerRuntime,
    project: &Project,
) -> Result<DataState, String> {
    let plan = installed_plan(store, project)?;
    let volumes = data_volumes(project, plan.as_ref())?;
    if volumes.is_empty() {
        return Ok(DataState::None);
    }
    let unfinished = destination_journal(store, project, identity)?.is_some()
        || backup_v2::read_tx_journal(store, &project.id)?.is_some();
    if unfinished || !missing_volumes(rt, &volumes).await?.is_empty() {
        return Ok(DataState::Missing);
    }
    Ok(DataState::Found)
}

/// Whether the engine has lost any image the installed version runs from.
pub(crate) async fn images_missing(rt: &ContainerRuntime, project: &Project) -> bool {
    let Some(installed) = &project.installed else {
        return false;
    };
    for image in installed
        .service_images
        .values()
        .chain([&installed.image_id])
    {
        // An engine that cannot answer is reported by whatever runs next.
        if !rt.image_exists(image).await.unwrap_or(true) {
            return true;
        }
    }
    false
}

/// Rebuilds the installed version's images from its own archived source, never
/// from newer unpublished edits.
async fn rebuild_installed_images(
    store: &Store,
    rt: &ContainerRuntime,
    project: &mut Project,
    staging_dir: &Path,
    progress: &BuildProgressHandle,
) -> Result<(), String> {
    if !images_missing(rt, project).await {
        return Ok(());
    }
    let staging =
        Staging(staging_dir.join(format!("pockets-recover-{}", uuid::Uuid::new_v4().simple())));
    create_private_dir(&staging.0)?;
    let source = crate::podman_volumes::stage_installed_source(store, project, &staging.0)?;
    let output = staging.0.join("output");
    create_private_dir(&output)?;
    let installed = project
        .installed
        .as_mut()
        .ok_or("Only an installed Pocket can be recovered.")?;
    if installed.manifest.is_v2() {
        let values =
            crate::runtime_settings::image_values(store, &project.id, &installed.manifest)?;
        let mut plan = crate::compose::compile_build_plan(&installed.manifest, &source, &values)?;
        crate::podman_volumes::pin_image_sources(&mut plan, installed)?;
        (installed.image_id, installed.service_images) = crate::orchestrator::prepare_plan_images(
            rt,
            &project.id,
            &plan,
            &source,
            &output,
            progress,
        )
        .await?;
    } else {
        installed.image_id = crate::builder::build_image_with_runtime_and_args(
            rt,
            &source,
            &output,
            &project.id,
            &installed.manifest.source_build_args(),
            progress,
        )
        .await?;
    }
    project.built_image_id = Some(installed.image_id.clone());
    Ok(())
}

const DESTINATION_JOURNAL: &str = "recovery-";

/// Each destination has a separate journal, even while the installed
/// record still points at the original engine. Its journal and rollback
/// archive must survive a failed or interrupted move.
fn destination_store(store: &Store, binding: &PocketRuntimeBinding) -> Result<Store, String> {
    use sha2::{Digest, Sha256};
    // A context is a mutable alias. Several aliases can reach the same volumes.
    let identity =
        serde_json::to_vec(&(binding.engine, &binding.instance_id)).map_err(|e| e.to_string())?;
    let mut destination = store.clone();
    destination.journal_name = format!("{DESTINATION_JOURNAL}{:x}.json", Sha256::digest(identity));
    Ok(destination)
}

/// Include journals written by versions that hashed the entire binding.
/// Use the recorded identity, never just the filename, to select a rollback.
pub(crate) fn destination_journals(
    store: &Store,
    id: &str,
) -> Result<Vec<(Store, backup_v2::LifecycleTransaction)>, String> {
    crate::projects::validate_project_id(id)?;
    let mut journals = Vec::new();
    for entry in std::fs::read_dir(store.root().join(id))
        .map_err(|e| format!("Cannot check recovery journals: {e}"))?
    {
        let name = entry.map_err(|e| e.to_string())?.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with(DESTINATION_JOURNAL) || !name.ends_with(".json") {
            continue;
        }
        let mut destination = store.clone();
        destination.journal_name = name.to_owned();
        if let Some(tx) = backup_v2::read_tx_journal(&destination, id)? {
            if tx.project_id != id || tx.binding.is_none() || tx.kind == backup_v2::TxKind::Update {
                return Err("Cannot verify the interrupted recovery journal.".into());
            }
            journals.push((destination, tx));
        }
    }
    Ok(journals)
}

fn destination_journal(
    store: &Store,
    project: &Project,
    identity: &RuntimeIdentity,
) -> Result<Option<(Store, backup_v2::LifecycleTransaction)>, String> {
    let mut found = None;
    for (destination, tx) in destination_journals(store, &project.id)? {
        let binding = tx.binding.as_ref().ok_or("Missing recovery engine.")?;
        if binding.engine != identity.engine {
            continue;
        }
        let (Some(saved), Some(live)) = (&binding.instance_id, &identity.instance_id) else {
            return Err("Cannot identify the engine for this interrupted recovery.".into());
        };
        if saved != live {
            continue;
        }
        binding.verify_against(identity)?;
        if found.is_some() {
            return Err("Multiple interrupted recoveries point to this engine.".into());
        }
        found = Some((destination, tx));
    }
    Ok(found)
}

/// Recovers `project` onto the engine behind `rt`. Images are prepared first,
/// as that is slow and changes nothing; `gate` then yields the guard that
/// keeps other lifecycle work out while data is replaced.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn recover_with_runtime<T, G: Future<Output = Result<T, String>>>(
    store: &Store,
    rt: &ContainerRuntime,
    identity: &RuntimeIdentity,
    project: &Project,
    source: &RecoverySource,
    staging_dir: &Path,
    progress: &BuildProgressHandle,
    gate: G,
) -> Result<Recovered, String> {
    let plan = installed_plan(store, project)?;
    let volumes = data_volumes(project, plan.as_ref())?;
    // Refuse what cannot work before a long download.
    match (source, &plan) {
        (RecoverySource::Archive { path, .. }, Some(plan)) => {
            drop(backup_v2::stage_restore(plan, path, staging_dir)?);
        }
        (RecoverySource::Archive { path, .. }, None) => crate::pocket::validate_tar_backup(path)?,
        (RecoverySource::Current { allow_empty: true }, _) => {}
        (RecoverySource::Current { allow_empty: false }, _) => {
            let missing = missing_volumes(rt, &volumes).await?;
            if !missing.is_empty() {
                return Err(no_saved_data(&missing));
            }
        }
    }
    let mut next = project.clone();
    rebuild_installed_images(store, rt, &mut next, staging_dir, progress).await?;

    let _guard = gate.await?;
    if store.load(&project.id)? != *project {
        return Err("This Pocket changed while it was being recovered. Try again.".to_owned());
    }
    let binding = PocketRuntimeBinding::from_identity(identity);
    // A move commits by saving the destination binding. If killed between
    // save and journal removal, never replay that rollback on a later move.
    for (destination, tx) in destination_journals(store, &project.id)? {
        if tx.binding.as_ref() == Some(&project.effective_runtime_binding())
            && tx.phase == backup_v2::TxPhase::Applying
        {
            backup_v2::clear_tx_journal(&destination, &project.id)?;
        }
    }
    // On the same engine startup must see and settle any interrupted
    // restore through the normal journal, even before the final save.
    if project
        .effective_runtime_binding()
        .verify_against(identity)
        .is_ok()
    {
        backup_v2::require_recovered(store, &project.id)?;
        return move_data(store, rt, identity, next, source, &volumes, staging_dir).await;
    }
    if let Some((destination, tx)) = destination_journal(store, project, identity)? {
        // Use the verified original binding for replay, including its alias.
        next.runtime_binding = tx.binding.clone();
        backup_v2::recover_transaction(&destination, &next, tx, staging_dir, Some(rt.clone()))
            .await?;
    }
    let destination = destination_store(store, &binding)?;
    next.runtime_binding = Some(binding.clone());
    let original = backup_v2::read_tx_journal(store, &project.id)?;
    if let Some(mut tx) = original.clone() {
        // Upgrade legacy journals before changing the binding. If killed
        // after saving the project, startup must still refuse cross-replay.
        tx.binding
            .get_or_insert_with(|| project.effective_runtime_binding());
        tx.superseded_by = Some(binding);
        backup_v2::write_tx_journal(store, &tx)?;
    }
    let moved = move_data(
        &destination,
        rt,
        identity,
        next,
        source,
        &volumes,
        staging_dir,
    )
    .await?;
    if original.is_some() {
        archive_previous(store, &project.id)?;
    }
    Ok(moved)
}

pub(crate) fn archive_previous(store: &Store, id: &str) -> Result<(), String> {
    let path = backup_v2::tx_journal_path(store, id)?;
    std::fs::rename(
        &path,
        path.with_file_name(format!("previous-{}.json", uuid::Uuid::new_v4())),
    )
    .map_err(|e| {
        format!("The data was restored but the previous journal could not be archived: {e}")
    })
}

async fn move_data(
    store: &Store,
    rt: &ContainerRuntime,
    identity: &RuntimeIdentity,
    mut project: Project,
    source: &RecoverySource,
    volumes: &[(String, String)],
    staging_dir: &Path,
) -> Result<Recovered, String> {
    let pending = match source {
        RecoverySource::Archive { path, absent } => {
            Some(restore_data_with_runtime(store, rt, &project, path, absent, staging_dir).await?)
        }
        RecoverySource::Current { .. } => None,
    };
    let missing_volumes = missing_volumes(rt, volumes).await?;
    if matches!(source, RecoverySource::Current { allow_empty: false })
        && !missing_volumes.is_empty()
    {
        return Err(no_saved_data(&missing_volumes));
    }
    record_volumes(store, &project, &missing_volumes)?;
    project.runtime_binding = Some(PocketRuntimeBinding::from_identity(identity));
    project.desired_running = false;
    store.save(&project)?;
    let (skipped_volumes, undo_saved) = match pending {
        Some(restore) => restore.commit(store, &project.id)?,
        None => Default::default(),
    };
    Ok(Recovered {
        project,
        skipped_volumes,
        missing_volumes,
        undo_saved,
    })
}

/// Older versions told Linux hosts apart only by the path of their Podman
/// storage. Keeps the Pockets that were installed on this one, so that an
/// update does not ask their owner to recover them. Runs before anything asks
/// which engine a Pocket belongs to.
pub(crate) async fn keep_pockets_on_this_host(
    ctx: &crate::AppContext,
    only: Option<&str>,
) -> Result<(), String> {
    let store = ctx.store();
    let projects = match only {
        Some(id) => vec![store.load(id)?],
        None => store.list()?,
    };
    let older: Vec<_> = projects
        .into_iter()
        .filter(|project| older_storage_path(project).is_some())
        .map(|project| project.id)
        .collect();
    if older.is_empty() {
        return Ok(());
    }
    let (rt, detection) = crate::engine::resolve_runtime(crate::engine::EngineKind::Podman).await?;
    let identity = detection
        .identity
        .ok_or("Podman could not be identified.")?;
    let machine = crate::engine::podman::local_machine_id();
    let _guard = ctx.controller.lifecycle_guard().await?;
    for id in older {
        if let Err(err) = keep_on_this_host(&store, &rt, &identity, &id, machine.as_deref()).await {
            eprintln!("pockets: could not check where Pocket {id} is installed: {err}");
        }
    }
    Ok(())
}

/// The storage path that an older version saved as the identity of an engine.
fn older_storage_path(project: &Project) -> Option<String> {
    let binding = project.runtime_binding.as_ref()?;
    let path = binding.instance_id.as_deref()?.strip_prefix("native:")?;
    (binding.engine == crate::engine::EngineKind::Podman).then(|| path.to_owned())
}

/// Updates one such record, if the data shows that it was installed here. A
/// data folder copied from another computer has the same path but not the
/// data, and an unfinished recovery may have left only part of it.
pub(crate) async fn keep_on_this_host(
    store: &Store,
    rt: &ContainerRuntime,
    identity: &RuntimeIdentity,
    id: &str,
    machine: Option<&str>,
) -> Result<bool, String> {
    let mut project = store.load(id)?;
    let Some(path) = older_storage_path(&project) else {
        return Ok(false);
    };
    let mut binding = project.effective_runtime_binding();
    binding.instance_id = Some(crate::engine::podman::native_identity(&path, machine));
    if machine.is_none() || binding.verify_against(identity).is_err() {
        return Ok(false);
    }
    if project.built_image_id.is_some() {
        let plan = installed_plan(store, &project)?;
        let volumes = data_volumes(&project, plan.as_ref())?;
        if has_unfinished_work(store, id)? || !missing_volumes(rt, &volumes).await?.is_empty() {
            return Ok(false);
        }
    }
    project.runtime_binding = Some(binding);
    store.save(&project)?;
    Ok(true)
}

/// Whether a restore, update or recovery onto any engine never finished.
fn has_unfinished_work(store: &Store, id: &str) -> Result<bool, String> {
    let folder = store.root().join(id);
    let entries = std::fs::read_dir(&folder)
        .map_err(|err| format!("Could not check {}: {err}", folder.display()))?;
    for entry in entries {
        let name = entry.map_err(|err| err.to_string())?.file_name();
        let name = name.to_string_lossy();
        if name == store.journal_name
            || (name.starts_with(DESTINATION_JOURNAL) && name.ends_with(".json"))
        {
            return Ok(true);
        }
    }
    Ok(false)
}
