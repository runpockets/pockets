//! Opt-in live integration test for the full Docker container runtime pipeline.
//!
//! Runs completely isolated inside a temporary Pockets data directory so no
//! user Pockets, Podman machines, or host settings are ever touched.
//!
//! Run with:
//! `cargo test -p pockets-core --lib docker_live -- --ignored --nocapture`

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::engine::{self, EngineKind};
use crate::pocket::PocketState;
use crate::projects::{NetworkMode, Phase};
use crate::resource_monitor::MonitorState;
use crate::{
    creation, local_sites, pocket, project_lifecycle, project_preview, resource_monitor, runtime,
    source, AppContext,
};

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/personal-notes")
}

fn hidden_token(html: &str) -> Result<String, String> {
    html.split("name=\"token\" value=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "the Notes home page carries no hidden token input".to_owned())
}

async fn http_get(client: &reqwest::Client, url: &str) -> Result<String, String> {
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|err| format!("GET {url} failed: {err}"))?;
    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|err| format!("GET {url} body read failed: {err}"))?;
    if !status.is_success() {
        return Err(format!("GET {url} returned HTTP {status}"));
    }
    Ok(body)
}

async fn run_docker_lifecycle_test() -> Result<(), String> {
    let _ports = crate::local_sites::lock_live_test_ports()?;
    // 1. Verify Docker is detected and Ready.
    let overview =
        engine::detect_overview(Path::new("/tmp/pockets-docker-probe-nonexistent")).await;
    let docker_det = overview
        .engines
        .iter()
        .find(|e| e.engine == EngineKind::Docker)
        .ok_or("Docker engine missing from detect_overview")?;
    if docker_det.state != runtime::RuntimeState::Ready {
        return Err(format!(
            "Docker is not Ready ({:?}): {}",
            docker_det.state, docker_det.message
        ));
    }
    let docker_identity = docker_det
        .identity
        .as_ref()
        .ok_or("Docker detection missing identity")?;
    if docker_identity
        .instance_id
        .as_deref()
        .unwrap_or("")
        .is_empty()
    {
        return Err("Docker identity is missing instance_id (info.ID)".to_owned());
    }
    eprintln!(
        "[docker_live] Detected Docker {:?} (provider={:?}, instance_id={:?}, mem={:?}, cpus={:?})",
        docker_det.capabilities.version,
        docker_identity.provider,
        docker_identity.instance_id,
        docker_det.capabilities.memory_bytes,
        docker_det.capabilities.cpu_cores,
    );

    // 2. Create isolated AppContext with Docker selected as default engine.
    let tmp = tempfile::Builder::new()
        .prefix("pockets-docker-live-")
        .tempdir()
        .map_err(|e| format!("tempdir failed: {e}"))?;
    let ctx = AppContext::new(tmp.path().to_path_buf());
    engine::set_default_engine(ctx.data_dir(), EngineKind::Docker).await?;

    // 3. Import Personal Notes fixture and drive full lifecycle on Docker.
    let imported = source::import_project(&ctx.store(), &fixture_dir())?;
    let project_id = imported.id.clone();
    eprintln!("[docker_live] Imported project {project_id}");

    // Ensure cleanup happens even if an assertion fails mid-test.
    let outcome = drive_docker_steps(&ctx, &project_id, tmp.path()).await;

    let _ = project_preview::project_preview_stop(&ctx, project_id.clone()).await;
    let cleanup_res = project_lifecycle::delete_project(&ctx, project_id.clone()).await;
    // Also clean up the unique build image tag from Docker so we leave zero artifacts behind.
    let tag = format!("localhost/pockets-managed-{project_id}:build");
    let _ = runtime::run(&docker_identity.binary_path, &["rmi", "-f", &tag]).await;

    match (outcome, cleanup_res) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(e), Ok(())) => Err(e),
        (Ok(()), Err(c)) => Err(format!(
            "test passed but delete_project cleanup failed: {c}"
        )),
        (Err(e), Err(c)) => Err(format!("{e} (cleanup also failed: {c})")),
    }
}

