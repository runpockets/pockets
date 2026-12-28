//! Native lifecycle service for managed projects: status, start, stop,
//! preview marking, and hard deletion, all keyed by project id alone.
//!
//! The [`tauri::command`]s here take exactly one frontend argument —
//! the project `id` — and hold the shared [`crate::Controller`]
//! lifecycle lock for their whole call, so project and bundled-Pocket
//! engine operations never interleave. Everything beyond the id (store
//! root, Podman binary, container name, volume, image, port, and URL)
//! is resolved natively; no path, image, URL, flag, or argument list
//! ever crosses from the webview.
//!
//! [`open_project`] is the only command that touches the browser, and
//! it persists the [`mark_previewed`] marker only after the native open
//! actually succeeded. A successful build installs a project on its own,
//! so there is no separate keep step: preview marking is metadata only,
//! never a gate on installation. No build is ever run here; this module
//! only drives containers that are already built.
//!
//! Every operation resolves state from the authoritative [`Store`] record
//! by id — never from a frontend-supplied name, image, path, or argument
//! list — and pins the [`Target`] to the record's immutable built image
//! id, which overrides any mutable manifest tag. The record's id is the
//! only identity source: `mark_previewed` mutates at most `previewed`,
//! never the id, phase, source digest, or the manifest-derived volume.
//!
//! Unbuilt records never reach the engine: [`status`] reports a stopped
//! view with a build-first message without any Podman call, [`start`] and
//! [`stop`] fail with an actionable build-first error, and [`delete`] skips
//! the engine outright — a draft never created a container or a volume.
//! The single-file record read runs inline; the store's atomic save remains
//! the only record write path, and [`delete`] is the only path that ever
//! removes a record directory.
//!
//! [`delete`] is the one destructive command here, and its order is the
//! entire safety story: the owned container, then the data volume, then local
//! runtime settings, then the record directory. Engine teardown runs before the record goes,
//! so a failed teardown leaves the authoritative record intact and the
//! delete retryable, and because every step treats what is already gone as
//! success, a retry repeats only the work that has not happened yet — even
//! a record directory that outlived a completed teardown is finished by the
//! next attempt. The built image is deliberately never removed: it is
//! content-addressed and may be shared by other pockets built from
//! identical sources, so the leak is accepted instead of guessing at who
//! else depends on the digest (see [`crate::pocket`]).

use std::path::Path;

use crate::engine::{self, ContainerRuntime, EngineKind, PocketRuntimeBinding, RuntimeIdentity};
use crate::health;
use crate::lan::{Endpoint, Owner, Settings as LanSettings};
use crate::local_sites::{self, Site};
use crate::pocket::{self, PocketState, PocketStatus, Target};
use crate::projects::{NetworkMode, Project, Store};
use crate::tailscale;
use crate::{AppContext, PocketView};

async fn resolve_project_runtime(
    project: &Project,
) -> Result<(ContainerRuntime, RuntimeIdentity), String> {
    engine::resolve_runtime_for_binding(&project.effective_runtime_binding()).await
}

fn persist_runtime_binding_if_missing(
    store: &Store,
    id: &str,
    identity: &RuntimeIdentity,
) -> Result<(), String> {
    let mut project = store.load(id)?;
    if project.runtime_binding.is_some() {
        return Ok(());
    }
    project.runtime_binding = Some(PocketRuntimeBinding::from_identity(identity));
    store.save(&project)?;
    Ok(())
}

/// Resolves the managed Pocket's persistent site address when ready, updating
/// `view.status.url` and returning the verified loopback port + stable slug.
fn apply_managed_site(
    view: &mut PocketView,
    store: &Store,
    project: &Project,
) -> Result<(Option<u16>, String), String> {
    if view.ready {
        let address = Site::Managed(project).running_address(store, view.status.url.as_deref())?;
        let port = address.port;
        let slug = address
            .slug()
            .map(str::to_owned)
            .unwrap_or_else(|| local_sites::slug_for_project(store, project));
        view.status.url = Some(address.url());
        Ok((Some(port), slug))
    } else {
        view.status.url = None;
        Ok((None, local_sites::slug_for_project(store, project)))
    }
}

pub async fn project_status(ctx: &AppContext, id: String) -> Result<PocketView, String> {
    let _serializing = ctx.controller.lifecycle_guard().await?;
    let store = ctx.store();
    let project = store.load(&id)?;
    let mut view = if project.built_image_id.is_some() {
        let (rt, _) = resolve_project_runtime(&project).await?;
        let view = status_for_project_with_runtime(&store, &rt, &project).await?;
        // The dashboard offers recovery on a status error. An interrupted
        // restore is settled separately on start before checking inventory.
        if view.status.state == PocketState::Stopped
            && crate::backup_v2::read_tx_journal(&store, &id)?.is_none()
        {
            crate::recovery::volume_counts(&store, &rt, &project, false)
                .await?
                .require_intact()?;
        }
        view
    } else {
        draft_status(&project)
    };
    let (port, slug) = apply_managed_site(&mut view, &store, &project)?;
    view.tailscale = Some(
        tailscale::reconcile_project_share(&store, &ctx.tailscale_portal, &project.id, &slug, port)
            .await?,
    );
    Ok(view)
}

fn lan_endpoint(
    rt: &ContainerRuntime,
    project: &Project,
    view: &PocketView,
    port: Option<u16>,
) -> Result<Endpoint, String> {
    let port = port.ok_or("Start the Pocket and wait until it is ready before sharing.")?;
    let owner = if project.installed_manifest().is_v2() {
        let service = view
            .services
            .iter()
            .find(|s| s.is_entrypoint)
            .ok_or("Missing installed entrypoint.")?;
        Owner::Service {
            project_id: project.id.clone(),
            name: service.name.clone(),
        }
    } else {
        Owner::Single(managed_target(project, require_built(project)?)?)
    };
    Ok(Endpoint {
        runtime: rt.clone(),
        owner,
        port,
    })
}

async fn ready_lan_endpoint(store: &Store, project: &Project) -> Result<Endpoint, String> {
    require_built(project)?;
    let (rt, _) = resolve_project_runtime(project).await?;
    let mut view = status_for_project_with_runtime(store, &rt, project).await?;
    let (port, _) = apply_managed_site(&mut view, store, project)?;
    lan_endpoint(&rt, project, &view, port)
}

pub async fn set_project_lan(
    ctx: &AppContext,
    id: String,
    settings: Option<LanSettings>,
) -> Result<(), String> {
    crate::projects::validate_project_id(&id)?;
    let Some(settings) = settings else {
        // Revocation must work even if the engine or the project is gone.
        ctx.controller.lan.disable(&id).await;
        return Ok(());
    };
    settings.validate()?;
    let _guard = ctx.controller.lifecycle_guard().await?;
    let store = ctx.store();
    let project = store.load(&id)?;
    let endpoint = ready_lan_endpoint(&store, &project).await?;
    ctx.controller.lan.enable(id, settings, endpoint).await
}

/// Reconcile changes made by separate CLI processes or the container engine.
pub async fn refresh_lan_shares(ctx: &AppContext) {
    let lan = &ctx.controller.lan;
    lan.check_networks().await;
    for (id, share) in lan.list().await {
        let Ok(_guard) = ctx.controller.lifecycle.try_read() else {
            return;
        };
        let store = ctx.store();
        let Ok(project) = store.load(&id) else {
            lan.disable(&id).await;
            continue;
        };
        if share.message.is_some() {
            continue;
        }
        if share.active {
            // An already running Pocket can predate the desired_running flag.
            lan.check_owner(&id).await;
        } else if project.desired_running {
            if let Ok(endpoint) = ready_lan_endpoint(&store, &project).await {
                lan.resume(&id, endpoint).await;
            }
        }
    }
}

pub async fn set_project_tailscale(
    ctx: &AppContext,
    id: String,
    enabled: bool,
) -> Result<PocketView, String> {
    let _serializing = ctx.controller.lifecycle_guard().await?;
    let store = ctx.store();
    let project = store.load(&id)?;
    require_built(&project)?;
    let (rt, _) = resolve_project_runtime(&project).await?;
    let mut view = status_for_project_with_runtime(&store, &rt, &project).await?;
    let (port, slug) = apply_managed_site(&mut view, &store, &project)?;
    let share = tailscale::set_enabled(
        &store,
        &ctx.tailscale_portal,
        &project.id,
        &slug,
        enabled,
        port,
    )
    .await?;
    view.tailscale = Some(share);
    Ok(view)
}

/// Rebuilds images the engine has lost, through the same checked path as an
/// update. Call it without holding the lifecycle guard.
async fn rebuild_missing_images(
    ctx: &AppContext,
    store: &Store,
    rt: &ContainerRuntime,
    identity: &RuntimeIdentity,
    project: &Project,
) -> Result<(), String> {
    let engine = rt.kind().display_name();
    if project.has_pending_changes() {
        return Err(format!(
            "This Pocket's built image is missing from {engine} (for example after \
             reinstalling or resetting {engine}). Click Update to rebuild it from your \
             current source.",
        ));
    }
    let Some(_build_guard) = ctx.build_jobs.try_claim() else {
        return Err(
            "This Pocket's image needs to be rebuilt, and another Pocket is building right now. \
             Wait for that build to finish and click Open again."
                .to_owned(),
        );
    };
    let progress = ctx.build_jobs.begin(&project.id);
    let values = crate::runtime_settings::launch_values(
        store,
        &project.id,
        crate::runtime_settings::Environment::Installed,
    )
    .await?;
    let staging_dir = ctx.staging_dir()?;
    let rebuilt = async {
        let candidate = crate::creation::build_candidate_image_with_runtime(
            store,
            rt,
            Some(PocketRuntimeBinding::from_identity(identity)),
            &project.id,
            &progress,
        )
        .await?;
        let _rebuild_lock = ctx.controller.lifecycle_guard().await?;
        crate::project_updates::apply_candidate_with_progress(
            store,
            rt,
            candidate,
            &values,
            &staging_dir,
            Some(&progress),
            crate::data_snapshots::SnapshotPolicy::BestEffort,
        )
        .await
    };
    // Boxed so that starting a Pocket keeps a small future.
    if let Err(err) = Box::pin(rebuilt).await {
        progress.fail(&err);
        return Err(format!(
            "This Pocket's built image was missing from {engine} and could not be rebuilt automatically: {err}"
        ));
    }
    Ok(())
}

pub async fn start_project(ctx: &AppContext, id: String) -> Result<PocketView, String> {
    start_requested(ctx, id, false).await
}

async fn start_requested(
    ctx: &AppContext,
    id: String,
    automatic: bool,
) -> Result<PocketView, String> {
    let store = ctx.store();
    crate::recovery::keep_pockets_on_this_host(ctx, Some(&id)).await?;
    let initial_project = store.load(&id)?;
    let (rt, identity) = resolve_project_runtime(&initial_project).await?;
    if rt.kind() == EngineKind::Podman {
        let _ = crate::runtime::ensure_engine_cpu_cores(rt.binary()).await;
    }
    // A restore, engine move or stop can finish during a slow probe,
    // rebuild or settings lookup. Check again at each lock acquisition.
    let requested = || -> Result<Project, String> {
        let project = store.load(&id)?;
        project
            .effective_runtime_binding()
            .verify_against(&identity)?;
        if automatic && !project.desired_running {
            return Err("The Pocket is now set to stay stopped.".into());
        }
        Ok(project)
    };
    let mut serializing = ctx.controller.lifecycle_guard().await?;
    let project = requested()?;
    let image_id = require_built(&project)?;
    let staging_dir = ctx.staging_dir()?;
    crate::backup_v2::recover_if_needed(&store, &project, &staging_dir).await?;
    crate::recovery::volume_counts(&store, &rt, &project, true)
        .await?
        .require_intact()?;
    let view = if project.installed_manifest().is_v2() {
        drop(serializing);
        // A changed image selection needs an explicit update instead.
        if crate::recovery::images_missing(&rt, &project).await
            && !crate::creation::image_update_pending(&store, &project)?
        {
            rebuild_missing_images(ctx, &store, &rt, &identity, &project).await?;
        }
        let values = crate::runtime_settings::launch_values(
            &store,
            &id,
            crate::runtime_settings::Environment::Installed,
        )
        .await?;
        serializing = ctx.controller.lifecycle_guard().await?;
        if crate::creation::image_update_pending(&store, &requested()?)? {
            return Err("The selected container image changed. Choose Update to build and verify it before starting.".into());
        }
        start_v2_with_runtime(&store, &rt, &id, &values, &staging_dir).await?
    } else {
        let target = managed_target(&project, image_id)?;
        let current = pocket::inspect_target_with_runtime(&rt, &target).await?;
        if current.state == PocketState::Running {
            finish_start_with_runtime(&rt, &project, &target, current).await?
        } else {
            let image_exists = rt.image_exists(image_id).await.unwrap_or(false);
            if !image_exists {
                drop(serializing);
                rebuild_missing_images(ctx, &store, &rt, &identity, &project).await?;
            } else {
                // Keychain / vault reads happen outside the lifecycle lock.
                drop(serializing);
            }
            let values = crate::runtime_settings::launch_values(
                &store,
                &id,
                crate::runtime_settings::Environment::Installed,
            )
            .await?;
            serializing = ctx.controller.lifecycle_guard().await?;
            requested()?;
            start_with_runtime(&store, &rt, &id, &values, &staging_dir).await?
        }
    };
    let _ = persist_runtime_binding_if_missing(&store, &id, &identity);
    let project = store.load(&id)?;
    crate::recovery::record_volumes(&store, &project, &[])?;
    if let Err(err) = set_desired_running(&store, &id, true) {
        eprintln!("pockets: could not persist running state for {id}: {err}");
    }
    let mut view = view;
    let (port, slug) = apply_managed_site(&mut view, &store, &project)?;
    if let Ok(endpoint) = lan_endpoint(&rt, &project, &view, port) {
        ctx.controller.lan.resume(&id, endpoint).await;
    }
    view.tailscale = Some(match port {
        Some(port) => {
            tailscale::restore_on_start(&store, &ctx.tailscale_portal, &project.id, &slug, port)
                .await
        }
        None => {
            tailscale::reconcile_project_share(
                &store,
                &ctx.tailscale_portal,
                &project.id,
                &slug,
                None,
            )
            .await?
        }
    });
    drop(serializing);
    Ok(view)
}

