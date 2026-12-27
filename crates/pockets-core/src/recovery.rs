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
                && volume.backup_policy != BackupPolicy::Exclude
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

/// How many of a Pocket's data volumes there should be, and how many exist.
pub(crate) struct VolumeCounts {
    pub expected: usize,
    pub present: usize,
}

pub(crate) async fn volume_counts(
    store: &Store,
    rt: &ContainerRuntime,
    project: &Project,
) -> Result<VolumeCounts, String> {
    let plan = installed_plan(store, project)?;
    let volumes = data_volumes(project, plan.as_ref())?;
    let missing = missing_volumes(rt, &volumes).await?.len();
    Ok(VolumeCounts {
        expected: volumes.len(),
        present: volumes.len() - missing,
    })
}

pub(crate) async fn data_state(
    store: &Store,
    rt: &ContainerRuntime,
    project: &Project,
) -> Result<DataState, String> {
    let plan = installed_plan(store, project)?;
    let volumes = data_volumes(project, plan.as_ref())?;
    if volumes.is_empty() {
        return Ok(DataState::None);
    }
    let unfinished = backup_v2::read_tx_journal(store, &project.id)?.is_some();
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

/// Settles a restore or update that never finished. Returns the journal if it
/// was only set aside, because this engine has nothing for it to act on: it
/// then describes the old engine, which still needs it if recovery fails.
async fn settle_unfinished_work(
    store: &Store,
    rt: &ContainerRuntime,
    project: &Project,
    volumes: &[(String, String)],
    staging_dir: &Path,
) -> Result<Option<backup_v2::LifecycleTransaction>, String> {
    let Some(tx) = backup_v2::read_tx_journal(store, &project.id)? else {
        return Ok(None);
    };
    if missing_volumes(rt, volumes).await?.len() == volumes.len() {
        backup_v2::clear_tx_journal(store, &project.id)?;
        return Ok(Some(tx));
    }
    backup_v2::recover_transaction(store, project, tx, staging_dir, Some(rt.clone())).await?;
    Ok(None)
}

/// Recovers `project` onto the engine behind `rt`. Images are prepared first,
/// as that is slow and changes nothing; `gate` then yields the guard that
/// keeps other lifecycle work out while data is replaced.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn recover_with_runtime<G: Future>(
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

    let _guard = gate.await;
    if store.load(&project.id)? != *project {
        return Err("This Pocket changed while it was being recovered. Try again.".to_owned());
    }
    let set_aside = settle_unfinished_work(store, rt, &next, &volumes, staging_dir).await?;
    let moved = move_data(store, rt, identity, next, source, &volumes, staging_dir).await;
    if let (Err(_), Some(tx)) = (&moved, set_aside) {
        if backup_v2::read_tx_journal(store, &project.id)?.is_none() {
            backup_v2::write_tx_journal(store, &tx)?;
        }
    }
    moved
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
    let (skipped_volumes, undo_saved) = match source {
        RecoverySource::Archive { path, absent } => {
            restore_data_with_runtime(store, rt, &project, path, absent, staging_dir).await?
        }
        RecoverySource::Current { .. } => Default::default(),
    };
    let missing_volumes = missing_volumes(rt, volumes).await?;
    if matches!(source, RecoverySource::Current { allow_empty: false })
        && !missing_volumes.is_empty()
    {
        return Err(no_saved_data(&missing_volumes));
    }
    project.runtime_binding = Some(PocketRuntimeBinding::from_identity(identity));
    project.desired_running = false;
    store.save(&project)?;
    Ok(Recovered {
        project,
        skipped_volumes,
        missing_volumes,
        undo_saved,
    })
}
