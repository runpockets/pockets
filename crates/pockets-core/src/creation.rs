//! Command boundary for the project list, the native import flow, and
//! the single-action build orchestration.
//!
//! These commands are the webview's creation-side boundary to the
//! file-backed [`projects::Store`] (the lifecycle commands only ever
//! toggle a record's preview flag); the frontend never supplies a path,
//! a tag, or build arguments anywhere here: the only build-related input
//! accepted from the webview is a project id that merely selects an
//! existing native record. Everything a build touches — manifest,
//! Containerfile, snapshot files, context directory, image tag, output
//! directory — is derived natively from that record and the store
//! layout. The store root is fixed natively to
//! `app_data_dir().join("projects")` and [`project_store`] is the single
//! place that resolves it, so every slice roots its store handle at
//! exactly the same directory.
//!
//! Every filesystem traversal or write runs on Tauri's blocking pool via
//! [`tauri::async_runtime::spawn_blocking`], never on an async command
//! thread, so a slow or huge store can never stall the event loop.
//!
//! Import is deliberately dialog-first: the native folder picker runs
//! before the store is even resolved, so cancelling performs no
//! filesystem work at all — in particular the app data directory is
//! never created by a cancelled import. The selected host path moves only
//! between native code ([`project_dialog::pick_source_folder`] and
//! [`source::import_project`]) and is never sent to the webview; only
//! the persisted record, whose only path-like fields are the snapshot's
//! normalized source-relative paths, crosses back.
//!
//! Builds are a single in-app action with no native confirmation dialog,
//! serialized by one global slot ([`BuildJobs`], reported as a busy error
//! rather than a hidden queue), and deliberately run *without* holding
//! the [`Controller`](crate::Controller) lifecycle lock: a long `podman
//! build` must never block Pocket status, start, or stop. The slot is
//! claimed *before* anything is allocated, so concurrent build requests
//! can never stack two builds; a busy request returns immediately and
//! changes no record and no progress state. Live progress is read from a
//! separate map that never touches the build lock, so status stays
//! responsive mid-build. A successful build commits the verified image
//! id and installs the record: it becomes `Installed` without launching
//! the app or requiring a preview, keeping its id, summary, and data.

use std::collections::HashMap;
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;

use crate::builder::{self, BuildProgress, BuildProgressHandle, BuildState};
use crate::projects::{self, Phase, Store};
use crate::source;
use crate::AppContext;

/// Native build-job state, injected via `tauri::State`.
///
/// The `build` mutex serializes whole builds so only one managed
/// `podman build` ever runs at a time. Commands `try_lock` it and report
/// a busy error rather than queueing: a queued command would sit behind
/// a minutes-long build with no observable state. The `progress` map is
/// guarded by a plain `std::sync::Mutex` held only long enough to insert
/// or clone a handle — reading progress never takes the build lock.
#[derive(Default)]
pub struct BuildJobs {
    build: tokio::sync::Mutex<()>,
    progress: std::sync::Mutex<HashMap<String, BuildProgressHandle>>,
}

impl BuildJobs {
    /// Claims the single build slot, or `None` when a build is already
    /// running. The returned guard releases the slot when the calling
    /// command ends. Also claimed by the AI conversation finalize step so
    /// a snapshot save never interleaves with a build.
    pub(crate) fn try_claim(&self) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        self.build.try_lock().ok()
    }

    /// Registers a fresh job for `id`, replacing any earlier job's
    /// handle so a re-issued build can never inherit a stale log.
    pub(crate) fn begin(&self, id: &str) -> BuildProgressHandle {
        let handle = BuildProgressHandle::new();
        self.progress
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id.to_owned(), handle.clone());
        handle
    }

    /// The remembered handle for `id`, if a build was ever started for
    /// it. Takes only the map lock, never the build lock.
    fn handle(&self, id: &str) -> Option<BuildProgressHandle> {
        self.progress
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(id)
            .cloned()
    }
}

fn blocking_failed(what: &str) -> String {
    format!(
        "Pockets could not finish {what}; the file operation was \
         interrupted. Try again; no project record was overwritten."
    )
}

/// Loads the record for `id` on the blocking pool. `load` validates the
/// id shape before touching the filesystem, so this is also the
/// frontend id-validation gate for both build commands.
async fn load_record(store: &Store, id: &str) -> Result<projects::Project, String> {
    let root = store.root().to_path_buf();
    let id = id.to_owned();
    tokio::task::spawn_blocking(move || Store::new(root).load(&id))
        .await
        .map_err(|_| blocking_failed("loading the project record"))?
}