pub async fn stop_project(ctx: &AppContext, id: String) -> Result<PocketView, String> {
    let _serializing = ctx.controller.lifecycle_guard().await?;
    let store = ctx.store();
    let project = store.load(&id)?;
    let (rt, _) = resolve_project_runtime(&project).await?;
    ctx.controller.lan.pause(&id).await;
    let mut view = stop_with_runtime(&store, &rt, &id).await?;
    if let Err(err) = set_desired_running(&store, &id, false) {
        eprintln!("pockets: could not persist stopped state for {id}: {err}");
    }
    view.tailscale = Some(tailscale::pause_on_stop(&store, &ctx.tailscale_portal, &id).await);
    Ok(view)
}

/// Reads recent combined stdout/stderr logs from a built project's installed container(s).
pub async fn project_logs(
    ctx: &AppContext,
    id: String,
    tail: Option<u32>,
) -> Result<String, String> {
    project_service_logs(ctx, id, None, tail).await
}

/// Reads recent logs for one specific service (or combined across all services when `service` is `None`).
pub async fn project_service_logs(
    ctx: &AppContext,
    id: String,
    service: Option<String>,
    tail: Option<u32>,
) -> Result<String, String> {
    let store = ctx.store();
    let project = store.load(&id)?;
    let image_id = require_built(&project)?;
    let (rt, _) = resolve_project_runtime(&project).await?;
    let effective_tail = tail.unwrap_or(pocket::DEFAULT_LOG_TAIL);
    if project.installed_manifest().is_v2() {
        let plan = compile_installed_plan(
            &store,
            &project,
            &Default::default(),
            crate::compose::CompileMode::StaticValidation,
        )?;
        return crate::orchestrator::logs_plan(&rt, &id, &plan, service.as_deref(), effective_tail)
            .await;
    }
    let target = managed_target(&project, image_id)?;
    pocket::logs_target_with_runtime(&rt, &target, effective_tail).await
}

/// Updates the outbound network policy (`standard` or `offline`) for a project.
/// Restart the installed Pocket for a change to take effect on a running container.
pub async fn set_project_network_mode(
    ctx: &AppContext,
    id: String,
    mode: NetworkMode,
) -> Result<Project, String> {
    let _serializing = ctx.controller.lifecycle_guard().await?;
    let store = ctx.store();
    let mut project = store.load(&id)?;
    if mode == NetworkMode::Offline
        && project.effective_runtime_binding().engine == EngineKind::Docker
    {
        return Err(
            "Offline network isolation is not yet verified safe on Docker. Keep this Docker \
             Pocket on Standard mode, or run offline-only Pockets on Podman."
                .to_owned(),
        );
    }
    let previous = project.network_mode;
    project.network_mode = mode;
    store.save(&project)?;

    if previous == NetworkMode::Offline && mode == NetworkMode::Standard {
        if let Some(image_id) = project.built_image_id.as_deref() {
            if let Ok((rt, _)) = resolve_project_runtime(&project).await {
                if let Ok(target) = managed_target(&project, image_id) {
                    let is_running = pocket::inspect_target_with_runtime(&rt, &target)
                        .await
                        .is_ok_and(|s| s.state == PocketState::Running);
                    if !is_running {
                        let _ = pocket::remove_offline_network_with_runtime(&rt, &target).await;
                    }
                }
            }
        }
    }
    Ok(project)
}

const MIN_POCKET_MEMORY_BYTES: u64 = 16 * 1024 * 1024;
const MAX_POCKET_MEMORY_BYTES: u64 = 64 * 1024 * 1024 * 1024;

/// Updates the owner-configured container memory ceiling override for an
/// installed Pocket (`None` restores the manifest / Compose default).
///
/// When `service` is `Some(name)`, updates only that named service's override
/// in `project.service_memory_limits`; when `service` is `None`, updates the
/// project-wide `project.memory_limit_bytes` override.
pub async fn set_project_memory_limit(
    ctx: &AppContext,
    id: String,
    memory_bytes: Option<u64>,
    service: Option<String>,
) -> Result<Project, String> {
    if let Some(bytes) = memory_bytes {
        if !(MIN_POCKET_MEMORY_BYTES..=MAX_POCKET_MEMORY_BYTES).contains(&bytes) {
            return Err(
                "Memory limit must be between 16 MiB and 64 GiB (or cleared to use the Pocket default)."
                    .to_owned(),
            );
        }
    }
    let normalized_service = match service {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || trimmed.len() > 64
                || !trimmed
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
            {
                return Err(format!("Invalid service name {raw:?}."));
            }
            Some(trimmed.to_owned())
        }
        None => None,
    };
    let _serializing = ctx.controller.lifecycle_guard().await?;
    let store = ctx.store();
    let mut project = store.load(&id)?;
    match normalized_service {
        Some(svc_name) => {
            if let Some(bytes) = memory_bytes {
                project.service_memory_limits.insert(svc_name, bytes);
            } else {
                project.service_memory_limits.remove(&svc_name);
            }
        }
        None => {
            project.memory_limit_bytes = memory_bytes;
        }
    }
    store.save(&project)?;
    Ok(project)
}

/// Applies project-wide and per-service memory ceiling overrides onto a compiled
/// `v1alpha2` [`crate::app_plan::AppPlan`]. Per-service overrides take precedence
/// over `project.memory_limit_bytes`.
pub(crate) fn apply_memory_overrides(project: &Project, plan: &mut crate::app_plan::AppPlan) {
    for (svc_name, svc) in plan.services.iter_mut() {
        if let Some(&override_bytes) = project.service_memory_limits.get(svc_name) {
            svc.resources.memory_bytes = override_bytes;
        } else if let Some(override_bytes) = project.memory_limit_bytes {
            svc.resources.memory_bytes = override_bytes;
        }
    }
}

const DEFAULT_V1_MEMORY_BYTES: u64 = 512 * 1024 * 1024;
const ENGINE_MEMORY_WARN_RATIO: f64 = 0.85;

/// Computes `(total_memory_bytes, service_count)` for `project` using the
/// installed snapshot (or working source for drafts) and any per-Pocket or
/// per-service memory overrides.
pub(crate) fn planned_memory_budget(store: &Store, project: &Project) -> (u64, u32) {
    if project.installed_manifest().is_v2() {
        let compiled = installed_snapshot_dir(store, project).ok().and_then(|dir| {
            crate::compose::compile_app_plan(
                project.installed_manifest(),
                &dir,
                &Default::default(),
                crate::compose::CompileMode::StaticValidation,
            )
            .ok()
        });
        if let Some(mut plan) = compiled {
            apply_memory_overrides(project, &mut plan);
            let count = u32::try_from(plan.services.len()).unwrap_or(1).max(1);
            return (plan.total_memory_bytes(), count);
        }
        let per_service = project
            .memory_limit_bytes
            .unwrap_or(crate::app_plan::DEFAULT_SERVICE_MEMORY_BYTES);
        (per_service, 1)
    } else {
        (
            project
                .memory_limit_bytes
                .unwrap_or(DEFAULT_V1_MEMORY_BYTES),
            1,
        )
    }
}

/// Aggregate memory footprint of other already-running Pockets on the same
/// container engine.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OtherRunningMemory {
    pub count: usize,
    pub usage_bytes: u64,
    pub limit_bytes: u64,
}

/// Returns a warning if `project`'s configured memory budget — alone or combined
/// with other running Pockets on the same engine — exceeds or leaves little
/// headroom within the target container engine's available RAM.
pub(crate) fn project_memory_budget_warning(
    store: &Store,
    project: &Project,
    engine_kind: EngineKind,
    caps: &engine::RuntimeCapabilities,
    other_running: OtherRunningMemory,
) -> Option<String> {
    let avail = caps.memory_bytes.filter(|&b| b > 0)?;
    let (needed, service_count) = planned_memory_budget(store, project);
    let threshold = (avail as f64 * ENGINE_MEMORY_WARN_RATIO) as u64;
    let combined_usage = needed.saturating_add(other_running.usage_bytes);
    let combined_limits = needed.saturating_add(other_running.limit_bytes);

    let alone_warns = needed > threshold;
    let usage_warns = other_running.usage_bytes > 0 && combined_usage > threshold;
    let limits_overcommit = other_running.limit_bytes > 0 && combined_limits > avail;

    if !alone_warns && !usage_warns && !limits_overcommit {
        return None;
    }

    let gib = 1024.0 * 1024.0 * 1024.0;
    let needed_gib = needed as f64 / gib;
    let avail_gib = avail as f64 / gib;
    let scope = if service_count > 1 {
        format!("across {service_count} services")
    } else {
        "for its container".to_owned()
    };
    let engine_label = engine_kind.display_name();
    let other_noun = if other_running.count == 1 {
        "1 other running Pocket".to_owned()
    } else {
        format!("{} other running Pockets", other_running.count)
    };

    let body = if needed > avail {
        let mut msg = format!(
            "Pocket '{}' budgets {needed_gib:.1} GiB RAM {scope}, which exceeds the {avail_gib:.1} GiB available to {engine_label}",
            project.manifest.metadata.name
        );
        if other_running.count > 0 && other_running.limit_bytes > 0 {
            let total_lim_gib = combined_limits as f64 / gib;
            msg.push_str(&format!(
                " ({total_lim_gib:.1} GiB combined with {other_noun})"
            ));
        }
        msg
    } else if limits_overcommit {
        let other_lim_gib = other_running.limit_bytes as f64 / gib;
        let total_lim_gib = combined_limits as f64 / gib;
        let usage_note = if other_running.usage_bytes > 0 {
            let other_use_gib = other_running.usage_bytes as f64 / gib;
            format!(", {other_use_gib:.1} GiB currently used")
        } else {
            String::new()
        };
        format!(
            "Pocket '{}' budgets {needed_gib:.1} GiB RAM {scope}. Together with {other_noun} on {engine_label} ({other_lim_gib:.1} GiB configured{usage_note}), combined limits reach {total_lim_gib:.1} GiB and exceed the {avail_gib:.1} GiB available to {engine_label}",
            project.manifest.metadata.name
        )
    } else if usage_warns {
        let other_use_gib = other_running.usage_bytes as f64 / gib;
        format!(
            "Pocket '{}' budgets {needed_gib:.1} GiB RAM {scope}, while {other_noun} on {engine_label} currently use {other_use_gib:.1} GiB of {avail_gib:.1} GiB available RAM",
            project.manifest.metadata.name
        )
    } else {
        format!(
            "Pocket '{}' budgets {needed_gib:.1} GiB RAM {scope}, which leaves little headroom in {engine_label}'s {avail_gib:.1} GiB available RAM",
            project.manifest.metadata.name
        )
    };

    let advice = if engine_kind == EngineKind::Podman && caps.vm_isolated {
        " Increase Podman VM memory in Pockets (Container runtime) or with `podman machine set --memory <MiB>` to avoid OOM crashes."
    } else if engine_kind == EngineKind::Docker && caps.vm_isolated {
        " Increase Docker's memory limit in Docker Desktop settings or lower this Pocket's memory limit to avoid OOM crashes."
    } else {
        " Lower this Pocket's memory limit or stop other running Pockets if you see out-of-memory crashes."
    };
    Some(format!("{body}.{advice}"))
}

/// Checks whether starting `id` would exceed or crowd its target container
/// engine's available RAM (including other running Pockets on that engine),
/// returning an advisory warning when so.
pub async fn check_project_memory_budget(ctx: &AppContext, id: &str) -> Option<String> {
    let store = ctx.store();
    let project = store.load(id).ok()?;
    let engine_kind = project.effective_runtime_binding().engine;
    let overview = engine::detect_overview(ctx.data_dir()).await;
    let det = overview
        .engines
        .iter()
        .find(|e| e.engine == engine_kind && e.state == crate::runtime::RuntimeState::Ready)?;

    let mut other_running = OtherRunningMemory::default();
    if let Ok(snapshot) = crate::resource_monitor::resource_snapshot(ctx).await {
        for pocket in snapshot.pockets {
            if pocket.id == project.id {
                continue;
            }
            if pocket.state != crate::resource_monitor::MonitorState::Running {
                continue;
            }
            if pocket.engine.is_some_and(|e| e != engine_kind) {
                continue;
            }
            other_running.count += 1;
            other_running.usage_bytes = other_running
                .usage_bytes
                .saturating_add(pocket.memory_bytes.unwrap_or(0));
            let limit = pocket.memory_limit_bytes.or_else(|| {
                store
                    .load(&pocket.id)
                    .ok()
                    .map(|p| planned_memory_budget(&store, &p).0)
            });
            if let Some(limit_bytes) = limit {
                other_running.limit_bytes = other_running.limit_bytes.saturating_add(limit_bytes);
            }
        }
    }

    project_memory_budget_warning(
        &store,
        &project,
        engine_kind,
        &det.capabilities,
        other_running,
    )
}

/// Best-effort startup recovery: starts installed Pockets that were left
/// running before a daemon, VM, or host restart across all ready engines.
pub async fn reconcile_desired_running(ctx: &AppContext) {
    let engines = engine::detect_all_engines().await;
    let ready_engines: Vec<EngineKind> = engines
        .iter()
        .filter(|e| e.state == crate::runtime::RuntimeState::Ready)
        .map(|e| e.engine)
        .collect();
    if ready_engines.is_empty() {
        return;
    }
    let store = ctx.store();
    let candidates: Vec<String> = match store.list() {
        Ok(projects) => projects
            .into_iter()
            .filter(|project| {
                project.desired_running
                    && project.built_image_id.is_some()
                    && ready_engines.contains(&project.effective_runtime_binding().engine)
            })
            .map(|project| project.id)
            .collect(),
        Err(err) => {
            eprintln!("pockets: could not inspect projects for startup recovery: {err}");
            return;
        }
    };
    for id in candidates {
        if let Err(err) = start_requested(ctx, id.clone(), true).await {
            eprintln!("pockets: could not auto-start Pocket {id} on startup: {err}");
        }
    }
}

