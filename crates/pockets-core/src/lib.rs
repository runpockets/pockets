//! Core engine for Pockets (macOS and Linux): Podman orchestration, project
//! store, live development preview, Tailscale Serve integration, runtime
//! secrets, backups, version history, and resource monitoring.

#[cfg(not(unix))]
compile_error!(
    "Pockets supports macOS and Linux. On Windows, run Pockets inside WSL2 using the Linux installer."
);

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;

pub mod app_plan;
pub mod app_update;
#[cfg(test)]
mod backup_live;
#[cfg(test)]
mod backup_safety_tests;
pub mod backup_v2;
pub mod builder;
pub mod compose;
mod containerfile;
pub mod creation;
pub mod data_snapshots;
pub mod development;
pub mod development_commands;
#[cfg(test)]
mod docker_live;
pub mod encrypted_backups;
pub mod engine;
pub mod favicon;
pub mod fs_browser;
pub mod git;
pub mod github_install;
pub mod health;
pub mod hub;
pub mod lan;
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
pub mod recovery;
pub mod releases;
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
pub mod storage_usage;
pub mod tailscale;
pub mod tailscale_portal;
pub mod uninstall;
pub mod upstream;
pub mod validate;
pub mod versions;
mod whole_pocket;

/// Semantic version baked into this Pockets binary (set from the release tag
/// via `POCKETS_VERSION`, falling back to `CARGO_PKG_VERSION` in local builds).
pub const APP_VERSION: &str = env!("POCKETS_APP_VERSION");

/// Locked in the data folder by whichever process is changing a Pocket.
pub const LIFECYCLE_LOCK: &str = "lifecycle.lock";

/// Shared lifecycle lock serializing mutating Podman operations across Pockets,
/// including those of other processes that use the same data folder.
#[derive(Clone, Default)]
pub struct Controller {
    lifecycle: Arc<tokio::sync::RwLock<()>>,
    /// Absent only in tests that have no data folder.
    lock_file: Option<Arc<Path>>,
    pub lan: lan::LanShares,
}

/// Held while a Pocket is being changed.
pub(crate) struct LifecycleGuard<'a> {
    /// Unlocked by closing it, which also happens if this process is killed.
    _shared: Option<std::fs::File>,
    _local: tokio::sync::RwLockWriteGuard<'a, ()>,
}

impl Controller {
    fn for_data_dir(data_dir: &Path) -> Self {
        Self {
            lock_file: Some(data_dir.join(LIFECYCLE_LOCK).into()),
            ..Self::default()
        }
    }

    pub(crate) async fn lifecycle_guard(&self) -> Result<LifecycleGuard<'_>, String> {
        let local = self.lifecycle.write().await;
        Ok(LifecycleGuard {
            _shared: self.lock_shared().await?,
            _local: local,
        })
    }

    async fn lock_shared(&self) -> Result<Option<std::fs::File>, String> {
        let Some(path) = self.lock_file.as_deref() else {
            return Ok(None);
        };
        let file = open_lock_file(path)?;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Some(file)),
                Err(std::fs::TryLockError::WouldBlock) => {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                Err(std::fs::TryLockError::Error(err)) => {
                    return Err(format!(
                        "Cannot safely change Pockets without locking the data folder: {err}"
                    ));
                }
            }
        }
    }

    /// Whether another process has been changing a Pocket for a whole second,
    /// so that whoever started a command can be told why it waits.
    pub async fn is_busy_elsewhere(&self) -> bool {
        let quick = std::time::Duration::from_secs(1);
        tokio::time::timeout(quick, self.lock_shared())
            .await
            .is_err()
    }
}

fn open_lock_file(path: &Path) -> Result<std::fs::File, String> {
    use std::os::unix::fs::OpenOptionsExt;
    path.parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| {
            std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(path)
        })
        .map_err(|err| format!("Cannot lock {}: {err}", path.display()))
}