/// Every persisted project, sorted by native id.
pub async fn list_projects(ctx: &AppContext) -> Result<Vec<ProjectView>, String> {
    let store = ctx.store();
    tokio::task::spawn_blocking(move || {
        Ok(store
            .list()?
            .into_iter()
            .map(|project| {
                // A broken development link must not hide an installed app.
                // The development panel reports the link error separately.
                let development_linked =
                    crate::development::is_linked(&store, &project.id).unwrap_or(false);
                let linked_state = if development_linked {
                    crate::development::check_linked_source(&store, &project)
                } else {
                    crate::development::LinkedSourceState::Unchanged
                };
                let unsynced_changes =
                    matches!(linked_state, crate::development::LinkedSourceState::Changed);
                let linked_invalid = matches!(
                    linked_state,
                    crate::development::LinkedSourceState::Invalid(_)
                );
                let linked_folder = if development_linked {
                    crate::development::linked_folder(&store, &project.id)
                        .ok()
                        .flatten()
                } else {
                    None
                };
                let stored_source = store.source_path(&project.id).ok();
                let placeholder_containerfile = match linked_folder.as_deref() {
                    Some(dir) if dir.is_dir() => dir_has_placeholder_containerfile(dir),
                    _ => crate::pocketize::is_placeholder_containerfile(&project.containerfile),
                };
                let preview_unavailable_reason = crate::project_preview::unavailable_reason(
                    &project,
                    linked_folder.as_deref(),
                    stored_source.as_deref(),
                );
                let (ready_to_build, build_blockers) = if project.phase == projects::Phase::Draft
                    || unsynced_changes
                    || linked_invalid
                {
                    let target = linked_folder.or(stored_source);
                    match target {
                        Some(dir) if dir.is_dir() => {
                            let report = crate::validate::validate_path(&dir);
                            (report.ready_to_build, report.errors)
                        }
                        _ => (true, Vec::new()),
                    }
                } else {
                    (true, Vec::new())
                };
                let (
                    default_memory_limit_bytes,
                    default_memory_limit_max_bytes,
                    default_total_memory_limit_bytes,
                    service_count,
                    service_default_memory_limits,
                ) = if project.installed_manifest().is_v2() {
                    let plan_dir = if project.installed.is_some() {
                        crate::project_lifecycle::installed_snapshot_dir(&store, &project).ok()
                    } else {
                        crate::development::linked_folder(&store, &project.id)
                            .ok()
                            .flatten()
                            .filter(|d| d.is_dir())
                            .or_else(|| store.source_path(&project.id).ok())
                    };
                    let stats = plan_dir
                        .and_then(|dir| {
                            crate::compose::compile_app_plan(
                                project.installed_manifest(),
                                &dir,
                                &Default::default(),
                                crate::compose::CompileMode::StaticValidation,
                            )
                            .ok()
                        })
                        .and_then(|plan| {
                            let count = u32::try_from(plan.services.len()).ok()?;
                            if count == 0 {
                                return None;
                            }
                            let total = plan.total_memory_bytes();
                            let per_service: std::collections::BTreeMap<String, u64> = plan
                                .services
                                .iter()
                                .map(|(name, svc)| (name.clone(), svc.resources.memory_bytes))
                                .collect();
                            let mut iter = plan.services.values().map(|s| s.resources.memory_bytes);
                            let first = iter.next()?;
                            let (min_b, max_b) =
                                iter.fold((first, first), |(lo, hi), b| (lo.min(b), hi.max(b)));
                            Some((
                                min_b,
                                (max_b != min_b).then_some(max_b),
                                total,
                                count,
                                per_service,
                            ))
                        });
                    match stats {
                        Some((min_b, max_b, total, count, per_service)) => {
                            (Some(min_b), max_b, Some(total), Some(count), per_service)
                        }
                        None => (
                            Some(crate::app_plan::DEFAULT_SERVICE_MEMORY_BYTES),
                            None,
                            Some(crate::app_plan::DEFAULT_SERVICE_MEMORY_BYTES),
                            Some(1),
                            std::collections::BTreeMap::new(),
                        ),
                    }
                } else {
                    (
                        Some(512 * 1024 * 1024),
                        None,
                        Some(512 * 1024 * 1024),
                        Some(1),
                        std::collections::BTreeMap::new(),
                    )
                };
                let image_update_pending = image_update_pending(&store, &project).unwrap_or(false);
                ProjectView {
                    last_snapshot: crate::data_snapshots::last_attempt(&store, &project.id),
                    image_update_pending,
                    project,
                    development_linked,
                    unsynced_changes,
                    ready_to_build,
                    placeholder_containerfile,
                    build_blockers,
                    preview_unavailable_reason,
                    default_memory_limit_bytes,
                    default_memory_limit_max_bytes,
                    default_total_memory_limit_bytes,
                    service_count,
                    service_default_memory_limits,
                }
            })
            .collect::<Vec<_>>())
    })
    .await
    .map_err(|_| blocking_failed("listing your Pockets"))?
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectView {
    #[serde(flatten)]
    pub project: projects::Project,
    pub development_linked: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unsynced_changes: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub image_update_pending: bool,
    /// Whether the most recent update saved a data snapshot first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_snapshot: Option<crate::data_snapshots::SnapshotAttempt>,
    pub ready_to_build: bool,
    pub placeholder_containerfile: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub build_blockers: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview_unavailable_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_memory_limit_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_memory_limit_max_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_total_memory_limit_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_count: Option<u32>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub service_default_memory_limits: std::collections::BTreeMap<String, u64>,
}

/// Returns `true` when `dir/Containerfile` is a regular, bounded file that
/// still carries Pockets' unadapted placeholder header.
fn dir_has_placeholder_containerfile(dir: &std::path::Path) -> bool {
    use std::io::Read;

    const MAX_BYTES: u64 = 128 * 1024;
    let path = dir.join("Containerfile");
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        return false;
    };
    if !meta.file_type().is_file() || meta.len() > MAX_BYTES {
        return false;
    }
    let Ok(file) = std::fs::File::open(&path) else {
        return false;
    };
    let mut bytes = Vec::new();
    if file.take(MAX_BYTES + 1).read_to_end(&mut bytes).is_err() || bytes.len() as u64 > MAX_BYTES {
        return false;
    }
    let text = String::from_utf8_lossy(&bytes);
    crate::pocketize::is_placeholder_containerfile(&text)
}

/// Imports one Pocket folder and returns the persisted record.
pub async fn import_project(
    ctx: &AppContext,
    selected: PathBuf,
) -> Result<projects::Project, String> {
    let store = ctx.store();
    tokio::task::spawn_blocking(move || source::import_project(&store, &selected))
        .await
        .map_err(|_| blocking_failed("importing the selected folder"))?
}

/// Builds the image for project `id` and returns the persisted record,
/// now `phase: "installed"` and carrying its verified image id. A
/// successful build installs: it never launches the app and never
/// requires a preview, and the record keeps its native id, summary,
/// previewed flag, and data exactly as recorded. There is no native
/// confirmation dialog — the in-app Build press is the action itself.
///
/// The id is the only frontend input and only ever selects a persisted
/// record: the trusted record is loaded first (which also validates the
/// id), its manifest must support this host architecture, and a project
/// with an installed revision is updated only when source has changed. The global build slot is
/// then claimed — busy is an immediate error, never a hidden queue —
/// before anything is allocated. On claim a fresh progress handle is
/// registered and [`build_approved_project`] does the work. The
/// `Controller` lifecycle lock is deliberately not held: status, start,
/// and stop stay responsive while a build runs.
/// When a project has a linked development folder, capture its current
/// approved source before building so Build and start / Update always
/// packages what live Preview shows rather than a stale earlier snapshot.
fn sync_if_linked(store: &Store, id: &str) -> Result<projects::Project, String> {
    if crate::development::is_linked(store, id)? {
        crate::development::sync(store, id)
    } else {
        store.load(id)
    }
}

pub(crate) fn image_update_pending(
    store: &Store,
    project: &projects::Project,
) -> Result<bool, String> {
    let Some(installed) = &project.installed else {
        return Ok(false);
    };
    if !installed.manifest.is_compose() {
        return Ok(false);
    }
    let dir = crate::project_lifecycle::installed_snapshot_dir(store, project)?;
    let plain = crate::runtime_settings::image_values(store, &project.id, &installed.manifest)?;
    let selected = crate::compose::compile_build_plan(&installed.manifest, &dir, &plain)?;
    let previous = if installed.image_sources.is_empty() {
        // Legacy builds only used the Compose file defaults.
        if plain.is_empty() {
            return Ok(false);
        }
        crate::compose::image_sources(&crate::compose::compile_build_plan(
            &installed.manifest,
            &dir,
            &Default::default(),
        )?)
    } else {
        installed.image_sources.clone()
    };
    Ok(crate::compose::image_sources(&selected) != previous)
}

pub async fn build_project(ctx: &AppContext, id: String) -> Result<projects::Project, String> {
    build_project_with_policy(ctx, id, crate::data_snapshots::SnapshotPolicy::Required).await
}

