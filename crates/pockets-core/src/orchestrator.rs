//! Multi-service container orchestrator driving [`AppPlan`] across Podman and Docker.
//!
//! Coordinates per-Pocket isolated bridge networks, DNS service aliases,
//! prebuilt image pulls + local builds with immutable `sha256:` digest pinning,
//! topological DAG startup with `started` / `healthy` / `completed` waits,
//! automatic partial-failure rollback, `Degraded` status reporting, reverse-DAG
//! graceful shutdown, per-service + combined logs, and clean teardown.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::app_plan::{
    AppPlan, ServiceHealthcheckPlan, ServiceImageSource, ServiceMount, ServicePlan,
};
use crate::builder::BuildProgressHandle;
use crate::engine::{BuildSpec, ContainerRuntime, EngineKind, NetworkCreateSpec};
use crate::manifest::{DependencyCondition, FolderAccess, RestartPolicy, VolumeType};
use crate::pocket::{
    self, PocketState, PocketStatus, MANAGED_NAME_PREFIX, MANAGED_OWNERSHIP_PREFIX, OWNERSHIP_LABEL,
};
use crate::projects::{validate_project_id, NetworkMode};
use crate::storage_grants::ResolvedPlanGrants;

/// Label recording which logical service inside a multi-service Pocket owns a container.
pub const SERVICE_LABEL: &str = "dev.pockets.service";
/// Label recording which logical volume name inside a Pocket owns a named volume.
pub const VOLUME_LABEL: &str = "dev.pockets.volume";