/// Cooperative cancellation handle shared between an active operation and
/// callers that may cancel it (such as an explicit cancel RPC or dropped HTTP
/// request).
#[derive(Clone, Default)]
pub struct CancelToken {
    inner: Arc<CancelTokenInner>,
}

#[derive(Default)]
struct CancelTokenInner {
    cancelled: AtomicBool,
    notify: tokio::sync::Notify,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.inner.cancelled.store(true, Ordering::Release);
        self.inner.notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::Acquire)
    }

    pub async fn cancelled(&self) {
        let notified = self.inner.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }
}

struct ActiveBackupExport {
    export_id: u64,
    cancel: CancelToken,
    finished: AtomicBool,
    done: tokio::sync::Notify,
}

impl ActiveBackupExport {
    fn mark_finished(&self) {
        self.finished.store(true, Ordering::Release);
        self.done.notify_waiters();
    }

    async fn wait_finished(&self) {
        let notified = self.done.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.finished.load(Ordering::Acquire) {
            return;
        }
        notified.await;
    }
}

/// Tracks active backup exports per Pocket so an in-flight export can be
/// cancelled cleanly and callers can await cleanup completion.
#[derive(Clone, Default)]
pub struct BackupExports {
    inner: Arc<BackupExportsInner>,
}

#[derive(Default)]
struct BackupExportsInner {
    next_id: std::sync::atomic::AtomicU64,
    active: Mutex<HashMap<String, Vec<Arc<ActiveBackupExport>>>>,
}

/// Unregisters an active backup export and wakes any waiting cancel requests
/// when dropped.
pub struct BackupExportRegistration {
    inner: Arc<BackupExportsInner>,
    project_id: String,
    entry: Arc<ActiveBackupExport>,
}

impl Drop for BackupExportRegistration {
    fn drop(&mut self) {
        {
            let mut map = self.inner.active.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entries) = map.get_mut(&self.project_id) {
                entries.retain(|e| e.export_id != self.entry.export_id);
                if entries.is_empty() {
                    map.remove(&self.project_id);
                }
            }
        }
        self.entry.mark_finished();
    }
}

impl BackupExports {
    pub fn register(&self, project_id: &str) -> (CancelToken, BackupExportRegistration) {
        let export_id = self
            .inner
            .next_id
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        let cancel = CancelToken::new();
        let entry = Arc::new(ActiveBackupExport {
            export_id,
            cancel: cancel.clone(),
            finished: AtomicBool::new(false),
            done: tokio::sync::Notify::new(),
        });
        {
            let mut map = self.inner.active.lock().unwrap_or_else(|e| e.into_inner());
            map.entry(project_id.to_owned())
                .or_default()
                .push(entry.clone());
        }
        let registration = BackupExportRegistration {
            inner: self.inner.clone(),
            project_id: project_id.to_owned(),
            entry,
        };
        (cancel, registration)
    }