/// Same as [`build_project`]; `policy` decides whether an update may go ahead
/// without a data snapshot.
pub async fn build_project_with_policy(
    ctx: &AppContext,
    id: String,
    policy: crate::data_snapshots::SnapshotPolicy,
) -> Result<projects::Project, String> {
    let store = ctx.store();
    let _ = load_record(&store, &id).await?;
    let Some(_serializing) = ctx.build_jobs.try_claim() else {
        return Err(
            "Another Pocket is building right now. Wait for it to finish, \
             then start this build again."
                .to_owned(),
        );
    };
    let project = {
        let _lifecycle = ctx.controller.lifecycle_guard().await?;
        let sync_store = store.clone();
        let sync_id = id.clone();
        tokio::task::spawn_blocking(move || sync_if_linked(&sync_store, &sync_id))
            .await
            .map_err(|_| blocking_failed("syncing your Pocket's source"))??
    };
    project.manifest.validate_host()?;
    if project.manifest.requires_root_containerfile() {
        crate::pocketize::ensure_containerfile_adapted(&project.containerfile)?;
    }
    let updating = project.installed.is_some();
    let (rt, binding) = if updating {
        let (rt, identity) =
            crate::engine::resolve_runtime_for_binding(&project.effective_runtime_binding())
                .await?;
        let binding = project
            .runtime_binding
            .clone()
            .unwrap_or_else(|| crate::engine::PocketRuntimeBinding::from_identity(&identity));
        (rt, binding)
    } else {
        let (rt, detection) =
            resolve_initial_build_runtime(ctx.data_dir(), &project.manifest).await?;
        let identity = detection
            .identity
            .ok_or("The container runtime did not report a verifiable instance identity.")?;
        (
            rt,
            crate::engine::PocketRuntimeBinding::from_identity(&identity),
        )
    };
    if updating {
        crate::backup_v2::require_recovered(&store, &project.id)?;
        if !project.has_pending_changes() && !image_update_pending(&store, &project)? {
            let image_present = match project.installed.as_ref() {
                Some(installed) => rt.image_exists(&installed.image_id).await.unwrap_or(false),
                None => false,
            };
            if image_present {
                return Err("This Pocket already has its current source installed.".into());
            }
        }
    } else {
        guard_buildable(&project)?;
    }
    let progress = ctx.build_jobs.begin(&project.id);
    let result = if updating {
        Box::pin(async {
            let candidate = Box::pin(build_candidate_image_with_runtime(
                &store,
                &rt,
                Some(binding),
                &project.id,
                &progress,
            ))
            .await?;
            progress.mark_running();
            progress.set_step("Applying update");
            let values = crate::runtime_settings::launch_values(
                &store,
                &project.id,
                crate::runtime_settings::Environment::Installed,
            )
            .await?;
            let staging_dir = ctx.staging_dir()?;
            let _lifecycle = ctx.controller.lifecycle_guard().await?;
            ctx.controller.lan.pause(&project.id).await;
            let committed = Box::pin(crate::project_updates::apply_candidate_with_progress(
                &store,
                &rt,
                candidate,
                &values,
                &staging_dir,
                Some(&progress),
                policy,
            ))
            .await?;
            Ok(committed)
        })
        .await
    } else {
        Box::pin(build_approved_project_with_runtime(
            &store,
            &rt,
            Some(binding),
            &project.id,
            &progress,
        ))
        .await
    };
    match result {
        Ok(committed) => Ok(committed),
        Err(err) => {
            progress.fail(&err);
            Err(err)
        }
    }
}

pub async fn project_build_status(ctx: &AppContext, id: String) -> Result<BuildProgress, String> {
    let store = ctx.store();
    let project = load_record(&store, &id).await?;
    if let Some(handle) = ctx.build_jobs.handle(&project.id) {
        return Ok(handle.snapshot());
    }
    if project.built_image_id.is_some() {
        return Ok(BuildProgress {
            state: BuildState::Succeeded,
            ..Default::default()
        });
    }
    Ok(BuildProgress::default())
}

/// Pre-build download estimate for one container image referenced by a Pocket.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImagePullEstimate {
    pub image: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    pub cached: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub download_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layer_count: Option<u32>,
}

/// Pre-build download summary returned by `estimate_project_pull_size`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectPullEstimate {
    pub images: Vec<ImagePullEstimate>,
    pub uncached_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_download_bytes: Option<u64>,
    pub complete: bool,
}

/// Inspects which images a Pocket build/update will need to pull and returns
/// their estimated compressed download size before starting.
pub async fn estimate_project_pull_size(
    ctx: &AppContext,
    id: String,
) -> Result<ProjectPullEstimate, String> {
    let store = ctx.store();
    let project = load_record(&store, &id).await?;
    let source_dir = store.source_path(&project.id)?;

    let mut refs: Vec<(String, Option<String>)> = Vec::new();
    let mut push_unique = |image: String, service: Option<String>| {
        if !refs.iter().any(|(existing, _)| existing == &image) {
            refs.push((image, service));
        }
    };

    if project.manifest.is_v2() {
        let manifest = project.manifest.clone();
        let dir = source_dir.clone();
        let plan_opt = tokio::task::spawn_blocking(move || {
            crate::compose::compile_app_plan(
                &manifest,
                &dir,
                &std::collections::BTreeMap::new(),
                crate::compose::CompileMode::StaticValidation,
            )
            .ok()
        })
        .await
        .ok()
        .flatten();
        if let Some(plan) = plan_opt {
            for svc_name in &plan.startup_order {
                let Some(svc) = plan.services.get(svc_name) else {
                    continue;
                };
                match &svc.source {
                    crate::app_plan::ServiceImageSource::Prebuilt { image } => {
                        push_unique(image.clone(), Some(svc_name.clone()));
                    }
                    crate::app_plan::ServiceImageSource::LocalBuild {
                        context,
                        containerfile,
                        ..
                    } => {
                        let ctx_clean = context.trim_start_matches("./").trim_end_matches('/');
                        let ctx_dir = if ctx_clean.is_empty() || ctx_clean == "." {
                            source_dir.clone()
                        } else {
                            source_dir.join(ctx_clean)
                        };
                        let cf_name = containerfile.as_deref().unwrap_or("Containerfile");
                        if let Ok(cf_text) = std::fs::read_to_string(ctx_dir.join(cf_name)) {
                            for img in crate::builder::extract_containerfile_base_images(&cf_text) {
                                push_unique(img, Some(svc_name.clone()));
                            }
                        }
                    }
                }
            }
        }
    } else {
        for img in crate::builder::extract_containerfile_base_images(&project.containerfile) {
            push_unique(img, None);
        }
    }

    if refs.is_empty() {
        return Ok(ProjectPullEstimate {
            images: Vec::new(),
            uncached_count: 0,
            total_download_bytes: Some(0),
            complete: true,
        });
    }

    let engine_kind = project.effective_runtime_binding().engine;
    let (rt, _) = crate::engine::resolve_runtime(engine_kind).await?;

    let mut images = Vec::with_capacity(refs.len());
    let mut uncached_count = 0usize;
    let mut total_download_bytes = 0u64;
    let mut any_known = false;
    let mut complete = true;

    for (image, service) in refs {
        let cached = rt.image_exists(&image).await.unwrap_or(false);
        if cached {
            images.push(ImagePullEstimate {
                image,
                service,
                cached: true,
                download_bytes: Some(0),
                layer_count: None,
            });
            continue;
        }
        uncached_count += 1;
        if let Some(summary) = rt.inspect_remote_image_manifest(&image).await {
            any_known = true;
            total_download_bytes = total_download_bytes.saturating_add(summary.total_bytes);
            images.push(ImagePullEstimate {
                image,
                service,
                cached: false,
                download_bytes: Some(summary.total_bytes),
                layer_count: Some(summary.layer_count),
            });
        } else {
            complete = false;
            images.push(ImagePullEstimate {
                image,
                service,
                cached: false,
                download_bytes: None,
                layer_count: None,
            });
        }
    }

    Ok(ProjectPullEstimate {
        images,
        uncached_count,
        total_download_bytes: if uncached_count == 0 {
            Some(0)
        } else if any_known {
            Some(total_download_bytes)
        } else {
            None
        },
        complete,
    })
}