pub async fn open_project(
    ctx: &AppContext,
    id: String,
    open_host_browser: bool,
    prefer_remote: bool,
) -> Result<String, String> {
    let _serializing = ctx.controller.lifecycle_guard().await?;
    let store = ctx.store();
    let project = store.load(&id)?;
    let (rt, _) = resolve_project_runtime(&project).await?;
    let view = status_for_project_with_runtime(&store, &rt, &project).await?;
    if !view.ready {
        return Err(
            "The Pocket is not reachable yet. Start it and wait until it reports ready.".to_owned(),
        );
    }
    let address = Site::Managed(&project).running_address(&store, view.status.url.as_deref())?;
    let url = if prefer_remote {
        let slug = address
            .slug()
            .map(str::to_owned)
            .unwrap_or_else(|| crate::local_sites::slug_for_project(&store, &project));
        let share = tailscale::reconcile_project_share(
            &store,
            &ctx.tailscale_portal,
            &project.id,
            &slug,
            Some(address.port),
        )
        .await?;
        if share.active {
            share.url.unwrap_or_else(|| address.url())
        } else {
            let enabled = tailscale::set_enabled(
                &store,
                &ctx.tailscale_portal,
                &project.id,
                &slug,
                true,
                Some(address.port),
            )
            .await
            .map_err(|err| {
                format!(
                    "Could not open this Pocket remotely over Tailscale ({err}). \
                     On the host it is running at {} (forward port {} over SSH if not using Tailscale).",
                    address.url(),
                    address.port
                )
            })?;
            enabled.url.ok_or_else(|| {
                enabled.message.unwrap_or_else(|| {
                    format!(
                        "Tailscale route for this Pocket is not active yet. Forward port {} over SSH or enable Tailscale.",
                        address.port
                    )
                })
            })?
        }
    } else {
        address.url()
    };
    if open_host_browser {
        crate::open_in_browser(&url).await?;
    }
    mark_previewed(&store, &id)?;
    Ok(url)
}

pub async fn delete_project(ctx: &AppContext, id: String) -> Result<(), String> {
    let _settings = ctx.runtime_settings.0.lock().await;
    let _serializing = ctx.controller.lifecycle_guard().await?;
    let Some(_build_guard) = ctx.build_jobs.try_claim() else {
        return Err(
            "Cannot delete a Pocket while a build or update is in progress. Wait for it to finish and try again."
                .to_owned(),
        );
    };
    let store = ctx.store();
    crate::backup_v2::require_recovered(&store, &id)?;
    crate::project_preview::stop_owned(ctx, &id).await?;
    let loaded = store.load(&id)?;
    let checkout = crate::github_install::ManagedCheckout::for_deletion(ctx, &id);
    let has_nas_grants = {
        let grant_store =
            crate::storage_grants::StorageGrantStore::new(ctx.data_dir().to_path_buf());
        [
            crate::runtime_settings::Environment::Installed,
            crate::runtime_settings::Environment::Preview,
        ]
        .into_iter()
        .any(|env| {
            grant_store.load(&id, env).ok().is_some_and(|grants| {
                grants
                    .iter()
                    .any(|g| g.kind == crate::storage_grants::GrantKind::NetworkShare)
            })
        })
    };
    let binding = loaded.effective_runtime_binding();
    let rt = if binding.is_awaiting_recovery() {
        // Only a failed recovery can have left anything of it on the engine.
        Some(engine::resolve_runtime(binding.engine).await?.0)
    } else if loaded.built_image_id.is_some() {
        Some(resolve_project_runtime(&loaded).await?.0)
    } else if has_nas_grants {
        resolve_project_runtime(&loaded)
            .await
            .ok()
            .map(|(rt, _)| rt)
    } else {
        None
    };
    let cleanup_store = store.clone();
    let rt_for_secrets = rt.clone();
    ctx.controller.lan.disable(&id).await;
    delete_with_runtime(&store, rt.as_ref(), &id, async {
        if let Some(rt) = &rt_for_secrets {
            if rt.kind() == EngineKind::Podman {
                let scope = crate::runtime_env::Scope::new(
                    &id,
                    crate::runtime_settings::Environment::Installed,
                )?;
                crate::runtime_env::clear(rt.binary(), &scope).await?;
            }
            let grant_store =
                crate::storage_grants::StorageGrantStore::new(ctx.data_dir().to_path_buf());
            for env in [
                crate::runtime_settings::Environment::Installed,
                crate::runtime_settings::Environment::Preview,
            ] {
                if let Ok(grants) = grant_store.load(&id, env) {
                    for grant in grants {
                        if grant.kind == crate::storage_grants::GrantKind::NetworkShare {
                            crate::nas_mount::unmount_network_share(rt, &grant.host_path).await;
                        }
                    }
                }
            }
        }
        tailscale::cleanup_on_delete(&cleanup_store, &ctx.tailscale_portal, &id).await;
        let snap_store = cleanup_store.clone();
        let snap_id = id.clone();
        let grants_data_dir = ctx.data_dir().to_path_buf();
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            crate::data_snapshots::remove_all(&snap_store, &snap_id)?;
            crate::storage_grants::StorageGrantStore::new(grants_data_dir).forget_project(&snap_id)
        })
        .await
        .map_err(|_| "Removing stored data snapshots was interrupted.".to_owned())??;
        crate::runtime_settings::forget_project(&cleanup_store, id.clone()).await
    })
    .await?;

    if let Some(checkout) = checkout {
        let _ = tokio::task::spawn_blocking(move || checkout.cleanup(&store)).await;
    }

    Ok(())
}

/// Failure mode for a cancellable backup export.
#[derive(Debug, PartialEq, Eq)]
pub enum BackupExportError {
    Cancelled,
    Failed(String),
}

/// A finished backup export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupExport {
    /// Suggested human-readable archive filename.
    pub file_name: String,
    /// Set when the archive is good but the Pocket that was stopped to take it
    /// could not be started again.
    pub restart_warning: Option<String>,
    /// What the archive leaves out because it does not exist yet. Nothing
    /// went wrong.
    pub note: Option<String>,
}

/// Cancels any active backup export for `id` and waits for its cleanup
/// (stopping helper processes, removing staging files, and restarting a
/// quiesced Pocket) to finish. Returns `true` if an export was active.
pub async fn cancel_project_data_export(ctx: &AppContext, id: String) -> bool {
    ctx.backup_exports.cancel(&id).await
}

/// Exports one built project's Pockets-owned data volume(s) to `destination`
/// and returns the suggested human-readable archive filename.
///
/// A running Pocket is stopped for the copy and restarted afterwards. If its
/// state or saved settings cannot be read, the export fails before stopping it.
/// `v1alpha2` multi-volume Pockets export a portable v2 `.pockets-backup.tar`
/// bundle honoring `backupPolicy`.
pub async fn export_project_data_to_path(
    ctx: &AppContext,
    id: String,
    destination: &Path,
) -> Result<BackupExport, String> {
    export_project_data_to_path_cancellable(ctx, id, destination, crate::CancelToken::new())
        .await
        .map_err(|err| match err {
            BackupExportError::Cancelled => crate::runtime::BACKUP_EXPORT_CANCELLED.to_owned(),
            BackupExportError::Failed(msg) => msg,
        })
}

/// What a backup file holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupContents {
    /// Saved data only, to restore into the same installed Pocket.
    Data,
    /// The whole Pocket, secrets included, to recover it anywhere.
    WholePocket,
}

/// Like [`export_project_data_to_path`], stopping promptly when `cancel` is
/// triggered while still cleaning up temp files and restarting a Pocket that
/// was stopped for the copy.
pub async fn export_project_data_to_path_cancellable(
    ctx: &AppContext,
    id: String,
    destination: &Path,
    cancel: crate::CancelToken,
) -> Result<BackupExport, BackupExportError> {
    export_backup_to_path_cancellable(ctx, id, BackupContents::Data, destination, cancel).await
}

/// Writes a backup of `contents` to `destination`, stopping promptly when
/// `cancel` is triggered.
pub async fn export_backup_to_path_cancellable(
    ctx: &AppContext,
    id: String,
    contents: BackupContents,
    destination: &Path,
    cancel: crate::CancelToken,
) -> Result<BackupExport, BackupExportError> {
    // Settings must not change between being saved and the data being copied.
    let _settings = match contents {
        BackupContents::Data => None,
        BackupContents::WholePocket => Some(tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(BackupExportError::Cancelled),
            guard = ctx.runtime_settings.0.lock() => guard,
        }),
    };
    let _serializing = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(BackupExportError::Cancelled),
        guard = ctx.controller.lifecycle_guard() => guard.map_err(BackupExportError::Failed)?,
    };
    if cancel.is_cancelled() {
        return Err(BackupExportError::Cancelled);
    }

    let store = ctx.store();
    crate::backup_v2::require_recovered(&store, &id).map_err(BackupExportError::Failed)?;
    let project = store.load(&id).map_err(BackupExportError::Failed)?;
    let _ = require_built(&project).map_err(BackupExportError::Failed)?;
    let (rt, _) = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(BackupExportError::Cancelled),
        res = resolve_project_runtime(&project) => res.map_err(BackupExportError::Failed)?,
    };
    if cancel.is_cancelled() {
        return Err(BackupExportError::Cancelled);
    }
    let staging_dir = ctx.staging_dir().map_err(BackupExportError::Failed)?;
    let lan = &ctx.controller.lan;
    match contents {
        BackupContents::Data => {
            export_data_with_runtime(
                &store,
                &rt,
                &project,
                contents,
                destination,
                &staging_dir,
                lan,
                &cancel,
            )
            .await
        }
        BackupContents::WholePocket => {
            crate::whole_pocket::create_with_runtime(
                &store,
                &rt,
                &project,
                destination,
                &staging_dir,
                lan,
                &cancel,
            )
            .await
        }
    }
}

/// Engine-facing half of [`export_project_data_to_path_cancellable`]. The
/// caller holds the lifecycle lock, and says what the data is exported for.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn export_data_with_runtime(
    store: &Store,
    rt: &ContainerRuntime,
    project: &Project,
    contents: BackupContents,
    destination: &Path,
    staging_dir: &Path,
    lan: &crate::lan::LanShares,
    cancel: &crate::CancelToken,
) -> Result<BackupExport, BackupExportError> {
    let id = project.id.as_str();
    let default_name = backup_file_name(&project.manifest.metadata.name, "data-backup");

    if project.installed_manifest().is_v2() {
        let plan = compile_installed_plan(
            store,
            project,
            &Default::default(),
            crate::compose::CompileMode::StaticValidation,
        )
        .map_err(BackupExportError::Failed)?;
        // Everything needed to resume is resolved before anything is stopped.
        let was_running = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(BackupExportError::Cancelled),
            inspected = crate::orchestrator::inspect_plan(rt, id, &plan) => inspected
                .map(|s| s.status.state != PocketState::Stopped)
                .map_err(BackupExportError::Failed)?,
        };
        let resume_values = if was_running {
            Some(resume_values(store, id).await?)
        } else {
            None
        };
        if cancel.is_cancelled() {
            return Err(BackupExportError::Cancelled);
        }
        let limit = measure_backup(store, rt, project, contents, staging_dir, cancel).await?;
        let mut stopped_for_export = false;
        lan.pause(id).await;
        let export_res = crate::backup_v2::export_plan_backup_with_limit_cancellable(
            rt,
            id,
            &plan,
            destination,
            staging_dir,
            crate::backup_v2::BackupScope::ManualFull,
            None,
            Some(limit),
            Some(cancel),
            Some(&mut stopped_for_export),
        )
        .await
        .map_err(|err| crate::data_snapshots::explain_backup_size(err, limit));
        let restart_warning = match resume_values {
            Some(values) if stopped_for_export => restart_warning(
                id,
                start_v2_with_runtime(store, rt, id, &values, staging_dir).await,
            ),
            _ => None,
        };
        if cancel.is_cancelled()
            || matches!(
                export_res.as_ref(),
                Err(msg) if msg == crate::runtime::BACKUP_EXPORT_CANCELLED
            )
        {
            let _ = std::fs::remove_file(destination);
            return Err(BackupExportError::Cancelled);
        }
        let manifest = export_res.map_err(|err| export_failure(err, restart_warning.as_deref()))?;
        let coverage = crate::backup_v2::backup_coverage(&plan);
        let incomplete =
            manifest.volumes.len() < coverage.auto_volumes.len() + coverage.manual_volumes.len();
        let v2_name = default_name
            .strip_suffix("-data-backup.tar")
            .map(|base| format!("{base}.pockets-backup.tar"))
            .unwrap_or(default_name);
        return Ok(BackupExport {
            file_name: v2_name,
            restart_warning,
            note: incomplete.then(|| "Some managed volumes were missing during export.".to_owned()),
        });
    }

    let target = managed_target(
        project,
        require_built(project).map_err(BackupExportError::Failed)?,
    )
    .map_err(BackupExportError::Failed)?;
    let has_volume = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(BackupExportError::Cancelled),
        res = pocket::has_owned_volume_with_runtime(rt, &target) => {
            res.map_err(BackupExportError::Failed)?
        }
    };
    if !has_volume {
        return Err(BackupExportError::Failed(
            "This Pocket has no saved data volume yet. Start it at least once before exporting a backup."
                .to_owned(),
        ));
    }
    // Copying a volume under a live writer can tear its database files, so the
    // Pocket stops for the copy. Resolve what resuming needs before stopping.
    let was_active = pocket::is_active_with_runtime(rt, &target)
        .await
        .map_err(BackupExportError::Failed)?;
    let resume_values = if was_active {
        Some(resume_values(store, id).await?)
    } else {
        None
    };
    if cancel.is_cancelled() {
        return Err(BackupExportError::Cancelled);
    }
    let limit = measure_backup(store, rt, project, contents, staging_dir, cancel).await?;
    if was_active {
        lan.pause(id).await;
    }
    let res = async {
        if was_active {
            pocket::stop_target_with_runtime(rt, &target).await?;
            if pocket::is_active_with_runtime(rt, &target).await? {
                return Err(
                    "The Pocket did not stop, so its data could not be backed up safely."
                        .to_owned(),
                );
            }
        }
        pocket::export_volume_with_limit_cancellable(
            rt,
            &target,
            destination,
            Some(limit),
            Some(cancel),
        )
        .await
        .map_err(|err| crate::data_snapshots::explain_backup_size(err, limit))
    }
    .await;
    let restart_warning = match resume_values {
        Some(values) => restart_warning(
            id,
            start_with_runtime(store, rt, id, &values, staging_dir).await,
        ),
        None => None,
    };
    if cancel.is_cancelled()
        || matches!(
            res.as_ref(),
            Err(msg) if msg == crate::runtime::BACKUP_EXPORT_CANCELLED
        )
    {
        let _ = std::fs::remove_file(destination);
        return Err(BackupExportError::Cancelled);
    }
    res.map_err(|err| export_failure(err, restart_warning.as_deref()))?;
    Ok(BackupExport {
        file_name: default_name,
        restart_warning,
        note: None,
    })
}

