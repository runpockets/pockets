//! Core engine for Pockets (macOS and Linux): Podman orchestration, project
//! store, live development preview, Tailscale Serve integration, runtime
//! secrets, backups, version history, and resource monitoring.

#[cfg(not(unix))]
compile_error!(
    "Pockets supports macOS and Linux. On Windows, run Pockets inside WSL2 using the Linux installer."
);

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;

pub mod app_plan;
pub mod app_update;
#[cfg(test)]
mod backup_live;
pub mod backup_v2;
pub mod builder;
pub mod compose;
pub mod creation;
pub mod data_snapshots;
pub mod development;
pub mod development_commands;
#[cfg(test)]
mod docker_live;
pub mod engine;
pub mod favicon;
pub mod fs_browser;
pub mod git;
pub mod github_install;
pub mod health;
pub mod hub;
pub mod local_sites;
#[cfg(test)]
mod managed_live;
pub mod manifest;
#[cfg(test)]
mod multi_service_live;
pub mod nas_mount;
pub mod orchestrator;
pub mod pocket;
pub mod pocketize;
pub mod podman_volumes;
pub mod preview;
pub mod preview_egress;
pub mod preview_proxy;
pub mod preview_source;
pub mod project_lifecycle;
pub mod project_preview;
pub mod project_updates;
pub mod projects;
pub mod resource_monitor;
pub mod revision_commands;
pub mod revisions;
pub mod runtime;
pub mod runtime_env;
pub mod runtime_settings;
pub mod scaffold;
pub mod source;
pub mod storage_grants;
#[cfg(test)]
mod storage_live;
pub mod storage_monitor;
pub mod tailscale;
pub mod tailscale_portal;
pub mod uninstall;
pub mod upstream;
pub mod validate;
pub mod versions;

/// Semantic version baked into this Pockets binary (set from the release tag
/// via `POCKETS_VERSION`, falling back to `CARGO_PKG_VERSION` in local builds).
pub const APP_VERSION: &str = env!("POCKETS_APP_VERSION");

/// Shared lifecycle lock serializing mutating Podman operations across Pockets.
#[derive(Clone, Default)]
pub struct Controller {
    lifecycle: Arc<tokio::sync::RwLock<()>>,
}

impl Controller {
    pub(crate) async fn lifecycle_guard(&self) -> tokio::sync::RwLockWriteGuard<'_, ()> {
        self.lifecycle.write().await
    }
}

/// Process-wide Pockets runtime context shared by the CLI and HTTP daemon.
#[derive(Clone)]
pub struct AppContext {
    data_dir: PathBuf,
    pub controller: Controller,
    pub runtime_settings: Arc<runtime_settings::RuntimeSettings>,
    pub build_jobs: Arc<creation::BuildJobs>,
    pub previews: preview::Previews,
    pub project_previews: project_preview::ProjectPreviews,
    pub tailscale_portal: Arc<tailscale_portal::TailscalePortal>,
    pub tailscale_preview_shares: tailscale::PreviewShares,
}