/// Builds the image for draft `id` end to end and returns the persisted
/// record, installed with its verified image id. A successful build
/// installs the record (phase `Installed`) without launching the app or
/// requiring a preview. This is the service behind `build_project` — no
/// dialog, no job-map or lifecycle locks — so the follow-up opt-in live
/// Podman tests can drive it directly.
///
/// The whole flow is native and initial-installation only: the record is
/// freshly loaded and guarded ([`guard_buildable`]: draft, not yet built)
/// before anything is allocated, [`build_candidate_image`] then stages
/// and builds the working snapshot as a private candidate that changes
/// nothing persisted, and only afterwards does [`commit_built_image`]
/// atomically persist the verified `sha256:` id and the installed phase
/// onto a freshly loaded record. The commit refuses the image if the
/// record's source digest or manifest changed while it was building: the
/// fresh image describes exactly what was staged, not a working source
/// that drifted mid-build. Every filesystem step runs on the blocking
/// pool.
#[cfg(test)]
pub(crate) async fn build_approved_project(
    store: &Store,
    bin: &Path,
    id: &str,
    progress: &BuildProgressHandle,
) -> Result<projects::Project, String> {
    build_approved_project_with_runtime(
        store,
        &crate::engine::ContainerRuntime::podman(bin),
        None,
        id,
        progress,
    )
    .await
}

pub(crate) async fn build_approved_project_with_runtime(
    store: &Store,
    rt: &crate::engine::ContainerRuntime,
    runtime_binding: Option<crate::engine::PocketRuntimeBinding>,
    id: &str,
    progress: &BuildProgressHandle,
) -> Result<projects::Project, String> {
    let root = store.root().to_path_buf();

    {
        let root = root.clone();
        let id = id.to_owned();
        let loaded = tokio::task::spawn_blocking(move || Store::new(root).load(&id))
            .await
            .map_err(|_| blocking_failed("loading the project record"))??;
        guard_buildable(&loaded)?;
        if loaded.manifest.requires_root_containerfile() {
            crate::pocketize::ensure_containerfile_adapted(&loaded.containerfile)?;
        }
    }

    let candidate =
        build_candidate_image_with_runtime(store, rt, runtime_binding, id, progress).await?;
    let staged = candidate.project;
    let image_id = candidate.image_id;
    let service_images = candidate.service_images;
    let image_sources = candidate.image_sources;
    let binding = candidate.runtime_binding;

    let committed = {
        tokio::task::spawn_blocking(move || -> Result<projects::Project, String> {
            let store = Store::new(root);
            let current = store.load(&staged.id)?;
            if current.source_digest != staged.source_digest || current.manifest != staged.manifest
            {
                return Err(format!(
                    "project {} changed while its image was building; the new \
                     image was not installed. Build the current revision again.",
                    staged.id
                ));
            }
            commit_built_image_with_binding(
                &store,
                &staged.id,
                image_id,
                service_images,
                image_sources,
                binding,
            )
        })
        .await
        .map_err(|_| blocking_failed("recording the built image"))??
    };
    Ok(committed)
}

async fn resolve_initial_build_runtime(
    data_dir: &std::path::Path,
    manifest: &crate::manifest::Manifest,
) -> Result<
    (
        crate::engine::ContainerRuntime,
        crate::engine::EngineDetection,
    ),
    String,
> {
    if let Some(required) = manifest.required_runtime() {
        return crate::engine::resolve_runtime(required).await;
    }
    let configured = crate::engine::RuntimeConfig::load(data_dir)
        .ok()
        .flatten()
        .map(|cfg| cfg.default_engine);
    if configured.is_none() {
        if let Some(preferred) = manifest.runtime_preference() {
            if let Ok(resolved) = crate::engine::resolve_runtime(preferred).await {
                return Ok(resolved);
            }
        }
    }
    crate::engine::resolve_default_runtime(data_dir).await
}

pub(crate) struct BuiltCandidate {
    /// The working snapshot that was staged, digest-verified, and built.
    pub project: projects::Project,
    /// The verified image id (`sha256:<64 lowercase hex>`) of the primary build.
    pub image_id: String,
    /// Per-service pinned image IDs for `v1alpha2` multi-service / Compose Pockets.
    pub service_images: std::collections::BTreeMap<String, String>,
    pub image_sources: std::collections::BTreeMap<String, String>,
    /// Engine instance identity captured during the build, if known.
    pub runtime_binding: Option<crate::engine::PocketRuntimeBinding>,
}

#[cfg(test)]
pub(crate) async fn build_candidate_image(
    store: &Store,
    bin: &Path,
    id: &str,
    progress: &BuildProgressHandle,
) -> Result<BuiltCandidate, String> {
    build_candidate_image_with_runtime(
        store,
        &crate::engine::ContainerRuntime::podman(bin),
        None,
        id,
        progress,
    )
    .await
}