/// Refuses a backup that is too large or has no room, before anything stops.
/// Returns the most its data may take.
async fn measure_backup(
    store: &Store,
    rt: &ContainerRuntime,
    project: &Project,
    contents: BackupContents,
    staging_dir: &Path,
    cancel: &crate::CancelToken,
) -> Result<u64, BackupExportError> {
    let bytes = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(BackupExportError::Cancelled),
        bytes = crate::recovery::data_bytes(store, rt, project) => bytes,
    };
    // Packing holds the copied data and the finished file at the same time.
    let packed = contents == BackupContents::WholePocket || project.installed_manifest().is_v2();
    let free = crate::data_snapshots::free_bytes(staging_dir);
    crate::data_snapshots::backup_limit(bytes, free, if packed { 2 } else { 1 })
        .map_err(BackupExportError::Failed)
}

/// Loads the launch values an export needs to resume a running Pocket. An
/// unreadable record refuses the export while the Pocket is still running;
/// starting without its saved settings would be worse than no backup.
async fn resume_values(
    store: &Store,
    id: &str,
) -> Result<crate::runtime_env::Values, BackupExportError> {
    crate::runtime_settings::launch_values(
        store,
        id,
        crate::runtime_settings::Environment::Installed,
    )
    .await
    .map_err(|err| {
        BackupExportError::Failed(format!(
            "The backup was not started and the Pocket was left running, because its saved settings could not be loaded to restart it afterwards. {err}"
        ))
    })
}

/// Describes a Pocket that could not be started again after an export.
fn restart_warning(id: &str, restarted: Result<PocketView, String>) -> Option<String> {
    let err = restarted.err()?;
    // Engine errors can contain arbitrary application logs, including
    // credentials. Only fixed text may reach stderr, history or HTTP headers.
    let hint = if err.to_ascii_lowercase().contains("port already in use") {
        "Check for a port already in use."
    } else {
        "Check the Pocket’s logs and start it again."
    };
    let warning = format!("The Pocket could not be restarted after the backup. {hint}");
    eprintln!("pockets: {id}: {warning}");
    Some(warning)
}

pub(crate) fn export_failure(err: String, restart_warning: Option<&str>) -> BackupExportError {
    BackupExportError::Failed(match restart_warning {
        Some(warning) => format!("{err} {warning}"),
        None => err,
    })
}

/// Returns honest backup coverage metadata (auto, manual, excluded, external
/// volumes + DB migration advisory) for a Pocket.
pub async fn project_backup_coverage(
    ctx: &AppContext,
    id: String,
) -> Result<crate::backup_v2::BackupCoverageReport, String> {
    let store = ctx.store();
    let project = store.load(&id)?;
    let plan = compile_installed_plan(
        &store,
        &project,
        &Default::default(),
        crate::compose::CompileMode::StaticValidation,
    )?;
    Ok(crate::backup_v2::backup_coverage(&plan))
}

/// Result of restoring a Pocket's data volume from a backup archive.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreDataResult {
    pub file_name: String,
    pub status: PocketView,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped_volumes: Vec<String>,
    /// Volumes a recovered Pocket has no data for, which start out empty.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing_volumes: Vec<String>,
    /// The replaced data was kept, so this restore can be undone.
    pub undo_saved: bool,
}

/// What restoring one stored snapshot would do. Nothing is changed to find out.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestorePreview {
    pub snapshot: crate::data_snapshots::DataSnapshot,
    pub installed_version: String,
    /// Volumes whose current data is replaced. Empty for a Pocket whose single
    /// data folder is replaced as a whole.
    pub replaced: Vec<String>,
    /// Volumes removed again, because they did not exist when this was saved.
    pub removed: Vec<String>,
    /// Volumes and folders that stay as they are.
    pub unchanged: Vec<String>,
}

/// Restores one built project's data volume(s) from a `.tar` archive at `source`.
pub async fn restore_project_data_from_path(
    ctx: &AppContext,
    id: String,
    source: &Path,
    display_name: Option<String>,
) -> Result<RestoreDataResult, String> {
    let whole = whole_pocket_data(ctx, &id, source).await?;
    let data = whole.as_ref().and_then(|whole| whole.data());
    let source = data.as_deref().unwrap_or(source);
    let _serializing = ctx.controller.lifecycle_guard().await?;
    restore_project_data_locked(ctx, id, source, display_name, &[]).await
}

/// Unpacks `source` if it is a whole-Pocket backup, so that its data can be
/// used on its own. `None` means it is an ordinary data backup.
async fn whole_pocket_data(
    ctx: &AppContext,
    id: &str,
    source: &Path,
) -> Result<Option<crate::whole_pocket::Unpacked>, String> {
    let (id, source, staging) = (id.to_owned(), source.to_owned(), ctx.staging_dir()?);
    tokio::task::spawn_blocking(move || crate::whole_pocket::data_for(&source, &id, &staging))
        .await
        .map_err(|_| "Checking the backup was interrupted.".to_owned())?
}

/// The import has finished, but a retry must still roll it back if the
/// metadata cannot be saved. Dropping this leaves the journal intact.
#[must_use]
pub(crate) struct PendingRestore {
    undo: crate::data_snapshots::UndoCopy,
    undo_saved: bool,
    skipped_volumes: Vec<String>,
}

impl PendingRestore {
    pub(crate) fn commit(self, store: &Store, id: &str) -> Result<(Vec<String>, bool), String> {
        crate::backup_v2::clear_tx_journal(store, id)?;
        if self.undo_saved {
            self.undo.keep();
        } else {
            self.undo.discard();
        }
        Ok((self.skipped_volumes, self.undo_saved))
    }
}

/// Keep the lifecycle lock through commit.
pub(crate) async fn restore_data_with_runtime(
    store: &Store,
    rt: &crate::engine::ContainerRuntime,
    project: &Project,
    source: &Path,
    absent: &[String],
    staging_dir: &Path,
) -> Result<PendingRestore, String> {
    let undo = crate::data_snapshots::UndoCopy::prepare(store, project)?;
    if project.installed_manifest().is_v2() {
        let plan = compile_installed_plan(
            store,
            project,
            &Default::default(),
            crate::compose::CompileMode::StaticValidation,
        )?;
        let (restored, undo_saved) = crate::backup_v2::restore_plan_with_undo(
            store,
            rt,
            &project.id,
            &plan,
            source,
            staging_dir,
            absent,
            Some(&undo),
        )
        .await?;
        let skipped = restored.skipped_volumes.into_iter().map(|vol| vol.name);
        return Ok(PendingRestore {
            undo,
            undo_saved,
            skipped_volumes: skipped.collect(),
        });
    }
    let target = managed_target(project, require_built(project)?)?;
    let undo_saved = pocket::restore_project_volume_with_runtime(
        store,
        &project.id,
        rt,
        &target,
        source,
        staging_dir,
        Some(&undo),
    )
    .await?;
    Ok(PendingRestore {
        undo,
        undo_saved,
        skipped_volumes: Vec::new(),
    })
}

async fn restore_project_data_locked(
    ctx: &AppContext,
    id: String,
    source: &Path,
    display_name: Option<String>,
    absent: &[String],
) -> Result<RestoreDataResult, String> {
    let store = ctx.store();
    crate::backup_v2::require_recovered(&store, &id)?;
    let project = store.load(&id)?;
    let _ = require_built(&project)?;
    let (rt, _) = resolve_project_runtime(&project).await?;
    let staging_dir = ctx.staging_dir()?;

    ctx.controller.lan.pause(&id).await;
    let outcome =
        restore_data_with_runtime(&store, &rt, &project, source, absent, &staging_dir).await;
    let pending = match outcome {
        Ok(restored) => restored,
        Err(err) => {
            // Validation errors leave a running Pocket and its share intact.
            if !still_running(&store, &rt, &project).await {
                let _ = set_desired_running(&store, &id, false);
                let _ = tailscale::pause_on_stop(&store, &ctx.tailscale_portal, &id).await;
            }
            return Err(err);
        }
    };
    let missing_volumes = crate::recovery::record_restored_volumes(&store, &rt, &project).await?;
    let (skipped_volumes, undo_saved) = pending.commit(&store, &id)?;
    let mut status = status_for_project_with_runtime(&store, &rt, &project).await?;
    status.tailscale = Some(tailscale::pause_on_stop(&store, &ctx.tailscale_portal, &id).await);
    let file_name = display_name.unwrap_or_else(|| {
        source
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| source.display().to_string())
    });
    Ok(RestoreDataResult {
        file_name,
        status,
        skipped_volumes,
        missing_volumes,
        undo_saved,
    })
}

/// What the dashboard needs to offer recovery.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryCheck {
    /// The Pocket is installed on another engine than the one running now.
    pub needed: bool,
    pub engine: String,
    pub data: crate::recovery::DataState,
    pub snapshots: Vec<crate::data_snapshots::DataSnapshot>,
}

/// The data to recover a Pocket with, as chosen by its owner.
#[derive(Debug)]
pub enum RecoverFrom {
    Backup {
        path: std::path::PathBuf,
        display_name: Option<String>,
    },
    Snapshot(String),
    /// Data already on this engine; missing volumes start empty if allowed.
    Current {
        allow_empty: bool,
    },
}

/// The engine this Pocket would be recovered onto, or `None` while the Pocket
/// is already on it.
async fn recovery_runtime(
    store: &Store,
    project: &Project,
) -> Result<Option<(ContainerRuntime, RuntimeIdentity)>, String> {
    let binding = project.effective_runtime_binding();
    let (rt, detection) = engine::resolve_runtime(binding.engine).await?;
    let identity = detection.identity.ok_or_else(|| {
        format!(
            "{} did not report a verifiable runtime identity.",
            binding.engine.display_name()
        )
    })?;
    if binding.verify_against(&identity).is_ok()
        && (crate::backup_v2::read_tx_journal(store, &project.id)?.is_some()
            || crate::recovery::volume_counts(store, &rt, project, false)
                .await?
                .lost
                .is_empty())
    {
        return Ok(None);
    }
    Ok(Some((rt, identity)))
}

/// Reports whether a Pocket has to be recovered before it can be used here.
pub async fn check_project_recovery(ctx: &AppContext, id: String) -> Result<RecoveryCheck, String> {
    let store = ctx.store();
    let project = store.load(&id)?;
    require_built(&project)?;
    let engine = project.effective_runtime_binding().engine;
    let mut check = RecoveryCheck {
        needed: false,
        engine: engine.display_name().to_owned(),
        data: crate::recovery::DataState::None,
        snapshots: Vec::new(),
    };
    if let Some((rt, identity)) = recovery_runtime(&store, &project).await? {
        check.needed = true;
        check.data = crate::recovery::data_state(&identity, &store, &rt, &project).await?;
        check.snapshots = list_project_data_snapshots(ctx, id).await?;
    }
    Ok(check)
}

/// Moves a Pocket installed on another engine onto the one running now, with
/// its data. It stays stopped, and stays locked if anything fails.
pub async fn recover_project(
    ctx: &AppContext,
    id: String,
    from: RecoverFrom,
) -> Result<RestoreDataResult, String> {
    use crate::recovery::RecoverySource;

    let store = ctx.store();
    let project = store.load(&id)?;
    require_built(&project)?;
    let Some((rt, identity)) = recovery_runtime(&store, &project).await? else {
        return Err("This Pocket is already set up here, so it does not need recovering.".into());
    };
    // Holds the unpacked data until recovery has used it.
    let mut whole = None;
    let (source, file_name) = match from {
        RecoverFrom::Backup { path, display_name } => {
            let name = display_name.unwrap_or_else(|| "the backup".to_owned());
            let absent = Vec::new();
            whole = whole_pocket_data(ctx, &id, &path).await?;
            let path = whole.as_ref().and_then(|w| w.data()).unwrap_or(path);
            (RecoverySource::Archive { path, absent }, name)
        }
        RecoverFrom::Snapshot(snapshot) => {
            let found = crate::data_snapshots::find(&store, &id, &snapshot)?;
            let source = RecoverySource::Archive {
                path: crate::data_snapshots::archive_path(&store, &id, &snapshot)?,
                absent: found.absent_volumes,
            };
            (source, "a data snapshot".to_owned())
        }
        RecoverFrom::Current { allow_empty } => {
            (RecoverySource::Current { allow_empty }, String::new())
        }
    };
    let _building = claim_recovery_build(ctx)?;
    let result = run_recovery(ctx, (rt, identity), &project, &source, file_name).await;
    drop(whole);
    result
}

fn claim_recovery_build(ctx: &AppContext) -> Result<impl Drop + use<'_>, String> {
    ctx.build_jobs.try_claim().ok_or_else(|| {
        "Another Pocket is building right now. Wait for it to finish, then recover this one."
            .to_owned()
    })
}

/// Runs a recovery whose build slot is already claimed, and reports the
/// recovered Pocket's status.
async fn run_recovery(
    ctx: &AppContext,
    (rt, identity): (ContainerRuntime, RuntimeIdentity),
    project: &Project,
    source: &crate::recovery::RecoverySource,
    file_name: String,
) -> Result<RestoreDataResult, String> {
    let store = ctx.store();
    let id = project.id.as_str();
    let progress = ctx.build_jobs.begin(id);
    let recovered = crate::recovery::recover_with_runtime(
        &store,
        &rt,
        &identity,
        project,
        source,
        &ctx.staging_dir()?,
        &progress,
        ctx.controller.lifecycle_guard(),
    )
    .await;
    let recovered = match recovered {
        Ok(recovered) => recovered,
        Err(err) => {
            progress.fail(&err);
            return Err(err);
        }
    };
    progress.mark_succeeded();
    let _serializing = ctx.controller.lifecycle_guard().await?;
    let mut status = status_for_project_with_runtime(&store, &rt, &recovered.project).await?;
    status.tailscale = Some(tailscale::pause_on_stop(&store, &ctx.tailscale_portal, id).await);
    Ok(RestoreDataResult {
        file_name,
        status,
        skipped_volumes: recovered.skipped_volumes,
        missing_volumes: recovered.missing_volumes,
        undo_saved: recovered.undo_saved,
    })
}