const LOOPBACK_IP: &str = "127.0.0.1";
const DEPENDENCY_WAIT_TIMEOUT: Duration = Duration::from_secs(90);
const DEPENDENCY_POLL_INTERVAL: Duration = Duration::from_millis(500);
const SINGLE_SERVICE_READY_TIMEOUT: Duration = Duration::from_secs(30);
const MULTI_SERVICE_READY_TIMEOUT: Duration = Duration::from_secs(90);
const READY_POLL_INTERVAL: Duration = Duration::from_millis(500);
const READY_INSPECT_EVERY_POLLS: u32 = 4;
const CRASH_LOOP_RESTART_THRESHOLD: u32 = 2;
/// Inactivity stall timeout for an image pull: resets whenever the engine emits
/// output so large multi-GB images on slower links are never killed while progressing.
const IMAGE_PULL_STALL_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Per-service runtime status surfaced inside [`crate::PocketView::services`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceStatusView {
    pub name: String,
    pub state: ServiceRunState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health: Option<String>,
    pub is_entrypoint: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ServiceRunState {
    Running,
    Starting,
    Stopped,
    Completed,
    Unhealthy,
    Restarting,
}

/// Combined status of a multi-service Pocket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiServiceStatus {
    pub status: PocketStatus,
    pub services: Vec<ServiceStatusView>,
}

/// Deterministic container name for one service in a multi-service Pocket.
pub fn service_container_name(project_id: &str, service_name: &str) -> String {
    format!("{MANAGED_NAME_PREFIX}{project_id}-{service_name}")
}

/// Deterministic ownership label value shared by all containers/volumes/networks of a Pocket.
pub fn project_ownership_value(project_id: &str) -> String {
    format!("{MANAGED_OWNERSHIP_PREFIX}{project_id}")
}

/// Deterministic managed volume name for one volume in a `v1alpha2` / multi-service Pocket.
pub fn service_volume_name(project_id: &str, volume_name: &str) -> String {
    format!("{MANAGED_NAME_PREFIX}{project_id}-{volume_name}")
}

/// Deterministic primary isolated bridge network name for a multi-service Pocket.
pub fn primary_network_name(project_id: &str) -> String {
    format!("pockets-net-{project_id}")
}

/// Deterministic named internal network name for a multi-service Pocket.
pub fn named_network_name(project_id: &str, net_name: &str) -> String {
    if net_name == "default" {
        primary_network_name(project_id)
    } else {
        format!("pockets-net-{project_id}-{net_name}")
    }
}

/// Builds local services and pulls prebuilt images for every service in `plan`,
/// returning pinned `sha256:<64 hex>` digests per service plus the primary
/// entrypoint image ID.
pub async fn prepare_plan_images(
    rt: &ContainerRuntime,
    project_id: &str,
    plan: &AppPlan,
    staged_snapshot_dir: &Path,
    output_dir: &Path,
    progress: &BuildProgressHandle,
) -> Result<(String, BTreeMap<String, String>), String> {
    validate_project_id(project_id)?;
    let mut service_images = BTreeMap::new();

    // Pre-inspect uncached prebuilt images so we can report total expected download
    // size before starting pulls and feed layer sizes into live pull progress.
    let mut prebuilt_manifests = HashMap::new();
    let mut uncached_prebuilt: Vec<String> = Vec::new();
    for svc_name in &plan.startup_order {
        if let Some(svc) = plan.services.get(svc_name) {
            if let ServiceImageSource::Prebuilt { image } = &svc.source {
                if !uncached_prebuilt.contains(image)
                    && !rt.image_exists(image).await.unwrap_or(false)
                {
                    uncached_prebuilt.push(image.clone());
                }
            }
        }
    }
    if !uncached_prebuilt.is_empty() {
        let mut total_download = 0u64;
        let mut known_images = 0usize;
        for img in &uncached_prebuilt {
            if let Some(summary) = rt.inspect_remote_image_manifest(img).await {
                total_download = total_download.saturating_add(summary.total_bytes);
                known_images += 1;
                prebuilt_manifests.insert(img.clone(), summary);
            }
        }
        if known_images > 1 && total_download > 0 {
            progress.append_line(&format!(
                "[pockets] Estimated download: ~{} across {} images.",
                crate::builder::format_download_bytes(total_download),
                known_images
            ));
        }
    }

    let total_services = plan.startup_order.len();
    for (idx, svc_name) in plan.startup_order.iter().enumerate() {
        let svc_index = idx + 1;
        let svc = plan
            .services
            .get(svc_name)
            .ok_or_else(|| format!("service {svc_name:?} missing from AppPlan"))?;
        match &svc.source {
            ServiceImageSource::Prebuilt { image } => {
                progress.set_step(&format!(
                    "Preparing `{svc_name}` ({svc_index}/{total_services})"
                ));
                progress.append_line(&format!(
                    "[pockets] Preparing image for service `{svc_name}` ({image}) [{svc_index}/{total_services}]..."
                ));
                if rt.image_exists(image).await.unwrap_or(false) {
                    progress.append_line(&format!(
                        "[pockets] Image {image} is already cached locally."
                    ));
                } else {
                    let manifest_hint = prebuilt_manifests.get(image);
                    if let Some(hint) = manifest_hint {
                        let size_text = crate::builder::format_download_bytes(hint.total_bytes);
                        progress
                            .set_step(&format!("Pulling `{svc_name}` ({image} · ~{size_text})"));
                        progress.append_line(&format!(
                            "[pockets] Pulling {image} (~{size_text}, {} layers)...",
                            hint.layer_count
                        ));
                    } else {
                        progress.set_step(&format!("Pulling `{svc_name}` ({image})"));
                        progress.append_line(&format!("[pockets] Pulling {image}..."));
                    }
                    rt.pull_image_with_progress(
                        image,
                        IMAGE_PULL_STALL_TIMEOUT,
                        Some(svc_name.as_str()),
                        manifest_hint,
                        progress,
                    )
                    .await
                    .map_err(|e| {
                        format!("Could not pull image {image:?} for service {svc_name:?}: {e}")
                    })?;
                }
                let (image_id, image_size) =
                    rt.image_inspect_id_and_size(image).await.map_err(|e| {
                        format!(
                            "Could not pin image digest for service {svc_name:?} ({image}): {e}"
                        )
                    })?;
                if let Some(bytes) = image_size {
                    progress.append_line(&format!(
                        "[pockets] Pinned `{svc_name}` -> {image_id} ({})",
                        format_image_bytes(bytes)
                    ));
                } else {
                    progress.append_line(&format!("[pockets] Pinned `{svc_name}` -> {image_id}"));
                }
                service_images.insert(svc_name.clone(), image_id);
            }
            ServiceImageSource::LocalBuild {
                context,
                containerfile,
                target,
                build_args,
            } => {
                progress.set_step(&format!(
                    "Building `{svc_name}` ({svc_index}/{total_services})"
                ));
                progress.append_line(&format!(
                    "[pockets] Building image for service `{svc_name}` [{svc_index}/{total_services}]..."
                ));
                let ctx_clean = context.trim_start_matches("./").trim_end_matches('/');
                let ctx_dir = if ctx_clean.is_empty() || ctx_clean == "." {
                    staged_snapshot_dir.to_path_buf()
                } else {
                    staged_snapshot_dir.join(ctx_clean)
                };
                if !ctx_dir.is_dir() {
                    return Err(format!(
                        "Build context {context:?} for service {svc_name:?} is missing from the snapshot."
                    ));
                }
                let cf_path = resolve_containerfile_path(&ctx_dir, containerfile.as_deref())?;
                let iidfile = output_dir.join(format!("image-{svc_name}.iid"));
                let tag = format!("localhost/pockets-managed-{project_id}-{svc_name}:build");
                let spec = BuildSpec {
                    context: ctx_dir,
                    containerfile: cf_path,
                    tag,
                    iidfile,
                    target: target.clone(),
                    build_args: build_args.clone(),
                };
                let build_started = Instant::now();
                let image_id = rt
                    .build_image(&spec, progress)
                    .await
                    .map_err(|e| format!("Build failed for service {svc_name:?}: {e}"))?;
                progress.append_line(&format!(
                    "[pockets] Built `{svc_name}` -> {image_id} in {}",
                    crate::builder::format_elapsed(build_started.elapsed())
                ));
                service_images.insert(svc_name.clone(), image_id);
            }
        }
    }

    let primary_image = service_images
        .get(&plan.entrypoint.service)
        .cloned()
        .ok_or_else(|| {
            format!(
                "Entrypoint service {:?} has no prepared image digest.",
                plan.entrypoint.service
            )
        })?;
    Ok((primary_image, service_images))
}

fn resolve_containerfile_path(ctx_dir: &Path, explicit: Option<&str>) -> Result<PathBuf, String> {
    if let Some(name) = explicit {
        let p = ctx_dir.join(name.trim_start_matches("./"));
        if p.is_file() {
            return Ok(p);
        }
        return Err(format!(
            "Declared Containerfile/Dockerfile {name:?} was not found in build context."
        ));
    }
    for candidate in ["Containerfile", "Dockerfile"] {
        let p = ctx_dir.join(candidate);
        if p.is_file() {
            return Ok(p);
        }
    }
    Err("No Containerfile or Dockerfile found in service build context.".to_owned())
}

fn format_image_bytes(bytes: u64) -> String {
    const KB: f64 = 1000.0;
    const MB: f64 = 1_000_000.0;
    const GB: f64 = 1_000_000_000.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Starts all services of a multi-service Pocket in topological DAG order,
/// waiting on `started` / `healthy` / `completed` dependencies and rolling back
/// any started containers if any required service fails to start.
#[allow(clippy::too_many_arguments)]
pub async fn start_plan(
    rt: &ContainerRuntime,
    project_id: &str,
    plan: &AppPlan,
    service_images: &BTreeMap<String, String>,
    entrypoint_host_port: u16,
    runtime_values: &BTreeMap<String, String>,
    resolved_grants: &ResolvedPlanGrants,
    snapshot_dir: &Path,
    network_mode: NetworkMode,
    staging_dir: &Path,
) -> Result<MultiServiceStatus, String> {
    validate_project_id(project_id)?;
    if network_mode == NetworkMode::Offline && rt.kind() == EngineKind::Docker {
        return Err(
            "Offline network isolation is not yet verified safe on Docker. Keep this Docker \
             Pocket on Standard mode, or run offline-only Pockets on Podman."
                .to_owned(),
        );
    }

    // Pre-flight required external folder grants before creating any container.
    for (folder_name, folder_plan) in &plan.external_folders {
        if folder_plan.required && !resolved_grants.external_folders.contains_key(folder_name) {
            return Err(format!(
                "External folder {folder_name:?} ({}) must be granted before starting this Pocket.",
                folder_plan.description
            ));
        }
    }

    // Ensure networks & managed volumes exist and are owned by Pockets.
    ensure_plan_networks(rt, project_id, plan, network_mode).await?;
    ensure_plan_volumes(rt, project_id, plan).await?;

    // Clear any stale exited containers from previous runs so fresh recreation is clean.
    let current = inspect_plan(rt, project_id, plan).await?;
    if current.status.state == PocketState::Running {
        return Ok(current);
    }
    if current.status.state == PocketState::Degraded {
        // Cleanly stop degraded remnants before a fresh coordinated DAG start.
        stop_plan(rt, project_id, plan).await?;
    } else {
        remove_stopped_plan_containers(rt, project_id, plan).await?;
    }

    // Pre-validate every service image digest before starting any container so
    // a missing digest never orphans upstream services.
    for svc_name in &plan.startup_order {
        if !plan.services.contains_key(svc_name) {
            return Err(format!("service {svc_name:?} missing from AppPlan"));
        }
        if !service_images.contains_key(svc_name) {
            return Err(format!(
                "Missing pinned image digest for service {svc_name:?}; rebuild the Pocket."
            ));
        }
    }

    // Clear stale Podman scope secrets before launching fresh containers.
    if rt.kind() == EngineKind::Podman {
        let scope = crate::runtime_env::Scope::new(
            project_id,
            crate::runtime_settings::Environment::Installed,
        )?;
        let _ = crate::runtime_env::clear(rt.binary(), &scope).await;
    }

    let ownership = project_ownership_value(project_id);
    let mut started_containers: Vec<(String, u32)> = Vec::new();

    for svc_name in &plan.startup_order {
        let svc = plan
            .services
            .get(svc_name)
            .ok_or_else(|| format!("service {svc_name:?} missing from AppPlan"))?;
        let image_id = service_images.get(svc_name).ok_or_else(|| {
            format!("Missing pinned image digest for service {svc_name:?}; rebuild the Pocket.")
        })?;

        // 1. Wait on upstream dependencies. When a dependency declares its own
        //    container healthcheck (e.g. Postgres `pg_isready` or Valkey `ping`),
        //    promote short-form `depends_on` (`Started`) to `Healthy` so
        //    dependents don't race against database initialization or a
        //    crash-looping upstream service.
        for (dep_name, cond) in &svc.depends_on {
            let dep_svc = plan.services.get(dep_name);
            let effective_cond = effective_dependency_condition(*cond, dep_svc);
            if let Err(err) = wait_for_dependency(
                rt,
                project_id,
                dep_name,
                dep_svc,
                effective_cond,
                DEPENDENCY_WAIT_TIMEOUT,
            )
            .await
            {
                rollback_started(rt, project_id, plan, &started_containers).await;
                return Err(err);
            }
        }

        // 2. Launch this service container.
        let cname = service_container_name(project_id, svc_name);
        let launch_res = launch_service_container(
            rt,
            project_id,
            svc,
            image_id,
            &ownership,
            entrypoint_host_port,
            plan.entrypoint.port,
            runtime_values,
            resolved_grants,
            snapshot_dir,
            staging_dir,
        )
        .await;

        if let Err(err) = launch_res {
            let log_tail = rt
                .container_logs(&cname, 40)
                .await
                .ok()
                .filter(|s| !s.trim().is_empty());
            let _ = rt.remove_container(&cname, true).await;
            rollback_started(rt, project_id, plan, &started_containers).await;
            return Err(match log_tail {
                Some(tail) => {
                    format!("Service {svc_name:?} failed to start: {err}\nRecent logs:\n{tail}")
                }
                None => format!("Service {svc_name:?} failed to start: {err}"),
            });
        }
        started_containers.push((cname, svc.stop_grace_period_secs));
    }

    // 3. Inspect and verify entrypoint loopback URL + HTTP healthcheck.
    let status = match inspect_plan(rt, project_id, plan).await {
        Ok(s) => s,
        Err(err) => {
            rollback_started(rt, project_id, plan, &started_containers).await;
            return Err(err);
        }
    };
    let Some(url) = status.status.url.clone() else {
        rollback_started(rt, project_id, plan, &started_containers).await;
        return Err(format!(
            "Entrypoint service {:?} started without a verified 127.0.0.1 loopback mapping.",
            plan.entrypoint.service
        ));
    };

    let ready_timeout = if plan.is_multi_service {
        MULTI_SERVICE_READY_TIMEOUT
    } else {
        SINGLE_SERVICE_READY_TIMEOUT
    };
    if let Err(err) = wait_for_entrypoint_ready(rt, project_id, plan, &url, ready_timeout).await {
        rollback_started(rt, project_id, plan, &started_containers).await;
        return Err(err);
    }

    inspect_plan(rt, project_id, plan).await
}

/// Stops all services of a multi-service Pocket in reverse topological order,
/// honoring per-service stop grace periods so databases flush cleanly.
pub async fn stop_plan(
    rt: &ContainerRuntime,
    project_id: &str,
    plan: &AppPlan,
) -> Result<MultiServiceStatus, String> {
    validate_project_id(project_id)?;
    let ownership = project_ownership_value(project_id);

    for svc_name in plan.shutdown_order() {
        let cname = service_container_name(project_id, &svc_name);
        let grace = plan
            .services
            .get(&svc_name)
            .map_or(5, |s| s.stop_grace_period_secs);
        if let Some(inspected) = inspect_owned_service(rt, &cname, &ownership).await? {
            if inspected.running || inspected.restarting {
                rt.stop_container(&inspected.id, grace).await?;
            }
            rt.remove_container(&inspected.id, inspected.restarting)
                .await?;
        }
    }

    if rt.kind() == EngineKind::Podman {
        let scope = crate::runtime_env::Scope::new(
            project_id,
            crate::runtime_settings::Environment::Installed,
        )?;
        let _ = crate::runtime_env::clear(rt.binary(), &scope).await;
    }

    remove_owned_plan_networks(rt, project_id, plan).await;
    inspect_plan(rt, project_id, plan).await
}

/// Stops and removes every installed container of a Pocket, whichever version
/// created it, along with their injected secrets. Volumes are never touched.
pub(crate) async fn remove_project_containers(
    rt: &ContainerRuntime,
    project_id: &str,
) -> Result<(), String> {
    validate_project_id(project_id)?;
    let ownership = project_ownership_value(project_id);
    let single = format!("{MANAGED_NAME_PREFIX}{project_id}");
    let services = format!("{single}-");
    for row in rt.list_containers(Some(&format!("^{single}"))).await? {
        let Some(name) = row
            .names
            .iter()
            .map(|name| name.trim_start_matches('/'))
            .find(|name| *name == single || name.starts_with(&services))
        else {
            continue;
        };
        if let Some(found) = inspect_owned_service(rt, name, &ownership).await? {
            if found.running || found.restarting {
                rt.stop_container(&found.id, 10).await?;
            }
            rt.remove_container(&found.id, true).await?;
        }
    }
    if rt.kind() == EngineKind::Podman {
        let scope = crate::runtime_env::Scope::new(
            project_id,
            crate::runtime_settings::Environment::Installed,
        )?;
        let _ = crate::runtime_env::clear(rt.binary(), &scope).await;
    }
    Ok(())
}

/// Stops all containers, removes owned networks and **managed** volumes,
/// leaving user-selected host storage and external folders untouched.
pub async fn delete_plan_resources(
    rt: &ContainerRuntime,
    project_id: &str,
    plan: &AppPlan,
) -> Result<(), String> {
    validate_project_id(project_id)?;
    let _ = stop_plan(rt, project_id, plan).await?;
    let ownership = project_ownership_value(project_id);

    for (vol_name, vol_plan) in &plan.volumes {
        if vol_plan.volume_type != VolumeType::Managed {
            continue;
        }
        let engine_vol = service_volume_name(project_id, vol_name);
        let filter = format!("^{engine_vol}$");
        let existing = rt.volume_list(Some(&filter)).await?;
        if existing.iter().any(|v| v == &engine_vol) {
            let meta = rt.volume_inspect(&engine_vol).await?;
            if meta.labels.get(OWNERSHIP_LABEL).map(String::as_str) != Some(ownership.as_str()) {
                return Err(format!(
                    "Volume {engine_vol:?} is not labelled as managed by this Pocket; refusing to remove."
                ));
            }
            rt.volume_remove(&engine_vol).await?;
        }
    }

    // Remove locally built service image tags (best effort; never remove shared prebuilt base images).
    for (svc_name, svc) in &plan.services {
        if matches!(svc.source, ServiceImageSource::LocalBuild { .. }) {
            let tag = format!("localhost/pockets-managed-{project_id}-{svc_name}:build");
            let _ = crate::runtime::run(rt.binary(), &["rmi", &tag]).await;
        }
    }
    Ok(())
}

/// Reconciles live state of every service in `plan` from the container runtime.
pub async fn inspect_plan(
    rt: &ContainerRuntime,
    project_id: &str,
    plan: &AppPlan,
) -> Result<MultiServiceStatus, String> {
    validate_project_id(project_id)?;
    let ownership = project_ownership_value(project_id);
    let mut service_views = Vec::with_capacity(plan.startup_order.len());
    let mut running_count = 0usize;
    let mut restarting_count = 0usize;
    let mut degraded_reasons = Vec::new();
    let mut entrypoint_url: Option<String> = None;

    for svc_name in &plan.startup_order {
        let cname = service_container_name(project_id, svc_name);
        let is_ep = svc_name == &plan.entrypoint.service;
        let is_init = is_init_only_service(plan, svc_name);

        let inspected = inspect_owned_service(rt, &cname, &ownership).await?;
        let (state, health) = match inspected {
            None => {
                if !is_init {
                    degraded_reasons.push(format!("{svc_name} is stopped"));
                }
                (ServiceRunState::Stopped, None)
            }
            Some(info) => {
                if info.restarting {
                    restarting_count += 1;
                    degraded_reasons.push(format!("{svc_name} is restarting"));
                    (ServiceRunState::Restarting, info.health_status)
                } else if info.running {
                    running_count += 1;
                    if is_ep {
                        entrypoint_url = info
                            .loopback_port
                            .map(|p| format!("http://{LOOPBACK_IP}:{p}"));
                    }
                    match info.health_status.as_deref() {
                        Some("unhealthy") => {
                            degraded_reasons.push(format!("{svc_name} is unhealthy"));
                            (ServiceRunState::Unhealthy, info.health_status)
                        }
                        Some("starting") => (ServiceRunState::Starting, info.health_status),
                        _ => (ServiceRunState::Running, info.health_status),
                    }
                } else if is_init && info.exit_code == Some(0) {
                    (ServiceRunState::Completed, info.health_status)
                } else {
                    if !is_init {
                        degraded_reasons.push(format!("{svc_name} exited"));
                    }
                    (ServiceRunState::Stopped, info.health_status)
                }
            }
        };

        service_views.push(ServiceStatusView {
            name: svc_name.clone(),
            state,
            health,
            is_entrypoint: is_ep,
        });
    }

    let overall_state = if running_count == 0 && restarting_count == 0 {
        PocketState::Stopped
    } else if degraded_reasons.is_empty() && entrypoint_url.is_some() {
        PocketState::Running
    } else {
        PocketState::Degraded
    };

    let message = match overall_state {
        PocketState::Running => format!(
            "Running ({}/{} services healthy).",
            running_count,
            plan.services.len()
        ),
        PocketState::Stopped => "Stopped.".to_owned(),
        PocketState::Degraded => {
            if degraded_reasons.is_empty() {
                "Degraded: entrypoint has no verified loopback mapping.".to_owned()
            } else {
                format!("Degraded: {}.", degraded_reasons.join(", "))
            }
        }
    };

    Ok(MultiServiceStatus {
        status: PocketStatus {
            state: overall_state,
            url: if overall_state == PocketState::Stopped {
                None
            } else {
                entrypoint_url
            },
            message,
        },
        services: service_views,
    })
}

/// Fetches recent logs for a single service or combined across all services.
pub async fn logs_plan(
    rt: &ContainerRuntime,
    project_id: &str,
    plan: &AppPlan,
    service: Option<&str>,
    tail: u32,
) -> Result<String, String> {
    validate_project_id(project_id)?;
    let ownership = project_ownership_value(project_id);
    let capped = tail.clamp(1, pocket::MAX_LOG_TAIL);

    if let Some(svc_name) = service {
        if !plan.services.contains_key(svc_name) {
            return Err(format!("Unknown service {svc_name:?} in this Pocket."));
        }
        let cname = service_container_name(project_id, svc_name);
        let Some(info) = inspect_owned_service(rt, &cname, &ownership).await? else {
            return Ok(String::new());
        };
        return rt.container_logs(&info.id, capped).await;
    }

    let per_service_tail = (capped / (plan.services.len().max(1) as u32)).max(25);
    let mut combined = String::new();
    for svc_name in &plan.startup_order {
        let cname = service_container_name(project_id, svc_name);
        if let Some(info) = inspect_owned_service(rt, &cname, &ownership).await? {
            if let Ok(text) = rt.container_logs(&info.id, per_service_tail).await {
                for line in text.lines() {
                    combined.push_str(&format!("[{svc_name}] {line}\n"));
                }
            }
        }
    }
    Ok(combined)
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

fn is_init_only_service(plan: &AppPlan, svc_name: &str) -> bool {
    plan.services
        .values()
        .any(|other| other.depends_on.get(svc_name) == Some(&DependencyCondition::Completed))
}

async fn ensure_plan_networks(
    rt: &ContainerRuntime,
    project_id: &str,
    plan: &AppPlan,
    network_mode: NetworkMode,
) -> Result<(), String> {
    let ownership = project_ownership_value(project_id);
    let mut labels = BTreeMap::new();
    labels.insert(OWNERSHIP_LABEL.to_owned(), ownership.clone());

    let primary = primary_network_name(project_id);
    ensure_single_network(
        rt,
        &primary,
        network_mode == NetworkMode::Offline,
        &ownership,
        &labels,
    )
    .await?;

    let mut named_nets: std::collections::BTreeSet<&str> = plan
        .custom_networks
        .iter()
        .chain(plan.internal_networks.iter())
        .map(String::as_str)
        .filter(|n| *n != "default")
        .collect();
    for svc in plan.services.values() {
        for net in &svc.networks {
            if net != "default" {
                named_nets.insert(net.as_str());
            }
        }
    }
    for net_name in named_nets {
        let full_name = named_network_name(project_id, net_name);
        let is_internal =
            network_mode == NetworkMode::Offline || plan.internal_networks.contains(net_name);
        ensure_single_network(rt, &full_name, is_internal, &ownership, &labels).await?;
    }
    Ok(())
}

async fn ensure_single_network(
    rt: &ContainerRuntime,
    name: &str,
    internal: bool,
    ownership: &str,
    labels: &BTreeMap<String, String>,
) -> Result<(), String> {
    let filter = format!("^{name}$");
    let existing = rt.network_list(Some(&filter)).await?;
    if existing.iter().any(|n| n == name) {
        let meta = rt.network_inspect(name).await?;
        let owned = meta.labels.get(OWNERSHIP_LABEL).map(String::as_str) == Some(ownership);
        if !owned || meta.internal != internal {
            return Err(format!(
                "Network {name:?} exists with incompatible ownership or isolation settings; refusing to reuse."
            ));
        }
        return Ok(());
    }
    rt.network_create(&NetworkCreateSpec {
        name: name.to_owned(),
        internal,
        disable_dns: false, // Multi-service internal DNS is required!
        labels: labels.clone(),
    })
    .await
}

async fn remove_owned_plan_networks(rt: &ContainerRuntime, project_id: &str, plan: &AppPlan) {
    let ownership = project_ownership_value(project_id);
    let mut nets = vec![primary_network_name(project_id)];
    let mut named: std::collections::BTreeSet<&str> = plan
        .custom_networks
        .iter()
        .chain(plan.internal_networks.iter())
        .map(String::as_str)
        .filter(|n| *n != "default")
        .collect();
    for svc in plan.services.values() {
        for net in &svc.networks {
            if net != "default" {
                named.insert(net.as_str());
            }
        }
    }
    for net_name in named {
        nets.push(named_network_name(project_id, net_name));
    }
    for net in nets {
        let filter = format!("^{net}$");
        if let Ok(list) = rt.network_list(Some(&filter)).await {
            if list.iter().any(|n| n == &net) {
                if let Ok(meta) = rt.network_inspect(&net).await {
                    if meta.labels.get(OWNERSHIP_LABEL).map(String::as_str)
                        == Some(ownership.as_str())
                    {
                        let _ = rt.network_remove(&net).await;
                    }
                }
            }
        }
    }
}

async fn ensure_plan_volumes(
    rt: &ContainerRuntime,
    project_id: &str,
    plan: &AppPlan,
) -> Result<(), String> {
    let ownership = project_ownership_value(project_id);
    for (vol_name, vol_plan) in &plan.volumes {
        if vol_plan.volume_type != VolumeType::Managed {
            continue;
        }
        let engine_vol = service_volume_name(project_id, vol_name);
        let filter = format!("^{engine_vol}$");
        let existing = rt.volume_list(Some(&filter)).await?;
        if existing.iter().any(|v| v == &engine_vol) {
            let meta = rt.volume_inspect(&engine_vol).await?;
            if meta.labels.get(OWNERSHIP_LABEL).map(String::as_str) != Some(ownership.as_str()) {
                return Err(format!(
                    "Volume {engine_vol:?} exists but is not managed by this Pocket; refusing to mount."
                ));
            }
        } else {
            let mut labels = BTreeMap::new();
            labels.insert(OWNERSHIP_LABEL.to_owned(), ownership.clone());
            labels.insert(VOLUME_LABEL.to_owned(), vol_name.clone());
            rt.volume_create(&engine_vol, &labels).await?;
        }
    }
    Ok(())
}

async fn remove_stopped_plan_containers(
    rt: &ContainerRuntime,
    project_id: &str,
    plan: &AppPlan,
) -> Result<(), String> {
    let ownership = project_ownership_value(project_id);
    for svc_name in plan.shutdown_order() {
        let cname = service_container_name(project_id, &svc_name);
        if let Some(info) = inspect_owned_service(rt, &cname, &ownership).await? {
            if info.restarting {
                let _ = rt.stop_container(&info.id, 2).await;
                rt.remove_container(&info.id, true).await?;
            } else if !info.running {
                rt.remove_container(&info.id, false).await?;
            }
        }
    }
    Ok(())
}

async fn rollback_started(
    rt: &ContainerRuntime,
    project_id: &str,
    plan: &AppPlan,
    started: &[(String, u32)],
) {
    for (cname, grace) in started.iter().rev() {
        let _ = rt.stop_container(cname, (*grace).min(5)).await;
        let _ = rt.remove_container(cname, true).await;
    }
    if rt.kind() == EngineKind::Podman {
        if let Ok(scope) = crate::runtime_env::Scope::new(
            project_id,
            crate::runtime_settings::Environment::Installed,
        ) {
            let _ = crate::runtime_env::clear(rt.binary(), &scope).await;
        }
    }
    remove_owned_plan_networks(rt, project_id, plan).await;
}

fn effective_dependency_condition(
    cond: DependencyCondition,
    dep_svc: Option<&ServicePlan>,
) -> DependencyCondition {
    if cond == DependencyCondition::Started && dep_svc.is_some_and(|svc| svc.healthcheck.is_some())
    {
        DependencyCondition::Healthy
    } else {
        cond
    }
}

fn is_crash_looping(info: &InspectedService) -> bool {
    (info.restarting && info.restart_count >= CRASH_LOOP_RESTART_THRESHOLD)
        || info.restart_count > CRASH_LOOP_RESTART_THRESHOLD
}

fn capability_failure_hint(
    svc_name: &str,
    svc: Option<&ServicePlan>,
    logs: &str,
) -> Option<String> {
    if !svc.is_some_and(|s| s.security.capabilities.is_empty()) {
        return None;
    }
    let lower = logs.to_ascii_lowercase();
    let looks_like_cap_drop = lower.contains("operation not permitted")
        || lower.contains("cannot change ownership")
        || lower.contains("changing ownership")
        || lower.contains("gosu:")
        || lower.contains("su-exec:")
        || lower.contains("setpriv:");
    if !looks_like_cap_drop {
        return None;
    }
    Some(format!(
        "Hint: Service {svc_name:?} hit a permission error while dropping privileges or \
         changing file ownership. Pockets drops all Linux capabilities by default \
         (--cap-drop=ALL). Official database and cache images (such as Postgres, \
         Redis/Valkey, MariaDB, MySQL, or MongoDB) typically need narrow entrypoint \
         capabilities in compose.yaml:\n  \
         cap_add: [CHOWN, DAC_OVERRIDE, FOWNER, SETGID, SETUID]"
    ))
}

fn format_service_failure_with_hint(
    headline: String,
    svc_name: &str,
    svc: Option<&ServicePlan>,
    logs: &str,
) -> String {
    let trimmed = logs.trim();
    let hint = capability_failure_hint(svc_name, svc, trimmed);
    let mut out = headline;
    if !trimmed.is_empty() {
        out.push('\n');
        out.push_str(trimmed);
    }
    if let Some(hint) = hint {
        out.push('\n');
        out.push_str(&hint);
    }
    out
}

async fn wait_for_dependency(
    rt: &ContainerRuntime,
    project_id: &str,
    dep_name: &str,
    dep_svc: Option<&ServicePlan>,
    cond: DependencyCondition,
    timeout: Duration,
) -> Result<(), String> {
    let ownership = project_ownership_value(project_id);
    let cname = service_container_name(project_id, dep_name);
    let start = Instant::now();

    loop {
        let Some(info) = inspect_owned_service(rt, &cname, &ownership).await? else {
            return Err(format!(
                "Dependency service {dep_name:?} disappeared during startup."
            ));
        };

        match cond {
            DependencyCondition::Started => {
                if is_crash_looping(&info) {
                    let logs = rt.container_logs(&info.id, 30).await.unwrap_or_default();
                    return Err(format_service_failure_with_hint(
                        format!(
                            "Dependency service {dep_name:?} is crash-looping (exit code {:?}, {} restarts).",
                            info.exit_code, info.restart_count
                        ),
                        dep_name,
                        dep_svc,
                        &logs,
                    ));
                }
                if info.running && !info.restarting {
                    return Ok(());
                }
                if !info.restarting && info.exit_code.is_some() {
                    let logs = rt.container_logs(&info.id, 30).await.unwrap_or_default();
                    return Err(format_service_failure_with_hint(
                        format!(
                            "Dependency service {dep_name:?} exited before starting (code {:?}).",
                            info.exit_code
                        ),
                        dep_name,
                        dep_svc,
                        &logs,
                    ));
                }
            }
            DependencyCondition::Healthy => {
                if is_crash_looping(&info) {
                    let logs = rt.container_logs(&info.id, 30).await.unwrap_or_default();
                    return Err(format_service_failure_with_hint(
                        format!(
                            "Dependency service {dep_name:?} is crash-looping while waiting for healthcheck (exit code {:?}, {} restarts).",
                            info.exit_code, info.restart_count
                        ),
                        dep_name,
                        dep_svc,
                        &logs,
                    ));
                }
                if info.running {
                    match info.health_status.as_deref() {
                        Some("healthy") => return Ok(()),
                        None => return Ok(()), // No container healthcheck configured; running satisfies readiness.
                        Some("unhealthy") => {
                            let logs = rt.container_logs(&info.id, 30).await.unwrap_or_default();
                            return Err(format_service_failure_with_hint(
                                format!("Dependency service {dep_name:?} became unhealthy."),
                                dep_name,
                                dep_svc,
                                &logs,
                            ));
                        }
                        _ => {}
                    }
                } else if !info.restarting {
                    let logs = rt.container_logs(&info.id, 30).await.unwrap_or_default();
                    return Err(format_service_failure_with_hint(
                        format!(
                            "Dependency service {dep_name:?} exited while waiting for healthcheck (code {:?}).",
                            info.exit_code
                        ),
                        dep_name,
                        dep_svc,
                        &logs,
                    ));
                }
            }
            DependencyCondition::Completed => {
                if !info.running && !info.restarting {
                    if info.exit_code == Some(0) {
                        return Ok(());
                    }
                    let logs = rt.container_logs(&info.id, 30).await.unwrap_or_default();
                    return Err(format_service_failure_with_hint(
                        format!(
                            "Init service {dep_name:?} failed with exit code {:?}.",
                            info.exit_code
                        ),
                        dep_name,
                        dep_svc,
                        &logs,
                    ));
                }
            }
        }

        if start.elapsed() >= timeout {
            let logs = rt.container_logs(&info.id, 30).await.unwrap_or_default();
            return Err(format_service_failure_with_hint(
                format!("Timed out waiting for dependency service {dep_name:?} ({cond:?})."),
                dep_name,
                dep_svc,
                &logs,
            ));
        }
        tokio::time::sleep(DEPENDENCY_POLL_INTERVAL).await;
    }
}

/// Polls the entrypoint's loopback health endpoint until it responds 2xx or
/// `timeout` expires, while also monitoring companion services so a crashed,
/// unhealthy, or crash-looping dependency fails fast with its own logs before
/// rollback removes the containers.
async fn wait_for_entrypoint_ready(
    rt: &ContainerRuntime,
    project_id: &str,
    plan: &AppPlan,
    url: &str,
    timeout: Duration,
) -> Result<(), String> {
    let ownership = project_ownership_value(project_id);
    let deadline = tokio::time::Instant::now() + timeout;
    let mut poll_count: u32 = 0;

    loop {
        match tokio::time::timeout_at(
            deadline,
            crate::health::is_ready(url, &plan.entrypoint.healthcheck),
        )
        .await
        {
            Ok(Ok(true)) => return Ok(()),
            Ok(Ok(false)) => {}
            Ok(Err(err)) => return Err(err),
            Err(_elapsed) => {
                return Err(collect_readiness_failure_diagnostics(
                    rt,
                    project_id,
                    plan,
                    &ownership,
                    format!(
                        "Pocket entrypoint {:?} did not become ready at {}: \
                         The Pocket was not reachable at {}{} after {} seconds. \
                         Make sure the Pocket container is running and its web server \
                         has started, then try again.",
                        plan.entrypoint.service,
                        plan.entrypoint.healthcheck,
                        url.trim_end_matches('/'),
                        plan.entrypoint.healthcheck,
                        timeout.as_secs(),
                    ),
                )
                .await);
            }
        }

        poll_count = poll_count.saturating_add(1);
        if poll_count.is_multiple_of(READY_INSPECT_EVERY_POLLS) {
            if let Some(fail_msg) =
                detect_failed_service_during_startup(rt, project_id, plan, &ownership).await
            {
                return Err(fail_msg);
            }
        }

        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(collect_readiness_failure_diagnostics(
                rt,
                project_id,
                plan,
                &ownership,
                format!(
                    "Pocket entrypoint {:?} did not become ready at {}: \
                     The Pocket was not reachable at {}{} after {} seconds. \
                     Make sure the Pocket container is running and its web server \
                     has started, then try again.",
                    plan.entrypoint.service,
                    plan.entrypoint.healthcheck,
                    url.trim_end_matches('/'),
                    plan.entrypoint.healthcheck,
                    timeout.as_secs(),
                ),
            )
            .await);
        }
        tokio::time::sleep((deadline - now).min(READY_POLL_INTERVAL)).await;
    }
}

async fn detect_failed_service_during_startup(
    rt: &ContainerRuntime,
    project_id: &str,
    plan: &AppPlan,
    ownership: &str,
) -> Option<String> {
    for svc_name in &plan.startup_order {
        if is_init_only_service(plan, svc_name) {
            continue;
        }
        let cname = service_container_name(project_id, svc_name);
        let Ok(Some(info)) = inspect_owned_service(rt, &cname, ownership).await else {
            continue;
        };
        let is_ep = svc_name == &plan.entrypoint.service;
        let reason = if is_crash_looping(&info) {
            Some(format!(
                "Service {svc_name:?} is crash-looping during startup (exit code {:?}, {} restarts).",
                info.exit_code, info.restart_count
            ))
        } else if info.health_status.as_deref() == Some("unhealthy") {
            Some(format!(
                "Service {svc_name:?} became unhealthy during startup."
            ))
        } else if !info.running && !info.restarting && info.exit_code.is_some() {
            Some(format!(
                "Service {svc_name:?} exited during startup (code {:?}).",
                info.exit_code
            ))
        } else {
            None
        };
        if let Some(headline) = reason {
            let svc_plan = plan.services.get(svc_name);
            let logs = rt.container_logs(&info.id, 30).await.unwrap_or_default();
            let mut msg = format_service_failure_with_hint(headline, svc_name, svc_plan, &logs);
            if !is_ep {
                let ep_name = service_container_name(project_id, &plan.entrypoint.service);
                if let Ok(ep_logs) = rt.container_logs(&ep_name, 15).await {
                    let trimmed = ep_logs.trim();
                    if !trimmed.is_empty() {
                        msg.push_str(&format!(
                            "\nRecent {:?} logs:\n{trimmed}",
                            plan.entrypoint.service
                        ));
                    }
                }
            }
            return Some(msg);
        }
    }
    None
}

async fn collect_readiness_failure_diagnostics(
    rt: &ContainerRuntime,
    project_id: &str,
    plan: &AppPlan,
    ownership: &str,
    headline: String,
) -> String {
    let mut out = headline;
    let mut hints: Vec<String> = Vec::new();

    // Check companion services first so a failing database/broker is obvious.
    for svc_name in &plan.startup_order {
        if svc_name == &plan.entrypoint.service || is_init_only_service(plan, svc_name) {
            continue;
        }
        let cname = service_container_name(project_id, svc_name);
        let Ok(Some(info)) = inspect_owned_service(rt, &cname, ownership).await else {
            continue;
        };
        let unhealthy_or_stopped = !info.running
            || info.restarting
            || info.restart_count > 0
            || matches!(
                info.health_status.as_deref(),
                Some("unhealthy") | Some("starting")
            );
        if !unhealthy_or_stopped {
            continue;
        }
        let state_desc = if info.restarting {
            format!("restarting ({} restarts)", info.restart_count)
        } else if !info.running {
            format!("exited (code {:?})", info.exit_code)
        } else if let Some(health) = info.health_status.as_deref() {
            format!("running ({health})")
        } else {
            format!("restarted {} times", info.restart_count)
        };
        let logs = rt.container_logs(&info.id, 25).await.unwrap_or_default();
        let trimmed = logs.trim();
        if let Some(hint) = capability_failure_hint(svc_name, plan.services.get(svc_name), trimmed)
        {
            hints.push(hint);
        }
        if trimmed.is_empty() {
            out.push_str(&format!("\nService {svc_name:?} status: {state_desc}."));
        } else {
            out.push_str(&format!(
                "\nService {svc_name:?} ({state_desc}) recent logs:\n{trimmed}"
            ));
        }
    }

    let ep_name = service_container_name(project_id, &plan.entrypoint.service);
    if let Ok(ep_logs) = rt.container_logs(&ep_name, 40).await {
        let trimmed = ep_logs.trim();
        if !trimmed.is_empty() {
            if let Some(hint) = capability_failure_hint(
                &plan.entrypoint.service,
                plan.services.get(&plan.entrypoint.service),
                trimmed,
            ) {
                hints.push(hint);
            }
            out.push_str(&format!("\nRecent logs:\n{trimmed}"));
        }
    }

    for hint in hints {
        out.push('\n');
        out.push_str(&hint);
    }
    out
}

#[allow(clippy::too_many_arguments)]
async fn launch_service_container(
    rt: &ContainerRuntime,
    project_id: &str,
    svc: &ServicePlan,
    image_id: &str,
    ownership: &str,
    entrypoint_host_port: u16,
    entrypoint_container_port: u16,
    runtime_values: &BTreeMap<String, String>,
    resolved_grants: &ResolvedPlanGrants,
    snapshot_dir: &Path,
    staging_dir: &Path,
) -> Result<(), String> {
    let cname = service_container_name(project_id, &svc.name);
    let networks: Vec<String> = if svc.networks.is_empty() {
        vec![primary_network_name(project_id)]
    } else {
        svc.networks
            .iter()
            .map(|n| named_network_name(project_id, n))
            .collect()
    };
    let multi_net = networks.len() > 1;

    let mut args: Vec<String> = Vec::new();
    if multi_net {
        args.push("create".to_owned());
    } else {
        args.push("run".to_owned());
        args.push("--detach".to_owned());
    }

    args.extend([
        "--pull=never".to_owned(),
        "--name".to_owned(),
        cname.clone(),
        "--label".to_owned(),
        format!("{OWNERSHIP_LABEL}={ownership}"),
        "--label".to_owned(),
        format!("{SERVICE_LABEL}={}", svc.name),
        "--network".to_owned(),
        networks[0].clone(),
        "--network-alias".to_owned(),
        svc.name.clone(),
        format!("--memory={}", svc.resources.memory_bytes),
        format!("--pids-limit={}", svc.resources.pids_limit),
        "--cap-drop=ALL".to_owned(),
        "--security-opt=no-new-privileges".to_owned(),
    ]);

    if let Some(cpus) = svc.resources.cpus {
        args.push(format!("--cpus={cpus}"));
    }
    if let Some(shm) = svc.resources.shm_size_bytes {
        args.push(format!("--shm-size={shm}"));
    }
    if svc.security.read_only_rootfs {
        args.push("--read-only".to_owned());
    }
    for cap in &svc.security.capabilities {
        args.push(format!("--cap-add={cap}"));
    }
    if let Some(user) = &svc.user {
        args.push("--user".to_owned());
        args.push(user.clone());
    }
    if let Some(wd) = &svc.working_dir {
        args.push("--workdir".to_owned());
        args.push(wd.clone());
    }

    // Restart policy
    let restart_str = match svc.restart {
        RestartPolicy::No => "no",
        RestartPolicy::Always => "always",
        RestartPolicy::UnlessStopped => "unless-stopped",
        RestartPolicy::OnFailure => "on-failure:5",
    };
    args.push(format!("--restart={restart_str}"));

    // Healthcheck flags (if declared)
    if let Some(hc) = &svc.healthcheck {
        append_healthcheck_args(&mut args, hc);
    }

    // Publish loopback port ONLY for the entrypoint service!
    if svc.is_entrypoint {
        args.push("--publish".to_owned());
        args.push(format!(
            "{LOOPBACK_IP}:{entrypoint_host_port}:{entrypoint_container_port}"
        ));
    }

    // Mounts (declared volumes, config files, declared external folders, and user-added extra folders)
    append_service_mount_args(
        &mut args,
        rt.kind(),
        project_id,
        svc,
        resolved_grants,
        snapshot_dir,
    )?;

    // Build combined env map (plain + secrets). Secrets go through the
    // engine's secret delivery channel (ephemeral 0600 --env-file on Docker;
    // env-file / secret delivery on Podman).
    let mut secret_values: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in &svc.environment {
        if svc.secret_env_keys.contains(k) {
            secret_values.insert(k.clone(), v.clone());
        } else {
            args.push("--env".to_owned());
            args.push(format!("{k}={v}"));
        }
    }
    for key in &svc.secret_env_keys {
        if !secret_values.contains_key(key) {
            if let Some(val) = runtime_values.get(key) {
                secret_values.insert(key.clone(), val.clone());
            }
        }
    }

    if let Some(ep) = &svc.entrypoint {
        if let Some(first) = ep.first() {
            args.push("--entrypoint".to_owned());
            args.push(first.clone());
        }
    }

    args.push(image_id.to_owned());

    if let Some(ep) = &svc.entrypoint {
        if ep.len() > 1 {
            args.extend(ep[1..].iter().cloned());
        }
    }
    if let Some(cmd) = &svc.command {
        args.extend(cmd.iter().cloned());
    }

    // Execute create/run with engine-appropriate secret delivery.
    match rt.kind() {
        EngineKind::Docker => {
            rt.run_with_env_values(args, &secret_values, staging_dir)
                .await?;
        }
        EngineKind::Podman => {
            if secret_values.is_empty() {
                rt.run_with_env_values(args, &BTreeMap::new(), staging_dir)
                    .await?;
            } else {
                // Use Podman native secrets scoped to project_id + service.
                let scope = crate::runtime_env::Scope::new(
                    project_id,
                    crate::runtime_settings::Environment::Installed,
                )?;
                let bindings =
                    crate::runtime_env::prepare(rt.binary(), &scope, &secret_values).await?;
                bindings.run(rt.binary(), args).await?;
            }
        }
    }

    // If the service belongs to additional internal networks, connect them before start.
    if multi_net {
        for extra_net in &networks[1..] {
            if let Err(err) = rt
                .network_connect_with_alias(extra_net, &cname, &svc.name)
                .await
            {
                let _ = rt.remove_container(&cname, true).await;
                return Err(format!(
                    "Could not attach service {:?} to network {extra_net:?}: {err}",
                    svc.name
                ));
            }
        }
        rt.start_container(&cname).await?;
    }

    Ok(())
}

fn format_bind_mount(source: &str, target: &str, read_only: bool) -> Result<String, String> {
    if source.is_empty()
        || source.bytes().any(|b| b < 0x20 || b == 0x7f)
        || source.contains(',')
        || source.contains('"')
    {
        return Err(format!(
            "Bind mount source path {source:?} contains unsafe characters for container mount serialization."
        ));
    }
    if target.is_empty()
        || target.bytes().any(|b| b < 0x20 || b == 0x7f)
        || target.contains(',')
        || target.contains('"')
    {
        return Err(format!(
            "Bind mount target path {target:?} contains unsafe characters for container mount serialization."
        ));
    }
    let ro_flag = if read_only { ",readonly" } else { "" };
    Ok(format!(
        "type=bind,source={source},target={target}{ro_flag}"
    ))
}

fn append_service_mount_args(
    args: &mut Vec<String>,
    engine_kind: EngineKind,
    project_id: &str,
    svc: &ServicePlan,
    resolved_grants: &ResolvedPlanGrants,
    snapshot_dir: &Path,
) -> Result<(), String> {
    for mount in &svc.mounts {
        match mount {
            ServiceMount::Volume {
                volume_name,
                target,
                read_only,
            } => {
                let ro_flag = if *read_only { ",readonly" } else { "" };
                args.push("--mount".to_owned());
                if let Some(host_path) = resolved_grants.user_volumes.get(volume_name) {
                    let host_str = host_path
                        .to_str()
                        .ok_or("User-selected volume host path is not valid UTF-8.")?;
                    args.push(format_bind_mount(host_str, target, *read_only)?);
                } else {
                    let engine_vol = service_volume_name(project_id, volume_name);
                    args.push(format!(
                        "type=volume,source={engine_vol},target={target}{ro_flag}"
                    ));
                }
            }
            ServiceMount::ReadOnlyConfig {
                snapshot_rel_path,
                target,
            } => {
                let host_cfg = snapshot_dir.join(snapshot_rel_path);
                let host_str = host_cfg
                    .to_str()
                    .ok_or("Config file path is not valid UTF-8.")?;
                args.push("--mount".to_owned());
                args.push(format_bind_mount(host_str, target, true)?);
            }
            ServiceMount::ExternalFolder {
                folder_name,
                target,
                access,
            } => {
                let slot_key = (svc.name.clone(), target.clone(), folder_name.clone());
                let resolved_slot = if !resolved_grants.external_folder_slots.is_empty() {
                    resolved_grants
                        .external_folder_slots
                        .get(&slot_key)
                        .map(|(p, a)| (p, *a))
                } else {
                    resolved_grants
                        .external_folders
                        .get(folder_name)
                        .map(|p| (p, *access))
                };
                if let Some((host_path, approved_access)) = resolved_slot {
                    if *access == FolderAccess::ReadWrite
                        && approved_access == FolderAccess::ReadOnly
                    {
                        return Err(format!(
                            "External folder {folder_name:?} on service {:?} ({target}) requests read-write access, but the approved grant is read-only.",
                            svc.name
                        ));
                    }
                    let effective_ro = *access == FolderAccess::ReadOnly
                        || approved_access == FolderAccess::ReadOnly;
                    let host_str = host_path
                        .to_str()
                        .ok_or("External folder path is not valid UTF-8.")?;
                    args.push("--mount".to_owned());
                    args.push(format_bind_mount(host_str, target, effective_ro)?);
                }
            }
        }
    }

    if let Some(extras) = resolved_grants.extra_service_mounts.get(&svc.name) {
        for extra in extras {
            let ro_flag = if extra.access == FolderAccess::ReadOnly {
                ",readonly"
            } else {
                ""
            };
            args.push("--mount".to_owned());
            if extra.is_network_share && engine_kind == EngineKind::Docker {
                let vol_name =
                    crate::nas_mount::docker_nas_volume_name_from_mount_path(&extra.host_path)
                        .unwrap_or_else(|| {
                            crate::nas_mount::docker_nas_volume_name(project_id, &extra.name)
                        });
                let nocopy_flag = if extra.access == FolderAccess::ReadWrite {
                    ",volume-nocopy"
                } else {
                    ""
                };
                args.push(format!(
                    "type=volume,source={vol_name},target={}{ro_flag}{nocopy_flag}",
                    extra.target
                ));
            } else {
                let host_str = extra
                    .host_path
                    .to_str()
                    .ok_or("Extra folder path is not valid UTF-8.")?;
                args.push(format_bind_mount(
                    host_str,
                    &extra.target,
                    extra.access == FolderAccess::ReadOnly,
                )?);
            }
        }
    }
    Ok(())
}

fn append_healthcheck_args(args: &mut Vec<String>, hc: &ServiceHealthcheckPlan) {
    let cmd = match hc.test.first().map(String::as_str) {
        Some("CMD-SHELL") => hc.test.get(1).cloned().unwrap_or_default(),
        Some("CMD") => shell_join(&hc.test[1..]),
        _ => shell_join(&hc.test),
    };
    if cmd.is_empty() {
        return;
    }
    args.push(format!("--health-cmd={cmd}"));
    args.push(format!("--health-interval={}s", hc.interval_secs));
    args.push(format!("--health-timeout={}s", hc.timeout_secs));
    args.push(format!("--health-retries={}", hc.retries));
    if hc.start_period_secs > 0 {
        args.push(format!("--health-start-period={}s", hc.start_period_secs));
    }
}

fn shell_join(parts: &[String]) -> String {
    parts
        .iter()
        .map(|p| {
            if p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b':'))
            {
                p.clone()
            } else {
                format!("'{}'", p.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Debug)]
struct InspectedService {
    id: String,
    running: bool,
    restarting: bool,
    restart_count: u32,
    exit_code: Option<i64>,
    health_status: Option<String>,
    loopback_port: Option<u16>,
}

#[derive(Deserialize)]
struct RawServiceInspect {
    #[serde(rename = "Id")]
    id: String,
    #[serde(rename = "Name", default)]
    name: String,
    #[serde(rename = "RestartCount", default)]
    restart_count: u32,
    #[serde(rename = "State", default)]
    state: Option<RawServiceState>,
    #[serde(rename = "Config", default)]
    config: Option<RawServiceConfig>,
    #[serde(rename = "NetworkSettings", default)]
    network_settings: Option<RawServiceNet>,
}

#[derive(Deserialize)]
struct RawServiceState {
    #[serde(rename = "Running", default)]
    running: bool,
    #[serde(rename = "Restarting", default)]
    restarting: bool,
    #[serde(rename = "ExitCode", default)]
    exit_code: Option<i64>,
    #[serde(rename = "Health", default)]
    health: Option<RawHealth>,
}

#[derive(Deserialize)]
struct RawHealth {
    #[serde(rename = "Status", default)]
    status: Option<String>,
}

#[derive(Deserialize)]
struct RawServiceConfig {
    #[serde(rename = "Labels", default)]
    labels: Option<BTreeMap<String, String>>,
}

#[derive(Deserialize)]
struct RawServiceNet {
    #[serde(rename = "Ports", default)]
    ports: Option<HashMap<String, Option<Vec<RawPortBinding>>>>,
}

#[derive(Deserialize)]
struct RawPortBinding {
    #[serde(rename = "HostIp", default)]
    host_ip: Option<String>,
    #[serde(rename = "HostPort", default)]
    host_port: Option<String>,
}

/// Re-check only the installed entrypoint before forwarding a new LAN connection.
pub(crate) async fn owns_entrypoint_port(
    rt: &ContainerRuntime,
    project_id: &str,
    service: &str,
    port: u16,
) -> bool {
    let name = service_container_name(project_id, service);
    inspect_owned_service(rt, &name, &project_ownership_value(project_id))
        .await
        .is_ok_and(|info| {
            info.is_some_and(|s| s.running && !s.restarting && s.loopback_port == Some(port))
        })
}

async fn inspect_owned_service(
    rt: &ContainerRuntime,
    container_name: &str,
    expected_ownership: &str,
) -> Result<Option<InspectedService>, String> {
    let filter = format!("^{container_name}$");
    let rows = rt.list_containers(Some(&filter)).await?;
    let Some(found) = rows.iter().find(|r| r.has_name(container_name)) else {
        return Ok(None);
    };
    if !crate::pocket::is_safe_container_id(&found.id) {
        return Err(format!(
            "Container engine returned unexpected container id {:?} for {container_name}.",
            found.id
        ));
    }
    let raw = rt.inspect_container_raw(&found.id).await?;
    let entries: Vec<RawServiceInspect> = serde_json::from_slice(&raw)
        .map_err(|e| format!("Could not parse container inspect JSON for {container_name}: {e}"))?;
    let [entry] = entries.as_slice() else {
        return Err(format!(
            "Container inspect returned {} entries for {container_name}.",
            entries.len()
        ));
    };
    let clean_name = entry.name.trim_start_matches('/');
    let owned = entry
        .config
        .as_ref()
        .and_then(|c| c.labels.as_ref())
        .and_then(|l| l.get(OWNERSHIP_LABEL))
        .map(String::as_str)
        == Some(expected_ownership);
    if clean_name != container_name || !owned {
        return Err(format!(
            "Container {container_name:?} exists but is not owned by this Pocket; refusing to control it."
        ));
    }

    let state = entry.state.as_ref();
    let loopback_port = extract_single_loopback_port(
        entry
            .network_settings
            .as_ref()
            .and_then(|ns| ns.ports.as_ref()),
    );
    Ok(Some(InspectedService {
        id: entry.id.clone(),
        running: state.is_some_and(|s| s.running),
        restarting: state.is_some_and(|s| s.restarting),
        restart_count: entry.restart_count,
        exit_code: state.and_then(|s| s.exit_code),
        health_status: state
            .and_then(|s| s.health.as_ref())
            .and_then(|h| h.status.clone())
            .filter(|s| !s.is_empty()),
        loopback_port,
    }))
}

fn extract_single_loopback_port(
    ports: Option<&HashMap<String, Option<Vec<RawPortBinding>>>>,
) -> Option<u16> {
    let mut bindings = Vec::new();
    for list in ports?.values().filter_map(Option::as_ref) {
        bindings.extend(list.iter());
    }
    let [binding] = bindings.as_slice() else {
        return None;
    };
    if binding.host_ip.as_deref()? != LOOPBACK_IP {
        return None;
    }
    let port: u16 = binding.host_port.as_deref()?.parse().ok()?;
    (port != 0).then_some(port)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_names_follow_pockets_conventions() {
        let id = "a".repeat(32);
        assert_eq!(
            service_container_name(&id, "database"),
            format!("pockets-project-{id}-database")
        );
        assert_eq!(
            service_volume_name(&id, "pgdata"),
            format!("pockets-project-{id}-pgdata")
        );
        assert_eq!(primary_network_name(&id), format!("pockets-net-{id}"));
        assert_eq!(
            named_network_name(&id, "default"),
            format!("pockets-net-{id}")
        );
        assert_eq!(
            named_network_name(&id, "backend"),
            format!("pockets-net-{id}-backend")
        );
    }

    #[test]
    fn shell_join_quotes_arguments_with_spaces_safely() {
        assert_eq!(
            shell_join(&[
                "pg_isready".into(),
                "-U".into(),
                "my user".into(),
                "-d".into(),
                "app".into(),
            ]),
            "pg_isready -U 'my user' -d app"
        );
    }

    #[test]
    fn append_service_mount_args_includes_declared_and_extra_folders() {
        let yaml = r#"
apiVersion: pockets.dev/v1alpha2
kind: Pocket
metadata:
  id: media-app
  name: Media
  version: "1.0.0"
  description: Media server
compatibility:
  architectures: [arm64, amd64]
entrypoint:
  service: jellyfin
  port: 8096
  healthcheck: /health
services:
  jellyfin:
    image: docker.io/library/alpine:3.20
    volumes:
      - source: config
        target: /config
    externalFolders:
      - source: media
        target: /media
volumes:
  config:
    type: managed
externalFolders:
  media:
    description: Primary media
    access: read-only
    required: true
"#;
        let plan = AppPlan::from_manifest(&crate::manifest::parse_manifest(yaml).unwrap()).unwrap();
        let svc = plan.services.get("jellyfin").unwrap();
        let mut resolved = ResolvedPlanGrants::default();
        resolved
            .external_folders
            .insert("media".into(), PathBuf::from("/Users/alice/Movies"));
        let project_id = "a".repeat(32);
        resolved.extra_service_mounts.insert(
            "jellyfin".into(),
            vec![
                crate::storage_grants::ExtraBindMount {
                    name: "ssd-movies".into(),
                    host_path: PathBuf::from("/Volumes/SSD/Movies"),
                    target: "/mnt/ssd-movies".into(),
                    access: FolderAccess::ReadOnly,
                    is_network_share: false,
                },
                crate::storage_grants::ExtraBindMount {
                    name: "downloads".into(),
                    host_path: PathBuf::from("/Users/alice/Downloads"),
                    target: "/mnt/downloads".into(),
                    access: FolderAccess::ReadWrite,
                    is_network_share: false,
                },
                crate::storage_grants::ExtraBindMount {
                    name: "nas-movies".into(),
                    host_path: crate::nas_mount::vm_mount_path(&project_id, "nas-movies"),
                    target: "/mnt/nas-movies".into(),
                    access: FolderAccess::ReadOnly,
                    is_network_share: true,
                },
                crate::storage_grants::ExtraBindMount {
                    name: "nas-uploads".into(),
                    host_path: crate::nas_mount::vm_mount_path(&project_id, "nas-uploads"),
                    target: "/mnt/nas-uploads".into(),
                    access: FolderAccess::ReadWrite,
                    is_network_share: true,
                },
            ],
        );

        let mut podman_args = Vec::new();
        append_service_mount_args(
            &mut podman_args,
            EngineKind::Podman,
            &project_id,
            svc,
            &resolved,
            Path::new("/tmp/snap"),
        )
        .unwrap();

        assert!(podman_args.contains(&format!(
            "type=volume,source=pockets-project-{project_id}-config,target=/config"
        )));
        assert!(podman_args
            .contains(&"type=bind,source=/Users/alice/Movies,target=/media,readonly".to_owned()));
        assert!(podman_args.contains(
            &"type=bind,source=/Volumes/SSD/Movies,target=/mnt/ssd-movies,readonly".to_owned()
        ));
        assert!(podman_args
            .contains(&"type=bind,source=/Users/alice/Downloads,target=/mnt/downloads".to_owned()));
        assert!(podman_args.contains(&format!(
            "type=bind,source=/run/pockets-nas/{project_id}/nas-movies,target=/mnt/nas-movies,readonly"
        )));

        let mut docker_args = Vec::new();
        append_service_mount_args(
            &mut docker_args,
            EngineKind::Docker,
            &project_id,
            svc,
            &resolved,
            Path::new("/tmp/snap"),
        )
        .unwrap();
        assert!(docker_args.contains(&format!(
            "type=volume,source=pockets-nas-{project_id}-nas-movies,target=/mnt/nas-movies,readonly"
        )));
        assert!(docker_args.contains(&format!(
            "type=volume,source=pockets-nas-{project_id}-nas-uploads,target=/mnt/nas-uploads,volume-nocopy"
        )));
    }

    #[test]
    fn short_form_depends_on_promotes_to_healthy_when_dependency_has_healthcheck() {
        let yaml = r#"
apiVersion: pockets.dev/v1alpha2
kind: Pocket
metadata:
  id: db-app
  name: DB App
  version: "1.0.0"
  description: App with database
compatibility:
  architectures: [arm64, amd64]
entrypoint:
  service: app
  port: 8080
  healthcheck: /health
services:
  db:
    image: docker.io/library/postgres:17-alpine
    healthcheck:
      test: ["CMD-SHELL", "pg_isready"]
  cache:
    image: docker.io/library/alpine:3.20
  app:
    image: docker.io/library/alpine:3.20
    dependsOn:
      db:
        condition: started
      cache:
        condition: started
"#;
        let plan = AppPlan::from_manifest(&crate::manifest::parse_manifest(yaml).unwrap()).unwrap();
        assert_eq!(
            effective_dependency_condition(DependencyCondition::Started, plan.services.get("db")),
            DependencyCondition::Healthy
        );
        assert_eq!(
            effective_dependency_condition(
                DependencyCondition::Started,
                plan.services.get("cache")
            ),
            DependencyCondition::Started
        );
        assert_eq!(
            effective_dependency_condition(DependencyCondition::Completed, plan.services.get("db")),
            DependencyCondition::Completed
        );
    }

    #[test]
    fn crash_loop_and_capability_hint_detect_cap_drop_database_failures() {
        let yaml = r#"
apiVersion: pockets.dev/v1alpha2
kind: Pocket
metadata:
  id: db-app
  name: DB App
  version: "1.0.0"
  description: App with database
compatibility:
  architectures: [arm64, amd64]
entrypoint:
  service: app
  port: 8080
  healthcheck: /health
services:
  database:
    image: docker.io/library/postgres:17-alpine
  database_with_caps:
    image: docker.io/library/postgres:17-alpine
    security:
      capabilities: [CHOWN, DAC_OVERRIDE, FOWNER, SETGID, SETUID]
  app:
    image: docker.io/library/alpine:3.20
"#;
        let plan = AppPlan::from_manifest(&crate::manifest::parse_manifest(yaml).unwrap()).unwrap();

        let healthy_info = InspectedService {
            id: "a".repeat(12),
            running: true,
            restarting: false,
            restart_count: 0,
            exit_code: Some(0),
            health_status: Some("healthy".to_owned()),
            loopback_port: None,
        };
        assert!(!is_crash_looping(&healthy_info));

        let looping_info = InspectedService {
            id: "b".repeat(12),
            running: false,
            restarting: true,
            restart_count: 2,
            exit_code: Some(1),
            health_status: None,
            loopback_port: None,
        };
        assert!(is_crash_looping(&looping_info));

        let hint = capability_failure_hint(
            "database",
            plan.services.get("database"),
            "chown: changing ownership of '/var/lib/postgresql/data': Operation not permitted",
        );
        assert!(hint.is_some());
        assert!(hint
            .unwrap()
            .contains("CHOWN, DAC_OVERRIDE, FOWNER, SETGID, SETUID"));

        // Do not emit the missing-capability hint when capabilities are already granted.
        assert!(capability_failure_hint(
            "database_with_caps",
            plan.services.get("database_with_caps"),
            "chown: changing ownership of '/var/lib/postgresql/data': Operation not permitted",
        )
        .is_none());

        // Do not emit the hint for unrelated errors.
        assert!(capability_failure_hint(
            "database",
            plan.services.get("database"),
            "FATAL: password authentication failed for user postgres",
        )
        .is_none());
    }
}