pub(crate) async fn build_candidate_image_with_runtime(
    store: &Store,
    rt: &crate::engine::ContainerRuntime,
    runtime_binding: Option<crate::engine::PocketRuntimeBinding>,
    id: &str,
    progress: &BuildProgressHandle,
) -> Result<BuiltCandidate, String> {
    let root = store.root().to_path_buf();

    let record = {
        let root = root.clone();
        let id = id.to_owned();
        tokio::task::spawn_blocking(move || Store::new(root).load(&id))
            .await
            .map_err(|_| blocking_failed("loading the project record"))??
    };
    record.manifest.validate_host()?;

    progress.mark_running();
    progress.set_step("Staging build context");
    progress.append_line(&format!(
        "[pockets] Using {} runtime.",
        rt.kind().display_name()
    ));
    progress.append_line("[pockets] Staging build context...");

    let staged = record.clone();
    let project_id = record.id.clone();
    let (build_dir, context, image_values) = {
        let root = root.clone();
        tokio::task::spawn_blocking(move || -> Result<_, String> {
            let store = Store::new(root);
            let build_dir = create_build_dir(&store, &staged.id)?;
            let context = source::prepare_build_context(&store, &staged, &build_dir)?;
            let image_values =
                crate::runtime_settings::image_values(&store, &staged.id, &staged.manifest)?;
            Ok((build_dir, context, image_values))
        })
        .await
        .map_err(|_| blocking_failed("staging the build context"))??
    };
    progress.append_line(&format!(
        "[pockets] Build context ready: {} {} ({}).",
        record.files.len(),
        if record.files.len() == 1 {
            "file"
        } else {
            "files"
        },
        format_context_bytes(record.total_bytes),
    ));

    let build_started = std::time::Instant::now();
    let mut image_sources = std::collections::BTreeMap::new();
    let (image_id, service_images) = if record.manifest.is_v2() {
        let plan = crate::compose::compile_build_plan(&record.manifest, &context, &image_values)?;
        if record.manifest.is_compose() {
            image_sources = crate::compose::image_sources(&plan);
        }
        let prepared = crate::orchestrator::prepare_plan_images(
            rt,
            &project_id,
            &plan,
            &context,
            &build_dir,
            progress,
        )
        .await?;
        progress.append_line(&format!(
            "[pockets] All images ready in {}.",
            builder::format_elapsed(build_started.elapsed())
        ));
        progress.mark_succeeded();
        prepared
    } else {
        let source_build_args = record.manifest.source_build_args();
        let image_id = builder::build_image_with_runtime_and_args(
            rt,
            &context,
            &build_dir,
            &project_id,
            &source_build_args,
            progress,
        )
        .await?;
        progress.append_line(&format!(
            "[pockets] Image built in {}.",
            builder::format_elapsed(build_started.elapsed())
        ));
        (image_id, std::collections::BTreeMap::new())
    };

    Ok(BuiltCandidate {
        project: record,
        image_id,
        service_images,
        image_sources,
        runtime_binding,
    })
}