/// A Pocket added from a whole-Pocket backup.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AddedPocket {
    pub project: Project,
    /// Set once its data is back and it can be started.
    pub recovered: Option<RestoreDataResult>,
    /// Why it is not: the Pocket stays locked, and its card offers another try.
    pub problem: Option<String>,
}

/// Adds a Pocket from the whole-Pocket backup at `source`, rebuilds it and
/// puts its data back. It stays stopped. Nothing is added unless the file is
/// intact, the Pocket is not already here, and its engine is running.
pub async fn add_pocket_from_backup(
    ctx: &AppContext,
    source: &Path,
    display_name: Option<String>,
) -> Result<AddedPocket, String> {
    add_expected_pocket(ctx, source, display_name, None).await
}

pub(crate) async fn add_expected_pocket(
    ctx: &AppContext,
    source: &Path,
    display_name: Option<String>,
    expected: Option<&str>,
) -> Result<AddedPocket, String> {
    use crate::recovery::RecoverySource;
    use crate::whole_pocket;

    let interrupted = |_| "Reading the backup was interrupted.".to_owned();
    let (store, staging) = (ctx.store(), ctx.staging_dir()?);
    let (file, file_store, file_staging) = (source.to_owned(), store.clone(), staging.clone());
    let (unpacked, incoming) = tokio::task::spawn_blocking(move || {
        let unpacked = whole_pocket::unpack(&file, &file_staging)?;
        let incoming = unpacked.project()?;
        whole_pocket::refuse_existing(&file_store, &incoming.id)?;
        Ok::<_, String>((unpacked, incoming))
    })
    .await
    .map_err(interrupted)??;
    if expected.is_some_and(|id| id != incoming.id) {
        return Err("The backup belongs to a different Pocket.".into());
    }
    let runtime = recovery_runtime(&store, &incoming)
        .await?
        .ok_or("This Pocket is already set up here, so it does not need recovering.")?;
    let _building = claim_recovery_build(ctx)?;
    let (unpacked, project) = {
        let _settings = ctx.runtime_settings.0.lock().await;
        let _serializing = ctx.controller.lifecycle_guard().await?;
        tokio::task::spawn_blocking(move || {
            let project = whole_pocket::place(&store, &unpacked, &staging)?;
            Ok::<_, String>((unpacked, project))
        })
        .await
        .map_err(interrupted)??
    };
    let data = match unpacked.data() {
        Some(path) => RecoverySource::Archive {
            path,
            absent: Vec::new(),
        },
        None => RecoverySource::Current { allow_empty: true },
    };
    let name = display_name.unwrap_or_else(|| "the backup".to_owned());
    let outcome = run_recovery(ctx, runtime, &project, &data, name).await;
    let (recovered, problem) = match outcome {
        Ok(result) => (Some(result), None),
        Err(err) => (None, Some(err)),
    };
    Ok(AddedPocket {
        project: ctx.store().load(&project.id)?,
        recovered,
        problem,
    })
}

/// Whether a Pocket whose restore failed was left running. A v2 Pocket counts
/// as running unless every service is known to be stopped.
async fn still_running(
    store: &Store,
    rt: &crate::engine::ContainerRuntime,
    project: &Project,
) -> bool {
    if project.installed_manifest().is_v2() {
        let Ok(plan) = compile_installed_plan(
            store,
            project,
            &Default::default(),
            crate::compose::CompileMode::StaticValidation,
        ) else {
            return true;
        };
        return !crate::orchestrator::inspect_plan(rt, &project.id, &plan)
            .await
            .is_ok_and(|s| s.status.state == PocketState::Stopped);
    }
    let Ok(target) = require_built(project).and_then(|image| managed_target(project, image)) else {
        return false;
    };
    pocket::inspect_target_with_runtime(rt, &target)
        .await
        .is_ok_and(|s| s.state == PocketState::Running)
}

/// Lists automatic pre-update data volume snapshots saved for a Pocket.
pub async fn list_project_data_snapshots(
    ctx: &AppContext,
    id: String,
) -> Result<Vec<crate::data_snapshots::DataSnapshot>, String> {
    let store = ctx.store();
    tokio::task::spawn_blocking(move || {
        store.load(&id)?;
        crate::data_snapshots::list(&store, &id)
    })
    .await
    .map_err(|_| "Listing data snapshots was interrupted.".to_owned())?
}

/// Restores a Pocket's data volume from a stored automatic pre-update snapshot.
pub async fn restore_project_data_snapshot(
    ctx: &AppContext,
    id: String,
    snapshot_id: String,
) -> Result<RestoreDataResult, String> {
    let _serializing = ctx.controller.lifecycle_guard().await?;
    let store = ctx.store();
    let resolve_id = id.clone();
    let resolve_snap = snapshot_id.clone();
    let (snapshot, archive) = tokio::task::spawn_blocking(move || {
        Ok::<_, String>((
            crate::data_snapshots::find(&store, &resolve_id, &resolve_snap)?,
            crate::data_snapshots::archive_path(&store, &resolve_id, &resolve_snap)?,
        ))
    })
    .await
    .map_err(|_| "Resolving data snapshot path was interrupted.".to_owned())??;
    let kind = if snapshot.undo {
        "before-restore"
    } else {
        "pre-update"
    };
    let display = format!("{kind}-{}.tar", &snapshot_id[..8]);
    restore_project_data_locked(ctx, id, &archive, Some(display), &snapshot.absent_volumes).await
}

/// Checks a stored snapshot and describes what restoring it would change.
pub async fn preview_project_data_snapshot(
    ctx: &AppContext,
    id: String,
    snapshot_id: String,
) -> Result<RestorePreview, String> {
    let store = ctx.store();
    let staging = ctx.staging_dir()?;
    tokio::task::spawn_blocking(move || {
        preview_snapshot(&store, &store.load(&id)?, &snapshot_id, &staging)
    })
    .await
    .map_err(|_| "Checking the data snapshot was interrupted.".to_owned())?
}

pub(crate) fn preview_snapshot(
    store: &Store,
    project: &Project,
    snapshot_id: &str,
    staging: &Path,
) -> Result<RestorePreview, String> {
    let mut snapshot = crate::data_snapshots::find(store, &project.id, snapshot_id)?;
    let archive = crate::data_snapshots::archive_path(store, &project.id, snapshot_id)?;
    let installed_version = project.installed_manifest().metadata.version.clone();
    if !project.installed_manifest().is_v2() {
        pocket::validate_tar_backup(&archive)?;
        return Ok(RestorePreview {
            snapshot,
            installed_version,
            replaced: Vec::new(),
            removed: Vec::new(),
            unchanged: Vec::new(),
        });
    }
    let plan = compile_installed_plan(
        store,
        project,
        &Default::default(),
        crate::compose::CompileMode::StaticValidation,
    )?;
    let manifest = crate::backup_v2::stage_restore(&plan, &archive, staging)?.manifest;
    if snapshot.version.is_none() {
        snapshot.version = Some(manifest.pocket_version);
    }
    let replaced: Vec<String> = manifest.volumes.into_iter().map(|vol| vol.name).collect();
    let mut removed = crate::backup_v2::removable_volumes(&plan, &snapshot.absent_volumes);
    removed.retain(|name| !replaced.contains(name));
    let unchanged = plan
        .volumes
        .keys()
        .filter(|name| !replaced.contains(name) && !removed.contains(name))
        .chain(plan.external_folders.keys())
        .cloned()
        .collect();
    Ok(RestorePreview {
        snapshot,
        installed_version,
        replaced,
        removed,
        unchanged,
    })
}

pub async fn reset_project_data(ctx: &AppContext, id: String) -> Result<PocketView, String> {
    let _serializing = ctx.controller.lifecycle_guard().await?;
    let store = ctx.store();
    crate::backup_v2::require_recovered(&store, &id)?;
    let project = store.load(&id)?;
    let (rt, _) = resolve_project_runtime(&project).await?;
    ctx.controller.lan.pause(&id).await;
    let mut view = reset_data_with_runtime(&store, &rt, &id).await?;
    crate::recovery::save_inventory(&store, &project, &[])?;
    if let Err(err) = set_desired_running(&store, &id, false) {
        eprintln!("pockets: could not persist stopped state for {id}: {err}");
    }
    view.tailscale = Some(tailscale::pause_on_stop(&store, &ctx.tailscale_portal, &id).await);
    Ok(view)
}

/// Lists local user-approved host storage grants for a Pocket environment.
/// Lists declared Tier B (`user-selected`) and Tier C (`externalFolders`) storage
/// slots for a Pocket so the UI can prompt the owner to choose local folders.
pub async fn list_project_storage_slots(
    ctx: &AppContext,
    id: String,
) -> Result<Vec<crate::storage_grants::DeclaredStorageSlot>, String> {
    let store = ctx.store();
    let project = store.load(&id)?;
    let plan = compile_installed_plan(
        &store,
        &project,
        &Default::default(),
        crate::compose::CompileMode::StaticValidation,
    )?;
    Ok(crate::storage_grants::declared_storage_slots(&plan))
}

pub async fn list_project_storage_grants(
    ctx: &AppContext,
    id: String,
    environment: crate::runtime_settings::Environment,
) -> Result<Vec<crate::storage_grants::StorageGrant>, String> {
    let store = ctx.store();
    let _ = store.load(&id)?;
    let grant_store = crate::storage_grants::StorageGrantStore::new(ctx.data_dir().to_path_buf());
    grant_store.load(&id, environment)
}

/// Result of saving a storage grant, paired with live host + VM health check.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetStorageGrantResult {
    pub grant: crate::storage_grants::StorageGrant,
    pub health: crate::storage_monitor::GrantHealthReport,
}

/// Validates, persists, and verifies a user-approved host directory grant.
#[allow(clippy::too_many_arguments)]
pub async fn set_project_storage_grant(
    ctx: &AppContext,
    id: String,
    environment: crate::runtime_settings::Environment,
    kind: crate::storage_grants::GrantKind,
    name: String,
    service: String,
    mount_target: String,
    host_path: std::path::PathBuf,
    access: crate::manifest::FolderAccess,
    workload: Option<crate::manifest::WorkloadKind>,
) -> Result<SetStorageGrantResult, String> {
    let store = ctx.store();
    let project = store.load(&id)?;
    let grant_store = crate::storage_grants::StorageGrantStore::new(ctx.data_dir().to_path_buf());
    if project.installed_manifest().is_v2() {
        let plan = compile_installed_plan(
            &store,
            &project,
            &Default::default(),
            crate::compose::CompileMode::StaticValidation,
        )?;
        let mut candidate = grant_store.load(&id, environment)?;
        candidate.retain(|g| {
            !(g.kind == kind
                && g.name == name
                && g.service == service
                && g.mount_target == mount_target)
        });
        candidate.push(crate::storage_grants::StorageGrant {
            kind,
            name: name.clone(),
            service: service.clone(),
            mount_target: mount_target.clone(),
            host_path: host_path.clone(),
            access,
            workload,
            mount_dev: None,
            fs_type: None,
            is_removable_mount: false,
            share_url: None,
            share_username: None,
            granted_at_seconds: 0,
        });
        crate::storage_grants::validate_grants_against_plan_mounts(&plan, &candidate)?;
    }
    let grant = grant_store.upsert_grant(
        &id,
        environment,
        kind,
        &name,
        &service,
        &mount_target,
        &host_path,
        access,
        workload,
    )?;
    let mounts = crate::storage_monitor::read_active_mounts();
    let health = match resolve_project_runtime(&project).await {
        Ok((rt, _)) => crate::storage_monitor::verify_grant_full(&rt, &grant, &mounts).await,
        Err(_) => crate::storage_monitor::verify_grant_on_host(&grant, &mounts),
    };
    Ok(SetStorageGrantResult { grant, health })
}

/// Adds an extra user-approved host directory grant to a `v1alpha2` Pocket,
/// automatically assigning a unique non-nested container mount target (such as
/// `/mnt/movies` or `/mnt/movies-2`) on the chosen service (defaulting to the
/// Pocket's entrypoint service).
pub async fn add_project_storage_grant(
    ctx: &AppContext,
    id: String,
    environment: crate::runtime_settings::Environment,
    service: Option<String>,
    host_path: std::path::PathBuf,
    access: crate::manifest::FolderAccess,
) -> Result<SetStorageGrantResult, String> {
    let store = ctx.store();
    let project = store.load(&id)?;
    if !project.installed_manifest().is_v2() {
        return Err(
            "Additional host folder grants are only supported on multi-service / Compose Pockets."
                .to_owned(),
        );
    }
    let plan = compile_installed_plan(
        &store,
        &project,
        &Default::default(),
        crate::compose::CompileMode::StaticValidation,
    )?;
    let target_service = service
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| plan.entrypoint.service.clone());

    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let canonical = crate::storage_grants::validate_host_storage_path(
        &host_path,
        ctx.data_dir(),
        home.as_deref(),
    )?;

    let grant_store = crate::storage_grants::StorageGrantStore::new(ctx.data_dir().to_path_buf());
    let existing = grant_store.load(&id, environment)?;
    if let Some(dup) = existing
        .iter()
        .find(|g| g.service == target_service && g.host_path == canonical)
    {
        return Err(format!(
            "Folder {} is already granted to service {:?} at {:?}.",
            canonical.display(),
            target_service,
            dup.mount_target
        ));
    }

    let (name, mount_target) = crate::storage_grants::allocate_extra_folder_slot(
        &plan,
        &existing,
        &target_service,
        &canonical,
    )?;

    let grant = grant_store.upsert_grant(
        &id,
        environment,
        crate::storage_grants::GrantKind::ExternalFolder,
        &name,
        &target_service,
        &mount_target,
        &canonical,
        access,
        None,
    )?;
    let mounts = crate::storage_monitor::read_active_mounts();
    let health = match resolve_project_runtime(&project).await {
        Ok((rt, _)) => crate::storage_monitor::verify_grant_full(&rt, &grant, &mounts).await,
        Err(_) => crate::storage_monitor::verify_grant_on_host(&grant, &mounts),
    };
    Ok(SetStorageGrantResult { grant, health })
}

