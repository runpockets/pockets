//! Explicit application updates. The caller holds BuildJobs, then Controller,
//! through deployment and commit. Building the candidate happens beforehand,
//! while the installed app is still available.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::creation::BuiltCandidate;
use crate::data_snapshots::{SnapshotAttempt, SnapshotOutcome};
use crate::pocket::{self, PocketState, ReplacementReceipt, Target};
use crate::projects::{InstalledRevision, Phase, Project, Store};

fn require_same_source(current: &Project, staged: &Project) -> Result<(), String> {
    if current.id != staged.id
        || current.source_digest != staged.source_digest
        || current.manifest != staged.manifest
        || current.files != staged.files
        || current.total_bytes != staged.total_bytes
        || current.containerfile != staged.containerfile
        || current.installed != staged.installed
    {
        return Err(
            "The pocket changed while its update was building. Build the current revision again."
                .to_owned(),
        );
    }
    Ok(())
}

fn prepare_installation(
    store: &Store,
    candidate: &BuiltCandidate,
) -> Result<(Project, Project), String> {
    crate::backup_v2::require_recovered(store, &candidate.project.id)?;
    let current = store.load(&candidate.project.id)?;
    require_same_source(&current, &candidate.project)?;
    if let Some(installed) = &current.installed {
        if !installed.manifest.is_v2() && !current.manifest.is_v2() {
            if installed.manifest.storage.path != current.manifest.storage.path {
                return Err(
                    "An update cannot change the data-volume mount path. Keep the installed storage path."
                        .to_owned(),
                );
            }
        } else if installed.manifest.is_v2() && current.manifest.is_v2() {
            let snapshot_dir = store.source_path(&current.id)?;
            let prev_snapshot_dir = installed
                .revision_id
                .as_deref()
                .and_then(|rev_id| {
                    crate::revisions::revision_source_dir(store, &current.id, rev_id)
                        .filter(|dir| dir.is_dir())
                })
                .unwrap_or_else(|| snapshot_dir.clone());
            let prev_plan = crate::compose::compile_app_plan(
                &installed.manifest,
                &prev_snapshot_dir,
                &Default::default(),
                crate::compose::CompileMode::StaticValidation,
            )
            .map_err(|err| {
                format!(
                    "Could not verify permission changes against the currently installed version: {err}"
                )
            })?;
            let cand_plan = crate::compose::compile_app_plan(
                &current.manifest,
                &snapshot_dir,
                &Default::default(),
                crate::compose::CompileMode::StaticValidation,
            )
            .map_err(|err| {
                format!("Could not compile the updated Pocket to check storage permissions: {err}")
            })?;
            let esc = crate::storage_grants::diff_storage_permissions(&prev_plan, &cand_plan);
            if esc.requires_approval() {
                let mut reasons = Vec::new();
                if !esc.added_folders.is_empty() {
                    reasons.push(format!(
                        "new external folders: {}",
                        esc.added_folders.join(", ")
                    ));
                }
                if !esc.escalated_to_read_write.is_empty() {
                    reasons.push(format!(
                        "read-only -> read-write escalation: {}",
                        esc.escalated_to_read_write.join(", ")
                    ));
                }
                if !esc.added_services_or_targets.is_empty() {
                    reasons.push(format!(
                        "expanded mount targets: {}",
                        esc.added_services_or_targets.join(", ")
                    ));
                }
                return Err(format!(
                    "This update requests expanded host folder permissions ({}) and requires explicit user approval before applying.",
                    reasons.join("; ")
                ));
            }
        } else if !installed.manifest.is_v2() && current.manifest.is_v2() {
            let snapshot_dir = store.source_path(&current.id)?;
            let cand_plan = crate::compose::compile_app_plan(
                &current.manifest,
                &snapshot_dir,
                &Default::default(),
                crate::compose::CompileMode::StaticValidation,
            )
            .map_err(|err| {
                format!("Could not compile the updated Pocket to check storage permissions: {err}")
            })?;
            if !cand_plan.external_folders.is_empty() {
                let folders: Vec<String> = cand_plan.external_folders.keys().cloned().collect();
                return Err(format!(
                    "This update switches to v1alpha2 and requests host folder permissions (new external folders: {}) and requires explicit user approval before applying.",
                    folders.join(", ")
                ));
            }
        }
    }
    let revision = crate::revisions::archive_current(store, &current.id, "Build / Update")?;
    let mut next = current.clone();
    next.installed = Some(InstalledRevision {
        image_id: candidate.image_id.clone(),
        manifest: current.manifest.clone(),
        source_digest: current.source_digest.clone(),
        revision_id: Some(revision.id),
        built_at_seconds: Some(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|_| "the system clock is before the Unix epoch")?
                .as_secs() as i64,
        ),
        service_images: candidate.service_images.clone(),
        image_sources: candidate.image_sources.clone(),
    });
    next.built_image_id = Some(candidate.image_id.clone());
    next.phase = Phase::Installed;
    if candidate.runtime_binding.is_some() {
        next.runtime_binding = candidate.runtime_binding.clone();
    }
    next.validate()?;
    Ok((current, next))
}

async fn save_installation(
    store: &Store,
    expected: &Project,
    next: Project,
) -> Result<Project, String> {
    let root = store.root().to_path_buf();
    let expected = expected.clone();
    tokio::task::spawn_blocking(move || {
        let store = Store::new(root);
        let fresh = store.load(&expected.id)?;
        require_same_source(&fresh, &expected)?;
        let mut committed = fresh;
        committed.installed = next.installed;
        committed.built_image_id = next.built_image_id;
        committed.phase = Phase::Installed;
        if next.runtime_binding.is_some() {
            committed.runtime_binding = next.runtime_binding;
        }
        store.save(&committed)?;
        // The install is committed; the version log only describes it, so
        // a failure to record it never turns a working Update into an error.
        if let Err(error) =
            crate::versions::record_install(&store, &committed, expected.installed.as_ref())
        {
            eprintln!("pockets: the version history was not updated: {error}");
        }
        Ok(committed)
    })
    .await
    .map_err(|_| "recording the installed revision was interrupted".to_owned())?
}