fn format_context_bytes(bytes: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    const KIB: u64 = 1024;
    if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
fn commit_built_image(
    store: &Store,
    id: &str,
    image_id: String,
) -> Result<projects::Project, String> {
    commit_built_image_with_binding(
        store,
        id,
        image_id,
        Default::default(),
        Default::default(),
        None,
    )
}

fn commit_built_image_with_binding(
    store: &Store,
    id: &str,
    image_id: String,
    service_images: std::collections::BTreeMap<String, String>,
    image_sources: std::collections::BTreeMap<String, String>,
    runtime_binding: Option<crate::engine::PocketRuntimeBinding>,
) -> Result<projects::Project, String> {
    let mut record = store.load(id)?;
    guard_buildable(&record)?;
    let archived_rev = crate::revisions::archive_current(store, id, "Initial build").ok();
    if archived_rev.is_some() || !service_images.is_empty() {
        record.installed = Some(projects::InstalledRevision {
            image_id: image_id.clone(),
            manifest: record.manifest.clone(),
            source_digest: record.source_digest.clone(),
            revision_id: archived_rev.as_ref().map(|r| r.id.clone()),
            built_at_seconds: archived_rev.as_ref().map(|r| r.created_at_seconds),
            service_images,
            image_sources,
        });
    }
    record.built_image_id = Some(image_id);
    record.phase = Phase::Installed;
    if runtime_binding.is_some() {
        record.runtime_binding = runtime_binding;
    }
    store.save(&record)?;
    Ok(record)
}

/// Guards that `record` is still buildable: a draft with no built image.
/// Checked on every fresh load inside [`build_approved_project`] and
/// [`commit_built_image`], so a re-issued build command can never
/// rebuild or overwrite an installed or already-built project.
fn guard_buildable(record: &projects::Project) -> Result<(), String> {
    if record.phase != Phase::Draft {
        return Err(format!(
            "project {} is already installed; only draft projects can be built.",
            record.id
        ));
    }
    if record.built_image_id.is_some() {
        return Err(format!(
            "project {} already has a built image; each imported snapshot \
             is built once.",
            record.id
        ));
    }
    Ok(())
}

/// Allocates `<root>/<id>/builds/<uuid>` exclusively with mode 0700 and
/// returns it. The id is validated through the store's own
/// id-guarded pathing (`source_path` shares [`Store`]'s join guard), so
/// a hostile id can never move the builds directory outside the store.
/// 0700 is what the builder's output-directory check requires for the
/// image-id file, and the exclusive create means a fresh uuid can
/// never reuse or clobber an earlier build directory.
fn create_build_dir(store: &Store, id: &str) -> Result<PathBuf, String> {
    let project_dir = store
        .source_path(id)?
        .parent()
        .ok_or_else(|| format!("the project directory for {id} could not be derived"))?
        .to_path_buf();
    let builds = project_dir.join("builds");
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&builds)
        .map_err(|err| {
            format!(
                "the builds directory {} could not be created: {err}",
                builds.display()
            )
        })?;
    let dir = builds.join(uuid::Uuid::new_v4().simple().to_string());
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(|err| {
            format!(
                "the build directory {} could not be created: {err}",
                dir.display()
            )
        })?;
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest;
    use crate::projects::SourceSummary;

    fn test_summary() -> SourceSummary {
        SourceSummary {
            files: vec!["app/main.go".to_owned(), "go.mod".to_owned()],
            total_bytes: 2048,
            containerfile: "FROM scratch\n".to_owned(),
            source_digest: "a".repeat(64),
        }
    }

    /// The service guards run before anything Podman-facing: an already
    /// installed project and a malformed id are refused without
    /// allocating anything and without the shared progress ever leaving
    /// `Idle` — `builder::build_image` transitions to `Running` on any
    /// attempted build, and the deliberately bogus binary path would
    /// then have produced a `Failed` job. All other build coverage
    /// belongs to the final opt-in live phase.
    #[tokio::test]
    async fn build_service_refuses_installed_and_invalid_ids_before_building() {
        let dir = tempfile::TempDir::new().expect("temp store root");
        let store = Store::new(dir.path().join("projects"));
        let manifest = manifest::bundled_manifest().expect("bundled manifest");
        let mut installed = store
            .create(manifest, test_summary())
            .expect("create must succeed");
        installed.phase = Phase::Installed;
        installed.built_image_id = Some(format!("sha256:{}", "b".repeat(64)));
        store.save(&installed).expect("mark installed");

        let bin = Path::new("/definitely/not/podman");
        let progress = BuildProgressHandle::new();

        let err = build_approved_project(&store, bin, &installed.id, &progress)
            .await
            .expect_err("an installed project must never be rebuilt");
        assert!(err.contains("already"), "unexpected error: {err}");

        let err = build_approved_project(&store, bin, "not-a-project-id", &progress)
            .await
            .expect_err("a malformed id must never be built");
        assert!(err.contains("valid project id"), "unexpected error: {err}");

        // Neither refusal allocated or ran anything: no builds directory
        // under the project, and the handle never left the Idle default.
        let project_dir = store.root().join(&installed.id);
        assert!(
            !project_dir.join("builds").exists(),
            "a refused build must not allocate a builds directory"
        );
        let snapshot = progress.snapshot();
        assert_eq!(snapshot.state, BuildState::Idle);
        assert!(snapshot.error.is_none());
    }

    /// A successful build commits the verified image id and installs:
    /// the record must become `Installed` without launching anything or
    /// requiring a preview — it stays unpreviewed — while the native id
    /// and every recorded source field — `source_digest` included —
    /// carry over verbatim and durably. No Podman involved: this drives
    /// the commit step on its own.
    #[test]
    fn commit_built_image_installs_and_retains_identity() {
        let dir = tempfile::TempDir::new().expect("temp store root");
        let store = Store::new(dir.path().join("projects"));
        let manifest = manifest::bundled_manifest().expect("bundled manifest");
        let draft = store
            .create(manifest, test_summary())
            .expect("create must succeed");

        let image_id = format!("sha256:{}", "c".repeat(64));
        let committed = commit_built_image(&store, &draft.id, image_id.clone())
            .expect("committing a build result must succeed");

        assert_eq!(committed.id, draft.id, "the native id is immutable");
        assert_eq!(
            committed.source_digest, draft.source_digest,
            "the recorded snapshot must not change"
        );
        assert_eq!(
            committed.phase,
            Phase::Installed,
            "a successful build installs"
        );
        assert!(!committed.previewed, "building must not preview");
        assert_eq!(committed.built_image_id.as_deref(), Some(image_id.as_str()));

        // Durable across a reopen: a fresh store sees exactly the same
        // installed, still-unpreviewed built record. The store's own
        // normalization pins the authoritative `installed` revision from
        // the committed mirror, so the reopened copy carries it where
        // the just-saved in-memory clone left it unset.
        let reopened = Store::new(dir.path().join("projects"));
        let mut expected = committed.clone();
        expected.installed = Some(projects::InstalledRevision {
            image_id: image_id.clone(),
            manifest: draft.manifest.clone(),
            source_digest: draft.source_digest.clone(),
            revision_id: None,
            built_at_seconds: None,
            service_images: Default::default(),
            image_sources: Default::default(),
        });
        assert_eq!(
            reopened.load(&draft.id).expect("load after commit"),
            expected
        );
    }

    /// The completion handoff (`ai::agent::handoff`) is exactly
    /// [`source::import_project`] — the same snapshot path a human folder
    /// pick uses — so it can only ever produce an ordinary draft:
    /// `Phase::Draft` with no built image. Explicit Build is the only
    /// promotion path: committing the verified image id (a build's final
    /// step) is what installs the record, nothing before it.
    #[test]
    fn completion_handoff_imports_a_draft_and_only_the_build_installs() {
        let dir = tempfile::TempDir::new().expect("temp store root");
        let store = Store::new(dir.path().join("projects"));

        // A minimal importable Pocket folder, the shape the agent leaves
        // its generated workspace in at completion (`pocket.yaml` and
        // `Containerfile` at the root).
        let source = tempfile::TempDir::new().expect("temp source");
        std::fs::write(
            source.path().join("pocket.yaml"),
            concat!(
                "apiVersion: pockets.dev/v1alpha1\n",
                "kind: Pocket\n",
                "metadata:\n",
                "  id: demo-pocket\n",
                "  name: Demo Pocket\n",
                "  version: 0.1.0\n",
                "  description: A demo pocket\n",
                "runtime:\n",
                "  image: localhost/demo-pocket:0.1.0\n",
                "  architectures: [arm64, amd64]\n",
                "web:\n",
                "  port: 8080\n",
                "  healthcheck: /health\n",
                "storage:\n",
                "  name: demo-data\n",
                "  path: /data\n",
            ),
        )
        .expect("write manifest");
        std::fs::write(source.path().join("Containerfile"), "FROM scratch\n")
            .expect("write Containerfile");

        let imported = crate::source::import_project(&store, source.path())
            .expect("the generated workspace must import");
        assert_eq!(
            imported.phase,
            Phase::Draft,
            "completion handoff ends at draft state"
        );
        assert_eq!(
            imported.built_image_id, None,
            "handoff never builds or installs"
        );

        // Only the explicit Build commits the image and installs.
        let image_id = format!("sha256:{}", "d".repeat(64));
        let installed = commit_built_image(&store, &imported.id, image_id.clone())
            .expect("committing a build result must succeed");
        assert_eq!(
            installed.phase,
            Phase::Installed,
            "explicit Build is the only promotion path"
        );
        assert_eq!(installed.built_image_id.as_deref(), Some(image_id.as_str()));
    }

    /// Writes an executable stand-in for `podman` that appends every
    /// invocation to `record` as one space-joined line and answers the
    /// pinned `podman build ... --iidfile <path>` by writing `image_id`
    /// to the iidfile. Only shell builtins and redirections: completing
    /// the fake build needs no external tool.
    fn fake_build_podman(dir: &Path, record: &Path, image_id: &str) -> PathBuf {
        let script = format!(
            r#"#!/bin/sh
{{ printf '%s ' "$@"; printf '\n'; }} >> '{}'
prev=''
iid=''
for arg in "$@"; do
    if [ "$prev" = '--iidfile' ]; then iid=$arg; fi
    prev=$arg
done
printf '%s\n' '{}' > "$iid"
exit 0
"#,
            record.display(),
            image_id
        );
        let bin = dir.join("fake-podman");
        std::fs::write(&bin, script).expect("write fake podman");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755))
                .expect("chmod fake podman");
        }
        bin
    }

    /// Every file path under `dir`, relative to it, sorted: a change to
    /// the managed source shows up as a difference between two listings.
    fn listed_files(dir: &Path) -> Vec<String> {
        let mut files = Vec::new();
        let mut pending = vec![dir.to_path_buf()];
        while let Some(current) = pending.pop() {
            for entry in std::fs::read_dir(&current).expect("read source dir") {
                let path = entry.expect("source entry").path();
                if path.is_dir() {
                    pending.push(path);
                } else if let Ok(relative) = path.strip_prefix(dir) {
                    files.push(relative.display().to_string());
                }
            }
        }
        files.sort();
        files
    }

    /// A candidate build for an installed pocket produces a new image
    /// while the installed record, its revision metadata, and the
    /// managed source stay exactly as they were, and the whole flow
    /// touches the engine exactly once: the stand-in records every call,
    /// so any run, start, stop, rm, or volume invocation would show up.
    /// No live Podman and no real deployment: acceptance here is that
    /// the candidate image exists while the installed state does not
    /// change.
    #[tokio::test]
    async fn candidate_build_of_an_installed_pocket_never_mutates_the_record() {
        let dir = tempfile::TempDir::new().expect("temp store root");
        let store = Store::new(dir.path().join("projects"));

        // A real managed source, so the digest-verified staging runs
        // against genuine bytes rather than an in-memory-only summary.
        let source = tempfile::TempDir::new().expect("temp source");
        std::fs::write(
            source.path().join("pocket.yaml"),
            concat!(
                "apiVersion: pockets.dev/v1alpha1\n",
                "kind: Pocket\n",
                "metadata:\n",
                "  id: demo-pocket\n",
                "  name: Demo Pocket\n",
                "  version: 0.1.0\n",
                "  description: A demo pocket\n",
                "runtime:\n",
                "  image: localhost/demo-pocket:0.1.0\n",
                "  architectures: [arm64, amd64]\n",
                "web:\n",
                "  port: 8080\n",
                "  healthcheck: /health\n",
                "storage:\n",
                "  name: demo-data\n",
                "  path: /data\n",
            ),
        )
        .expect("write manifest");
        std::fs::write(source.path().join("Containerfile"), "FROM scratch\n")
            .expect("write Containerfile");
        let draft = crate::source::import_project(&store, source.path())
            .expect("the demo folder must import");

        // Mark the pocket installed through the store so `installed` is
        // the normalized, authoritative revision, then take the baseline
        // a fresh load sees.
        let old_image = format!("sha256:{}", "b".repeat(64));
        let mut installed = draft.clone();
        installed.built_image_id = Some(old_image.clone());
        store.save(&installed).expect("mark installed");
        let before = store.load(&draft.id).expect("installed baseline");
        assert_eq!(before.phase, Phase::Installed);
        assert_eq!(before.built_image_id.as_deref(), Some(old_image.as_str()));
        let revision = before.installed.clone().expect("the revision is pinned");
        assert_eq!(revision.image_id, old_image);

        let source_dir = store.source_path(&draft.id).expect("managed source path");
        let files_before = listed_files(&source_dir);

        let new_image = format!("sha256:{}", "e".repeat(64));
        let invocations = dir.path().join("invocations.txt");
        let bin = fake_build_podman(dir.path(), &invocations, &new_image);
        let progress = BuildProgressHandle::new();

        let candidate = build_candidate_image(&store, &bin, &draft.id, &progress)
            .await
            .expect("an installed pocket must accept a candidate build");

        // The candidate carries the new image plus the exact working
        // snapshot for the caller's compare at commit — the installed
        // metadata inside the snapshot is still the old revision.
        assert_eq!(candidate.image_id, new_image);
        assert_eq!(
            candidate.project, before,
            "the candidate must pin the staged working snapshot"
        );
        let snapshot = progress.snapshot();
        assert_eq!(snapshot.state, BuildState::Succeeded);
        assert!(snapshot.error.is_none());

        // The installed record is unchanged: no image was installed and
        // the revision was not replaced by the candidate.
        let after = store
            .load(&draft.id)
            .expect("reload after the candidate build");
        assert_eq!(after, before);
        assert_eq!(after.built_image_id.as_deref(), Some(old_image.as_str()));
        assert_eq!(after.installed.as_ref(), Some(&revision));

        // The managed source was only ever read: the same files remain.
        assert_eq!(
            listed_files(&source_dir),
            files_before,
            "a candidate build must not touch the managed source"
        );

        // The image came from a fresh private build directory staged
        // under the project, not from any installed state.
        let builds = store.root().join(&draft.id).join("builds");
        let mut entries = std::fs::read_dir(&builds)
            .expect("the candidate build must allocate a builds directory")
            .map(|entry| entry.expect("builds entry").path())
            .collect::<Vec<_>>();
        entries.sort();
        assert_eq!(entries.len(), 1, "exactly one build directory");
        let iid = std::fs::read_to_string(entries[0].join("image-id.txt"))
            .expect("the build must record its image id");
        assert_eq!(iid.trim(), new_image);

        // The engine saw exactly one invocation and it was the build:
        // no container run/start/stop/rm and no volume call ever reached
        // the binary.
        let lines: Vec<String> = std::fs::read_to_string(&invocations)
            .expect("invocation record")
            .lines()
            .map(|line| line.trim_end().to_owned())
            .collect();
        assert_eq!(
            lines.len(),
            1,
            "only the build may invoke podman: {lines:?}"
        );
        assert!(
            lines[0].starts_with("build "),
            "the only call must be a build: {lines:?}"
        );
        assert!(
            lines[0].contains("--iidfile"),
            "the build must be iidfile-pinned: {lines:?}"
        );
    }

    #[test]
    fn sync_if_linked_captures_unsynced_folder_edits_before_building() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("linked-app");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(
            root.join("pocket.yaml"),
            include_str!("../../../examples/hello-pocket/pocket.yaml"),
        )
        .unwrap();
        std::fs::write(root.join("Containerfile"), "FROM scratch\n").unwrap();
        std::fs::write(root.join("server.js"), "console.log('starter');\n").unwrap();

        let store = Store::new(temp.path().join("store"));
        let linked = crate::development::link(&store, None, &root).unwrap();
        let initial_digest = linked.source_digest.clone();

        // Simulate editing the linked folder in an external coding tool
        // without clicking Sync source before Build and start.
        std::fs::write(root.join("server.js"), "console.log('real app');\n").unwrap();

        let synced = sync_if_linked(&store, &linked.id).expect("linked sync succeeds");
        assert_ne!(
            synced.source_digest, initial_digest,
            "live linked edits must be captured before building"
        );
        let stored_server =
            std::fs::read_to_string(store.source_path(&linked.id).unwrap().join("server.js"))
                .unwrap();
        assert_eq!(stored_server, "console.log('real app');\n");

        // Unlinked records keep their stored snapshot unchanged.
        crate::development::unlink(&store, &linked.id).unwrap();
        std::fs::write(root.join("server.js"), "console.log('after unlink');\n").unwrap();
        let unlinked = sync_if_linked(&store, &linked.id).expect("unlinked load succeeds");
        assert_eq!(unlinked.source_digest, synced.source_digest);
    }
    #[tokio::test]
    async fn compose_build_pins_selected_tag_and_detects_settings_only_updates() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().join("projects"));
        let src = temp.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(
            src.join("pocket.yaml"),
            r#"apiVersion: pockets.dev/v1alpha2
kind: Pocket
metadata: {id: test-app, name: Demo, version: 1.0.0, description: Selection test.}
compatibility: {architectures: [arm64, amd64]}
compose:
  file: compose.yaml
  entrypoint: {service: web, port: 8080, healthcheck: /health}
runtimeVariables:
  - name: VERSION
    kind: plain
    purpose: Container image version.
"#,
        )
        .unwrap();
        std::fs::write(
            src.join("compose.yaml"),
            "services:\n  web:\n    image: docker.io/library/alpine:${VERSION:-latest}\n",
        )
        .unwrap();
        let project = crate::source::import_project(&store, &src).unwrap();
        let vault = temp.path().join("runtime-secrets");
        std::fs::create_dir(&vault).unwrap();
        let set = |kind: &str, tag: &str| {
            let settings =
                serde_json::json!({"version":1,"variables":{"VERSION":{"kind":kind,"value":tag}}});
            std::fs::write(
                vault.join(format!("{}__installed.json", project.id)),
                settings.to_string(),
            )
            .unwrap();
        };
        set("plain", "3.20");
        let engine = temp.path().join("engine");
        let digest = format!("sha256:{}", "1".repeat(64));
        std::fs::write(
            &engine,
            format!(
                r#"#!/bin/sh
case "$1 $2" in
 "image exists") test "$3" = "docker.io/library/alpine:3.20";;
 "image inspect") test "$5" = "docker.io/library/alpine:3.20" || exit 1; echo '{digest} 123';;
 *) exit 1;;