impl AppContext {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            controller: Controller::default(),
            runtime_settings: Arc::new(runtime_settings::RuntimeSettings::default()),
            build_jobs: Arc::new(creation::BuildJobs::default()),
            previews: preview::Previews::default(),
            project_previews: project_preview::ProjectPreviews::default(),
            tailscale_portal: Arc::new(tailscale_portal::TailscalePortal::default()),
            tailscale_preview_shares: tailscale::PreviewShares::default(),
        }
    }

    pub fn from_default_data_dir() -> Result<Self, String> {
        Ok(Self::new(fs_browser::default_data_dir()?))
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn store(&self) -> projects::Store {
        projects::Store::new(self.data_dir.join("projects"))
    }

    /// Ensures an owner-only (`0700`) staging directory exists under Pockets'
    /// data directory for temporary backup exports, uploads, and pre-restore
    /// rollback snapshots (avoiding small RAM-backed `/tmp` filesystems).
    pub fn staging_dir(&self) -> Result<PathBuf, String> {
        let dir = self.data_dir.join("tmp");
        std::fs::create_dir_all(&dir)
            .map_err(|err| format!("Could not create Pockets staging directory: {err}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        Ok(dir)
    }

    /// Runs non-fatal startup maintenance: sweeps orphaned preview containers
    /// and stale transfer staging files, restarts installed Pockets that were
    /// left running before a reboot, and restores the Tailscale port 443
    /// launcher if any installed Pocket is opted in.
    pub async fn startup_housekeeping(&self) {
        sweep_stale_staging_files(&self.data_dir.join("tmp"));
        for problem in preview::sweep_at_launch(self).await {
            eprintln!("preview orphan sweep: {problem}");
        }
        for note in backup_v2::recover_interrupted_transactions(self).await {
            eprintln!("pockets recovery: {note}");
        }
        project_lifecycle::reconcile_desired_running(self).await;
        let store = self.store();
        tailscale::startup_sync_portal(&store, &self.tailscale_portal).await;
    }
}

/// Removes stale temporary transfer archives (`pockets-export-*`,
/// `.pockets-export-*`, `pockets-import-*`) left behind after a crash while
/// leaving `pockets-restore-rollback-*` manual recovery snapshots intact.
pub(crate) fn sweep_stale_staging_files(staging_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(staging_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with("pockets-export-")
            || name.starts_with(".pockets-export-")
            || name.starts_with(".pockets-env-")
            || name.starts_with("pockets-import-")
        {
            let _ = std::fs::remove_file(&path);
        } else if name.starts_with("pockets-v2-export-")
            || name.starts_with("pockets-v2-restore-")
            || name.starts_with("pockets-v2-rollback-")
        {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

/// Command-facing Pocket status: Podman-reconciled status flattened with HTTP
/// readiness and optional Tailscale sharing status.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PocketView {
    #[serde(flatten)]
    pub status: pocket::PocketStatus,
    pub ready: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tailscale: Option<tailscale::TailscaleShareView>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<orchestrator::ServiceStatusView>,
}

impl PocketView {
    fn for_site(
        mut self,
        store: &projects::Store,
        site: local_sites::Site<'_>,
    ) -> Result<Self, String> {
        self.status.url = if self.ready {
            Some(
                site.running_address(store, self.status.url.as_deref())?
                    .url(),
            )
        } else {
            None
        };
        Ok(self)
    }
}

/// Locates Podman or returns an OS-specific install instruction.
pub fn require_podman() -> Result<PathBuf, String> {
    runtime::find_podman().ok_or_else(runtime::missing_podman_message)
}

/// Reconciles the bundled Pocket status from the active container runtime and probes `/health`.
pub(crate) async fn read_status_with_runtime(
    rt: &engine::ContainerRuntime,
) -> Result<PocketView, String> {
    let status = pocket::inspect_target_with_runtime(rt, &pocket::Target::bundled()).await?;
    let ready = match &status.url {
        Some(url) if status.state == pocket::PocketState::Running => {
            let manifest = manifest::bundled_manifest()?;
            health::is_ready(url, &manifest.web.healthcheck).await?
        }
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
#[allow(dead_code)]
pub(crate) async fn read_status(bin: &Path) -> Result<PocketView, String> {
    read_status_with_runtime(&engine::ContainerRuntime::podman(bin)).await
}

pub fn get_manifest() -> Result<manifest::Manifest, String> {
    let manifest = manifest::bundled_manifest()?;
    manifest.validate_host()?;
    Ok(manifest)
}

/// Probes all supported runtimes and returns the active engine's legacy-compatible
/// [`runtime::DetectionReport`].
pub async fn detect_runtime() -> runtime::DetectionReport {
    match fs_browser::default_data_dir() {
        Ok(dir) => engine::detect_overview(&dir)
            .await
            .active
            .to_legacy_report(),
        Err(_) => runtime::detect_runtime().await,
    }
}

/// Probes all supported runtimes for `ctx` and returns the active engine's report.
pub async fn detect_runtime_for_context(ctx: &AppContext) -> runtime::DetectionReport {
    engine::detect_overview(ctx.data_dir())
        .await
        .active
        .to_legacy_report()
}

/// Full multi-runtime discovery overview (Podman + Docker, capabilities, security profile).
pub async fn detect_runtime_overview(ctx: &AppContext) -> engine::RuntimeOverview {
    engine::detect_overview(ctx.data_dir()).await
}

/// Persists the installation-wide default engine for newly installed Pockets.
pub async fn set_default_runtime(
    ctx: &AppContext,
    engine_kind: engine::EngineKind,
) -> Result<engine::RuntimeOverview, String> {
    engine::set_default_engine(ctx.data_dir(), engine_kind).await
}

pub async fn bootstrap_runtime() -> runtime::DetectionReport {
    match fs_browser::default_data_dir() {
        Ok(dir) => engine::bootstrap_engine(&dir, None)
            .await
            .active
            .to_legacy_report(),
        Err(_) => runtime::bootstrap_runtime().await,
    }
}

pub async fn bootstrap_runtime_for_context(
    ctx: &AppContext,
    engine_kind: Option<engine::EngineKind>,
) -> engine::RuntimeOverview {
    engine::bootstrap_engine(ctx.data_dir(), engine_kind).await
}

pub async fn detect_tailscale(ctx: &AppContext) -> Result<tailscale::TailscaleReport, String> {
    Ok(tailscale::detect_tailscale(&ctx.tailscale_portal).await)
}

pub async fn pocket_status(ctx: &AppContext) -> Result<PocketView, String> {
    let _serializing = ctx.controller.lifecycle_guard().await;
    let (rt, _) = engine::resolve_default_runtime(ctx.data_dir()).await?;
    let store = ctx.store();
    read_status_with_runtime(&rt)
        .await?
        .for_site(&store, local_sites::Site::Bundled)
}

pub async fn start_pocket(ctx: &AppContext) -> Result<PocketView, String> {
    let _serializing = ctx.controller.lifecycle_guard().await;
    let (rt, _) = engine::resolve_default_runtime(ctx.data_dir()).await?;
    let manifest = manifest::bundled_manifest()?;
    let store = ctx.store();
    let staging_dir = ctx.staging_dir()?;
    let status = pocket::start_target_with_runtime(
        &rt,
        &pocket::Target::bundled(),
        &Default::default(),
        &store,
        local_sites::Site::Bundled,
        &staging_dir,
    )
    .await?;
    let url = match &status.url {
        Some(url) if status.state == pocket::PocketState::Running => url.clone(),
        _ => return Err(format!("The Pocket did not start. {}", status.message)),
    };
    health::wait_ready(&url, &manifest.web.healthcheck).await?;
    read_status_with_runtime(&rt)
        .await?
        .for_site(&store, local_sites::Site::Bundled)
}

pub async fn stop_pocket(ctx: &AppContext) -> Result<PocketView, String> {
    let _serializing = ctx.controller.lifecycle_guard().await;
    let (rt, _) = engine::resolve_default_runtime(ctx.data_dir()).await?;
    let status = pocket::stop_target_with_runtime(&rt, &pocket::Target::bundled()).await?;
    Ok(PocketView {
        status,
        ready: false,
        tailscale: None,
        services: Vec::new(),
    })
}

pub async fn open_pocket(
    ctx: &AppContext,
    open_host_browser: bool,
    prefer_remote: bool,
) -> Result<String, String> {
    let _serializing = ctx.controller.lifecycle_guard().await;
    let (rt, _) = engine::resolve_default_runtime(ctx.data_dir()).await?;
    let view = read_status_with_runtime(&rt).await?;
    if !view.ready {
        return Err(
            "The Pocket is not reachable yet. Start it and wait until it reports ready.".to_owned(),
        );
    }
    let store = ctx.store();
    let address = local_sites::Site::Bundled.running_address(&store, view.status.url.as_deref())?;
    let url = if prefer_remote {
        tailscale::enable_port_serve(address.port).await.map_err(|err| {
            format!(
                "Could not open this Pocket remotely over Tailscale ({err}). \
                 Local address on the host is {} (forward port {} over SSH if not using Tailscale).",
                address.url(),
                address.port
            )
        })?
    } else {
        address.url()
    };
    if open_host_browser {
        open_in_browser(&url).await?;
    }
    Ok(url)
}

/// Opens a validated local URL in the host OS's default browser without a shell.
pub async fn open_in_browser(url: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        runtime::run(Path::new("/usr/bin/open"), &[url])
            .await
            .map(|_| ())
    }
    #[cfg(not(target_os = "macos"))]
    {
        runtime::run(Path::new("xdg-open"), &[url])
            .await
            .map(|_| ())
    }
}

/// Opens a local directory in the host OS's file manager without a shell.
pub async fn open_path_in_os(path: &Path) -> Result<(), String> {
    let path_str = path
        .to_str()
        .ok_or("The folder path must be valid UTF-8.")?;
    #[cfg(target_os = "macos")]
    {
        runtime::run(Path::new("/usr/bin/open"), &[path_str])
            .await
            .map(|_| ())
    }
    #[cfg(not(target_os = "macos"))]
    {
        runtime::run(Path::new("xdg-open"), &[path_str])
            .await
            .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staging_dir_is_owner_only_and_sweep_preserves_rollback_archives() {
        let temp = tempfile::tempdir().expect("temp data dir");
        let ctx = AppContext::new(temp.path().to_path_buf());
        let staging = ctx.staging_dir().expect("staging dir created");
        assert_eq!(staging, temp.path().join("tmp"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&staging).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "staging directory must be owner-only 0700");
        }

        let stale_export = staging.join("pockets-export-123.tar");
        let stale_dot_export = staging.join(".pockets-export-123-abc.tmp");
        let stale_import = staging.join("pockets-import-456.tar");
        let rollback = staging.join("pockets-restore-rollback-789.tar");
        std::fs::write(&stale_export, b"export").unwrap();
        std::fs::write(&stale_dot_export, b"dot-export").unwrap();
        std::fs::write(&stale_import, b"import").unwrap();
        std::fs::write(&rollback, b"rollback").unwrap();

        sweep_stale_staging_files(&staging);

        assert!(!stale_export.exists(), "stale export should be swept");
        assert!(
            !stale_dot_export.exists(),
            "stale hidden export temp file should be swept"
        );
        assert!(!stale_import.exists(), "stale import should be swept");
        assert!(
            rollback.exists(),
            "manual rollback recovery archive must be preserved"
        );
    }
}