/// Tells the owner what happened to saved data after a rolled-back update,
/// pointing to a snapshot only when this update actually saved one.
fn saved_data_note(snapshot: Option<&SnapshotAttempt>) -> &'static str {
    match snapshot.map(|attempt| attempt.outcome) {
        Some(SnapshotOutcome::Saved) => {
            "Saved data was not rolled back automatically (you can restore the pre-update snapshot under Data if needed)."
        }
        Some(SnapshotOutcome::Failed) => {
            "Saved data was not rolled back, and no snapshot was saved before this update."
        }
        _ => "Saved data was not rolled back.",
    }
}

#[allow(clippy::too_many_arguments)]
async fn restore_after_failure(
    rt: &crate::engine::ContainerRuntime,
    current_target: &Target,
    previous_target: &Target,
    receipt: &ReplacementReceipt,
    previous_healthcheck: &str,
    values: &crate::runtime_env::Values,
    staging_dir: &Path,
    snapshot: Option<&SnapshotAttempt>,
    cause: String,
) -> String {
    let restored = pocket::restore_replacement_with_runtime(
        rt,
        current_target,
        previous_target,
        receipt,
        values,
        staging_dir,
    )
    .await;
    let recovery = match restored {
        Ok(status) if receipt.was_running => {
            match status.url.filter(|_| status.state == PocketState::Running) {
                Some(url) => crate::health::wait_ready(&url, previous_healthcheck).await,
                None => Err("the previous container did not return to a running state".to_owned()),
            }
        }
        Ok(_) => Ok(()),
        Err(error) => Err(error),
    };
    match recovery {
        Ok(()) => format!(
            "{cause} The previous installed version was restored. {}",
            saved_data_note(snapshot)
        ),
        Err(error) => format!(
            "{cause} Restoring the previous version also failed: {error}. \
             The installed record still names the previous image; the data volume was not removed."
        ),
    }
}

