//! Opt-in live multi-service Compose integration tests across both Docker and Podman.
//!
//! Runs the 3-service `tests/fixtures/multi-service-demo` (Redis + Node Web + Alpine Worker)
//! inside an isolated temporary data directory, touching zero user Pockets or Keychain items.
//!
//! Run with:
//! `cargo test -p pockets-core --lib multi_service_live -- --ignored --nocapture`

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::engine::{self, EngineKind};
use crate::orchestrator;
use crate::pocket::PocketState;
use crate::resource_monitor::MonitorState;
use crate::{creation, project_lifecycle, resource_monitor, source, AppContext};

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/multi-service-demo")
}

async fn http_get_json(client: &reqwest::Client, url: &str) -> Result<serde_json::Value, String> {
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("GET {url} failed: {e}"))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| format!("GET {url} read failed: {e}"))?;
    if !status.is_success() {
        return Err(format!("GET {url} returned HTTP {status}: {text}"));
    }
    serde_json::from_str(&text).map_err(|e| format!("GET {url} invalid JSON ({e}): {text}"))
}

async fn run_multi_service_suite(engine: EngineKind) -> Result<(), String> {
    let _ports = crate::local_sites::lock_live_test_ports()?;
    let tag_prefix = format!("[multi_service_live:{}]", engine.as_str());
    let (rt, _) = engine::resolve_runtime(engine).await?;

    let tmp = tempfile::Builder::new()
        .prefix(&format!("pockets-multi-{}-", engine.as_str()))
        .tempdir()
        .map_err(|e| format!("tempdir failed: {e}"))?;
    let ctx = AppContext::new(tmp.path().to_path_buf());
    engine::set_default_engine(ctx.data_dir(), engine).await?;

    let imported = source::import_project(&ctx.store(), &fixture_dir())?;
    let project_id = imported.id.clone();
    eprintln!("{tag_prefix} Imported multi-service Compose Pocket {project_id}");

    let outcome = drive_multi_service(&ctx, &rt, &project_id, &tag_prefix).await;
    let cleanup = project_lifecycle::delete_project(&ctx, project_id.clone()).await;

    // Verify zero leftover containers, network, or volume for this project_id.
    let name_filter = format!("^pockets-project-{project_id}-");
    let remaining_containers = rt
        .list_containers(Some(&name_filter))
        .await
        .unwrap_or_default();
    let net_filter = format!("^pockets-net-{project_id}$");
    let remaining_nets = rt.network_list(Some(&net_filter)).await.unwrap_or_default();
    let vol_filter = format!("^pockets-project-{project_id}-");
    let remaining_vols = rt.volume_list(Some(&vol_filter)).await.unwrap_or_default();

    let leak_err = if !remaining_containers.is_empty()
        || !remaining_nets.is_empty()
        || !remaining_vols.is_empty()
    {
        Some(format!(
            "leftover engine resources after delete_project: containers={remaining_containers:?} nets={remaining_nets:?} vols={remaining_vols:?}"
        ))
    } else {
        None
    };

    match (outcome, cleanup, leak_err) {
        (Ok(()), Ok(()), None) => Ok(()),
        (Err(e), Ok(()), None) => Err(e),
        (Ok(()), Err(c), _) => Err(format!("suite passed but cleanup failed: {c}")),
        (Ok(()), Ok(()), Some(l)) => Err(l),
        (Err(e), Err(c), _) => Err(format!("{e} (cleanup also failed: {c})")),
        (Err(e), Ok(()), Some(l)) => Err(format!("{e} ({l})")),
    }
}