    /// Cancels all active backup exports for `project_id` and waits for their
    /// cleanup (killing helper processes, deleting temp files, and restarting
    /// quiesced v2 services) to finish. Returns `true` if at least one active
    /// export was found.
    pub async fn cancel(&self, project_id: &str) -> bool {
        let entries: Vec<Arc<ActiveBackupExport>> = {
            let map = self.inner.active.lock().unwrap_or_else(|e| e.into_inner());
            map.get(project_id).cloned().unwrap_or_default()
        };
        if entries.is_empty() {
            return false;
        }
        for entry in &entries {
            entry.cancel.cancel();
        }
        for entry in &entries {
            entry.wait_finished().await;
        }
        true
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
    pub backup_exports: BackupExports,
    /// Keeps encrypted backups, restores and checks out of each other's way.
    pub encrypted_backups: Arc<encrypted_backups::Work>,
    pub tailscale_portal: Arc<tailscale_portal::TailscalePortal>,
    pub tailscale_preview_shares: tailscale::PreviewShares,
}

impl AppContext {
    pub fn new(data_dir: PathBuf) -> Self {
        let controller = Controller::for_data_dir(&data_dir);
        let runtime_settings = Arc::new(runtime_settings::RuntimeSettings::default());
        let build_jobs = Arc::new(creation::BuildJobs::default());
        let previews = preview::Previews::default();
        let project_previews = project_preview::ProjectPreviews::default();
        let backup_exports = BackupExports::default();
        let encrypted_backups = Arc::new(encrypted_backups::Work::default());
        let tailscale_portal = Arc::new(tailscale_portal::TailscalePortal::default());
        let tailscale_preview_shares = tailscale::PreviewShares::default();

        let weak_portal = Arc::downgrade(&tailscale_portal);
        let cb_data_dir = data_dir.clone();
        let cb_controller = controller.clone();
        let cb_runtime_settings = Arc::clone(&runtime_settings);
        let cb_build_jobs = Arc::clone(&build_jobs);
        let cb_previews = previews.clone();
        let cb_project_previews = project_previews.clone();
        let cb_backup_exports = backup_exports.clone();
        let cb_encrypted_backups = Arc::clone(&encrypted_backups);
        let cb_preview_shares = tailscale_preview_shares.clone();
        tailscale_portal.set_lifecycle_handler(Arc::new(move |project_id, action| {
            let weak_portal = weak_portal.clone();
            let data_dir = cb_data_dir.clone();
            let controller = cb_controller.clone();
            let runtime_settings = Arc::clone(&cb_runtime_settings);
            let build_jobs = Arc::clone(&cb_build_jobs);
            let previews = cb_previews.clone();
            let project_previews = cb_project_previews.clone();
            let backup_exports = cb_backup_exports.clone();
            let encrypted_backups = Arc::clone(&cb_encrypted_backups);
            let tailscale_preview_shares = cb_preview_shares.clone();
            Box::pin(async move {
                let portal = weak_portal
                    .upgrade()
                    .ok_or_else(|| "Pockets portal is no longer active.".to_owned())?;
                let ctx = AppContext {
                    data_dir,
                    controller,
                    runtime_settings,
                    build_jobs,
                    previews,
                    project_previews,
                    backup_exports,
                    encrypted_backups,
                    tailscale_portal: portal,
                    tailscale_preview_shares,
                };
                match action {
                    tailscale_portal::PortalAction::Start => {
                        project_lifecycle::start_project(&ctx, project_id)
                            .await
                            .map(|_| ())
                    }
                    tailscale_portal::PortalAction::Stop => {
                        project_lifecycle::stop_project(&ctx, project_id)
                            .await
                            .map(|_| ())
                    }
                }
            })
        }));

        Self {
            data_dir,
            controller,
            runtime_settings,
            build_jobs,
            previews,
            project_previews,
            backup_exports,
            encrypted_backups,
            tailscale_portal,
            tailscale_preview_shares,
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

    /// Keep the file open for the entire daemon lifetime. Claim the folder
    /// before accepting requests or sweeping interrupted transfers.
    pub async fn claim_daemon(&self) -> Result<std::fs::File, String> {
        let daemon = open_lock_file(&self.data_dir.join("daemon.lock"))?;
        // A program that the previous daemon was just starting can hold a copy
        // of its lock for a moment.
        let mut tries = 0;
        while let Err(err) = daemon.try_lock() {
            tries += 1;
            if tries > 20 {
                return Err(format!(
                    "Cannot claim the Pockets data folder. Check for another running daemon: {err}"
                ));
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let _guard = self.controller.lifecycle_guard().await?;
        sweep_stale_staging_files(&self.data_dir.join("tmp"));
        data_snapshots::sweep_partial_archives(&self.data_dir);
        Ok(daemon)
    }

    pub async fn startup_housekeeping(&self) {
        if let Err(problem) = recovery::keep_pockets_on_this_host(self, None).await {
            eprintln!("pockets: could not check which Pockets are installed here: {problem}");
        }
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
            || name.starts_with("pockets-recover-")
            || name.starts_with("pockets-whole-")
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

/// Derives a domain-separated 64-hex token from `master` using SHA-256 so
/// browser cookies, remote bearer tokens, and favicon cookies cannot be
/// cross-replayed as the raw CLI `session.key`.
pub fn derive_scoped_token(domain: &str, master: &str) -> String {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    hasher.update(domain.as_bytes());
    hasher.update(b"\0");
    hasher.update(master.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Locates Podman or returns an OS-specific install instruction.
pub fn require_podman() -> Result<PathBuf, String> {
    runtime::find_podman().ok_or_else(runtime::missing_podman_message)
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

    #[tokio::test]
    async fn separate_processes_change_pockets_one_at_a_time() {
        let temp = tempfile::tempdir().unwrap();
        // Like the app and a terminal command, these share only the folder.
        let app = AppContext::new(temp.path().join("data"));
        let terminal = AppContext::new(temp.path().join("data"));
        let other = AppContext::new(temp.path().join("other"));
        let short = std::time::Duration::from_millis(300);

        let working = app.controller.lifecycle_guard().await.unwrap();
        let waiting = terminal.controller.lifecycle_guard();
        assert!(tokio::time::timeout(short, waiting).await.is_err());
        let elsewhere = other.controller.lifecycle_guard();
        assert!(tokio::time::timeout(short, elsewhere).await.is_ok());

        assert!(terminal.controller.is_busy_elsewhere().await);
        drop(working);
        assert!(!terminal.controller.is_busy_elsewhere().await);
        let next = terminal.controller.lifecycle_guard();
        assert!(tokio::time::timeout(short, next).await.is_ok());
        let again = app.controller.lifecycle_guard();
        assert!(tokio::time::timeout(short, again).await.is_ok());
    }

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

    #[tokio::test]
    async fn backup_exports_cancel_signals_active_export_and_waits_for_cleanup() {
        let exports = BackupExports::default();
        assert!(
            !exports.cancel("p-1").await,
            "cancelling with no active export returns false"
        );

        let (cancel, registration) = exports.register("p-1");
        let cleanup_done = Arc::new(AtomicBool::new(false));
        let cleanup_flag = cleanup_done.clone();

        let worker = tokio::spawn(async move {
            let _reg = registration;
            cancel.cancelled().await;
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            cleanup_flag.store(true, Ordering::Release);
        });

        let cancelled = exports.cancel("p-1").await;
        assert!(cancelled, "cancelling active export returns true");
        assert!(
            cleanup_done.load(Ordering::Acquire),
            "cancel() must wait until export cleanup drops its registration"
        );
        worker.await.unwrap();
        assert!(
            !exports.cancel("p-1").await,
            "completed export must be unregistered"
        );
    }

    #[tokio::test]
    async fn lock_errors_deny_both_writers() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(LIFECYCLE_LOCK)).unwrap();
        for _ in 0..2 {
            let app = AppContext::new(dir.path().to_owned());
            assert!(app.controller.lifecycle_guard().await.is_err());
        }
    }

    #[tokio::test]
    async fn a_restarted_daemon_waits_for_a_lock_that_is_being_let_go() {
        let dir = tempfile::tempdir().unwrap();
        let app = AppContext::new(dir.path().to_owned());
        let daemon = app.claim_daemon().await.unwrap();
        // A program that is just being started has a copy for a moment.
        let copy = daemon.try_clone().unwrap();
        drop(daemon);
        let started = async {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            drop(copy);
        };
        let (next, ()) = tokio::join!(app.claim_daemon(), started);
        next.unwrap();
    }

    #[tokio::test]
    async fn second_daemon_cannot_sweep_live_work() {
        let dir = tempfile::tempdir().unwrap();
        let first = AppContext::new(dir.path().to_owned());
        let second = AppContext::new(dir.path().to_owned());
        let daemon = first.claim_daemon().await.unwrap();
        let work = whole_pocket::Staging::create(&first.staging_dir().unwrap()).unwrap();
        assert!(second.claim_daemon().await.is_err());
        assert!(work.0.exists());
        drop(daemon);
        let _next = second.claim_daemon().await.unwrap();
        assert!(!work.0.exists());
    }
}