/// Apply a built image to the same pocket using Podman (backwards-compatible wrapper).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async fn apply_candidate(
    store: &Store,
    bin: &Path,
    candidate: BuiltCandidate,
) -> Result<Project, String> {
    let staging_dir = store
        .root()
        .parent()
        .unwrap_or_else(|| store.root())
        .join("tmp");
    apply_candidate_with_runtime(
        store,
        &crate::engine::ContainerRuntime::podman(bin),
        candidate,
        &Default::default(),
        &staging_dir,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn restore_v2_after_failure(
    store: &Store,
    rt: &crate::engine::ContainerRuntime,
    previous: &Project,
    prev_source_dir: &Path,
    next: &Project,
    next_source_dir: &Path,
    was_running: bool,
    values: &crate::runtime_env::Values,
    staging_dir: &Path,
    snapshot: Option<&SnapshotAttempt>,
    cause: String,
) -> String {
    // Best-effort teardown of any replacement containers before restoring the previous revision.
    if next.installed_manifest().is_v2() {
        if let Ok(next_plan) = crate::compose::compile_app_plan(
            next.installed_manifest(),
            next_source_dir,
            &Default::default(),
            crate::compose::CompileMode::StaticValidation,
        ) {
            let _ = crate::orchestrator::stop_plan(rt, &next.id, &next_plan).await;
        }
    } else if let Some(replacement) = next.installed.as_ref() {
        if let Ok(next_target) =
            Target::managed(&replacement.manifest, &next.id, &replacement.image_id)
        {
            let next_target = next_target
                .with_network_mode(next.network_mode)
                .with_memory_limit_bytes(next.memory_limit_bytes);
            let _ = pocket::stop_target_with_runtime(rt, &next_target).await;
            let _ = pocket::remove_target_with_runtime(rt, &next_target).await;
        }
    }

    let recovery: Result<(), String> = if !was_running {
        Ok(())
    } else if previous.installed_manifest().is_v2() {
        crate::project_lifecycle::start_v2_project_with_runtime(
            store,
            rt,
            previous,
            prev_source_dir,
            values,
            staging_dir,
        )
        .await
        .and_then(|view| {
            if view.status.state == PocketState::Running {
                Ok(())
            } else {
                Err("the previous services did not return to a running state".to_owned())
            }
        })
    } else if let Some(installed) = previous.installed.as_ref() {
        match Target::managed(&installed.manifest, &previous.id, &installed.image_id) {
            Ok(target) => {
                let target = target
                    .with_network_mode(previous.network_mode)
                    .with_memory_limit_bytes(previous.memory_limit_bytes);
                match pocket::start_target_with_runtime(
                    rt,
                    &target,
                    values,
                    store,
                    crate::local_sites::Site::Managed(previous),
                    staging_dir,
                )
                .await
                {
                    Ok(status) => {
                        match status.url.filter(|_| status.state == PocketState::Running) {
                            Some(url) => {
                                crate::health::wait_ready(&url, &installed.manifest.web.healthcheck)
                                    .await
                            }
                            None => Err("the previous container did not return to a running state"
                                .to_owned()),
                        }
                    }
                    Err(err) => Err(err),
                }
            }
            Err(err) => Err(err),
        }
    } else {
        Ok(())
    };

    match recovery {
        Ok(()) => format!(
            "{cause} The previous installed version was restored. {}",
            saved_data_note(snapshot)
        ),
        Err(error) => format!(
            "{cause} Restoring the previous version also failed: {error}. \
             The installed record still names the previous image; the data volume was not removed."
        ),
    }
}

fn format_unhealthy_cause(detail: &str) -> String {
    let trimmed = detail.trim();
    if trimmed.ends_with('.') || trimmed.ends_with('!') || trimmed.ends_with('?') {
        format!("The update did not become healthy: {trimmed}")
    } else {
        format!("The update did not become healthy: {trimmed}.")
    }
}

#[allow(clippy::too_many_arguments)]
async fn apply_v2_candidate_with_runtime(
    store: &Store,
    rt: &crate::engine::ContainerRuntime,
    previous: Project,
    next: Project,
    values: &crate::runtime_env::Values,
    staging_dir: &Path,
    progress: Option<&crate::builder::BuildProgressHandle>,
) -> Result<Project, String> {
    let installed = previous
        .installed
        .as_ref()
        .ok_or("missing previous installed revision")?;
    let replacement = next.installed.as_ref().ok_or("the update has no image")?;
    let snapshot_dir = store.source_path(&previous.id)?;
    let prev_source_dir = installed
        .revision_id
        .as_deref()
        .and_then(|rev| crate::revisions::revision_source_dir(store, &previous.id, rev))
        .unwrap_or_else(|| snapshot_dir.clone());

    let (was_running, captured) = if installed.manifest.is_v2() {
        let prev_plan = crate::compose::compile_app_plan(
            &installed.manifest,
            &prev_source_dir,
            &Default::default(),
            crate::compose::CompileMode::StaticValidation,
        )?;
        let current = crate::orchestrator::inspect_plan(rt, &previous.id, &prev_plan).await?;
        // Degraded services can still be serving traffic. Never stop them
        // without verifying the replacement or attempting recovery.
        let running = current.status.state != PocketState::Stopped;
        if running {
            crate::local_sites::Site::Managed(&previous)
                .running_address(store, current.status.url.as_deref())?;
            crate::orchestrator::stop_plan(rt, &previous.id, &prev_plan).await?;
        }
        let captured = crate::data_snapshots::capture_pre_update_v2_with_runtime(
            store,
            rt,
            &previous,
            &prev_source_dir,
        )
        .await;
        (running, captured)
    } else {
        let previous_target =
            Target::managed(&installed.manifest, &previous.id, &installed.image_id)?
                .with_network_mode(previous.network_mode)
                .with_memory_limit_bytes(previous.memory_limit_bytes);
        let current = pocket::inspect_target_with_runtime(rt, &previous_target).await?;
        let running = current.state == PocketState::Running;
        if running {
            crate::local_sites::Site::Managed(&previous)
                .running_address(store, current.url.as_deref())?;
        }
        let _ = pocket::stop_target_with_runtime(rt, &previous_target).await?;
        pocket::remove_target_with_runtime(rt, &previous_target).await?;
        let captured = crate::data_snapshots::capture_pre_update_with_runtime(
            store,
            rt,
            &previous,
            &previous_target,
        )
        .await;
        (running, captured)
    };
    let snapshot =
        crate::data_snapshots::record_attempt(store, &previous.id, captured, progress).await;

    if was_running {
        if let Some(p) = progress {
            p.mark_running();
            p.set_step("Starting updated Pocket and checking health");
            p.append_line("[pockets] Starting updated Pocket and checking health...");
        }
        let start_result: Result<(), String> = if replacement.manifest.is_v2() {
            let v2_res = crate::project_lifecycle::start_v2_project_with_runtime(
                store,
                rt,
                &next,
                &snapshot_dir,
                values,
                staging_dir,
            )
            .await
            .and_then(|view| {
                if view.status.state == PocketState::Running {
                    Ok(())
                } else {
                    Err("The updated services did not reach a running state.".to_owned())
                }
            });
            if let Err(err) = &v2_res {
                if let Some(p) = progress {
                    p.append_line("[pockets] Startup/health check failed:");
                    for line in err.lines() {
                        p.append_line(line);
                    }
                    p.append_line("[pockets] Restoring previous version...");
                }
            }
            v2_res
        } else {
            let next_target =
                Target::managed(&replacement.manifest, &next.id, &replacement.image_id)?
                    .with_network_mode(next.network_mode)
                    .with_memory_limit_bytes(next.memory_limit_bytes);
            let v1_res = match pocket::start_target_with_runtime(
                rt,
                &next_target,
                values,
                store,
                crate::local_sites::Site::Managed(&next),
                staging_dir,
            )
            .await
            {
                Ok(status) => match &status.url {
                    Some(url) if status.state == PocketState::Running => {
                        pocket::wait_target_ready_with_runtime(
                            rt,
                            &next_target,
                            url,
                            &replacement.manifest.web.healthcheck,
                        )
                        .await
                    }
                    _ => Err(pocket::diagnose_target_failure_with_runtime(
                        rt,
                        &next_target,
                        "The updated container did not reach a running state.".to_owned(),
                    )
                    .await),
                },
                Err(err) => Err(pocket::TargetReadinessFailure {
                    headline: err,
                    logs: None,
                }),
            };
            v1_res.map_err(|failure| {
                if let Some(p) = progress {
                    failure.record_to_progress(p);
                    p.append_line("[pockets] Restoring previous version...");
                }
                failure.format_concise()
            })
        };
        if let Err(error) = start_result {
            return Err(restore_v2_after_failure(
                store,
                rt,
                &previous,
                &prev_source_dir,
                &next,
                &snapshot_dir,
                was_running,
                values,
                staging_dir,
                Some(&snapshot),
                format_unhealthy_cause(&error),
            )
            .await);
        }
    }

    match save_installation(store, &previous, next.clone()).await {
        Ok(project) => {
            if let Some(p) = progress {
                if was_running {
                    p.append_line("[pockets] Update applied and verified healthy.");
                }
                p.mark_succeeded();
            }
            Ok(project)
        }
        Err(error) => Err(restore_v2_after_failure(
            store,
            rt,
            &previous,
            &prev_source_dir,
            &next,
            &snapshot_dir,
            was_running,
            values,
            staging_dir,
            Some(&snapshot),
            format!("The updated image could not be recorded: {error}."),
        )
        .await),
    }
}

/// Apply a built image to the same pocket via `rt`. Installed metadata is
/// committed only after a previously running app is healthy on its replacement
/// image. A stopped app stays stopped. No path here removes or restores user data.
pub(crate) async fn apply_candidate_with_runtime(
    store: &Store,
    rt: &crate::engine::ContainerRuntime,
    candidate: BuiltCandidate,
    values: &crate::runtime_env::Values,
    staging_dir: &Path,
) -> Result<Project, String> {
    apply_candidate_with_progress(store, rt, candidate, values, staging_dir, None).await
}

/// Same as [`apply_candidate_with_runtime`], streaming startup/health progress
/// and any pre-rollback container logs into `progress` so they remain visible
/// under Technical details.
pub(crate) async fn apply_candidate_with_progress(
    store: &Store,
    rt: &crate::engine::ContainerRuntime,
    candidate: BuiltCandidate,
    values: &crate::runtime_env::Values,
    staging_dir: &Path,
    progress: Option<&crate::builder::BuildProgressHandle>,
) -> Result<Project, String> {
    let root = store.root().to_path_buf();
    let (previous, next) =
        tokio::task::spawn_blocking(move || prepare_installation(&Store::new(root), &candidate))
            .await
            .map_err(|_| "preparing the installed revision was interrupted".to_owned())??;

    let Some(installed) = previous.installed.as_ref() else {
        let saved = save_installation(store, &previous, next).await?;
        if let Some(p) = progress {
            p.mark_succeeded();
        }
        return Ok(saved);
    };
    let replacement = next.installed.as_ref().ok_or("the update has no image")?;
    if installed.manifest.is_v2() || replacement.manifest.is_v2() {
        return Box::pin(apply_v2_candidate_with_runtime(
            store,
            rt,
            previous,
            next,
            values,
            staging_dir,
            progress,
        ))
        .await;
    }
    let previous_target = Target::managed(&installed.manifest, &previous.id, &installed.image_id)?
        .with_network_mode(previous.network_mode)
        .with_memory_limit_bytes(previous.memory_limit_bytes);
    let next_target = Target::managed(&replacement.manifest, &next.id, &replacement.image_id)?
        .with_network_mode(next.network_mode)
        .with_memory_limit_bytes(next.memory_limit_bytes);
    let current = pocket::inspect_target_with_runtime(rt, &previous_target).await?;
    if current.state == PocketState::Running {
        crate::local_sites::Site::Managed(&previous)
            .running_address(store, current.url.as_deref())?;
        if let Some(p) = progress {
            p.mark_running();
            p.set_step("Starting updated Pocket and checking health");
            p.append_line("[pockets] Starting updated Pocket and checking health...");
        }
    }
    let snapshot = std::sync::OnceLock::new();
    let receipt = pocket::replace_target_with_runtime(
        rt,
        &previous_target,
        &next_target,
        values,
        staging_dir,
        progress,
        || async {
            let captured = crate::data_snapshots::capture_pre_update_with_runtime(
                store,
                rt,
                &previous,
                &previous_target,
            )
            .await;
            let attempt =
                crate::data_snapshots::record_attempt(store, &previous.id, captured, progress)
                    .await;
            let _ = snapshot.set(attempt);
        },
    )
    .await?;
    let readiness = if receipt.was_running {
        match &receipt.status.url {
            Some(url) if receipt.status.state == PocketState::Running => {
                pocket::wait_target_ready_with_runtime(
                    rt,
                    &next_target,
                    url,
                    &replacement.manifest.web.healthcheck,
                )
                .await
            }
            _ => Err(pocket::diagnose_target_failure_with_runtime(
                rt,
                &next_target,
                "The updated container did not reach a running state.".to_owned(),
            )
            .await),
        }
    } else {
        Ok(())
    };
    if let Err(failure) = readiness {
        if let Some(p) = progress {
            failure.record_to_progress(p);
            p.append_line("[pockets] Restoring previous version...");
        }
        return Err(restore_after_failure(
            rt,
            &next_target,
            &previous_target,
            &receipt,
            &installed.manifest.web.healthcheck,
            values,
            staging_dir,
            snapshot.get(),
            format_unhealthy_cause(&failure.format_concise()),
        )
        .await);
    }
    match save_installation(store, &previous, next).await {
        Ok(project) => {
            if let Some(p) = progress {
                if receipt.was_running {
                    p.append_line("[pockets] Update applied and verified healthy.");
                }
                p.mark_succeeded();
            }
            Ok(project)
        }
        Err(error) => Err(restore_after_failure(
            rt,
            &next_target,
            &previous_target,
            &receipt,
            &installed.manifest.web.healthcheck,
            values,
            staging_dir,
            snapshot.get(),
            format!("The updated image could not be recorded: {error}."),
        )
        .await),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, Store, Project) {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(
            source.join("pocket.yaml"),
            include_str!("../../../examples/hello-pocket/pocket.yaml"),
        )
        .unwrap();
        std::fs::write(source.join("Containerfile"), "FROM scratch\n").unwrap();
        let store = Store::new(temp.path().join("store"));
        let project = crate::source::import_project(&store, &source).unwrap();
        (temp, store, project)
    }

    fn candidate(project: Project, digit: char) -> BuiltCandidate {
        BuiltCandidate {
            project,
            image_id: format!("sha256:{}", digit.to_string().repeat(64)),
            service_images: Default::default(),
            image_sources: Default::default(),
            runtime_binding: None,
        }
    }

    #[tokio::test]
    async fn applying_a_first_candidate_preserves_identity_without_starting_an_engine() {
        let (_temp, store, project) = fixture();
        let installed = apply_candidate(
            &store,
            Path::new("/missing-podman"),
            candidate(project.clone(), 'a'),
        )
        .await
        .unwrap();
        assert_eq!(installed.id, project.id);
        assert_eq!(installed.source_digest, project.source_digest);
        assert_eq!(installed.phase, Phase::Installed);
        assert!(!installed.has_pending_changes());
        assert!(installed.installed.as_ref().unwrap().revision_id.is_some());
        assert_eq!(store.list().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_stale_candidate_cannot_deploy_or_change_the_installed_record() {
        let (temp, store, project) = fixture();
        let installed = apply_candidate(
            &store,
            Path::new("/missing-podman"),
            candidate(project, 'a'),
        )
        .await
        .unwrap();
        let stale = candidate(installed.clone(), 'b');
        let source = temp.path().join("source");
        std::fs::write(
            source.join("extra.txt"),
            "an edit after the candidate build",
        )
        .unwrap();
        let working =
            crate::revisions::publish_working(&store, &installed.id, &source, "External edit")
                .unwrap();
        let error = apply_candidate(&store, Path::new("/missing-podman"), stale)
            .await
            .unwrap_err();
        assert!(error.contains("changed while its update was building"));
        assert_eq!(store.load(&installed.id).unwrap(), working);
        assert_eq!(working.installed, installed.installed);
    }

    #[tokio::test]
    async fn deployment_failure_does_not_commit_a_new_installed_revision() {
        let (temp, store, project) = fixture();
        let installed = apply_candidate(
            &store,
            Path::new("/missing-podman"),
            candidate(project, 'a'),
        )
        .await
        .unwrap();
        std::fs::write(temp.path().join("source/extra.txt"), "new working revision").unwrap();
        let working = crate::revisions::publish_working(
            &store,
            &installed.id,
            &temp.path().join("source"),
            "External edit",
        )
        .unwrap();
        assert!(apply_candidate(
            &store,
            Path::new("/missing-podman"),
            candidate(working.clone(), 'b')
        )
        .await
        .is_err());
        assert_eq!(store.load(&installed.id).unwrap(), working);
        assert_eq!(working.installed, installed.installed);
        assert!(working.has_pending_changes());
    }

    fn v2_fixture() -> (tempfile::TempDir, Store, Project) {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(
            source.join("pocket.yaml"),
            r#"apiVersion: pockets.dev/v1alpha2
kind: Pocket
metadata:
  id: demo-compose
  name: Demo Compose
  version: "0.1.0"
  description: Multi-service test pocket.
compatibility:
  architectures: [arm64, amd64]
compose:
  file: compose.yaml
  entrypoint:
    service: web
    port: 8080
    healthcheck: /health
"#,
        )
        .unwrap();
        std::fs::write(
            source.join("compose.yaml"),
            r#"services:
  web:
    build: .
    ports:
      - "8080"
"#,
        )
        .unwrap();
        std::fs::write(source.join("Containerfile"), "FROM scratch\n").unwrap();
        let store = Store::new(temp.path().join("store"));
        let project = crate::source::import_project(&store, &source).unwrap();
        (temp, store, project)
    }

    fn v2_candidate(project: Project, digit: char) -> BuiltCandidate {
        let digest = format!("sha256:{}", digit.to_string().repeat(64));
        let mut service_images = std::collections::BTreeMap::new();
        service_images.insert("web".to_owned(), digest.clone());
        BuiltCandidate {
            project,
            image_id: digest,
            service_images,
            image_sources: Default::default(),
            runtime_binding: None,
        }
    }

    fn write_fake_v2_podman(
        dir: &Path,
        project_id: &str,
        host_port: u16,
        initially_running: bool,
    ) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let record = dir.join("invocations.txt");
        let state_file = dir.join("running.state");
        let started_marker = dir.join("started.marker");
        if initially_running {
            std::fs::write(&state_file, "1").unwrap();
        }
        let cname = crate::orchestrator::service_container_name(project_id, "web");
        let ownership = crate::orchestrator::project_ownership_value(project_id);
        let net_name = crate::orchestrator::primary_network_name(project_id);
        let cid = "6e1f2c3d4b5a69788796a5b4c3d2e1f0a9b8c7d6e5f4a3b2c1d0e9f8a7b6c5d4";
        let ps_json = format!(r#"[{{"Id":"{cid}","Names":["{cname}"]}}]"#);
        let inspect_json = format!(
            r#"[{{"Id":"{cid}","Name":"{cname}","State":{{"Status":"running","Running":true,"Restarting":false,"ExitCode":0}},"Config":{{"Labels":{{"{label}":"{ownership}"}}}},"NetworkSettings":{{"Ports":{{"8080/tcp":[{{"HostIp":"127.0.0.1","HostPort":"{host_port}"}}]}}}}}}]"#,
            label = pocket::OWNERSHIP_LABEL,
        );
        let net_inspect_json = format!(
            r#"[{{"Id":"net1","Name":"{net_name}","Driver":"bridge","Internal":false,"Labels":{{"{label}":"{ownership}"}}}}]"#,
            label = pocket::OWNERSHIP_LABEL,
        );
        let script = format!(
            r#"#!/bin/sh
{{ printf '%s ' "$@"; printf '\n'; }} >> '{record}'
case "$1" in
  ps)
    if [ -f '{state}' ]; then
      printf '%s\n' '{ps_json}'
    else
      printf '[]\n'
    fi
    ;;
  inspect)
    if [ -f '{degraded}' ] && [ ! -f '{started}' ]; then
        printf '%s\n' '{inspect_json}' | sed 's/"ExitCode":0/"ExitCode":0,"Health":{{"Status":"unhealthy"}}/'
    else
        printf '%s\n' '{inspect_json}'
    fi
    ;;
  stop|rm)
    rm -f '{state}'
    ;;
  run)
    printf '1' > '{state}'
    printf '1' > '{started}'
    printf '{cid}\n'
    ;;
  network)
    case "$2" in
      ls)
        printf '[]\n'
        ;;
      inspect)
        printf '%s\n' '{net_inspect_json}'
        ;;
      create|rm)
        ;;
    esac
    ;;
  volume)
    case "$2" in
      ls)
        printf '[]\n'
        ;;
    esac
    ;;
  secret)
    case "$2" in
      ls)
        printf '[]\n'
        ;;
    esac
    ;;