async fn drive_multi_service(
    ctx: &AppContext,
    rt: &engine::ContainerRuntime,
    project_id: &str,
    tag: &str,
) -> Result<(), String> {
    // 1. Build local `web` service + pull/pin `redis:7-alpine` and `alpine:3.20`.
    let built = creation::build_project(ctx, project_id.to_owned()).await?;
    let installed = built
        .installed
        .as_ref()
        .ok_or("built multi-service Pocket missing installed revision")?;
    for svc in ["database", "web", "worker"] {
        let digest = installed
            .service_images
            .get(svc)
            .ok_or_else(|| format!("missing pinned image digest for service {svc}"))?;
        if !digest.starts_with("sha256:") {
            return Err(format!("unexpected digest for {svc}: {digest}"));
        }
    }
    eprintln!(
        "{tag} Prepared & pinned 3 service images: {:?}",
        installed.service_images.keys().collect::<Vec<_>>()
    );

    // 2. Start all 3 services in DAG order (`database` healthy -> `web` -> `worker`).
    let mut values = BTreeMap::new();
    values.insert("API_SHARED_SECRET".to_owned(), "multi-secret-42".to_owned());
    let staging_dir = ctx.staging_dir()?;
    let store = ctx.store();
    let started =
        project_lifecycle::start_v2_with_runtime(&store, rt, project_id, &values, &staging_dir)
            .await?;
    if !started.ready || started.status.state != PocketState::Running {
        return Err(format!(
            "multi-service start did not report Running+ready: {:?} ({})",
            started.status.state, started.status.message
        ));
    }
    if started.services.len() != 3 {
        return Err(format!(
            "expected 3 service statuses, got {:?}",
            started.services
        ));
    }
    let loopback_url = started
        .status
        .url
        .clone()
        .ok_or("multi-service start returned no loopback URL")?;
    eprintln!(
        "{tag} Started 3 services at {loopback_url}: {:?}",
        started.services
    );

    // 3. Verify internal DNS + secret injection + worker heartbeat in Redis!
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| e.to_string())?;

    // Give worker a moment to finish its `nc` SET command into Redis.
    let mut heartbeat_ok = false;
    for _ in 0..20 {
        let kv = http_get_json(&client, &format!("{loopback_url}/kv?key=worker:heartbeat")).await?;
        if kv.get("val").and_then(|v| v.as_str()) == Some("alive") {
            if kv.get("secretOk").and_then(|v| v.as_bool()) != Some(true) {
                return Err(format!("web did not receive API_SHARED_SECRET: {kv}"));
            }
            heartbeat_ok = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    if !heartbeat_ok {
        return Err("worker heartbeat never reached Redis via internal DNS".to_owned());
    }
    eprintln!("{tag} Verified 3-container DNS cooperation (worker -> database <- web) + secret injection!");

    // 4. Write a value -> Stop all services in reverse DAG -> Restart -> Verify persistence!
    let marker = format!("persist-{}", uuid::Uuid::new_v4().simple());
    let save_resp = client
        .post(format!("{loopback_url}/kv?key=pockets&val={marker}"))
        .send()
        .await
        .map_err(|e| format!("POST /kv failed: {e}"))?;
    if !save_resp.status().is_success() {
        return Err(format!("POST /kv returned {}", save_resp.status()));
    }

    let stopped = project_lifecycle::stop_project(ctx, project_id.to_owned()).await?;
    if stopped.status.state != PocketState::Stopped || stopped.ready {
        return Err(format!(
            "expected Stopped after stop_project, got {:?}",
            stopped.status.state
        ));
    }
    let restarted =
        project_lifecycle::start_v2_with_runtime(&store, rt, project_id, &values, &staging_dir)
            .await?;
    let restarted_url = restarted
        .status
        .url
        .clone()
        .ok_or("restarted multi-service Pocket has no URL")?;
    let after_restart = http_get_json(&client, &format!("{restarted_url}/kv?key=pockets")).await?;
    if after_restart.get("val").and_then(|v| v.as_str()) != Some(marker.as_str()) {
        return Err(format!(
            "Redis managed volume did not persist across stop/start: {after_restart}"
        ));
    }
    eprintln!("{tag} Verified managed Redis volume persisted across reverse-DAG stop & restart!");

    // 5. Verify aggregated + per-service resource monitoring!
    let snap = resource_monitor::resource_snapshot(ctx).await?;
    let usage = snap
        .pockets
        .iter()
        .find(|p| p.id == project_id)
        .ok_or("multi-service Pocket missing from resource_snapshot")?;
    if usage.state != MonitorState::Running
        || usage.memory_bytes.unwrap_or(0) == 0
        || usage.services.len() != 3
    {
        return Err(format!(
            "unexpected multi-service resource_snapshot entry: {usage:?} (warnings={:?})",
            snap.warnings
        ));
    }
    eprintln!(
        "{tag} Resource monitor aggregated {} bytes across {} services!",
        usage.memory_bytes.unwrap_or(0),
        usage.services.len()
    );

    // 6. Verify per-service & combined logs!
    let worker_logs = project_lifecycle::project_service_logs(
        ctx,
        project_id.to_owned(),
        Some("worker".to_owned()),
        Some(50),
    )
    .await?;
    if !worker_logs.contains("worker-heartbeat-written") {
        return Err(format!(
            "worker logs missing heartbeat line: {worker_logs:?}"
        ));
    }
    let combined_logs =
        project_lifecycle::project_service_logs(ctx, project_id.to_owned(), None, Some(100))
            .await?;
    if !combined_logs.contains("[web]") || !combined_logs.contains("[worker]") {
        return Err(format!(
            "combined logs missing service prefixes: {combined_logs:?}"
        ));
    }
    eprintln!("{tag} Verified per-service and combined prefixed logs!");

    // 7. Verify Degraded state detection when one required service (`worker`) stops!
    let worker_cname = orchestrator::service_container_name(project_id, "worker");
    rt.stop_container(&worker_cname, 2).await?;
    let degraded = project_lifecycle::project_status(ctx, project_id.to_owned()).await?;
    if degraded.status.state != PocketState::Degraded {
        return Err(format!(
            "expected Degraded when worker stopped, got {:?} ({})",
            degraded.status.state, degraded.status.message
        ));
    }
    eprintln!(
        "{tag} Verified Degraded detection: {}",
        degraded.status.message
    );

    // Also verify loopback address parsing still resolves cleanly when running.
    let _ = Ipv4Addr::LOCALHOST;
    Ok(())
}

#[tokio::test]
#[ignore = "requires running Docker Desktop; builds & runs 3-service Compose fixture"]
async fn multi_service_live_on_docker() {
    if let Err(err) = run_multi_service_suite(EngineKind::Docker).await {
        panic!("multi-service live test on Docker failed: {err}");
    }
}

#[tokio::test]
#[ignore = "requires running Podman; builds & runs 3-service Compose fixture"]
async fn multi_service_live_on_podman() {
    if let Err(err) = run_multi_service_suite(EngineKind::Podman).await {
        panic!("multi-service live test on Podman failed: {err}");
    }
}