/// Connects and persists a direct SMB/CIFS NAS share grant on a `v1alpha2`
/// Pocket, mounting it directly inside the Podman Linux VM before saving so
/// connection or credential errors surface immediately.
#[allow(clippy::too_many_arguments)]
pub async fn add_project_nas_grant(
    ctx: &AppContext,
    id: String,
    environment: crate::runtime_settings::Environment,
    service: Option<String>,
    share_url: String,
    username: Option<String>,
    password: Option<String>,
    access: crate::manifest::FolderAccess,
) -> Result<SetStorageGrantResult, String> {
    let store = ctx.store();
    let project = store.load(&id)?;
    if !project.installed_manifest().is_v2() {
        return Err(
            "NAS share mounts are only supported on multi-service / Compose Pockets.".to_owned(),
        );
    }

    let parsed = crate::nas_mount::parse_smb_share_url(&share_url)?;
    let clean_user = username
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let clean_pass = password.filter(|s| !s.is_empty());
    if let Some(ref u) = clean_user {
        crate::nas_mount::validate_smb_credential_field("Username", u)?;
    }
    if let Some(ref p) = clean_pass {
        crate::nas_mount::validate_smb_credential_field("Password", p)?;
    }

    let plan = compile_installed_plan(
        &store,
        &project,
        &Default::default(),
        crate::compose::CompileMode::StaticValidation,
    )?;
    let target_service = service
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| plan.entrypoint.service.clone());

    let grant_store = crate::storage_grants::StorageGrantStore::new(ctx.data_dir().to_path_buf());
    let existing = grant_store.load(&id, environment)?;
    if let Some(dup) = existing.iter().find(|g| {
        g.kind == crate::storage_grants::GrantKind::NetworkShare
            && g.service == target_service
            && g.share_url.as_deref() == Some(parsed.unc.as_str())
    }) {
        return Err(format!(
            "NAS share {} is already attached to service {:?} at {:?}.",
            parsed.unc, target_service, dup.mount_target
        ));
    }

    let (name, mount_target) = crate::storage_grants::allocate_extra_folder_slot(
        &plan,
        &existing,
        &target_service,
        Path::new(&parsed.leaf_name),
    )?;
    let vm_mount = crate::nas_mount::vm_mount_path_for_env(&id, environment, &name);
    let creds = crate::nas_mount::NasCredentials {
        username: clean_user.clone(),
        password: clean_pass,
    };

    let (rt, _) = resolve_project_runtime(&project).await?;
    let probe_grant = crate::storage_grants::StorageGrant {
        kind: crate::storage_grants::GrantKind::NetworkShare,
        name: name.clone(),
        service: target_service.clone(),
        mount_target: mount_target.clone(),
        host_path: vm_mount.clone(),
        access,
        workload: None,
        mount_dev: None,
        fs_type: Some("cifs".to_owned()),
        is_removable_mount: true,
        share_url: Some(parsed.unc.clone()),
        share_username: clean_user.clone(),
        granted_at_seconds: 0,
    };

    // Test mounting the SMB share live inside the VM BEFORE saving anything!
    crate::nas_mount::ensure_network_share_mounted(&rt, &probe_grant, &creds).await?;

    let grant = match grant_store.upsert_network_share_grant(
        &id,
        environment,
        &name,
        &target_service,
        &mount_target,
        vm_mount.clone(),
        parsed.unc,
        clean_user,
        access,
    ) {
        Ok(grant) => grant,
        Err(err) => {
            crate::nas_mount::unmount_network_share(&rt, &vm_mount).await;
            return Err(err);
        }
    };
    let cred_store = crate::nas_mount::NasCredentialStore::new(ctx.data_dir().to_path_buf());
    if let Err(err) = cred_store.set(&id, environment, &name, creds) {
        let _ = grant_store.revoke_grant(
            &id,
            environment,
            crate::storage_grants::GrantKind::NetworkShare,
            &name,
            &target_service,
            &mount_target,
        );
        crate::nas_mount::unmount_network_share(&rt, &vm_mount).await;
        return Err(err);
    }

    let mounts = crate::storage_monitor::read_active_mounts();
    let health = crate::storage_monitor::verify_grant_full(&rt, &grant, &mounts).await;
    Ok(SetStorageGrantResult { grant, health })
}

/// Re-mounts an existing SMB/CIFS NAS share grant inside the Podman VM using
/// its saved credentials and returns its refreshed health report.
pub async fn reconnect_project_nas_grant(
    ctx: &AppContext,
    id: String,
    environment: crate::runtime_settings::Environment,
    name: String,
    service: String,
    mount_target: String,
) -> Result<crate::storage_monitor::GrantHealthReport, String> {
    let store = ctx.store();
    let project = store.load(&id)?;
    let grant_store = crate::storage_grants::StorageGrantStore::new(ctx.data_dir().to_path_buf());
    let grants = grant_store.load(&id, environment)?;
    let grant = grants
        .into_iter()
        .find(|g| {
            g.kind == crate::storage_grants::GrantKind::NetworkShare
                && g.name == name
                && g.service == service
                && g.mount_target == mount_target
        })
        .ok_or_else(|| format!("NAS share grant '{name}' was not found."))?;

    let (rt, _) = resolve_project_runtime(&project).await?;
    let cred_store = crate::nas_mount::NasCredentialStore::new(ctx.data_dir().to_path_buf());
    let creds = cred_store.get(&id, environment, &grant.name)?;
    crate::nas_mount::ensure_network_share_mounted(&rt, &grant, &creds).await?;

    let mounts = crate::storage_monitor::read_active_mounts();
    Ok(crate::storage_monitor::verify_grant_full(&rt, &grant, &mounts).await)
}

/// Revokes a single storage grant (never deletes or alters user host files).
pub async fn revoke_project_storage_grant(
    ctx: &AppContext,
    id: String,
    environment: crate::runtime_settings::Environment,
    kind: crate::storage_grants::GrantKind,
    name: String,
    service: String,
    mount_target: String,
) -> Result<bool, String> {
    let store = ctx.store();
    let project = store.load(&id)?;
    let grant_store = crate::storage_grants::StorageGrantStore::new(ctx.data_dir().to_path_buf());
    let removed = grant_store.revoke_grant_returning(
        &id,
        environment,
        kind,
        &name,
        &service,
        &mount_target,
    )?;
    let Some(removed_grant) = removed else {
        return Ok(false);
    };
    if kind == crate::storage_grants::GrantKind::NetworkShare {
        let cred_store = crate::nas_mount::NasCredentialStore::new(ctx.data_dir().to_path_buf());
        let _ = cred_store.remove(&id, environment, &removed_grant.name);
        if let Ok((rt, _)) = resolve_project_runtime(&project).await {
            crate::nas_mount::unmount_network_share(&rt, &removed_grant.host_path).await;
        }
    }
    Ok(true)
}

/// Checks host mountpoint and container VM visibility health for all grants of a Pocket.
pub async fn check_project_storage_health(
    ctx: &AppContext,
    id: String,
    environment: crate::runtime_settings::Environment,
) -> Result<Vec<crate::storage_monitor::GrantHealthReport>, String> {
    let store = ctx.store();
    let project = store.load(&id)?;
    let grant_store = crate::storage_grants::StorageGrantStore::new(ctx.data_dir().to_path_buf());
    let grants = grant_store.load(&id, environment)?;
    let mounts = crate::storage_monitor::read_active_mounts();
    let rt_opt = resolve_project_runtime(&project)
        .await
        .ok()
        .map(|(rt, _)| rt);
    let mut reports = Vec::with_capacity(grants.len());
    for grant in &grants {
        let rep = match &rt_opt {
            Some(rt) => crate::storage_monitor::verify_grant_full(rt, grant, &mounts).await,
            None => crate::storage_monitor::verify_grant_on_host(grant, &mounts),
        };
        reports.push(rep);
    }
    Ok(reports)
}

#[cfg(test)]
#[allow(dead_code)]
pub(crate) async fn reset_data(store: &Store, bin: &Path, id: &str) -> Result<PocketView, String> {
    reset_data_with_runtime(store, &ContainerRuntime::podman(bin), id).await
}

async fn reset_data_with_runtime(
    store: &Store,
    rt: &ContainerRuntime,
    id: &str,
) -> Result<PocketView, String> {
    let project = store.load(id)?;
    let _ = require_built(&project)?;
    if project.installed_manifest().is_v2() {
        let plan = compile_installed_plan(
            store,
            &project,
            &Default::default(),
            crate::compose::CompileMode::StaticValidation,
        )?;
        crate::backup_v2::reset_plan_managed_volumes(rt, id, &plan).await?;
        return status_for_project_with_runtime(store, rt, &project).await;
    }
    let target = managed_target(&project, require_built(&project)?)?;
    pocket::reset_volume_with_runtime(rt, &target).await?;
    status_for_project_with_runtime(store, rt, &project).await
}

pub(crate) fn backup_file_name(name: &str, kind: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !slug.is_empty() && !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    let slug = slug.trim_matches('-');
    let base = if slug.is_empty() { "pocket" } else { slug };
    format!("{base}-{kind}.tar")
}

/// Reports the project's lifecycle state reconciled from Podman, plus a
/// loopback health probe when running.
///
/// An unbuilt record is reported as stopped with a build-first message
/// and no engine call at all: there is no container, image, or volume to
/// look up yet. A built record is inspected as its managed target, and
/// the health endpoint from the *record's own* manifest is probed only
/// while running with a validated loopback mapping — a stopped (or
/// unmapped) Pocket is never probed and never ready.
#[cfg(test)]
pub(crate) async fn status(store: &Store, bin: &Path, id: &str) -> Result<PocketView, String> {
    let project = store.load(id)?;
    status_for_project_with_runtime(store, &ContainerRuntime::podman(bin), &project).await
}

pub(crate) fn installed_snapshot_dir(
    store: &Store,
    project: &Project,
) -> Result<std::path::PathBuf, String> {
    if let Some(rev_id) = project
        .installed
        .as_ref()
        .and_then(|r| r.revision_id.as_deref())
    {
        if let Some(dir) = crate::revisions::revision_source_dir(store, &project.id, rev_id) {
            if dir.is_dir() {
                return Ok(dir);
            }
        }
    }
    store.source_path(&project.id)
}

pub(crate) fn compile_installed_plan(
    store: &Store,
    project: &Project,
    runtime_values: &crate::runtime_env::Values,
    mode: crate::compose::CompileMode,
) -> Result<crate::app_plan::AppPlan, String> {
    let snapshot_dir = installed_snapshot_dir(store, project)?;
    crate::compose::compile_app_plan(
        project.installed_manifest(),
        &snapshot_dir,
        runtime_values,
        mode,
    )
}

fn draft_status(project: &Project) -> PocketView {
    PocketView {
        status: PocketStatus {
            state: PocketState::Stopped,
            url: None,
            message: build_first_message(project),
        },
        ready: false,
        tailscale: None,
        services: Vec::new(),
    }
}

async fn status_for_project_with_runtime(
    store: &Store,
    rt: &ContainerRuntime,
    project: &Project,
) -> Result<PocketView, String> {
    let Some(image_id) = project.built_image_id.as_deref() else {
        return Ok(draft_status(project));
    };
    if project.installed_manifest().is_v2() {
        let plan = compile_installed_plan(
            store,
            project,
            &Default::default(),
            crate::compose::CompileMode::StaticValidation,
        )?;
        let multi = crate::orchestrator::inspect_plan(rt, &project.id, &plan).await?;
        let ready = match &multi.status.url {
            Some(url) if multi.status.state == PocketState::Running => {
                health::is_ready(url, &plan.entrypoint.healthcheck).await?
            }
            _ => false,
        };
        return Ok(PocketView {
            status: multi.status,
            ready,
            tailscale: None,
            services: multi.services,
        });
    }
    let target = managed_target(project, image_id)?;
    view_with_runtime(rt, &target, project).await
}

pub(crate) async fn start_v2_with_runtime(
    store: &Store,
    rt: &ContainerRuntime,
    id: &str,
    values: &crate::runtime_env::Values,
    staging_dir: &Path,
) -> Result<PocketView, String> {
    crate::backup_v2::require_recovered(store, id)?;
    let project = store.load(id)?;
    crate::recovery::volume_counts(store, rt, &project, true)
        .await?
        .require_intact()?;
    let snapshot_dir = installed_snapshot_dir(store, &project)?;
    start_v2_project_with_runtime(store, rt, &project, &snapshot_dir, values, staging_dir).await
}