esac
exit 0
"#,
            record = record.display(),
            state = state_file.display(),
            started = started_marker.display(),
            degraded = dir.join("degraded").display(),
        );
        let bin = dir.join("fake-podman");
        std::fs::write(&bin, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        (bin, record, started_marker)
    }

    fn spawn_health_server_on_marker(
        port: u16,
        marker: std::path::PathBuf,
    ) -> tokio::task::JoinHandle<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        tokio::spawn(async move {
            while !marker.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                .await
                .unwrap();
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    let _ = socket.read(&mut buf).await;
                    let _ = socket
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                        .await;
                });
            }
        })
    }

    #[tokio::test]
    async fn v2_running_pocket_update_stops_and_restarts_with_new_image_on_same_port() {
        verify_active_update(false).await;
    }

    #[tokio::test]
    async fn degraded_update_restarts_and_verifies_replacement() {
        verify_active_update(true).await;
    }

    async fn verify_active_update(degraded: bool) {
        let (temp, store, project) = v2_fixture();
        let installed = apply_candidate(
            &store,
            Path::new("/missing-podman"),
            v2_candidate(project, 'a'),
        )
        .await
        .unwrap();

        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let (bin, record, started_marker) =
            write_fake_v2_podman(temp.path(), &installed.id, port, true);
        if degraded {
            std::fs::write(temp.path().join("degraded"), "").unwrap();
        }
        let server = spawn_health_server_on_marker(port, started_marker);

        let source = temp.path().join("source");
        std::fs::write(source.join("index.html"), "<h1>v2 updated</h1>").unwrap();
        let working =
            crate::revisions::publish_working(&store, &installed.id, &source, "Local edit")
                .unwrap();

        let new_digest = format!("sha256:{}", "b".repeat(64));
        let updated = apply_candidate(&store, &bin, v2_candidate(working, 'b'))
            .await
            .unwrap();
        server.abort();

        assert_eq!(
            updated
                .installed
                .as_ref()
                .unwrap()
                .service_images
                .get("web"),
            Some(&new_digest)
        );
        assert!(!updated.has_pending_changes());
        assert_eq!(
            crate::data_snapshots::last_attempt(&store, &installed.id)
                .expect("update records its snapshot result")
                .outcome,
            crate::data_snapshots::SnapshotOutcome::NothingToSave
        );

        let log = std::fs::read_to_string(&record).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert!(
            lines.iter().any(|l| l.starts_with("stop ")),
            "expected running v2 container to be stopped during update; got:\n{log}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("run ") && l.contains(&new_digest) && l.contains(&format!("127.0.0.1:{port}:8080"))),
            "expected v2 update to restart container with new image on preserved port {port}; got:\n{log}"
        );
    }

    #[tokio::test]
    async fn v2_stopped_pocket_update_commits_without_starting_services() {
        let (temp, store, project) = v2_fixture();
        let installed = apply_candidate(
            &store,
            Path::new("/missing-podman"),
            v2_candidate(project, 'a'),
        )
        .await
        .unwrap();

        let (bin, record, _marker) = write_fake_v2_podman(temp.path(), &installed.id, 18999, false);

        let source = temp.path().join("source");
        std::fs::write(source.join("index.html"), "<h1>v2 stopped update</h1>").unwrap();
        let working =
            crate::revisions::publish_working(&store, &installed.id, &source, "Local edit")
                .unwrap();

        let new_digest = format!("sha256:{}", "c".repeat(64));
        let updated = apply_candidate(&store, &bin, v2_candidate(working, 'c'))
            .await
            .unwrap();

        assert_eq!(
            updated
                .installed
                .as_ref()
                .unwrap()
                .service_images
                .get("web"),
            Some(&new_digest)
        );
        let log = std::fs::read_to_string(&record).unwrap();
        assert!(
            !log.lines().any(|l| l.starts_with("run ")),
            "stopped v2 pocket must stay stopped after update; got:\n{log}"
        );
    }

    /// Every update route keeps going after a failed snapshot and records it.
    #[tokio::test]
    async fn updates_continue_after_a_failed_snapshot_and_record_the_result() {
        use crate::data_snapshots::last_attempt;
        for v2 in [false, true] {
            let (temp, store, project) = if v2 { v2_fixture() } else { fixture() };
            let build = |project, digit| {
                if v2 {
                    v2_candidate(project, digit)
                } else {
                    candidate(project, digit)
                }
            };
            let project = if v2 {
                // The shared fixture has no volume to snapshot.
                let source = temp.path().join("source");
                let compose = std::fs::read_to_string(source.join("compose.yaml")).unwrap();
                std::fs::write(
                    source.join("compose.yaml"),
                    format!("{compose}    volumes:\n      - data:/data\nvolumes:\n  data:\n"),
                )
                .unwrap();
                crate::revisions::publish_working(&store, &project.id, &source, "Add data").unwrap()
            } else {
                project
            };
            let missing = Path::new("/missing-podman");
            let installed = apply_candidate(&store, missing, build(project, 'a'))
                .await
                .unwrap();
            assert!(
                last_attempt(&store, &installed.id).is_none(),
                "a first install has nothing to report"
            );

            let volume = if v2 {
                let plan = crate::compose::compile_app_plan(
                    installed.installed_manifest(),
                    &store.source_path(&installed.id).unwrap(),
                    &Default::default(),
                    crate::compose::CompileMode::StaticValidation,
                )
                .unwrap();
                let name = plan.volumes.keys().next().expect("fixture has a volume");
                crate::orchestrator::service_volume_name(&installed.id, name)
            } else {
                format!("{}{}-data", pocket::MANAGED_NAME_PREFIX, installed.id)
            };
            let ownership = crate::orchestrator::project_ownership_value(&installed.id);
            let fail = temp.path().join("fail-export");
            std::fs::write(&fail, "").unwrap();
            let bin = temp.path().join("stopped-podman");
            std::fs::write(
                &bin,
                format!(
                    r#"#!/bin/sh
case "$1 $2" in
  "volume ls") printf '[{{"Name":"{volume}"}}]' ;;
  "volume inspect") printf '[{{"Name":"{volume}","Labels":{{"{label}":"{ownership}"}}}}]' ;;
  "volume export")
    if [ -f '{fail}' ]; then printf 'no space left on device' >&2; exit 1; fi
    head -c 2048 /dev/zero ;;
  *) printf '[]' ;;