esac
"#
            ),
        )
        .unwrap();
        std::fs::set_permissions(&engine, std::fs::Permissions::from_mode(0o700)).unwrap();
        let built = build_approved_project_with_runtime(
            &store,
            &crate::engine::ContainerRuntime::podman(engine),
            None,
            &project.id,
            &BuildProgressHandle::new(),
        )
        .await
        .unwrap();
        let installed = built.installed.as_ref().unwrap();
        assert_eq!(installed.service_images["web"], digest);
        assert_eq!(
            installed.image_sources["web"],
            "docker.io/library/alpine:3.20"
        );
        let reopened = store.load(&built.id).unwrap();
        assert_eq!(reopened.installed, built.installed);
        assert!(!image_update_pending(&store, &reopened).unwrap());
        set("plain", "3.21");
        assert!(image_update_pending(&store, &reopened).unwrap());
        set("secret", "hidden");
        assert!(
            crate::runtime_settings::image_values(&store, &built.id, &built.manifest)
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn list_projects_clears_placeholder_containerfile_when_linked_folder_is_adapted() {
        let temp = tempfile::tempdir().unwrap();
        let data_dir = temp.path().join("app-data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let ctx = AppContext::new(data_dir);
        let store = ctx.store();

        let root = temp.path().join("staker-console");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(
            root.join("pocket.yaml"),
            "apiVersion: pockets.dev/v1alpha1\nkind: Pocket\nmetadata:\n  id: staker-console\n  name: Staker Console\n  version: 0.1.0\n  description: Placeholder test.\nweb:\n  port: 8080\n  healthcheck: /health\nstorage:\n  name: staker-data\n  path: /data\nruntime:\n  image: staker-console:local\n  architectures: [arm64, amd64]\n",
        )
        .unwrap();
        std::fs::write(
            root.join("Containerfile"),
            format!(
                "{}\nFROM node:24-alpine\nUSER node\n",
                crate::pocketize::PLACEHOLDER_CONTAINERFILE_MARKER
            ),
        )
        .unwrap();
        std::fs::write(root.join("server.js"), "console.log('hi');\n").unwrap();

        let project = crate::source::import_project(&store, &root).unwrap();
        crate::development::link(&store, Some(&project.id), &root).unwrap();

        let before = list_projects(&ctx).await.unwrap();
        assert_eq!(before.len(), 1);
        assert!(before[0].placeholder_containerfile);
        assert!(!before[0].ready_to_build);

        // Adapting Containerfile in the linked folder clears the placeholder
        // flag immediately on the next listing, even before syncing or building.
        std::fs::write(
            root.join("Containerfile"),
            "FROM node:24-alpine\nWORKDIR /app\nCOPY . .\nRUN mkdir -p /data && chown node:node /data\nUSER node\nCMD [\"node\", \"server.js\"]\n",
        )
        .unwrap();

        let after = list_projects(&ctx).await.unwrap();
        assert_eq!(after.len(), 1);
        assert!(
            !after[0].placeholder_containerfile,
            "adapted linked Containerfile must clear placeholder_containerfile"
        );
        assert!(after[0].ready_to_build);
        assert!(
            crate::pocketize::is_placeholder_containerfile(&after[0].project.containerfile),
            "stored snapshot stays untouched until sync/build"
        );
    }

    #[tokio::test]
    async fn list_projects_surfaces_capture_blockers_for_installed_linked_pockets() {
        let temp = tempfile::tempdir().unwrap();
        let data_dir = temp.path().join("app-data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let ctx = AppContext::new(data_dir);
        let store = ctx.store();

        let root = temp.path().join("game-pocket");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(
            root.join("pocket.yaml"),
            "apiVersion: pockets.dev/v1alpha1\nkind: Pocket\nmetadata:\n  id: game-pocket\n  name: Game Pocket\n  version: 0.1.0\n  description: Linked capture blocker test.\nweb:\n  port: 8080\n  healthcheck: /health\nstorage:\n  name: game-data\n  path: /data\nruntime:\n  image: game-pocket:local\n  architectures: [arm64, amd64]\n",
        )
        .unwrap();
        std::fs::write(
            root.join("Containerfile"),
            "FROM node:24-alpine\nWORKDIR /app\nCOPY . .\nRUN mkdir -p /data && chown node:node /data\nUSER node\nCMD [\"node\", \"server.js\"]\n",
        )
        .unwrap();
        std::fs::write(root.join("server.js"), "console.log('hi');\n").unwrap();

        let mut project = crate::source::import_project(&store, &root).unwrap();
        let image_id = format!("sha256:{}", "a".repeat(64));
        project.phase = projects::Phase::Installed;
        project.built_image_id = Some(image_id.clone());
        project.installed = Some(projects::InstalledRevision {
            image_id,
            manifest: project.manifest.clone(),
            source_digest: project.source_digest.clone(),
            revision_id: None,
            built_at_seconds: Some(1_700_000_000),
            service_images: Default::default(),
            image_sources: Default::default(),
        });
        store.save(&project).unwrap();
        crate::development::link(&store, Some(&project.id), &root).unwrap();

        let clean = list_projects(&ctx).await.unwrap();
        assert_eq!(clean.len(), 1);
        assert!(clean[0].ready_to_build);
        assert!(clean[0].build_blockers.is_empty());

        // Break the linked folder with a symlink so capture_approved fails.
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("server.js"), root.join("bad-link.js")).unwrap();
        #[cfg(not(unix))]
        std::fs::write(root.join("pocket.yaml"), "metadata: [broken").unwrap();

        let blocked = list_projects(&ctx).await.unwrap();
        assert_eq!(blocked.len(), 1);
        assert!(!blocked[0].ready_to_build);
        assert!(
            !blocked[0].build_blockers.is_empty(),
            "installed linked pocket with capture failure must surface build_blockers"
        );
    }
}