/// Also starts both versions during an update, which holds the journal itself,
/// so checking for unfinished work is up to the caller.
pub(crate) async fn start_v2_project_with_runtime(
    store: &Store,
    rt: &ContainerRuntime,
    project: &Project,
    snapshot_dir: &Path,
    values: &crate::runtime_env::Values,
    staging_dir: &Path,
) -> Result<PocketView, String> {
    let id = project.id.as_str();
    let _ = require_built(project)?;
    let installed = project
        .installed
        .as_ref()
        .ok_or_else(|| build_first_message(project))?;
    let mut plan = crate::compose::compile_app_plan(
        project.installed_manifest(),
        snapshot_dir,
        values,
        crate::compose::CompileMode::RuntimeExecution,
    )?;
    apply_memory_overrides(project, &mut plan);
    // Idempotent start: if all services are already running, return immediately
    // without re-checking port availability (the running Pocket itself owns the port).
    let current = crate::orchestrator::inspect_plan(rt, id, &plan).await?;
    if current.status.state == PocketState::Running {
        let ready = match &current.status.url {
            Some(url) => health::is_ready(url, &plan.entrypoint.healthcheck).await?,
            None => false,
        };
        return Ok(PocketView {
            status: current.status,
            ready,
            tailscale: None,
            services: current.services,
        });
    }
    if current.status.state == PocketState::Degraded {
        // Release any lingering container holding the Pocket's pinned port before
        // checking port availability for a fresh coordinated start.
        crate::orchestrator::stop_plan(rt, id, &plan).await?;
    }
    let address = Site::Managed(project).address(store, None)?;
    let mut service_images = installed.service_images.clone();
    if service_images.is_empty() {
        // Fallback if a single-service v2 record only recorded primary image_id.
        service_images.insert(plan.entrypoint.service.clone(), installed.image_id.clone());
    }

    // Load and pre-flight verify all user-approved host storage grants (Tier B & Tier C)
    // before creating any container so missing/unmounted drives fail closed safely.
    let data_dir = store
        .root()
        .parent()
        .unwrap_or_else(|| store.root())
        .to_path_buf();
    let grant_store = crate::storage_grants::StorageGrantStore::new(data_dir.clone());
    let cred_store = crate::nas_mount::NasCredentialStore::new(data_dir.clone());
    let grants = grant_store.load(id, crate::runtime_settings::Environment::Installed)?;
    let resolved_grants = crate::storage_grants::resolve_plan_grants(&plan, &grants)?;
    if !grants.is_empty() {
        let home_dir = std::env::var_os("HOME").map(std::path::PathBuf::from);
        for grant in &grants {
            if grant.kind == crate::storage_grants::GrantKind::NetworkShare {
                let creds = cred_store
                    .get(
                        id,
                        crate::runtime_settings::Environment::Installed,
                        &grant.name,
                    )
                    .unwrap_or_default();
                crate::nas_mount::ensure_network_share_mounted(rt, grant, &creds).await?;
            } else {
                // Re-validate every local host grant right before container launch to
                // defend against post-approval symlink swaps into blocked paths.
                let verified = crate::storage_grants::validate_host_storage_path(
                    &grant.host_path,
                    &data_dir,
                    home_dir.as_deref(),
                )?;
                if verified != grant.host_path {
                    return Err(format!(
                        "Storage {:?} ({}) now resolves to a different location ({}). \
                         Revoke and re-approve this folder before starting.",
                        grant.name,
                        grant.host_path.display(),
                        verified.display()
                    ));
                }
            }
        }
        let active_mounts = crate::storage_monitor::read_active_mounts();
        for grant in &grants {
            let health = crate::storage_monitor::verify_grant_full(rt, grant, &active_mounts).await;
            if health.state != crate::storage_monitor::GrantHealthState::Ready {
                return Err(health.message.unwrap_or_else(|| {
                    format!(
                        "Storage {:?} ({}) is unavailable ({:?}). Reconnect or relocate it before starting.",
                        grant.name,
                        grant.host_path.display(),
                        health.state
                    )
                }));
            }
        }
    }

    let multi = crate::orchestrator::start_plan(
        rt,
        id,
        &plan,
        &service_images,
        address.port,
        values,
        &resolved_grants,
        snapshot_dir,
        project.network_mode,
        staging_dir,
    )
    .await?;
    let ready = match &multi.status.url {
        Some(url) if multi.status.state == PocketState::Running => {
            health::is_ready(url, &plan.entrypoint.healthcheck).await?
        }
        _ => false,
    };
    Ok(PocketView {
        status: multi.status,
        ready,
        tailscale: None,
        services: multi.services,
    })
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async fn start(
    store: &Store,
    bin: &Path,
    id: &str,
    values: &crate::runtime_env::Values,
) -> Result<PocketView, String> {
    let staging_dir = store
        .root()
        .parent()
        .unwrap_or_else(|| store.root())
        .join("tmp");
    start_with_runtime(
        store,
        &ContainerRuntime::podman(bin),
        id,
        values,
        &staging_dir,
    )
    .await
}

async fn start_with_runtime(
    store: &Store,
    rt: &ContainerRuntime,
    id: &str,
    values: &crate::runtime_env::Values,
    staging_dir: &Path,
) -> Result<PocketView, String> {
    crate::backup_v2::require_recovered(store, id)?;
    let project = store.load(id)?;
    crate::recovery::volume_counts(store, rt, &project, true)
        .await?
        .require_intact()?;
    let image_id = require_built(&project)?;
    let target = managed_target(&project, image_id)?;

    let status = pocket::start_target_with_runtime(
        rt,
        &target,
        values,
        store,
        Site::Managed(&project),
        staging_dir,
    )
    .await?;
    finish_start_with_runtime(rt, &project, &target, status).await
}

async fn finish_start_with_runtime(
    rt: &ContainerRuntime,
    project: &Project,
    target: &Target,
    status: PocketStatus,
) -> Result<PocketView, String> {
    let url = match &status.url {
        Some(url) if status.state == PocketState::Running => url.clone(),
        _ => {
            let failure = pocket::diagnose_target_failure_with_runtime(
                rt,
                target,
                format!("The Pocket did not start. {}", status.message),
            )
            .await;
            return Err(failure.format_with_logs());
        }
    };

    pocket::wait_target_ready_with_runtime(
        rt,
        target,
        &url,
        &project.installed_manifest().web.healthcheck,
    )
    .await
    .map_err(|failure| failure.format_with_logs())?;
    view_with_runtime(rt, target, project).await
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async fn stop(store: &Store, bin: &Path, id: &str) -> Result<PocketView, String> {
    stop_with_runtime(store, &ContainerRuntime::podman(bin), id).await
}

async fn stop_with_runtime(
    store: &Store,
    rt: &ContainerRuntime,
    id: &str,
) -> Result<PocketView, String> {
    let project = store.load(id)?;
    let image_id = require_built(&project)?;
    if project.installed_manifest().is_v2() {
        let plan = compile_installed_plan(
            store,
            &project,
            &Default::default(),
            crate::compose::CompileMode::StaticValidation,
        )?;
        let multi = crate::orchestrator::stop_plan(rt, id, &plan).await?;
        return Ok(PocketView {
            status: multi.status,
            ready: false,
            tailscale: None,
            services: multi.services,
        });
    }
    let target = managed_target(&project, image_id)?;
    let status = pocket::stop_target_with_runtime(rt, &target).await?;
    Ok(PocketView {
        status,
        ready: false,
        tailscale: None,
        services: Vec::new(),
    })
}

#[cfg(test)]
async fn delete(
    store: &Store,
    bin: Option<&Path>,
    id: &str,
    clear_runtime_settings: impl std::future::Future<Output = Result<(), String>>,
) -> Result<(), String> {
    let rt = bin.map(ContainerRuntime::podman);
    delete_with_runtime(store, rt.as_ref(), id, clear_runtime_settings).await
}

pub(crate) async fn delete_with_runtime(
    store: &Store,
    rt: Option<&ContainerRuntime>,
    id: &str,
    clear_runtime_settings: impl std::future::Future<Output = Result<(), String>>,
) -> Result<(), String> {
    let project = store.load(id)?;
    if let Some(image_id) = project.built_image_id.as_deref() {
        let owned_rt;
        let rt = match rt {
            Some(rt) => rt,
            None => {
                owned_rt = resolve_project_runtime(&project).await?.0;
                &owned_rt
            }
        };
        if project.installed_manifest().is_v2() {
            let plan = compile_installed_plan(
                store,
                &project,
                &Default::default(),
                crate::compose::CompileMode::StaticValidation,
            )?;
            crate::orchestrator::delete_plan_resources(rt, id, &plan).await?;
        } else {
            let target = managed_target(&project, image_id)?;
            pocket::remove_target_with_runtime(rt, &target).await?;
            pocket::remove_volume_with_runtime(rt, &target).await?;
            pocket::remove_offline_network_with_runtime(rt, &target).await?;
        }
    }
    clear_runtime_settings.await?;
    let remove_store = store.clone();
    let remove_id = id.to_owned();
    tokio::task::spawn_blocking(move || remove_store.remove(&remove_id))
        .await
        .map_err(|_| "Removing project record was interrupted.".to_owned())?
}

/// Synchronous record mutation: marks the built project as previewed and
/// atomically saves it, returning the persisted record.
///
/// Call this **only** after the native browser open for this project has
/// actually succeeded — it is the fact of a real preview, not a request
/// to open one; [`open_project`] is its only caller. An unbuilt record
/// is refused; a project is previewed at most once semantically, so
/// re-marking is idempotent. Only the `previewed` marker changes.
pub(crate) fn mark_previewed(store: &Store, id: &str) -> Result<Project, String> {
    let mut project = store.load(id)?;
    require_built(&project)?;
    project.previewed = true;
    store.save(&project)?;
    Ok(project)
}

/// The record's built image id, or an actionable build-first error. The
/// engine is never consulted for an unbuilt record.
fn require_built(project: &Project) -> Result<&str, String> {
    project
        .built_image_id
        .as_deref()
        .ok_or_else(|| build_first_message(project))
}

/// Build-first wording shared by the unbuilt status view and the
/// actionable start/stop refusal.
fn build_first_message(project: &Project) -> String {
    format!(
        "Project {} has not been built yet. Build it first; Pockets only \
         starts and stops built Pockets.",
        project.id
    )
}

/// Builds the project's lifecycle target: identity derives from the
/// record's validated id, the image is pinned to the record's immutable
/// built digest, and the port and mount path come from its pinned installed
/// manifest, never pending working source. Arbitrary arguments are impossible.
pub(crate) fn set_desired_running(
    store: &Store,
    id: &str,
    desired_running: bool,
) -> Result<(), String> {
    let mut project = store.load(id)?;
    if project.desired_running == desired_running {
        return Ok(());
    }
    project.desired_running = desired_running;
    store.save(&project)?;
    Ok(())
}

pub(crate) fn managed_target(project: &Project, image_id: &str) -> Result<Target, String> {
    Ok(
        Target::managed(project.installed_manifest(), &project.id, image_id)?
            .with_network_mode(project.network_mode)
            .with_memory_limit_bytes(project.memory_limit_bytes),
    )
}

/// Reconciles the target's status from Podman and probes the record
/// manifest's health endpoint only while running with a validated
/// loopback mapping, mirroring [`crate::read_status`] for one project.
async fn view_with_runtime(
    rt: &ContainerRuntime,
    target: &Target,
    project: &Project,
) -> Result<PocketView, String> {
    let status = pocket::inspect_target_with_runtime(rt, target).await?;
    let ready = match &status.url {
        Some(url) if status.state == PocketState::Running => {
            health::is_ready(url, &project.installed_manifest().web.healthcheck).await?
        }
        // Stopped (or no safe mapping): never ready, and never probed.
        _ => false,
    };
    Ok(PocketView {
        status,
        ready,
        tailscale: None,
        services: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest;
    use crate::projects::{Phase, SourceSummary};

    fn test_summary() -> SourceSummary {
        SourceSummary {
            files: vec!["app/main.go".to_owned(), "go.mod".to_owned()],
            total_bytes: 2048,
            containerfile: "FROM scratch\n".to_owned(),
            source_digest: "a".repeat(64),
        }
    }

    /// A fresh draft record in `store`, not yet built.
    fn draft(store: &Store) -> Project {
        store
            .create(
                manifest::bundled_manifest().expect("bundled manifest"),
                test_summary(),
            )
            .expect("draft create")
    }

    /// Marks `project` as built with an immutable digest and the
    /// `Installed` phase a successful build now commits, then persists it.
    fn mark_built(store: &Store, project: &mut Project) {
        project.built_image_id = Some(format!("sha256:{}", "b".repeat(64)));
        project.phase = Phase::Installed;
        store.save(project).expect("mark built");
        *project = store.load(&project.id).expect("reload installed pin");
    }

    /// Podman's report of the project container's ID: lowercase hex, the only
    /// form [`crate::pocket::is_safe_container_id`] accepts.
    const CONTAINER_ID: &str = "6e1f2c3d4b5a69788796a5b4c3d2e1f0a9b8c7d6e5f4a3b2c1d0e9f8a7b6c5d4";

    /// One `podman ps --format json` row for the project's container name.
    fn ps_row(id: &str) -> String {
        format!(r#"[{{"Id":"{CONTAINER_ID}","Names":["pockets-project-{id}"]}}]"#)
    }

    /// One `podman inspect` element for the project's container name. `owned`
    /// decides whether it carries the `dev.pockets.managed=project-<id>`
    /// label. Removal never uses a URL, so the port map is null.
    fn container_json(id: &str, owned: bool) -> String {
        let config = if owned {
            let key = pocket::OWNERSHIP_LABEL;
            format!(r#""Config":{{"Labels":{{"{key}":"project-{id}"}}}}"#)
        } else {
            r#""Config":{}"#.to_owned()
        };
        format!(
            r#"[{{"Id":"{CONTAINER_ID}","Name":"pockets-project-{id}","State":{{"Status":"running","Running":true}},{config},"NetworkSettings":{{"Ports":null}}}}]"#
        )
    }

    /// One `podman volume ls --format json` row for the project's data volume.
    fn volume_ls_row(id: &str) -> String {
        format!(r#"[{{"Name":"pockets-project-{id}-data"}}]"#)
    }

    /// One `podman volume inspect` result carrying this project's ownership
    /// label on its data volume.
    fn volume_inspect_json(id: &str) -> String {
        let key = pocket::OWNERSHIP_LABEL;
        format!(r#"[{{"Labels":{{"{key}":"project-{id}"}}}}]"#)
    }

    /// Writes an executable stand-in for `podman` that appends every
    /// invocation to `record` as one space-joined line, prints whatever `body`
    /// prints for the subcommand in `$1`, and exits 0. Only shell builtins are
    /// used: the script must not need any variable or external tool.
    fn fake_podman(dir: &Path, body: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let record = dir.join("invocations.txt");
        let script = format!(
            r#"#!/bin/sh
{{ printf '%s ' "$@"; printf '\n'; }} >> '{}'
{body}
exit 0
"#,
            record.display()
        );
        let bin = dir.join("fake-podman");
        std::fs::write(&bin, script).expect("write fake podman");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755))
                .expect("chmod fake podman");
        }
        (bin, record)
    }

    /// The recorded invocations in order, with the recorder's trailing
    /// separator trimmed so a full argument list compares verbatim.
    fn invocations(record: &Path) -> Vec<String> {
        let text = std::fs::read_to_string(record).expect("invocation record");
        text.lines()
            .map(|line| line.trim_end().to_owned())
            .collect()
    }

    #[tokio::test]
    async fn pending_working_manifest_cannot_change_installed_status_or_healthcheck() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::new(dir.path().join("projects"));
        let mut project = draft(&store);
        mark_built(&store, &mut project);
        let installed = project.installed_manifest().clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let expected_path = installed.web.healthcheck.clone();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 2048];
            let count = stream.read(&mut request).await.unwrap();
            let correct = String::from_utf8_lossy(&request[..count])
                .starts_with(&format!("GET {expected_path} "));
            let status = if correct { "200 OK" } else { "404 Not Found" };
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 {status}\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            correct
        });
        project.manifest.web.port = if installed.web.port == 9090 {
            8080
        } else {
            9090
        };
        project.manifest.web.healthcheck = "/pending-working-health".to_owned();
        project.source_digest = "c".repeat(64);
        store.save(&project).unwrap();
        let mut inspected: serde_json::Value =
            serde_json::from_str(&container_json(&project.id, true)).unwrap();
        inspected[0]["NetworkSettings"]["Ports"] = serde_json::json!({
            (format!("{}/tcp", installed.web.port)): [
                {"HostIp": "127.0.0.1", "HostPort": port.to_string()}
            ]
        });
        let script = format!(
            "case \"$1\" in\nps) printf '%s' '{}' ;;\ninspect) printf '%s' '{}' ;;\nesac",
            ps_row(&project.id),
            inspected
        );
        let (bin, calls) = fake_podman(dir.path(), &script);
        let view = status(&store, &bin, &project.id).await.unwrap();
        assert!(
            view.ready,
            "pending source must not change installed readiness"
        );
        assert_eq!(view.status.url, Some(format!("http://127.0.0.1:{port}")));
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(2), server)
                .await
                .unwrap()
                .unwrap()
        );
        assert!(invocations(&calls)
            .iter()
            .all(|line| line.starts_with("ps ") || line.starts_with("inspect ")));
    }

    /// A draft never reached the engine, so deleting it is a pure store
    /// operation: no binary is handed in at all, and the stand-in — which
    /// fails any call it is asked to make — must stay entirely uninvoked.
    #[tokio::test]
    async fn delete_of_an_unbuilt_draft_never_touches_the_engine() {
        let dir = tempfile::TempDir::new().expect("temp store root");
        let store = Store::new(dir.path().join("projects"));
        let draft = draft(&store);
        let project_dir = store.root().join(&draft.id);
        assert!(project_dir.is_dir(), "the draft owns its directory");

        // The stand-in would fail any call and record it; with no binary
        // handed to the delete at all, its record must stay nonexistent.
        let (_bin, record) = fake_podman(
            dir.path(),
            "echo 'an unbuilt delete must not call the engine' >&2; exit 1",
        );
        delete(&store, None, &draft.id, async { Ok(()) })
            .await
            .expect("an unbuilt project is deletable");

        assert!(
            !record.exists(),
            "an unbuilt delete must run no podman command at all: {:?}",
            std::fs::read_to_string(&record).unwrap_or_default()
        );
        assert!(
            !project_dir.exists(),
            "the record and its reserved source directory must be gone"
        );
        assert!(
            store.load(&draft.id).is_err(),
            "a deleted project must not load"
        );
    }

    #[tokio::test]
    async fn failed_runtime_settings_cleanup_leaves_the_project_delete_retryable() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path().join("projects"));
        let project = draft(&store);
        let error = delete(&store, None, &project.id, async {
            Err("Keychain denied access".into())
        })
        .await
        .unwrap_err();
        assert_eq!(error, "Keychain denied access");
        assert_eq!(store.load(&project.id).unwrap(), project);
        delete(&store, None, &project.id, async { Ok(()) })
            .await
            .unwrap();
        assert!(store.load(&project.id).is_err());
    }

    /// An unknown id is the store's problem, not the engine's: the record is
    /// loaded first, so both a malformed id and a well-formed id with no
    /// directory fail with the store's actionable error and nothing else is
    /// consulted or changed.
    #[tokio::test]
    async fn delete_of_an_unknown_or_malformed_id_changes_nothing() {
        let dir = tempfile::TempDir::new().expect("temp store root");
        let root = dir.path().join("projects");
        let store = Store::new(root.clone());
        let kept = draft(&store);

        let (bin, record) = fake_podman(
            dir.path(),
            "echo 'an unknown id must not call the engine' >&2; exit 1",
        );

        let err = delete(&store, Some(&bin), "not-a-project-id", async { Ok(()) })
            .await
            .expect_err("a malformed id must be refused");
        assert!(err.contains("valid project id"), "got {err}");

        let missing = "c".repeat(32);
        let err = delete(&store, Some(&bin), &missing, async { Ok(()) })
            .await
            .expect_err("an id with no record must be refused");
        assert!(err.contains("could not be read"), "got {err}");

        assert!(!record.exists(), "no engine call may precede a record");
        assert_eq!(
            store.load(&kept.id).expect("untouched record"),
            kept,
            "a refused delete must leave every other project alone"
        );
        assert!(root.join(&kept.id).is_dir());
    }

    /// The full teardown order for a built record: owned container, then data
    /// volume, then the record directory with its source snapshot inside — and
    /// the image deliberately untouched, so no `rmi` may ever appear.
    #[tokio::test]
    async fn delete_of_a_built_project_removes_container_then_volume_then_record() {
        let dir = tempfile::TempDir::new().expect("temp store root");
        let store = Store::new(dir.path().join("projects"));
        let mut built = draft(&store);
        mark_built(&store, &mut built);
        let id = built.id.clone();
        let project_dir = store.root().join(&id);
        let volume = format!("pockets-project-{id}-data");
        std::fs::write(
            store.source_path(&id).expect("source path").join("main.go"),
            b"package main",
        )
        .expect("source snapshot fixture");

        let script = [
            format!(r#"if [ "$1" = "ps" ]; then printf '{}'; fi"#, ps_row(&id)),
            format!(
                r#"if [ "$1" = "inspect" ]; then printf '{}'; fi"#,
                container_json(&id, true)
            ),
            format!(
                r#"if [ "$1" = "volume" ] && [ "$2" = "ls" ]; then printf '{}'; fi"#,
                volume_ls_row(&id)
            ),
            format!(
                r#"if [ "$1" = "volume" ] && [ "$2" = "inspect" ]; then printf '{}'; fi"#,
                volume_inspect_json(&id)
            ),
        ]
        .join("\n");
        let (bin, record) = fake_podman(dir.path(), &script);

        delete(&store, Some(&bin), &id, async {
            assert!(project_dir.is_dir());
            assert!(
                invocations(&record).contains(&format!("volume rm {volume}")),
                "volume must be removed before clearing settings"
            );
            Ok(())
        })
        .await
        .expect("built delete succeeds");

        assert_eq!(
            invocations(&record),
            vec![
                format!("ps --all --filter name=^pockets-project-{id}$ --format json"),
                format!("inspect {CONTAINER_ID}"),
                format!("rm -f {CONTAINER_ID}"),
                format!("volume ls --filter name=^{volume}$ --format json"),
                format!("volume inspect {volume}"),
                format!("volume rm {volume}"),
                format!("network ls --filter name=^pockets-offline-{id}$ --format {{{{.Name}}}}"),
            ],
            "container first, volume second, offline network check third, image untouched"
        );
        assert!(!project_dir.exists(), "the record directory must be gone");
        assert!(store.load(&id).is_err(), "a deleted project must not load");
    }

    /// Teardown runs before the record goes, so a refusal in the engine — here
    /// a foreign container squatting on the managed name — leaves the
    /// authoritative record exactly as it was and the delete retryable.
    #[tokio::test]
    async fn a_refused_teardown_leaves_the_record_in_place_for_a_retry() {
        let dir = tempfile::TempDir::new().expect("temp store root");
        let store = Store::new(dir.path().join("projects"));
        let mut built = draft(&store);
        mark_built(&store, &mut built);
        let id = built.id.clone();
        let project_dir = store.root().join(&id);

        let script = [
            format!(r#"if [ "$1" = "ps" ]; then printf '{}'; fi"#, ps_row(&id)),
            format!(
                r#"if [ "$1" = "inspect" ]; then printf '{}'; fi"#,
                container_json(&id, false)
            ),
        ]
        .join("\n");
        let (bin, record) = fake_podman(dir.path(), &script);

        let err = delete(&store, Some(&bin), &id, async { Ok(()) })
            .await
            .expect_err("a foreign container must block the delete");
        assert!(err.contains("refusing"), "got {err}");

        assert_eq!(
            store.load(&id).expect("the record must survive"),
            built,
            "a refused teardown must leave the record byte-for-byte intact"
        );
        assert!(project_dir.is_dir(), "nothing is deleted out of order");

        let calls = invocations(&record);
        assert!(
            !calls.iter().any(|line| line.starts_with("rm")),
            "the refusal must stop before any removal: {calls:?}"
        );
        assert!(
            !calls.iter().any(|line| line.starts_with("volume")),
            "a refused container must stop the whole teardown: {calls:?}"
        );
    }

    #[test]
    fn mark_previewed_requires_built_and_survives_store_reopen_preserving_identity() {
        let dir = tempfile::TempDir::new().expect("temp store root");
        let root = dir.path().join("projects");
        let store = Store::new(root.clone());

        // Never built: marking a preview is refused with a build-first
        // error, and the refusal leaves the draft untouched on disk.
        let unbuilt = draft(&store);
        let err = mark_previewed(&store, &unbuilt.id)
            .expect_err("unbuilt mark_previewed must be refused");
        assert!(
            err.contains("not been built"),
            "unbuilt refusal must be build-first, got {err}"
        );
        assert_eq!(
            store.load(&unbuilt.id).expect("record"),
            unbuilt,
            "a refused mark_previewed must not change the record"
        );

        // Built saved fixture: the mark persists, and a brand-new Store
        // over the same root must observe exactly the one allowed field
        // change. The `Installed` phase the successful build committed —
        // and the id, manifest, image id, and every source summary field
        // — are all preserved verbatim.
        let mut built = draft(&store);
        mark_built(&store, &mut built);
        let id = built.id.clone();

        let previewed = mark_previewed(&store, &id).expect("mark previewed");
        assert!(previewed.previewed);

        let reopened = Store::new(root);
        let reloaded = reopened.load(&id).expect("load after reopen");
        let mut expected = built.clone();
        expected.previewed = true;
        assert_eq!(reloaded, expected);
        assert_eq!(reloaded.phase, Phase::Installed);
        assert_eq!(reloaded.id, built.id);
        assert_eq!(reloaded.manifest, built.manifest);
        assert_eq!(reloaded.built_image_id, built.built_image_id);
        assert_eq!(reloaded.summary(), built.summary());
    }

    #[test]
    fn memory_budget_warning_flags_oversubscribed_pocket_and_clears_with_headroom() {
        let dir = tempfile::TempDir::new().expect("temp store root");
        let store = Store::new(dir.path().join("projects"));
        let mut project = draft(&store);
        project.memory_limit_bytes = Some(6 * 1024 * 1024 * 1024);

        let mut small_vm = engine::RuntimeCapabilities::empty(EngineKind::Podman);
        small_vm.memory_bytes = Some(4 * 1024 * 1024 * 1024);
        small_vm.vm_isolated = true;

        let warn = project_memory_budget_warning(
            &store,
            &project,
            EngineKind::Podman,
            &small_vm,
            OtherRunningMemory::default(),
        )
        .expect("6 GiB Pocket on 4 GiB VM must warn");
        assert!(warn.contains("6.0 GiB"), "got {warn}");
        assert!(warn.contains("exceeds"), "got {warn}");
        assert!(warn.contains("podman machine set --memory"), "got {warn}");

        let mut large_vm = engine::RuntimeCapabilities::empty(EngineKind::Podman);
        large_vm.memory_bytes = Some(12 * 1024 * 1024 * 1024);
        large_vm.vm_isolated = true;

        assert!(
            project_memory_budget_warning(
                &store,
                &project,
                EngineKind::Podman,
                &large_vm,
                OtherRunningMemory::default(),
            )
            .is_none(),
            "6 GiB Pocket on 12 GiB VM should have ample headroom"
        );

        // Starting a 6 GiB Pocket on a 12 GiB VM while another running Pocket
        // is already configured for 8 GiB (even if currently idle at 512 MiB)
        // must warn because combined configured limits (14 GiB) exceed 12 GiB.
        let combined_warn = project_memory_budget_warning(
            &store,
            &project,
            EngineKind::Podman,
            &large_vm,
            OtherRunningMemory {
                count: 1,
                usage_bytes: 512 * 1024 * 1024,
                limit_bytes: 8 * 1024 * 1024 * 1024,
            },
        )
        .expect("combined 14 GiB limits on 12 GiB VM must warn");
        assert!(combined_warn.contains("14.0 GiB"), "got {combined_warn}");
        assert!(
            combined_warn.contains("1 other running Pocket"),
            "got {combined_warn}"
        );
    }

    #[test]
    fn apply_memory_overrides_targets_individual_services_without_inflating_others() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let yaml = r#"
apiVersion: pockets.dev/v1alpha2
kind: Pocket
metadata:
  id: immich
  name: Immich
  version: 1.0.0
  description: Photo library.
compatibility:
  architectures: [arm64, amd64]
compose:
  file: compose.yaml
  entrypoint:
    service: immich-server
    port: 2283
    healthcheck: /api/server/ping
"#;
        let compose = r#"
services:
  immich-server:
    image: ghcr.io/immich-app/immich-server:v1.132.0
    mem_limit: 2g
  immich-machine-learning:
    image: ghcr.io/immich-app/immich-machine-learning:v1.132.0
    mem_limit: 4g
  database:
    image: ghcr.io/immich-app/postgres:14
    mem_limit: 2g
  redis:
    image: docker.io/valkey/valkey:9
    mem_limit: 512m
"#;
        std::fs::write(dir.path().join("compose.yaml"), compose).unwrap();
        let manifest = crate::manifest::parse_manifest(yaml).expect("manifest");
        let mut plan = crate::compose::compile_app_plan(
            &manifest,
            dir.path(),
            &Default::default(),
            crate::compose::CompileMode::StaticValidation,
        )
        .expect("plan");

        let summary = crate::projects::SourceSummary {
            files: vec!["pocket.yaml".into(), "compose.yaml".into()],
            total_bytes: 256,
            containerfile: "# compose\n".into(),
            source_digest: "a".repeat(64),
        };
        let mut project = Project::new(manifest, summary).expect("project");
        project
            .service_memory_limits
            .insert("immich-machine-learning".into(), 6 * 1024 * 1024 * 1024);

        apply_memory_overrides(&project, &mut plan);
        assert_eq!(
            plan.services["immich-machine-learning"]
                .resources
                .memory_bytes,
            6 * 1024 * 1024 * 1024
        );
        assert_eq!(
            plan.services["redis"].resources.memory_bytes,
            512 * 1024 * 1024
        );
        assert_eq!(
            plan.total_memory_bytes(),
            (2 * 1024 + 6 * 1024 + 2 * 1024 + 512) * 1024 * 1024
        );
    }
}