esac
"#,
                    label = pocket::OWNERSHIP_LABEL,
                    fail = fail.display(),
                ),
            )
            .unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            }

            let source = temp.path().join("source");
            let mut previous = None;
            for (digit, expected) in [
                ('b', SnapshotOutcome::Failed),
                ('c', SnapshotOutcome::Saved),
            ] {
                std::fs::write(source.join("index.html"), format!("<h1>{digit}</h1>")).unwrap();
                let working =
                    crate::revisions::publish_working(&store, &installed.id, &source, "Edit")
                        .unwrap();
                let updated = apply_candidate(&store, &bin, build(working, digit))
                    .await
                    .unwrap_or_else(|error| panic!("v2={v2}: update must continue: {error}"));
                assert!(!updated.has_pending_changes());
                let attempt = last_attempt(&store, &installed.id)
                    .unwrap_or_else(|| panic!("v2={v2}: result must be recorded"));
                assert_eq!(attempt.outcome, expected, "v2={v2}: {attempt:?}");
                assert_eq!(attempt.error.is_some(), expected == SnapshotOutcome::Failed);
                assert_ne!(previous, Some(attempt.id.clone()));
                previous = Some(attempt.id);
                let _ = std::fs::remove_file(&fail);
            }
            assert_eq!(
                crate::data_snapshots::list(&store, &installed.id)
                    .unwrap()
                    .len(),
                1
            );
            crate::data_snapshots::remove_all(&store, &installed.id).unwrap();
            assert!(last_attempt(&store, &installed.id).is_none());
        }
    }

    #[test]
    fn format_unhealthy_cause_avoids_double_period() {
        assert_eq!(
            format_unhealthy_cause("The Pocket container exited during startup (exit code 1)."),
            "The update did not become healthy: The Pocket container exited during startup (exit code 1)."
        );
        assert_eq!(
            format_unhealthy_cause("missing module"),
            "The update did not become healthy: missing module."
        );
    }

    #[tokio::test]
    async fn v1_running_update_captures_container_logs_into_progress_and_error_before_rollback() {
        let (temp, store, project) = fixture();
        let installed = apply_candidate(
            &store,
            Path::new("/missing-podman"),
            candidate(project, 'a'),
        )
        .await
        .unwrap();

        let old_digest = format!("sha256:{}", "a".repeat(64));
        let new_digest = format!("sha256:{}", "b".repeat(64));
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };

        let cname = format!("{}{}", pocket::MANAGED_NAME_PREFIX, installed.id);
        let ownership = format!("{}{}", pocket::MANAGED_OWNERSHIP_PREFIX, installed.id);
        let vol = format!("{}{}-data", pocket::MANAGED_NAME_PREFIX, installed.id);
        let cid_old = "1111111111111111111111111111111111111111111111111111111111111111";
        let cid_new = "2222222222222222222222222222222222222222222222222222222222222222";
        let state_file = temp.path().join("phase.state");
        let inspect_count_file = temp.path().join("new_inspect.count");
        let restored_marker = temp.path().join("restored.marker");
        let record = temp.path().join("podman.log");
        std::fs::write(&state_file, "old_running").unwrap();

        // Fake podman script:
        // - Initially serves the old container as running on `port`.
        // - When `run` is called with `new_digest`, reports the new container as
        //   running on the first inspect (right after `run`), then exited (code 1)
        //   on subsequent inspects so `wait_target_ready_with_runtime` catches it
        //   and grabs its logs before rollback removes it.
        // - When `run` is called with `old_digest` (rollback), marks `restored_marker`
        //   so the background health server answers 200 OK for recovery.
        let script = format!(
            r#"#!/bin/sh
{{ printf '%s ' "$@"; printf '\n'; }} >> '{record}'
state=$(cat '{state}' 2>/dev/null || printf 'none')
case "$1" in
  ps)
    case "$state" in
      old_running|restored_running)
        printf '[{{"Id":"{cid_old}","Names":["{cname}"]}}]\n'
        ;;
      new_running|new_exited)
        printf '[{{"Id":"{cid_new}","Names":["{cname}"]}}]\n'
        ;;
      *)
        printf '[]\n'
        ;;
    esac
    ;;
  inspect)
    case "$state" in
      old_running|restored_running)
        printf '[{{"Id":"{cid_old}","Name":"{cname}","RestartCount":0,"State":{{"Status":"running","Running":true,"Restarting":false,"ExitCode":0}},"Config":{{"Labels":{{"{label}":"{ownership}"}}}},"NetworkSettings":{{"Ports":{{"8080/tcp":[{{"HostIp":"127.0.0.1","HostPort":"{port}"}}]}}}}}}]\n'
        ;;
      new_running)
        count=$(cat '{inspect_count}' 2>/dev/null || printf '0')
        count=$((count + 1))
        printf '%s' "$count" > '{inspect_count}'
        if [ "$count" -eq 1 ]; then
          printf '[{{"Id":"{cid_new}","Name":"{cname}","RestartCount":0,"State":{{"Status":"running","Running":true,"Restarting":false,"ExitCode":0}},"Config":{{"Labels":{{"{label}":"{ownership}"}}}},"NetworkSettings":{{"Ports":{{"8080/tcp":[{{"HostIp":"127.0.0.1","HostPort":"{port}"}}]}}}}}}]\n'
        else
          printf 'new_exited' > '{state}'
          printf '[{{"Id":"{cid_new}","Name":"{cname}","RestartCount":0,"State":{{"Status":"exited","Running":false,"Restarting":false,"ExitCode":1}},"Config":{{"Labels":{{"{label}":"{ownership}"}}}}}}]\n'
        fi
        ;;
      new_exited)
        printf '[{{"Id":"{cid_new}","Name":"{cname}","RestartCount":0,"State":{{"Status":"exited","Running":false,"Restarting":false,"ExitCode":1}},"Config":{{"Labels":{{"{label}":"{ownership}"}}}}}}]\n'
        ;;
    esac
    ;;
  logs)
    printf 'Error [ERR_MODULE_NOT_FOUND]: Cannot find module /app/pocket/village-layout.ts\n'
    ;;
  image)
    exit 0
    ;;
  volume)
    case "$2" in
      ls)
        printf '[{{"Name":"{vol}"}}]\n'
        ;;
      inspect)
        printf '[{{"Name":"{vol}","Labels":{{"{label}":"{ownership}"}}}}]\n'
        ;;
      export)
        exit 1
        ;;
    esac
    ;;
  stop|rm)
    printf 'none' > '{state}'
    ;;
  run)
    case "$*" in
      *"{new_digest}"*)
        printf 'new_running' > '{state}'
        printf '%s\n' '{cid_new}'
        ;;
      *"{old_digest}"*)
        printf 'restored_running' > '{state}'
        printf '1' > '{restored}'
        printf '%s\n' '{cid_old}'
        ;;
    esac
    ;;
  secret)
    printf '[]\n'
    ;;
