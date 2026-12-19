//! Opt-in live 3-tier storage & external folder integration tests on Docker & Podman.
//!
//! Verifies:
//! 1. Startup refusal before required external folder / user-selected grants exist.
//! 2. VM visibility probe passes for real host folders shared into both Docker & Podman VMs.
//! 3. Read-only external folder serves host files and kernel-blocks container writes (EROFS).
//! 4. Runtime disconnection monitor safely stops the Pocket when storage disappears.
//! 5. Pre-flight sentinel refuses startup while storage is disconnected.
//! 6. `delete_project` removes Pockets' managed volume & container while leaving user folders 100% untouched.
//!
//! Run with:
//! `cargo test -p pockets-core --lib storage_live -- --ignored --nocapture --test-threads=1`

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::engine::{self, EngineKind};
use crate::manifest::FolderAccess;
use crate::pocket::PocketState;
use crate::runtime_settings::Environment;
use crate::storage_grants::GrantKind;
use crate::storage_monitor::{GrantHealthState, StorageDisconnectMonitor};
use crate::{creation, project_lifecycle, source, storage_monitor, AppContext};

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/media-browser-demo")
}

struct TempHomeDir(PathBuf);

impl TempHomeDir {
    fn new(prefix: &str) -> Result<Self, String> {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or("HOME env var missing")?;
        // Place inside `$HOME/.cache` (shared into both macOS Podman libkrun VM and Docker Desktop VM,
        // and outside blocked `$HOME/Library` and `$HOME/.ssh`).
        let base = home
            .join(".cache")
            .join(format!("{prefix}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&base).map_err(|e| format!("create test dir: {e}"))?;
        Ok(Self(base))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempHomeDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn run_storage_suite(engine: EngineKind) -> Result<(), String> {
    let _ports = crate::local_sites::lock_live_test_ports()?;
    let tag = format!("[storage_live:{}]", engine.as_str());
    let (rt, _) = engine::resolve_runtime(engine).await?;

    // Data dir in /tmp (strictly disjoint from user storage dir in $HOME/.cache).
    let data_tmp = tempfile::Builder::new()
        .prefix(&format!("pockets-storage-data-{}-", engine.as_str()))
        .tempdir_in("/tmp")
        .map_err(|e| format!("tempdir failed: {e}"))?;
    let user_tmp = TempHomeDir::new(&format!("pockets-storage-live-{}", engine.as_str()))?;
    let media_dir = user_tmp.path().join("movies");
    let moved_media_dir = user_tmp.path().join("movies-disconnected");
    let cache_dir = user_tmp.path().join("cache");
    std::fs::create_dir_all(&media_dir).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&cache_dir).map_err(|e| e.to_string())?;
    std::fs::write(media_dir.join("movie.txt"), "Blade Runner 2049").map_err(|e| e.to_string())?;
    std::fs::write(cache_dir.join("keep.txt"), "user-cache-keep").map_err(|e| e.to_string())?;

    let ctx = AppContext::new(data_tmp.path().to_path_buf());
    engine::set_default_engine(ctx.data_dir(), engine).await?;

    let imported = source::import_project(&ctx.store(), &fixture_dir())?;
    let project_id = imported.id.clone();

    let outcome = drive_storage_steps(
        &ctx,
        &project_id,
        &media_dir,
        &moved_media_dir,
        &cache_dir,
        &tag,
    )
    .await;

    // Ensure moved dir is back before cleanup/assertions.
    if !media_dir.exists() && moved_media_dir.exists() {
        let _ = std::fs::rename(&moved_media_dir, &media_dir);
    }

    let cleanup = project_lifecycle::delete_project(&ctx, project_id.clone()).await;

    // CRITICAL SAFETY CHECK: `delete_project` MUST NEVER delete user external folders or user-selected storage!
    let user_files_intact = media_dir.join("movie.txt").is_file()
        && cache_dir.join("keep.txt").is_file()
        && !media_dir.join("should-fail.txt").exists();

    let remaining_vols = rt
        .volume_list(Some(&format!("^pockets-project-{project_id}-")))
        .await
        .unwrap_or_default();

    match (
        outcome,
        cleanup,
        user_files_intact,
        remaining_vols.is_empty(),
    ) {
        (Ok(()), Ok(()), true, true) => {
            eprintln!("{tag} Verified delete_project cleaned managed volume & left user folders 100% intact!");
            Ok(())
        }
        (Err(e), _, _, _) => Err(e),
        (Ok(()), Err(c), _, _) => Err(format!("suite passed but delete_project failed: {c}")),
        (Ok(()), Ok(()), false, _) => {
            Err("CRITICAL: delete_project or container mutated/deleted user host files!".to_owned())
        }
        (Ok(()), Ok(()), true, false) => Err(format!(
            "managed volumes leaked after delete_project: {remaining_vols:?}"
        )),
    }
}

async fn drive_storage_steps(
    ctx: &AppContext,
    project_id: &str,
    media_dir: &Path,
    moved_media_dir: &Path,
    cache_dir: &Path,
    tag: &str,
) -> Result<(), String> {
    let _built = creation::build_project(ctx, project_id.to_owned()).await?;
    eprintln!("{tag} Built media-browser-demo Pocket");

    // 1. Starting before granting required storage MUST fail cleanly.
    let missing_err = project_lifecycle::start_project(ctx, project_id.to_owned()).await;
    if missing_err.is_ok() {
        return Err(
            "expected start_project to fail before required storage grants exist".to_owned(),
        );
    }
    eprintln!(
        "{tag} Unapproved start safely refused: {}",
        missing_err.unwrap_err()
    );

    // 2. Approve Tier C external folder (read-only) + Tier B user-selected cache (read-write).
    let ext_res = project_lifecycle::set_project_storage_grant(
        ctx,
        project_id.to_owned(),
        Environment::Installed,
        GrantKind::ExternalFolder,
        "media_library".to_owned(),
        "media".to_owned(),
        "/media".to_owned(),
        media_dir.to_path_buf(),
        FolderAccess::ReadOnly,
        None,
    )
    .await?;
    if ext_res.health.state != GrantHealthState::Ready {
        return Err(format!(
            "media_library grant not ready: {:?}",
            ext_res.health
        ));
    }

    let vol_res = project_lifecycle::set_project_storage_grant(
        ctx,
        project_id.to_owned(),
        Environment::Installed,
        GrantKind::UserSelectedVolume,
        "library_cache".to_owned(),
        "media".to_owned(),
        "/cache".to_owned(),
        cache_dir.to_path_buf(),
        FolderAccess::ReadWrite,
        None,
    )
    .await?;
    if vol_res.health.state != GrantHealthState::Ready {
        return Err(format!(
            "library_cache grant not ready: {:?}",
            vol_res.health
        ));
    }
    eprintln!("{tag} Approved Tier B + Tier C grants; both passed host + VM visibility probes!");

    // 3. Start Pocket and read host media file over HTTP.
    let started = project_lifecycle::start_project(ctx, project_id.to_owned()).await?;
    if !started.ready || started.status.state != PocketState::Running {
        return Err(format!(
            "Pocket failed to start with approved grants: {:?} ({})",
            started.status.state, started.status.message
        ));
    }
    let url = started
        .status
        .url
        .clone()
        .ok_or("missing URL for running media Pocket")?;
    let without_scheme = url.strip_prefix("http://").unwrap_or(&url);
    let (host, port_str) = without_scheme
        .rsplit_once(':')
        .ok_or_else(|| format!("bad url {url}"))?;
    let port: u16 = port_str.parse().map_err(|_| format!("bad port {url}"))?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .resolve(host, (Ipv4Addr::LOCALHOST, port).into())
        .build()
        .map_err(|e| e.to_string())?;

    let files_text = client
        .get(format!("{url}/files"))
        .send()
        .await
        .map_err(|e| format!("GET /files failed: {e}"))?
        .text()
        .await
        .map_err(|e| format!("GET /files read failed: {e}"))?;
    let files_resp: serde_json::Value =
        serde_json::from_str(&files_text).map_err(|e| format!("GET /files JSON failed: {e}"))?;
    if files_resp.get("sample").and_then(|v| v.as_str()) != Some("Blade Runner 2049") {
        return Err(format!("expected movie.txt contents, got {files_resp}"));
    }
    eprintln!("{tag} Verified container read host file from external read-only folder!");

    // 4. Verify kernel enforces read-only isolation inside the container!
    let write_resp = client
        .post(format!("{url}/attempt-write"))
        .send()
        .await
        .map_err(|e| format!("POST /attempt-write failed: {e}"))?;
    if write_resp.status().as_u16() != 403 {
        return Err(format!(
            "CRITICAL: write into read-only external folder was NOT blocked (HTTP {})!",
            write_resp.status()
        ));
    }
    let write_text = write_resp.text().await.map_err(|e| e.to_string())?;
    let write_body: serde_json::Value =
        serde_json::from_str(&write_text).map_err(|e| e.to_string())?;
    eprintln!("{tag} Kernel blocked write into read-only external folder: {write_body}");

    // 5. Simulate storage disconnection while running -> runtime monitor safely stops Pocket!
    std::fs::rename(media_dir, moved_media_dir).map_err(|e| format!("simulate disconnect: {e}"))?;
    let mut monitor = StorageDisconnectMonitor::new(Duration::from_millis(0));
    let stopped_list = storage_monitor::handle_disconnected_storage(ctx, &mut monitor).await;
    if !stopped_list.iter().any(|(id, _)| id == project_id) {
        return Err(
            "StorageDisconnectMonitor did not stop Pocket when external folder disappeared"
                .to_owned(),
        );
    }
    let after_disconnect = project_lifecycle::project_status(ctx, project_id.to_owned()).await?;
    if after_disconnect.status.state != PocketState::Stopped {
        return Err(format!(
            "expected Stopped after disconnect, got {:?}",
            after_disconnect.status.state
        ));
    }
    eprintln!(
        "{tag} Runtime disconnection monitor safely stopped Pocket when storage disappeared!"
    );

    // 6. Attempt start while disconnected -> pre-flight sentinel refuses!
    let refused_start = project_lifecycle::start_project(ctx, project_id.to_owned()).await;
    if refused_start.is_ok() {
        return Err(
            "expected pre-flight sentinel to refuse start while storage disconnected".to_owned(),
        );
    }
    eprintln!(
        "{tag} Pre-flight sentinel blocked disconnected start: {}",
        refused_start.unwrap_err()
    );

    // 7. Reconnect folder -> start succeeds cleanly again!
    std::fs::rename(moved_media_dir, media_dir).map_err(|e| format!("reconnect: {e}"))?;
    let recovered = project_lifecycle::start_project(ctx, project_id.to_owned()).await?;
    if !recovered.ready {
        return Err("Pocket did not recover after external folder reconnected".to_owned());
    }
    eprintln!("{tag} Pocket recovered cleanly after external folder reconnected!");

    Ok(())
}

#[tokio::test]
#[ignore = "requires running Docker Desktop; exercises 3-tier storage, RO enforcement, and disconnect handling"]
async fn storage_live_external_folder_on_docker() {
    if let Err(err) = run_storage_suite(EngineKind::Docker).await {
        panic!("storage live test on Docker failed: {err}");
    }
}

#[tokio::test]
#[ignore = "requires running Podman; exercises 3-tier storage, RO enforcement, and disconnect handling"]
async fn storage_live_external_folder_on_podman() {
    if let Err(err) = run_storage_suite(EngineKind::Podman).await {
        panic!("storage live test on Podman failed: {err}");
    }
}