async fn drive_docker_steps(
    ctx: &AppContext,
    project_id: &str,
    tmp_root: &Path,
) -> Result<(), String> {
    // 3. Build project on Docker.
    let built = creation::build_project(ctx, project_id.to_owned()).await?;
    if built.phase != Phase::Installed {
        return Err(format!("expected Installed phase, got {:?}", built.phase));
    }
    if built.built_image_id.is_none() {
        return Err("built project has no built_image_id".to_owned());
    }
    let binding = built
        .runtime_binding
        .as_ref()
        .ok_or("built project is missing runtime_binding")?;
    if binding.engine != EngineKind::Docker {
        return Err(format!("expected Docker binding, got {:?}", binding.engine));
    }
    if binding.instance_id.as_deref().unwrap_or("").is_empty() {
        return Err("persisted runtime_binding is missing instance_id".to_owned());
    }
    eprintln!(
        "[docker_live] Built image {:?}, pinned binding={:?}",
        built.built_image_id, binding
    );

    // 4. Verify offline mode fails closed on Docker.
    let offline_res = project_lifecycle::set_project_network_mode(
        ctx,
        project_id.to_owned(),
        NetworkMode::Offline,
    )
    .await;
    if offline_res.is_ok() {
        return Err("expected offline mode to be rejected on Docker".to_owned());
    }
    eprintln!(
        "[docker_live] Offline mode correctly rejected on Docker: {}",
        offline_res.unwrap_err()
    );

    // 5. Start project on Docker and verify HTTP read/write.
    let started = project_lifecycle::start_project(ctx, project_id.to_owned()).await?;
    if !started.ready || started.status.state != PocketState::Running {
        return Err(format!(
            "start_project did not report ready Running Pocket: {:?} ({:?})",
            started.status.state, started.status.message
        ));
    }
    let store = ctx.store();
    let refreshed = store.load(project_id)?;
    let url = started
        .status
        .url
        .clone()
        .ok_or("start_project returned no URL")?;
    let without_scheme = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("unexpected Pocket URL scheme: {url}"))?;
    let (host, port_str) = without_scheme
        .rsplit_once(':')
        .ok_or_else(|| format!("unexpected Pocket URL host:port: {url}"))?;
    let port: u16 = port_str
        .parse()
        .map_err(|_| format!("invalid Pocket URL port: {url}"))?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .resolve(host, (Ipv4Addr::LOCALHOST, port).into())
        .build()
        .map_err(|e| e.to_string())?;

    let marker = format!("docker-live-note-{}", uuid::Uuid::new_v4().simple());
    let home = http_get(&client, &format!("{url}/")).await?;
    let token = hidden_token(&home)?;
    let saved = client
        .post(format!("{url}/note"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!("note={marker}&token={token}"))
        .send()
        .await
        .map_err(|e| format!("POST /note failed: {e}"))?;
    if saved.status().as_u16() != 303 {
        return Err(format!("POST /note expected 303, got {}", saved.status()));
    }
    let after_save = http_get(&client, &format!("{url}/")).await?;
    if !after_save.contains(&marker) {
        return Err("saved note missing from GET / on Docker".to_owned());
    }
    eprintln!("[docker_live] Saved and verified note over HTTP at {url}");

    // 6. Verify resource_snapshot parses Docker stats cleanly.
    let snapshot = resource_monitor::resource_snapshot(ctx).await?;
    let entry = snapshot
        .pockets
        .iter()
        .find(|p| p.id == project_id)
        .ok_or("Docker Pocket missing from resource_snapshot")?;
    if entry.state != MonitorState::Running || entry.memory_bytes.unwrap_or(0) == 0 {
        return Err(format!(
            "unexpected Docker resource_snapshot entry: {entry:?} (warnings={:?})",
            snapshot.warnings
        ));
    }
    eprintln!(
        "[docker_live] Resource monitor reported cpu={:?}% mem={:?} bytes",
        entry.cpu_percent, entry.memory_bytes
    );

    // 7. Verify logs retrieval on Docker.
    let logs = project_lifecycle::project_logs(ctx, project_id.to_owned(), Some(50)).await?;
    eprintln!("[docker_live] Logs retrieved ({} bytes)", logs.len());

    // 8. Verify ephemeral 0600 env-file delivery leaves zero temp files behind.
    let (rt, _) =
        engine::resolve_runtime_for_binding(&refreshed.effective_runtime_binding()).await?;
    let staging_dir = ctx.staging_dir()?;
    let mut test_vars = BTreeMap::new();
    test_vars.insert(
        "POCKETS_DOCKER_SECRET_TEST".to_owned(),
        "super-secret-value-123".to_owned(),
    );
    let target = pocket::Target::managed(
        refreshed.installed_manifest(),
        project_id,
        refreshed.built_image_id.as_deref().unwrap(),
    )?;
    pocket::stop_target_with_runtime(&rt, &target).await?;
    let _ = pocket::start_target_with_runtime(
        &rt,
        &target,
        &test_vars,
        &store,
        local_sites::Site::Managed(&refreshed),
        &staging_dir,
    )
    .await?;
    let env_out = runtime::run(
        rt.binary(),
        &[
            "exec",
            &format!("pockets-project-{project_id}"),
            "printenv",
            "POCKETS_DOCKER_SECRET_TEST",
        ],
    )
    .await?;
    let printed = String::from_utf8_lossy(&env_out.stdout).trim().to_owned();
    if printed != "super-secret-value-123" {
        return Err(format!(
            "Docker ephemeral env-file secret not injected properly: got {printed:?}"
        ));
    }
    for entry in std::fs::read_dir(&staging_dir).map_err(|e| e.to_string())? {
        let name = entry.map_err(|e| e.to_string())?.file_name();
        if name.to_string_lossy().starts_with(".pockets-env-") {
            return Err(format!("stale ephemeral env file leaked: {name:?}"));
        }
    }
    eprintln!("[docker_live] Ephemeral 0600 env-file secret injected and cleaned up!");

    // 9. Export backup -> Reset data -> Verify note gone -> Restore backup -> Verify note back!
    let backup_path = tmp_root.join("docker-backup.tar");
    let suggested =
        project_lifecycle::export_project_data_to_path(ctx, project_id.to_owned(), &backup_path)
            .await?
            .file_name;
    let backup_len = std::fs::metadata(&backup_path)
        .map_err(|e| format!("backup file missing: {e}"))?
        .len();
    if backup_len == 0 {
        return Err("exported Docker backup tar is empty".to_owned());
    }
    eprintln!(
        "[docker_live] Exported Docker volume backup ({backup_len} bytes, suggested={suggested})"
    );

    let after_reset = project_lifecycle::reset_project_data(ctx, project_id.to_owned()).await?;
    if after_reset.ready || after_reset.status.state != PocketState::Stopped {
        return Err(format!(
            "expected Stopped after reset_project_data, got {:?}",
            after_reset.status.state
        ));
    }
    let started_after_reset = project_lifecycle::start_project(ctx, project_id.to_owned()).await?;
    if !started_after_reset.ready {
        return Err("Pocket not ready after starting post-reset".to_owned());
    }
    let home_after_reset = http_get(&client, &format!("{url}/")).await?;
    if home_after_reset.contains(&marker) {
        return Err("reset_project_data did not clear the note on Docker".to_owned());
    }
    eprintln!("[docker_live] Verified reset_project_data cleared volume");

    let restored = project_lifecycle::restore_project_data_from_path(
        ctx,
        project_id.to_owned(),
        &backup_path,
        Some(suggested),
    )
    .await?;
    if restored.status.ready || restored.status.status.state != PocketState::Stopped {
        return Err(format!(
            "expected Stopped after restore_project_data_from_path, got {:?}",
            restored.status.status.state
        ));
    }
    let started_after_restore =
        project_lifecycle::start_project(ctx, project_id.to_owned()).await?;
    if !started_after_restore.ready {
        return Err("Pocket not ready after starting post-restore".to_owned());
    }
    let home_after_restore = http_get(&client, &format!("{url}/")).await?;
    if !home_after_restore.contains(&marker) {
        return Err("restore_project_data_from_path did not restore the note on Docker".to_owned());
    }
    eprintln!("[docker_live] Verified restore_project_data_from_path restored saved note!");

    // 10. Runtime instance identity mismatch protection!
    let _ = project_lifecycle::stop_project(ctx, project_id.to_owned()).await?;
    let mut tampered = store.load(project_id)?;
    let original_binding = tampered.runtime_binding.clone();
    if let Some(ref mut b) = tampered.runtime_binding {
        b.instance_id = Some("00000000-0000-0000-0000-000000000000".to_owned());
    }
    store.save(&tampered)?;

    let mismatch_err = project_lifecycle::start_project(ctx, project_id.to_owned()).await;
    if mismatch_err.is_ok() {
        return Err("expected start_project to fail on runtime instance_id mismatch".to_owned());
    }
    eprintln!(
        "[docker_live] Runtime instance mismatch safely blocked start: {}",
        mismatch_err.unwrap_err()
    );

    // Restore original binding so cleanup/final check succeeds.
    tampered.runtime_binding = original_binding;
    store.save(&tampered)?;

    // 11. Live Preview on Docker (verifies dual-network loopback ingress + internal egress isolation)!
    let dev_dir = tmp_root.join("dev-workspace");
    std::fs::create_dir_all(&dev_dir).map_err(|e| format!("create dev_dir: {e}"))?;
    for file in ["Containerfile", "pocket.yaml", "package.json", "server.js"] {
        std::fs::copy(fixture_dir().join(file), dev_dir.join(file))
            .map_err(|e| format!("copy {file}: {e}"))?;
    }
    crate::development::link(&store, Some(project_id), &dev_dir)?;
    let _ = project_preview::project_preview_start(ctx, project_id.to_owned(), false).await?;
    let mut preview_url = None;
    for _ in 0..120 {
        let st =
            project_preview::project_preview_status(ctx, project_id.to_owned(), 0, false).await?;
        let preview_json =
            serde_json::to_value(&st).map_err(|e| format!("serialize preview: {e}"))?;
        let state = preview_json
            .get("state")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if state == "ready" {
            preview_url = preview_json
                .get("url")
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            break;
        }
        if state == "failed" {
            return Err(format!("Docker preview failed to start: {preview_json}"));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let preview_url =
        preview_url.ok_or("Docker preview did not reach ready state within 30 seconds")?;
    let preview_client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| e.to_string())?;
    let preview_html = http_get(&preview_client, &format!("{preview_url}/")).await?;
    if !preview_html.contains("Personal Notes") && !preview_html.contains("note") {
        return Err(format!(
            "unexpected Docker preview HTTP response from {preview_url}"
        ));
    }
    // Verify preview container itself has ZERO outbound internet egress!
    let egress_attempt = runtime::run(
        rt.binary(),
        &[
            "exec",
            &format!("pockets-preview-{project_id}"),
            "node",
            "-e",
            "fetch('https://1.1.1.1',{signal:AbortSignal.timeout(2000)}).then(()=>process.exit(0),()=>process.exit(1))",
        ],
    )
    .await;
    if egress_attempt.is_ok() {
        let _ = project_preview::project_preview_stop(ctx, project_id.to_owned()).await;
        return Err("Docker preview container unexpectedly reached 1.1.1.1!".to_owned());
    }
    let stopped_preview = project_preview::project_preview_stop(ctx, project_id.to_owned()).await?;
    if !stopped_preview {
        return Err("project_preview_stop returned false on Docker".to_owned());
    }
    eprintln!("[docker_live] Live Preview on Docker served {preview_url} with verified zero internet egress and clean stop!");

    Ok(())
}

#[tokio::test]
#[ignore = "requires running Docker Desktop; builds and runs isolated Personal Notes fixture"]
async fn docker_live_full_lifecycle_backup_secrets_and_identity() {
    if let Err(err) = run_docker_lifecycle_test().await {
        panic!("Docker live test failed: {err}");
    }
}