esac
exit 0
"#,
            record = record.display(),
            state = state_file.display(),
            inspect_count = inspect_count_file.display(),
            restored = restored_marker.display(),
            label = pocket::OWNERSHIP_LABEL,
        );
        let bin = temp.path().join("fake-v1-podman");
        std::fs::write(&bin, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let health_server = spawn_health_server_on_marker(port, restored_marker);

        let source = temp.path().join("source");
        std::fs::write(source.join("index.html"), "<h1>broken update</h1>").unwrap();
        let working =
            crate::revisions::publish_working(&store, &installed.id, &source, "Broken edit")
                .unwrap();

        let progress = crate::builder::BuildProgressHandle::new();
        let rt = crate::engine::ContainerRuntime::podman(&bin);
        let started = std::time::Instant::now();
        let err = apply_candidate_with_progress(
            &store,
            &rt,
            candidate(working, 'b'),
            &Default::default(),
            temp.path(),
            Some(&progress),
        )
        .await
        .expect_err("crashed replacement must fail update and roll back");
        health_server.abort();

        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "expected fast crash detection well under 30s, took {:?}",
            started.elapsed()
        );
        assert!(
            err.contains("exited during startup (exit code 1)"),
            "expected exit code in error: {err}"
        );
        assert!(
            err.contains("ERR_MODULE_NOT_FOUND"),
            "expected container log excerpt in error: {err}"
        );
        assert!(
            err.contains("The previous installed version was restored."),
            "expected rollback confirmation in error: {err}"
        );
        assert!(
            !err.contains(".."),
            "error message should not contain double periods: {err}"
        );
        // The snapshot failed too, so the rollback must not point to one.
        assert!(
            err.contains("no snapshot was saved") && !err.contains("you can restore"),
            "rollback must be honest about the missing snapshot: {err}"
        );
        let attempt = crate::data_snapshots::last_attempt(&store, &installed.id)
            .expect("failed update keeps its snapshot result");
        assert_eq!(
            attempt.outcome,
            crate::data_snapshots::SnapshotOutcome::Failed
        );
        assert!(attempt.error.is_some_and(|error| !error.is_empty()));
        assert!(progress
            .snapshot()
            .log
            .contains("Data snapshot failed; continuing without one"));

        let snap = progress.snapshot();
        assert!(
            snap.log
                .contains("Container logs (captured before rollback):"),
            "expected container log section in Technical details log:\n{}",
            snap.log
        );
        assert!(
            snap.log.contains("ERR_MODULE_NOT_FOUND"),
            "expected captured container log lines in Technical details log:\n{}",
            snap.log
        );

        // Verify `logs` was called before `rm` removed the failed new container.
        let invocations = std::fs::read_to_string(&record).unwrap();
        let logs_pos = invocations
            .find(&format!("logs --tail 40 {cid_new}"))
            .expect("expected podman logs on new container");
        let rm_pos = invocations
            .find(&format!("rm -f {cid_new}"))
            .expect("expected rollback rm on new container");
        assert!(
            logs_pos < rm_pos,
            "logs must be captured before rollback removes the container:\n{invocations}"
        );
    }
}
