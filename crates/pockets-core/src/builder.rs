//! Bounded Podman image builds with observable progress.
//!
//! A build runs `podman build` as an argument array without a shell, with a
//! fixed, security-pinned flag set (no build args, volumes, secrets, host
//! networking or output exports) so only managed tags and the caller's own
//! context directory ever reach Podman. Output is streamed in fixed-size
//! reads into the last [`MAX_LOG_BYTES`] of the shared [`BuildProgress`], the
//! child is killed if it exceeds [`BUILD_TIMEOUT`] or this future is dropped,
//! and success is confirmed by reading back a `sha256:<64 hex>` image ID from
//! the `--iidfile` rather than by parsing build logs.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::Read as _;
use std::path::Path;
use std::process::ExitStatus;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::io::AsyncReadExt;

/// Inactivity limit for a build: only fails if the engine produces zero output
/// for this long, so slow-but-progressing builds are never killed mid-way.
const BUILD_STALL_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Generous absolute safety ceiling for any single build or pull command.
const MAX_BUILD_WALL_TIMEOUT: Duration = Duration::from_secs(4 * 60 * 60);

/// Interval after which a silent image pull emits a progress heartbeat line.
const PULL_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);

/// Maximum bytes of combined build output retained in the progress log.
const MAX_LOG_BYTES: usize = 64 * 1024;

/// Fixed-size read buffer per stream; output is never buffered unbounded.
const READ_CHUNK_BYTES: usize = 8 * 1024;

/// File `podman build --iidfile` writes the built image ID to.
const IID_FILE_NAME: &str = "image-id.txt";

/// Read-back cap for the image ID file; the ID itself is 71 bytes.
const MAX_IID_FILE_BYTES: u64 = 256;

/// Maximum bytes of collapsed log tail quoted in a failure message.
const MAX_FAILURE_DETAIL_BYTES: usize = 2 * 1024;

/// Lifecycle state of a managed image build.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BuildState {
    /// Created but not started.
    Idle,
    /// The `podman build` child process is running.
    Running,
    /// The child exited successfully and its image ID was verified.
    Succeeded,
    /// Validation, spawn, timeout, exit-status or image-ID failure.
    Failed,
}

/// Structured progress for an active image pull, parsed from engine output.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PullProgress {
    pub image: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    /// Total unique image layers discovered so far when announced upfront (manifest or Docker).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_layers: Option<u32>,
    /// Layers that have started transferring (e.g. Podman non-TTY `Copying blob` lines).
    pub started_layers: u32,
    /// Layers confirmed downloaded so far.
    pub downloaded_layers: u32,
    /// Layers confirmed extracted / ready so far.
    pub completed_layers: u32,
    /// True once layer blobs have finished and the engine is writing config/manifest.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub finalizing: bool,
    /// Estimated compressed download size in bytes from the remote manifest, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    /// Compressed bytes downloaded so far across matched layers, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub downloaded_bytes: Option<u64>,
    /// Latest meaningful engine status line for this pull.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_status: Option<String>,
}

/// Serializable build state plus a rolling tail of container engine output.
///
/// `log` holds at most the last [`MAX_LOG_BYTES`] of combined stdout/stderr;
/// `truncated` records whether anything older was dropped.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildProgress {
    pub state: BuildState,
    pub log: String,
    pub truncated: bool,
    pub error: Option<String>,
    /// Current high-level build stage (e.g. pulling or building a service).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    /// Seconds elapsed since this build started (frozen on completion).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_secs: Option<u64>,
    /// Structured layer progress while an image pull is running.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pull: Option<PullProgress>,
}

impl Default for BuildProgress {
    fn default() -> Self {
        Self {
            state: BuildState::Idle,
            log: String::new(),
            truncated: false,
            error: None,
            step: None,
            elapsed_secs: None,
            pull: None,
        }
    }
}

#[derive(Default)]
struct BuildProgressInner {
    progress: BuildProgress,
    started_at: Option<Instant>,
    finished_elapsed_secs: Option<u64>,
    pending_cr: bool,
}

/// Cheaply clonable handle onto a shared [`BuildProgress`].
///
/// The build task writes to it while running; readers call [`snapshot`] to
/// observe progress without ever holding the lock across an await.
///
/// [`snapshot`]: BuildProgressHandle::snapshot
#[derive(Clone, Default)]
pub struct BuildProgressHandle {
    inner: Arc<Mutex<BuildProgressInner>>,
}

impl BuildProgressHandle {
    /// A fresh handle in the [`BuildState::Idle`] state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Current state, suitable for serializing to the UI.
    pub fn snapshot(&self) -> BuildProgress {
        let guard = self.lock();
        let mut out = guard.progress.clone();
        out.elapsed_secs = guard
            .finished_elapsed_secs
            .or_else(|| guard.started_at.map(|started| started.elapsed().as_secs()));
        out
    }

    /// Resets log and timing for a fresh build run.
    pub(crate) fn reset(&self) {
        self.update_inner(|inner| {
            inner.progress = BuildProgress::default();
            inner.started_at = None;
            inner.finished_elapsed_secs = None;
            inner.pending_cr = false;
        });
    }

    /// Records a failure that happened outside [`build_image`] — a
    /// service guard, a staging problem, or a record-save error — so
    /// readers observe [`BuildState::Failed`] with the reason instead of
    /// a stale state. The command wrapper calls this for every service
    /// error; failures already recorded by [`build_image`] carry this
    /// same message, so repeating the call is coherent either way.
    pub(crate) fn fail(&self, message: &str) {
        self.update_inner(|inner| {
            inner.progress.state = BuildState::Failed;
            inner.progress.error = Some(message.to_owned());
            inner.progress.pull = None;
            inner.progress.step = None;
            if inner.finished_elapsed_secs.is_none() {
                inner.finished_elapsed_secs = inner.started_at.map(|s| s.elapsed().as_secs());
            }
        });
    }

    pub(crate) fn mark_running(&self) {
        self.update_inner(|inner| {
            inner.progress.state = BuildState::Running;
            inner.progress.error = None;
            if inner.started_at.is_none() {
                inner.started_at = Some(Instant::now());
            }
            inner.finished_elapsed_secs = None;
        });
    }

    pub(crate) fn mark_succeeded(&self) {
        self.update_inner(|inner| {
            inner.progress.state = BuildState::Succeeded;
            inner.progress.error = None;
            inner.progress.pull = None;
            inner.progress.step = None;
            if inner.finished_elapsed_secs.is_none() {
                inner.finished_elapsed_secs = inner.started_at.map(|s| s.elapsed().as_secs());
            }
        });
    }

    pub(crate) fn set_step(&self, step: &str) {
        self.update_inner(|inner| {
            inner.progress.step = Some(step.to_owned());
        });
    }

    pub(crate) fn start_pull(
        &self,
        image: &str,
        service: Option<&str>,
        manifest_hint: Option<&crate::engine::RemoteManifestSummary>,
    ) {
        self.update_inner(|inner| {
            if inner.started_at.is_none() {
                inner.started_at = Some(Instant::now());
            }
            inner.progress.state = BuildState::Running;
            inner.progress.pull = Some(PullProgress {
                image: image.to_owned(),
                service: service.map(str::to_owned),
                total_layers: manifest_hint.map(|m| m.layer_count),
                started_layers: 0,
                downloaded_layers: 0,
                completed_layers: 0,
                finalizing: false,
                total_bytes: manifest_hint.map(|m| m.total_bytes),
                downloaded_bytes: manifest_hint.map(|_| 0),
                last_status: None,
            });
        });
    }

    pub(crate) fn update_pull(&self, pull: PullProgress) {
        self.update_inner(|inner| {
            inner.progress.pull = Some(pull);
        });
    }

    pub(crate) fn finish_pull(&self) {
        self.update_inner(|inner| {
            inner.progress.pull = None;
        });
    }

    pub(crate) fn append_line(&self, line: &str) {
        self.update_inner(|inner| {
            inner.pending_cr = false;
            let log = &mut inner.progress.log;
            if !log.is_empty() && !log.ends_with('\n') {
                log.push('\n');
            }
            log.push_str(line);
            log.push('\n');
            trim_log_to_cap(log, &mut inner.progress.truncated);
        });
    }

    /// Appends raw streamed stdout/stderr text into the rolling log, stripping
    /// ANSI escape sequences and honoring bare `\r` in-place line rewrites.
    pub(crate) fn append_stream_text(&self, raw: &str) {
        if raw.is_empty() {
            return;
        }
        let cleaned = sanitize_stream_chunk(raw);
        if cleaned.is_empty() {
            return;
        }
        self.update_inner(|inner| {
            let log = &mut inner.progress.log;
            for ch in cleaned.chars() {
                if ch == '\r' {
                    inner.pending_cr = true;
                    continue;
                }
                if ch == '\n' {
                    inner.pending_cr = false;
                    log.push('\n');
                    continue;
                }
                if inner.pending_cr {
                    inner.pending_cr = false;
                    let line_start = log.rfind('\n').map(|idx| idx + 1).unwrap_or(0);
                    log.truncate(line_start);
                }
                log.push(ch);
            }
            trim_log_to_cap(log, &mut inner.progress.truncated);
        });
    }

    fn update_inner(&self, edit: impl FnOnce(&mut BuildProgressInner)) {
        let mut guard = self.lock();
        edit(&mut guard);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BuildProgressInner> {
        // The critical sections are pure field writes; a panic elsewhere must
        // not make the progress permanently unobservable.
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn trim_log_to_cap(log: &mut String, truncated: &mut bool) {
    if log.len() > MAX_LOG_BYTES {
        let keep_from = log.len() - MAX_LOG_BYTES;
        let cut = log
            .char_indices()
            .find(|(idx, _)| *idx >= keep_from)
            .map(|(idx, _)| idx)
            .unwrap_or(0);
        log.drain(..cut);
        *truncated = true;
    }
}

/// Strips ANSI CSI/OSC escape sequences, bidi overrides, and non-printable
/// control characters while preserving `\n`, `\r`, and `\t` for stream handling.
fn sanitize_stream_chunk(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        if matches!(
            ch,
            '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200E}' | '\u{200F}' | '\u{061C}'
        ) {
            continue;
        }
        if !ch.is_control() || matches!(ch, '\n' | '\r' | '\t') {
            out.push(ch);
        }
    }
    out
}

/// Runs a managed `podman build` for `project_id` and returns the verified
/// image ID (`sha256:<64 lowercase hex>`).
///
/// `context` must be an absolute real directory containing a regular
/// (non-symlink) `Containerfile`; `output_dir` must be an existing private
/// (owner-only) directory provided by the caller where `image-id.txt` is
/// written. Progress transitions through [`BuildState::Running`] with a live
/// log tail and ends in [`BuildState::Succeeded`] or
/// [`BuildState::Failed`]. The child never outlives this future: it is killed
/// on drop and when [`BUILD_TIMEOUT`] elapses.
pub async fn build_image(
    bin: &Path,
    context: &Path,
    output_dir: &Path,
    project_id: &str,
    progress: &BuildProgressHandle,
) -> Result<String, String> {
    // Start every standalone build from a clean log so a reused handle cannot
    // show a previous build's output.
    progress.reset();

    let outcome = run_build(bin, context, output_dir, project_id, progress).await;
    match outcome {
        Ok(image_id) => {
            progress.mark_succeeded();
            Ok(image_id)
        }
        Err(message) => {
            progress.fail(&message);
            Err(message)
        }
    }
}

/// Runs a managed container image build via the provided [`ContainerRuntime`].
pub async fn build_image_with_runtime(
    rt: &crate::engine::ContainerRuntime,
    context: &Path,
    output_dir: &Path,
    project_id: &str,
    progress: &BuildProgressHandle,
) -> Result<String, String> {
    build_image_with_runtime_and_args(
        rt,
        context,
        output_dir,
        project_id,
        &std::collections::BTreeMap::new(),
        progress,
    )
    .await
}

/// Runs a managed container image build via the provided [`ContainerRuntime`]
/// with validated manifest-pinned `--build-arg` entries (for example from
/// `sources.<name>.buildArg`).
pub async fn build_image_with_runtime_and_args(
    rt: &crate::engine::ContainerRuntime,
    context: &Path,
    output_dir: &Path,
    project_id: &str,
    build_args: &std::collections::BTreeMap<String, String>,
    progress: &BuildProgressHandle,
) -> Result<String, String> {
    build_tagged_image_with_runtime(
        rt,
        context,
        output_dir,
        project_id,
        managed_tag(project_id),
        build_args,
        progress,
    )
    .await
}

/// Runs a cached preview container image build under the separate
/// `localhost/pockets-preview-<id>:dev` tag so preview builds never overwrite
/// an installed Pocket's managed image.
pub(crate) async fn build_preview_image_with_runtime(
    rt: &crate::engine::ContainerRuntime,
    context: &Path,
    output_dir: &Path,
    project_id: &str,
    build_args: &std::collections::BTreeMap<String, String>,
    progress: &BuildProgressHandle,
) -> Result<String, String> {
    build_tagged_image_with_runtime(
        rt,
        context,
        output_dir,
        project_id,
        preview_tag(project_id),
        build_args,
        progress,
    )
    .await
}

async fn build_tagged_image_with_runtime(
    rt: &crate::engine::ContainerRuntime,
    context: &Path,
    output_dir: &Path,
    project_id: &str,
    tag: String,
    build_args: &std::collections::BTreeMap<String, String>,
    progress: &BuildProgressHandle,
) -> Result<String, String> {
    // Preserve any existing log lines when the caller already started this
    // progress handle (e.g. staging/runtime headers); otherwise start clean.
    if progress.snapshot().state != BuildState::Running {
        progress.reset();
    }

    let outcome = async {
        validate_project_id(project_id)?;
        let containerfile = validate_context(context)?;
        let iidfile = validate_output_dir(output_dir)?;
        let spec = crate::engine::BuildSpec {
            context: context.to_path_buf(),
            containerfile,
            tag,
            iidfile,
            target: None,
            build_args: build_args.clone(),
        };
        progress.set_step("Building container image");
        rt.build_image(&spec, progress).await
    }
    .await;

    match outcome {
        Ok(image_id) => {
            progress.mark_succeeded();
            Ok(image_id)
        }
        Err(message) => {
            progress.fail(&message);
            Err(message)
        }
    }
}

/// Shared bounded build execution helper used by both `PodmanAdapter` and `DockerAdapter`.
pub(crate) async fn run_build_command(
    bin: &Path,
    args: &[String],
    extra_env: &[(&str, &str)],
    iidfile: &Path,
    engine_label: &str,
    base_image_manifests: &HashMap<String, crate::engine::RemoteManifestSummary>,
    progress: &BuildProgressHandle,
) -> Result<String, String> {
    let mut command = crate::runtime::command_for_bin(bin);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    for (key, value) in extra_env {
        command.env(key, value);
    }

    let mut child = command
        .spawn()
        .map_err(|err| format!("{engine_label} build could not be started: {err}"))?;
    progress.mark_running();

    let mut tracker = PullTracker::for_build(base_image_manifests.clone());
    let stream_res = stream_output(
        &mut child,
        progress,
        Some(&mut tracker),
        BUILD_STALL_TIMEOUT,
        MAX_BUILD_WALL_TIMEOUT,
    )
    .await;
    progress.finish_pull();

    let (status, cmd_log) =
        stream_res.map_err(|err| format_stream_error(engine_label, "build", err))?;

    if !status.success() {
        return Err(failure_message(
            engine_label,
            "build",
            status,
            &cmd_log.text(),
        ));
    }
    read_image_id(iidfile)
}

/// Shared bounded image pull helper that streams live stdout/stderr output,
/// tracks layer progress, and emits quiet-stretch heartbeats for large layers.
/// Uses an inactivity stall timeout so slow-but-progressing pulls finish cleanly.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_pull_command(
    bin: &Path,
    args: &[String],
    stall_timeout: Duration,
    engine_label: &str,
    image_ref: &str,
    service: Option<&str>,
    manifest_hint: Option<&crate::engine::RemoteManifestSummary>,
    progress: &BuildProgressHandle,
) -> Result<(), String> {
    let mut command = crate::runtime::command_for_bin(bin);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    let mut child = command
        .spawn()
        .map_err(|err| format!("{engine_label} pull could not be started: {err}"))?;
    progress.start_pull(image_ref, service, manifest_hint);

    let mut tracker = PullTracker::new(image_ref, service, manifest_hint.cloned());
    let started = Instant::now();
    let result = stream_output(
        &mut child,
        progress,
        Some(&mut tracker),
        stall_timeout,
        MAX_BUILD_WALL_TIMEOUT,
    )
    .await;
    progress.finish_pull();

    let (status, cmd_log) = result.map_err(|err| format_stream_error(engine_label, "pull", err))?;

    if !status.success() {
        return Err(failure_message(
            engine_label,
            "pull",
            status,
            &cmd_log.text(),
        ));
    }
    progress.append_line(&format!(
        "[pockets] Pulled {image_ref} in {}",
        format_elapsed(started.elapsed())
    ));
    Ok(())
}

async fn run_build(
    bin: &Path,
    context: &Path,
    output_dir: &Path,
    project_id: &str,
    progress: &BuildProgressHandle,
) -> Result<String, String> {
    validate_project_id(project_id)?;
    let tag = managed_tag(project_id);
    let containerfile = validate_context(context)?;
    let iidfile = validate_output_dir(output_dir)?;
    let args: Vec<String> = build_args(context, &containerfile, &tag, &iidfile)
        .into_iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    run_build_command(
        bin,
        &args,
        &[],
        &iidfile,
        "Podman",
        &HashMap::new(),
        progress,
    )
    .await
}

#[derive(Debug)]
enum StreamError {
    Io(std::io::Error),
    Stalled(Duration),
    MaxWall(Duration),
}

fn format_stream_error(engine_label: &str, op: &str, err: StreamError) -> String {
    match err {
        StreamError::Stalled(d) => {
            let mins = d.as_secs() / 60;
            if mins >= 1 && d.as_secs().is_multiple_of(60) {
                let unit = if mins == 1 { "minute" } else { "minutes" };
                format!("{engine_label} {op} made no progress for {mins} {unit} and was stopped.")
            } else {
                format!(
                    "{engine_label} {op} made no progress for {} seconds and was stopped.",
                    d.as_secs()
                )
            }
        }
        StreamError::MaxWall(d) => {
            let hours = d.as_secs() / 3600;
            if hours >= 1 {
                let unit = if hours == 1 { "hour" } else { "hours" };
                format!(
                    "{engine_label} {op} exceeded the {hours}-{unit} safety limit and was stopped."
                )
            } else {
                format!(
                    "{engine_label} {op} timed out after {} seconds and was stopped.",
                    d.as_secs()
                )
            }
        }
        StreamError::Io(io) => format!("{engine_label} {op} could not be run: {io}"),
    }
}

/// Stream stdout and stderr in fixed-size reads into the shared progress log
/// until both close, then reap the child. Enforces an inactivity stall timeout
/// (reset whenever the child emits output) plus an absolute wall-clock ceiling.
async fn stream_output(
    child: &mut tokio::process::Child,
    progress: &BuildProgressHandle,
    mut pull_tracker: Option<&mut PullTracker>,
    stall_timeout: Duration,
    max_wall_timeout: Duration,
) -> Result<(ExitStatus, BoundedLog), StreamError> {
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| StreamError::Io(std::io::Error::other("stdout was not piped")))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| StreamError::Io(std::io::Error::other("stderr was not piped")))?;

    let mut cmd_log = BoundedLog::default();
    let mut out_buf = vec![0u8; READ_CHUNK_BYTES];
    let mut err_buf = vec![0u8; READ_CHUNK_BYTES];
    let (mut out_open, mut err_open) = (true, true);
    let heartbeat = tokio::time::sleep(PULL_HEARTBEAT_INTERVAL);
    tokio::pin!(heartbeat);
    let stall = tokio::time::sleep(stall_timeout);
    tokio::pin!(stall);
    let max_wall = tokio::time::sleep(max_wall_timeout);
    tokio::pin!(max_wall);

    // At least one branch is always enabled while the loop runs, and each
    // `read` is cancellation-safe, so switching between streams loses nothing.
    while out_open || err_open {
        let heartbeat_enabled = pull_tracker.as_deref().is_some_and(PullTracker::is_active);
        tokio::select! {
            result = stdout.read(&mut out_buf), if out_open => {
                match result {
                    Ok(0) => out_open = false,
                    Ok(n) => {
                        record(&mut cmd_log, &out_buf[..n], progress, pull_tracker.as_deref_mut());
                        let now = tokio::time::Instant::now();
                        stall.as_mut().reset(now + stall_timeout);
                        if pull_tracker.as_deref().is_some_and(PullTracker::is_active) {
                            heartbeat.as_mut().reset(now + PULL_HEARTBEAT_INTERVAL);
                        }
                    }
                    Err(_) => out_open = false,
                }
            }
            result = stderr.read(&mut err_buf), if err_open => {
                match result {
                    Ok(0) => err_open = false,
                    Ok(n) => {
                        record(&mut cmd_log, &err_buf[..n], progress, pull_tracker.as_deref_mut());
                        let now = tokio::time::Instant::now();
                        stall.as_mut().reset(now + stall_timeout);
                        if pull_tracker.as_deref().is_some_and(PullTracker::is_active) {
                            heartbeat.as_mut().reset(now + PULL_HEARTBEAT_INTERVAL);
                        }
                    }
                    Err(_) => err_open = false,
                }
            }
            () = &mut heartbeat, if heartbeat_enabled => {
                if let Some(tracker) = pull_tracker.as_deref() {
                    progress.append_line(&tracker.heartbeat_line());
                }
                heartbeat.as_mut().reset(tokio::time::Instant::now() + PULL_HEARTBEAT_INTERVAL);
            }
            () = &mut stall => {
                let _ = child.start_kill();
                return Err(StreamError::Stalled(stall_timeout));
            }
            () = &mut max_wall => {
                let _ = child.start_kill();
                return Err(StreamError::MaxWall(max_wall_timeout));
            }
        }
    }

    if let Some(tracker) = pull_tracker {
        tracker.flush(progress);
    }

    let status = child.wait().await.map_err(StreamError::Io)?;
    Ok((status, cmd_log))
}

fn record(
    cmd_log: &mut BoundedLog,
    chunk: &[u8],
    progress: &BuildProgressHandle,
    pull_tracker: Option<&mut PullTracker>,
) {
    cmd_log.extend(chunk);
    let text = String::from_utf8_lossy(chunk);
    progress.append_stream_text(&text);
    if let Some(tracker) = pull_tracker {
        tracker.feed(&text, progress);
    }
}

/// Formats a duration concisely for build logs (e.g. `4.2s`, `1m 18s`).
pub(crate) fn format_elapsed(duration: Duration) -> String {
    let total_secs = duration.as_secs();
    if total_secs < 60 {
        format!("{:.1}s", duration.as_secs_f64())
    } else {
        let mins = total_secs / 60;
        let secs = total_secs % 60;
        format!("{mins}m {secs}s")
    }
}

/// Formats a byte count cleanly in binary units for build logs (e.g. `52.4 MiB`, `1.2 GiB`).
pub(crate) fn format_download_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Extracts external base image references from `FROM` instructions in a
/// Containerfile, skipping `scratch`, local multi-stage aliases, and unresolved
/// build-arg variables, while preserving first-seen order.
pub(crate) fn extract_containerfile_base_images(containerfile: &str) -> Vec<String> {
    let mut stages: HashSet<String> = HashSet::new();
    let mut images: Vec<String> = Vec::new();
    for raw_line in containerfile.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut tokens = trimmed.split_whitespace();
        let Some(keyword) = tokens.next() else {
            continue;
        };
        if !keyword.eq_ignore_ascii_case("FROM") {
            continue;
        }
        let mut image_ref: Option<&str> = None;
        let mut alias: Option<&str> = None;
        while let Some(tok) = tokens.next() {
            if tok.starts_with("--") {
                continue;
            }
            if image_ref.is_none() {
                image_ref = Some(tok);
            } else if tok.eq_ignore_ascii_case("AS") {
                alias = tokens.next();
                break;
            }
        }
        if let Some(img) = image_ref {
            let lower = img.to_ascii_lowercase();
            let is_local_stage = stages.contains(&lower);
            if !is_local_stage
                && lower != "scratch"
                && !img.contains('$')
                && !images.iter().any(|existing| existing == img)
            {
                images.push(img.to_owned());
            }
        }
        if let Some(stage_name) = alias {
            stages.insert(stage_name.to_ascii_lowercase());
        }
    }
    images
}

/// Tracks layer and blob progress lines emitted by `docker pull`, `podman pull`,
/// and base-image pulls inside `podman build` / `docker build`.
struct PullTracker {
    image: String,
    service: Option<String>,
    build_mode: bool,
    active: bool,
    started_at: Instant,
    partial_line: String,
    known_layers: HashSet<String>,
    started_layers: HashSet<String>,
    downloaded_layers: HashSet<String>,
    completed_layers: HashSet<String>,
    finalizing: bool,
    total_layers_known: bool,
    manifest_hint: Option<crate::engine::RemoteManifestSummary>,
    base_image_manifests: HashMap<String, crate::engine::RemoteManifestSummary>,
    in_flight_layer_bytes: HashMap<String, u64>,
    last_status: Option<String>,
}

impl PullTracker {
    fn new(
        image: &str,
        service: Option<&str>,
        manifest_hint: Option<crate::engine::RemoteManifestSummary>,
    ) -> Self {
        let total_layers_known = manifest_hint.is_some();
        Self {
            image: image.to_owned(),
            service: service.map(str::to_owned),
            build_mode: false,
            active: true,
            started_at: Instant::now(),
            partial_line: String::new(),
            known_layers: HashSet::new(),
            started_layers: HashSet::new(),
            downloaded_layers: HashSet::new(),
            completed_layers: HashSet::new(),
            finalizing: false,
            total_layers_known,
            manifest_hint,
            base_image_manifests: HashMap::new(),
            in_flight_layer_bytes: HashMap::new(),
            last_status: None,
        }
    }

    fn for_build(
        base_image_manifests: HashMap<String, crate::engine::RemoteManifestSummary>,
    ) -> Self {
        Self {
            image: String::new(),
            service: None,
            build_mode: true,
            active: false,
            started_at: Instant::now(),
            partial_line: String::new(),
            known_layers: HashSet::new(),
            started_layers: HashSet::new(),
            downloaded_layers: HashSet::new(),
            completed_layers: HashSet::new(),
            finalizing: false,
            total_layers_known: false,
            manifest_hint: None,
            base_image_manifests,
            in_flight_layer_bytes: HashMap::new(),
            last_status: None,
        }
    }

    fn is_active(&self) -> bool {
        self.active
    }

    fn begin_detected_pull(&mut self, image: &str, status_line: &str) {
        let normalized_image = image.trim().trim_end_matches("...").trim().to_owned();
        if self.active && self.image == normalized_image {
            self.last_status = Some(status_line.to_owned());
            return;
        }
        let hint = self.lookup_manifest_hint(&normalized_image);
        self.image = normalized_image;
        self.active = true;
        self.started_at = Instant::now();
        self.known_layers.clear();
        self.started_layers.clear();
        self.downloaded_layers.clear();
        self.completed_layers.clear();
        self.finalizing = false;
        self.in_flight_layer_bytes.clear();
        self.total_layers_known = hint.is_some();
        self.manifest_hint = hint;
        self.last_status = Some(status_line.to_owned());
    }

    fn lookup_manifest_hint(&self, image: &str) -> Option<crate::engine::RemoteManifestSummary> {
        if let Some(exact) = self.base_image_manifests.get(image) {
            return Some(exact.clone());
        }
        let short = image
            .strip_prefix("docker.io/library/")
            .or_else(|| image.strip_prefix("docker.io/"))
            .unwrap_or(image);
        for (key, val) in &self.base_image_manifests {
            let key_short = key
                .strip_prefix("docker.io/library/")
                .or_else(|| key.strip_prefix("docker.io/"))
                .unwrap_or(key);
            if key == image || key_short == short {
                return Some(val.clone());
            }
        }
        None
    }

    fn feed(&mut self, chunk: &str, progress: &BuildProgressHandle) {
        let cleaned = sanitize_stream_chunk(chunk);
        let mut changed = false;
        let mut deactivated = false;
        for ch in cleaned.chars() {
            if ch == '\n' || ch == '\r' {
                if !self.partial_line.is_empty() {
                    let line = std::mem::take(&mut self.partial_line);
                    match self.observe_line(&line, progress) {
                        LineObservation::Updated => changed = true,
                        LineObservation::Deactivated => {
                            deactivated = true;
                            changed = false;
                        }
                        LineObservation::Ignored => {}
                    }
                }
            } else if self.partial_line.len() < 512 {
                self.partial_line.push(ch);
            }
        }
        if deactivated {
            progress.finish_pull();
        } else if changed && self.active {
            progress.update_pull(self.snapshot());
        }
    }

    fn flush(&mut self, progress: &BuildProgressHandle) {
        if !self.partial_line.is_empty() {
            let line = std::mem::take(&mut self.partial_line);
            match self.observe_line(&line, progress) {
                LineObservation::Updated if self.active => progress.update_pull(self.snapshot()),
                LineObservation::Deactivated => progress.finish_pull(),
                _ => {}
            }
        }
    }

    fn canonical_layer_key(&self, id: &str) -> String {
        let hex = id
            .strip_prefix("sha256:")
            .unwrap_or(id)
            .to_ascii_lowercase();
        if let Some(hint) = &self.manifest_hint {
            if hint.layer_sizes.contains_key(&hex) {
                return hex;
            }
            if hex.len() >= 6 {
                if let Some(full) = hint
                    .layer_sizes
                    .keys()
                    .find(|k| k.starts_with(&hex) || hex.starts_with(k.as_str()))
                {
                    return full.clone();
                }
            }
        }
        hex
    }

    fn lookup_layer_size(&self, id: &str) -> Option<u64> {
        let hint = self.manifest_hint.as_ref()?;
        let hex = id
            .strip_prefix("sha256:")
            .unwrap_or(id)
            .to_ascii_lowercase();
        if hex.len() < 6 {
            return None;
        }
        if let Some(&exact) = hint.layer_sizes.get(&hex) {
            return Some(exact);
        }
        hint.layer_sizes
            .iter()
            .find(|(k, _)| k.starts_with(&hex) || hex.starts_with(k.as_str()))
            .map(|(_, &size)| size)
    }

    fn compute_downloaded_bytes(&self) -> Option<u64> {
        let hint = self.manifest_hint.as_ref()?;
        let mut total = 0u64;
        for id in &self.downloaded_layers {
            if let Some(sz) = self.lookup_layer_size(id) {
                total = total.saturating_add(sz);
            }
        }
        for (id, &partial) in &self.in_flight_layer_bytes {
            if !self.downloaded_layers.contains(id) {
                let capped = self
                    .lookup_layer_size(id)
                    .map_or(partial, |max_sz| partial.min(max_sz));
                total = total.saturating_add(capped);
            }
        }
        Some(total.min(hint.total_bytes))
    }

    fn snapshot(&self) -> PullProgress {
        let total_layers = if let Some(hint) = &self.manifest_hint {
            Some(hint.layer_count.max(self.known_layers.len() as u32))
        } else if self.total_layers_known && !self.known_layers.is_empty() {
            Some(self.known_layers.len() as u32)
        } else {
            None
        };
        PullProgress {
            image: self.image.clone(),
            service: self.service.clone(),
            total_layers,
            started_layers: self.started_layers.len() as u32,
            downloaded_layers: self.downloaded_layers.len() as u32,
            completed_layers: self.completed_layers.len() as u32,
            finalizing: self.finalizing,
            total_bytes: self.manifest_hint.as_ref().map(|h| h.total_bytes),
            downloaded_bytes: self.compute_downloaded_bytes(),
            last_status: self.last_status.clone(),
        }
    }

    fn heartbeat_line(&self) -> String {
        let elapsed = format_elapsed(self.started_at.elapsed());
        let started = self.started_layers.len();
        let completed = self.completed_layers.len();
        let downloaded = self.downloaded_layers.len();
        let total_layers = self
            .manifest_hint
            .as_ref()
            .map(|h| h.layer_count.max(self.known_layers.len() as u32) as usize)
            .filter(|&n| n > 0)
            .or_else(|| {
                (self.total_layers_known && !self.known_layers.is_empty())
                    .then_some(self.known_layers.len())
            });
        let size_note = match (
            self.compute_downloaded_bytes(),
            self.manifest_hint.as_ref().map(|h| h.total_bytes),
        ) {
            (Some(done), Some(total)) if total > 0 && done > 0 => {
                format!(
                    "; {} / {}",
                    format_download_bytes(done),
                    format_download_bytes(total)
                )
            }
            (_, Some(total)) if total > 0 => {
                format!("; ~{}", format_download_bytes(total))
            }
            _ => String::new(),
        };
        let finalizing_prefix = if self.finalizing {
            "finalizing image; "
        } else {
            ""
        };
        if let Some(total) = total_layers {
            if downloaded > completed {
                format!(
                    "[pockets] Still pulling {}... ({elapsed} elapsed; {finalizing_prefix}{completed}/{total} layers complete, {downloaded}/{total} downloaded{size_note})",
                    self.image
                )
            } else if completed > 0 || started == 0 {
                format!(
                    "[pockets] Still pulling {}... ({elapsed} elapsed; {finalizing_prefix}{completed}/{total} layers complete{size_note})",
                    self.image
                )
            } else {
                format!(
                    "[pockets] Still pulling {}... ({elapsed} elapsed; {finalizing_prefix}copying {started}/{total} layers{size_note})",
                    self.image
                )
            }
        } else if completed > 0 {
            format!(
                "[pockets] Still pulling {}... ({elapsed} elapsed; {finalizing_prefix}{completed} layers copied{size_note})",
                self.image
            )
        } else if started > 0 {
            format!(
                "[pockets] Still pulling {}... ({elapsed} elapsed; {finalizing_prefix}copying {started} layers{size_note})",
                self.image
            )
        } else if self.finalizing {
            format!(
                "[pockets] Still pulling {}... ({elapsed} elapsed; finalizing image{size_note})",
                self.image
            )
        } else {
            format!(
                "[pockets] Still pulling {}... ({elapsed} elapsed{size_note})",
                self.image
            )
        }
    }

    fn observe_line(&mut self, raw_line: &str, progress: &BuildProgressHandle) -> LineObservation {
        let trimmed = raw_line.trim().trim_end_matches('|').trim();
        if trimmed.is_empty() {
            return LineObservation::Ignored;
        }

        // In build mode, track Containerfile build steps and deactivate pull UI
        // once the engine moves on from `FROM` image pulls to build instructions.
        if self.build_mode {
            if let Some(step_rest) = trimmed.strip_prefix("STEP ") {
                if let Some((step_num, instr)) = step_rest.split_once(':') {
                    let instr_trimmed = instr.trim();
                    let upper = instr_trimmed.to_ascii_uppercase();
                    if upper.starts_with("FROM ") {
                        let base_img = instr_trimmed
                            .split_whitespace()
                            .skip(1)
                            .find(|t| !t.starts_with("--"))
                            .unwrap_or("");
                        if !base_img.is_empty() && !base_img.eq_ignore_ascii_case("scratch") {
                            progress.set_step(&format!("Step {step_num}: FROM {base_img}"));
                        }
                    } else {
                        let short_instr: String = instr_trimmed.chars().take(64).collect();
                        progress.set_step(&format!("Step {step_num}: {short_instr}"));
                        if self.active {
                            self.active = false;
                            return LineObservation::Deactivated;
                        }
                    }
                }
            }
            if trimmed.starts_with("COMMIT ") && self.active {
                self.active = false;
                return LineObservation::Deactivated;
            }
            // Podman build base-image pull detection: "Trying to pull <image>..."
            if let Some(rest) = trimmed.strip_prefix("Trying to pull ") {
                let image = rest.trim_end_matches("...").trim();
                if !image.is_empty() {
                    self.begin_detected_pull(image, trimmed);
                    return LineObservation::Updated;
                }
            }
            if let Some(rest) = trimmed.strip_prefix("Resolving \"") {
                if let Some((image, _)) = rest.split_once('"') {
                    if !image.is_empty() {
                        self.begin_detected_pull(image, trimmed);
                        return LineObservation::Updated;
                    }
                }
            }
            // Docker BuildKit plain progress: `#N [stage 1/4] FROM docker.io/library/node:24-alpine`
            if trimmed.starts_with('#') {
                if let Some(idx) = trimmed.find(" FROM ") {
                    let after_from = trimmed[idx + 6..].trim();
                    let image = after_from.split_whitespace().next().unwrap_or("");
                    if !image.is_empty() && !image.eq_ignore_ascii_case("scratch") {
                        self.begin_detected_pull(image, trimmed);
                        return LineObservation::Updated;
                    }
                }
                if self.active
                    && (trimmed.contains("] RUN ")
                        || trimmed.contains("] COPY ")
                        || trimmed.contains("] WORKDIR ")
                        || trimmed.contains("exporting to image"))
                {
                    self.active = false;
                    return LineObservation::Deactivated;
                }
            }
        }

        // Podman format: "Copying blob <id> ..." / "Copying config <id> ..." / "Trying to pull ..."
        if let Some(rest) = trimmed.strip_prefix("Copying blob ") {
            if self.build_mode && !self.active {
                self.begin_detected_pull("base image", trimmed);
            }
            let mut parts = rest.split_whitespace();
            if let Some(id) = parts.next() {
                let id_norm = self.canonical_layer_key(id);
                self.known_layers.insert(id_norm.clone());
                self.started_layers.insert(id_norm.clone());
                let lower = rest.to_ascii_lowercase();
                // Only count a blob as downloaded/completed when Podman explicitly
                // reports completion (`done`, `skipped`, `already exists`). In
                // non-TTY / podman-remote mode, Podman prints bare
                // `Copying blob sha256:<hex>` when a transfer *starts* (often up
                // to 6 concurrently) without per-blob `done` lines, so counting
                // bare lines as complete would falsely hit 100% while blobs are
                // still downloading or extracting.
                if lower.contains("done")
                    || lower.contains("skipped")
                    || lower.contains("already exists")
                {
                    self.downloaded_layers.insert(id_norm.clone());
                    self.completed_layers.insert(id_norm.clone());
                    self.in_flight_layer_bytes.remove(&id_norm);
                } else if let Some(done_bytes) = parse_inline_progress_bytes(rest) {
                    self.in_flight_layer_bytes.insert(id_norm, done_bytes);
                }
            }
            self.last_status = Some(trimmed.to_owned());
            return LineObservation::Updated;
        }
        if trimmed.starts_with("Copying config ") || trimmed.starts_with("Writing manifest ") {
            if self.active {
                // Once Podman starts copying the config or writing the manifest,
                // every image layer blob (including cached layers skipped silently) is done.
                self.finalizing = true;
                if let Some(hint) = &self.manifest_hint {
                    for hex in hint.layer_sizes.keys() {
                        self.known_layers.insert(hex.clone());
                        self.started_layers.insert(hex.clone());
                        self.downloaded_layers.insert(hex.clone());
                        self.completed_layers.insert(hex.clone());
                    }
                    self.in_flight_layer_bytes.clear();
                } else {
                    for id in &self.started_layers {
                        self.downloaded_layers.insert(id.clone());
                        self.completed_layers.insert(id.clone());
                    }
                    self.in_flight_layer_bytes.clear();
                }
                self.last_status = Some(trimmed.to_owned());
                return LineObservation::Updated;
            }
            return LineObservation::Ignored;
        }
        if trimmed.starts_with("Trying to pull ")
            || trimmed.starts_with("Getting image source signatures")
        {
            if self.active {
                self.last_status = Some(trimmed.to_owned());
                return LineObservation::Updated;
            }
            return LineObservation::Ignored;
        }

        // Docker format: "<layer-hex-id>: <status>"
        if let Some((prefix, rest)) = trimmed.split_once(':') {
            let id = prefix.trim();
            let status = rest.trim();
            if is_docker_layer_id(id) && !status.is_empty() {
                if self.build_mode && !self.active {
                    self.begin_detected_pull("base image", trimmed);
                }
                let id_norm = self.canonical_layer_key(id);
                let lower = status.to_ascii_lowercase();
                self.known_layers.insert(id_norm.clone());
                self.total_layers_known = true;
                if lower.starts_with("already exists") || lower.starts_with("pull complete") {
                    self.started_layers.insert(id_norm.clone());
                    self.downloaded_layers.insert(id_norm.clone());
                    self.completed_layers.insert(id_norm.clone());
                    self.in_flight_layer_bytes.remove(&id_norm);
                } else if lower.starts_with("download complete")
                    || lower.starts_with("verifying checksum")
                    || lower.starts_with("extracting")
                {
                    self.started_layers.insert(id_norm.clone());
                    self.downloaded_layers.insert(id_norm.clone());
                    self.in_flight_layer_bytes.remove(&id_norm);
                } else if lower.starts_with("downloading") {
                    self.started_layers.insert(id_norm.clone());
                    if let Some(done_bytes) = parse_inline_progress_bytes(status) {
                        self.in_flight_layer_bytes.insert(id_norm, done_bytes);
                    }
                }
                self.last_status = Some(trimmed.to_owned());
                return LineObservation::Updated;
            }
            if self.active
                && (id == "Digest" || id == "Status" || status.starts_with("Pulling from "))
            {
                if id == "Digest" || id == "Status" {
                    self.finalizing = true;
                }
                self.last_status = Some(trimmed.to_owned());
                return LineObservation::Updated;
            }
        }

        // Docker BuildKit blob transfer line: `#4 sha256:abcd... 12.3MB / 54.2MB`
        if self.build_mode && self.active && trimmed.starts_with('#') {
            let tokens: Vec<&str> = trimmed.split_whitespace().collect();
            if let Some(sha_tok) = tokens.iter().find(|t| t.starts_with("sha256:")) {
                let id_norm = self.canonical_layer_key(sha_tok);
                self.known_layers.insert(id_norm.clone());
                self.started_layers.insert(id_norm.clone());
                if trimmed.ends_with("done") {
                    self.downloaded_layers.insert(id_norm.clone());
                    self.completed_layers.insert(id_norm.clone());
                    self.in_flight_layer_bytes.remove(&id_norm);
                } else if let Some(done_bytes) = parse_inline_progress_bytes(trimmed) {
                    self.in_flight_layer_bytes.insert(id_norm, done_bytes);
                }
                self.last_status = Some(trimmed.to_owned());
                return LineObservation::Updated;
            }
        }

        LineObservation::Ignored
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineObservation {
    Updated,
    Deactivated,
    Ignored,
}

/// Parses the completed-bytes side of an inline progress fragment like
/// `42.3MiB / 184.5MiB` or `42.3MB/184.5MB`.
fn parse_inline_progress_bytes(text: &str) -> Option<u64> {
    let slash_idx = text.rfind('/')?;
    let before = text[..slash_idx].trim_end();
    let after = text[slash_idx + 1..].trim_start();
    let total_token = after.split_whitespace().next()?;
    crate::engine::docker::parse_human_bytes(total_token)?;
    let done_token = before.split_whitespace().last()?;
    crate::engine::docker::parse_human_bytes(done_token)
}

fn is_docker_layer_id(value: &str) -> bool {
    (6..=64).contains(&value.len())
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn validate_project_id(project_id: &str) -> Result<(), String> {
    if project_id.len() == 32 && is_lower_hex(project_id) {
        Ok(())
    } else {
        Err("Project ID must be exactly 32 lowercase hexadecimal characters.".to_owned())
    }
}

/// Registry name pinned to `localhost/` so a managed build can never name or
/// overwrite an image the user pulled from elsewhere.
fn managed_tag(project_id: &str) -> String {
    format!("localhost/pockets-managed-{project_id}:build")
}

/// Separate preview image tag pinned to `localhost/` so Containerfile-backed
/// previews never overwrite installed managed images.
pub(crate) fn preview_tag(project_id: &str) -> String {
    format!("localhost/pockets-preview-{project_id}:dev")
}

/// Rejects relative paths, symlinked contexts and non-regular Containerfiles;
/// returns the fixed `<context>/Containerfile` path.
fn validate_context(context: &Path) -> Result<std::path::PathBuf, String> {
    if !context.is_absolute() {
        return Err("Build context must be an absolute path.".to_owned());
    }
    let meta = std::fs::symlink_metadata(context)
        .map_err(|err| format!("Build context could not be inspected: {err}"))?;
    if meta.file_type().is_symlink() {
        return Err("Build context must not be a symbolic link.".to_owned());
    }
    if !meta.is_dir() {
        return Err("Build context is not a directory.".to_owned());
    }

    let containerfile = context.join("Containerfile");
    let cf_meta = std::fs::symlink_metadata(&containerfile)
        .map_err(|_| format!("No Containerfile was found in {}.", context.display()))?;
    if cf_meta.file_type().is_symlink() {
        return Err("The Containerfile must not be a symbolic link.".to_owned());
    }
    if !cf_meta.is_file() {
        return Err("The Containerfile is not a regular file.".to_owned());
    }
    Ok(containerfile)
}

/// Requires an existing absolute, non-symlink, owner-only directory provided
/// by the native caller; returns the image ID file path inside it.
fn validate_output_dir(output_dir: &Path) -> Result<std::path::PathBuf, String> {
    if !output_dir.is_absolute() {
        return Err("Build output directory must be an absolute path.".to_owned());
    }
    let meta = std::fs::symlink_metadata(output_dir)
        .map_err(|err| format!("Build output directory could not be inspected: {err}"))?;
    if meta.file_type().is_symlink() {
        return Err("Build output directory must not be a symbolic link.".to_owned());
    }
    if !meta.is_dir() {
        return Err("Build output directory is not a directory.".to_owned());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(
                "Build output directory must be private (no group or other access).".to_owned(),
            );
        }
    }

    let iidfile = output_dir.join(IID_FILE_NAME);
    if let Ok(existing) = std::fs::symlink_metadata(&iidfile) {
        if existing.file_type().is_symlink() || !existing.is_file() {
            return Err(format!(
                "{} must be absent or a regular file.",
                iidfile.display()
            ));
        }
    }
    Ok(iidfile)
}

/// The fixed argument array for every managed build: security flags are
/// hardcoded, paths and the managed tag are the only variables, and nothing
/// user-controlled can append flags (no shell, no build args, no mounts).
fn build_args(context: &Path, containerfile: &Path, tag: &str, iidfile: &Path) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "build".into(),
        // Only fetch base images that are genuinely absent; never re-pull.
        "--pull=missing".into(),
        // Never inherit host proxy settings into the build.
        "--http-proxy=false".into(),
        // Fresh private namespace per build; no host networking.
        "--network=private".into(),
        // One stage at a time keeps the log and resource use predictable.
        "--jobs=1".into(),
        "--file".into(),
        containerfile.as_os_str().to_os_string(),
        "--tag".into(),
        tag.into(),
        "--iidfile".into(),
        iidfile.as_os_str().to_os_string(),
    ];
    args.push(context.as_os_str().to_os_string());
    args
}

/// Read back and strictly validate the image ID Podman wrote to the iidfile.
fn read_image_id(iidfile: &Path) -> Result<String, String> {
    let file = std::fs::File::open(iidfile).map_err(|err| {
        format!("The build finished but its image ID file could not be read: {err}")
    })?;
    let mut bytes = Vec::new();
    file.take(MAX_IID_FILE_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|err| {
            format!("The build finished but its image ID file could not be read: {err}")
        })?;

    let value = String::from_utf8_lossy(&bytes).trim().to_owned();
    let valid = match value.strip_prefix("sha256:") {
        Some(hex) => hex.len() == 64 && is_lower_hex(hex),
        None => false,
    };
    if !valid {
        return Err(format!(
            "The build finished but did not produce a usable image ID in {}.",
            iidfile.display()
        ));
    }
    Ok(value)
}

fn failure_message(engine_label: &str, operation: &str, status: ExitStatus, log: &str) -> String {
    let reason = status
        .code()
        .map(|code| code.to_string())
        .unwrap_or_else(|| "terminated by signal".to_owned());
    let detail = collapse_tail(log);
    if detail.is_empty() {
        format!("{engine_label} {operation} failed (exit {reason}).")
    } else {
        format!("{engine_label} {operation} failed (exit {reason}): {detail}")
    }
}

/// Collapse the log tail to one line, keeping the end where the failure is.
fn collapse_tail(log: &str) -> String {
    let collapsed = log.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.len() <= MAX_FAILURE_DETAIL_BYTES {
        return collapsed;
    }
    let mut start = collapsed.len() - (MAX_FAILURE_DETAIL_BYTES - 3);
    while start < collapsed.len() && !collapsed.is_char_boundary(start) {
        start += 1;
    }
    format!("...{}", &collapsed[start..])
}

fn is_lower_hex(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Byte log that retains only its last [`MAX_LOG_BYTES`].
#[derive(Debug, Default)]
pub(crate) struct BoundedLog {
    bytes: Vec<u8>,
    truncated: bool,
}

impl BoundedLog {
    pub(crate) fn extend(&mut self, chunk: &[u8]) {
        let total = self.bytes.len() + chunk.len();
        if total > MAX_LOG_BYTES {
            self.truncated = true;
            let drop_count = total - MAX_LOG_BYTES;
            let existing = self.bytes.len();
            if drop_count >= existing {
                self.bytes.clear();
                self.bytes
                    .extend_from_slice(&chunk[drop_count - existing..]);
            } else {
                self.bytes.drain(..drop_count);
                self.bytes.extend_from_slice(chunk);
            }
        } else {
            self.bytes.extend_from_slice(chunk);
        }
    }

    pub(crate) fn text(&self) -> String {
        let mut start = 0;
        if self.truncated {
            while start < self.bytes.len() && (self.bytes[start] & 0xC0) == 0x80 {
                start += 1;
            }
        }
        String::from_utf8_lossy(&self.bytes[start..]).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const PROJECT_ID: &str = "0a1b2c3d4e5f60718293a4b5c6d7e8f9";

    #[test]
    fn build_args_pin_security_surface_tag_and_paths() {
        assert!(validate_project_id(PROJECT_ID).is_ok());
        assert!(validate_project_id("0A1b2c3d4e5f60718293a4b5c6d7e8f9").is_err());
        assert!(validate_project_id("deadbeef").is_err());

        let args = build_args(
            &PathBuf::from("/Users/tester/ctx"),
            &PathBuf::from("/Users/tester/ctx/Containerfile"),
            &managed_tag(PROJECT_ID),
            &PathBuf::from("/Users/tester/Library/Private/image-id.txt"),
        );

        assert_eq!(
            args,
            vec![
                OsString::from("build"),
                OsString::from("--pull=missing"),
                OsString::from("--http-proxy=false"),
                OsString::from("--network=private"),
                OsString::from("--jobs=1"),
                OsString::from("--file"),
                OsString::from("/Users/tester/ctx/Containerfile"),
                OsString::from("--tag"),
                OsString::from(format!("localhost/pockets-managed-{PROJECT_ID}:build")),
                OsString::from("--iidfile"),
                OsString::from("/Users/tester/Library/Private/image-id.txt"),
                OsString::from("/Users/tester/ctx"),
            ],
        );

        // The exact array above is the whole security surface; assert the
        // dangerous extension points can never appear as extra arguments.
        for forbidden in ["--build-arg", "--volume", "--secret", "--ssh", "--output"] {
            assert!(!args.iter().any(|arg| arg == forbidden));
        }
    }

    #[test]
    fn bounded_log_keeps_last_64kib_and_flags_truncation() {
        let mut log = BoundedLog::default();
        log.extend(b"step 1/3 ");
        log.extend(b"FROM alpine\n");
        assert_eq!(log.text(), "step 1/3 FROM alpine\n");
        assert!(!log.truncated);

        // Straddling write: the oldest bytes drop and the flag flips.
        let mut log = BoundedLog::default();
        log.extend(&vec![b'a'; MAX_LOG_BYTES - 4]);
        log.extend(&[b'b'; 10]);
        assert!(log.truncated);
        assert_eq!(log.bytes.len(), MAX_LOG_BYTES);
        assert!(log.text().starts_with('a'));
        assert!(log.text().ends_with('b'));

        // A single oversized chunk keeps only its own tail.
        let mut log = BoundedLog::default();
        log.extend(&vec![b'x'; MAX_LOG_BYTES * 2]);
        assert!(log.truncated);
        assert_eq!(log.bytes.len(), MAX_LOG_BYTES);
        assert_eq!(log.text(), "x".repeat(MAX_LOG_BYTES));
    }

    #[test]
    fn append_stream_text_strips_ansi_and_handles_carriage_returns() {
        let handle = BuildProgressHandle::new();
        handle.append_line("[pockets] Pulling example:latest...");
        handle.append_stream_text(
            "\x1b[32mDownloading 10%\x1b[0m\rDownloading 50%\rDownloading 100%\r",
        );
        handle.append_stream_text("\nDone\n");

        let snap = handle.snapshot();
        assert_eq!(
            snap.log,
            "[pockets] Pulling example:latest...\nDownloading 100%\nDone\n"
        );
    }

    #[test]
    fn pull_tracker_tracks_docker_layer_lifecycle() {
        let handle = BuildProgressHandle::new();
        handle.start_pull(
            "ghcr.io/open-webui/open-webui:main",
            Some("open-webui"),
            None,
        );
        let mut tracker = PullTracker::new(
            "ghcr.io/open-webui/open-webui:main",
            Some("open-webui"),
            None,
        );

        tracker.feed(
            "main: Pulling from open-webui/open-webui\n\
             7cf63256a31a: Pulling fs layer\n\
             bf9f8a6e24c1: Waiting\n\
             998877665544: Already exists\n",
            &handle,
        );
        let mid = handle.snapshot().pull.expect("pull active");
        assert_eq!(mid.total_layers, Some(3));
        assert_eq!(mid.downloaded_layers, 1);
        assert_eq!(mid.completed_layers, 1);

        tracker.feed(
            "7cf63256a31a: Verifying Checksum\n\
             7cf63256a31a: Download complete\n\
             7cf63256a31a: Pull complete\n\
             bf9f8a6e24c1: Download complete\n",
            &handle,
        );
        let later = handle.snapshot().pull.expect("pull active");
        assert_eq!(later.total_layers, Some(3));
        assert_eq!(later.downloaded_layers, 3);
        assert_eq!(later.completed_layers, 2);
        assert_eq!(
            later.last_status.as_deref(),
            Some("bf9f8a6e24c1: Download complete")
        );
        assert!(tracker
            .heartbeat_line()
            .contains("2/3 layers complete, 3/3 downloaded"));
    }

    #[test]
    fn pull_tracker_tracks_podman_blob_progress() {
        let handle = BuildProgressHandle::new();
        handle.start_pull(
            "ghcr.io/open-webui/open-webui:main",
            Some("open-webui"),
            None,
        );
        let mut tracker = PullTracker::new(
            "ghcr.io/open-webui/open-webui:main",
            Some("open-webui"),
            None,
        );

        tracker.feed(
            "Trying to pull ghcr.io/open-webui/open-webui:main...\n\
             Getting image source signatures\n\
             Copying blob sha256:7cf63256a31a done   | \n\
             Copying blob sha256:bf9f8a6e24c1 skipped: already exists  \n\
             Copying config sha256:998877665544 done   | \n",
            &handle,
        );
        let snap = handle.snapshot().pull.expect("pull active");
        assert_eq!(snap.total_layers, None);
        assert_eq!(snap.downloaded_layers, 2);
        assert_eq!(snap.completed_layers, 2);
        assert_eq!(
            snap.last_status.as_deref(),
            Some("Copying config sha256:998877665544 done")
        );
        assert!(tracker.heartbeat_line().contains("2 layers copied"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_pull_command_streams_output_and_preserves_prior_log() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::TempDir::new().expect("temp dir");
        let script = dir.path().join("fake-docker");
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             echo 'main: Pulling from open-webui/open-webui'\n\
             echo '7cf63256a31a: Pulling fs layer'\n\
             echo '7cf63256a31a: Download complete'\n\
             echo '7cf63256a31a: Pull complete'\n",
        )
        .expect("write script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod script");

        let progress = BuildProgressHandle::new();
        progress.mark_running();
        progress.append_line("[pockets] Pulling ghcr.io/open-webui/open-webui:main...");

        run_pull_command(
            &script,
            &[
                "pull".to_owned(),
                "ghcr.io/open-webui/open-webui:main".to_owned(),
            ],
            Duration::from_secs(10),
            "Docker",
            "ghcr.io/open-webui/open-webui:main",
            Some("open-webui"),
            None,
            &progress,
        )
        .await
        .expect("pull should succeed");

        let snap = progress.snapshot();
        assert!(snap.pull.is_none());
        assert!(snap
            .log
            .contains("[pockets] Pulling ghcr.io/open-webui/open-webui:main..."));
        assert!(snap.log.contains("7cf63256a31a: Pulling fs layer"));
        assert!(snap.log.contains("7cf63256a31a: Pull complete"));
        assert!(snap
            .log
            .contains("[pockets] Pulled ghcr.io/open-webui/open-webui:main in "));
    }

    #[test]
    fn pull_tracker_uses_manifest_hint_and_detects_containerfile_base_pulls() {
        let mut layer_sizes = HashMap::new();
        layer_sizes.insert(
            "7cf63256a31a0000000000000000000000000000000000000000000000000000".to_owned(),
            20_000_000,
        );
        layer_sizes.insert(
            "bf9f8a6e24c10000000000000000000000000000000000000000000000000000".to_owned(),
            30_000_000,
        );
        let hint = crate::engine::RemoteManifestSummary {
            total_bytes: 50_000_000,
            layer_count: 2,
            layer_sizes,
        };
        let mut base_map = HashMap::new();
        base_map.insert("docker.io/library/node:24-alpine".to_owned(), hint);

        let handle = BuildProgressHandle::new();
        handle.mark_running();
        let mut tracker = PullTracker::for_build(base_map);
        assert!(!tracker.is_active());

        tracker.feed(
            "STEP 1/4: FROM docker.io/library/node:24-alpine AS builder\n\
             Trying to pull docker.io/library/node:24-alpine...\n\
             Copying blob sha256:7cf63256a31a done   | \n",
            &handle,
        );
        assert!(tracker.is_active());
        let pull = handle.snapshot().pull.expect("build pull active");
        assert_eq!(pull.image, "docker.io/library/node:24-alpine");
        assert_eq!(pull.total_layers, Some(2));
        assert_eq!(pull.completed_layers, 1);
        assert_eq!(pull.total_bytes, Some(50_000_000));
        assert_eq!(pull.downloaded_bytes, Some(20_000_000));

        // Moving to the next Containerfile instruction clears the pull bar.
        tracker.feed("STEP 2/4: WORKDIR /src\n", &handle);
        assert!(!tracker.is_active());
        let after = handle.snapshot();
        assert!(after.pull.is_none());
        assert_eq!(after.step.as_deref(), Some("Step 2/4: WORKDIR /src"));
    }

    #[test]
    fn pull_tracker_tracks_podman_non_tty_bare_copying_blob_lines_as_in_progress() {
        let mut layer_sizes = HashMap::new();
        let d1 = "0aeae9e5c96856ad8a51ac2a81bf4ce73766c2199992b92fd9302dd7ec7a38de";
        let d2 = "a256293a339f59a399bb0126b219ddd25982df5b4768e7f982ba375c45fe65b7";
        let d3 = "53b09a7a417e364cb33e023380b3a2ac7f9f9f2fa9924b4c5280accde3d454b4";
        layer_sizes.insert(d1.to_owned(), 4_000_000);
        layer_sizes.insert(d2.to_owned(), 110_000_000);
        layer_sizes.insert(d3.to_owned(), 80_000_000);
        let hint = crate::engine::RemoteManifestSummary {
            total_bytes: 194_000_000,
            layer_count: 3,
            layer_sizes,
        };

        let handle = BuildProgressHandle::new();
        handle.start_pull("imresamu/postgis:17-3.5-alpine", Some("db"), Some(&hint));
        let mut tracker =
            PullTracker::new("imresamu/postgis:17-3.5-alpine", Some("db"), Some(hint));

        // Bare `Copying blob sha256:<hex>` lines in non-TTY / podman-remote mode
        // indicate blobs have *started* copying, not that they are complete.
        tracker.feed(
            &format!(
                "Copying blob sha256:{d1}\nCopying blob sha256:{d2}\nCopying blob sha256:{d3}\n"
            ),
            &handle,
        );
        let mid = handle.snapshot().pull.expect("pull active");
        assert_eq!(mid.total_layers, Some(3));
        assert_eq!(mid.started_layers, 3);
        assert_eq!(mid.downloaded_layers, 0);
        assert_eq!(mid.completed_layers, 0);
        assert!(!mid.finalizing);
        assert_eq!(mid.total_bytes, Some(194_000_000));
        assert_eq!(mid.downloaded_bytes, Some(0));
        let mid_hb = tracker.heartbeat_line();
        assert!(mid_hb.contains("copying 3/3 layers"), "got: {mid_hb}");
        assert!(mid_hb.contains("~185.0 MiB"), "got: {mid_hb}");
        assert!(!mid_hb.contains("complete"), "got: {mid_hb}");

        // Copying config confirms all layer blobs finished and enters finalizing.
        tracker.feed("Copying config sha256:a660d251af34be704bccfd6cc73c691106ca4f4a0306c35fc277b67c56d29ad4\n", &handle);
        let done = handle.snapshot().pull.expect("pull active");
        assert_eq!(done.total_layers, Some(3));
        assert_eq!(done.started_layers, 3);
        assert_eq!(done.completed_layers, 3);
        assert!(done.finalizing);
        assert_eq!(done.downloaded_bytes, Some(194_000_000));
        let done_hb = tracker.heartbeat_line();
        assert!(done_hb.contains("finalizing image"), "got: {done_hb}");
    }

    #[test]
    fn extracts_external_base_images_from_multistage_containerfile() {
        let cf = "\
# comment
FROM --platform=$BUILDPLATFORM docker.io/library/node:24-alpine AS builder
WORKDIR /src
FROM builder AS tester
RUN npm test
FROM docker.io/library/nginx:alpine
FROM scratch
FROM docker.io/library/node:24-alpine
";
        assert_eq!(
            extract_containerfile_base_images(cf),
            vec![
                "docker.io/library/node:24-alpine".to_owned(),
                "docker.io/library/nginx:alpine".to_owned(),
            ]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stall_timeout_allows_slow_progress_and_stops_silent_hang() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::TempDir::new().expect("temp dir");
        // Progressing script: emits output every 200ms for ~1.2s total (> 800ms stall limit).
        let progressing = dir.path().join("progressing");
        std::fs::write(
            &progressing,
            "#!/bin/sh\n\
             for i in 1 2 3 4 5 6; do\n\
               echo \"tick $i\"\n\
               sleep 0.2\n\
             done\n",
        )
        .unwrap();
        std::fs::set_permissions(&progressing, std::fs::Permissions::from_mode(0o755)).unwrap();

        let progress = BuildProgressHandle::new();
        progress.mark_running();
        let mut child = crate::runtime::command_for_bin(&progressing)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (status, _) = stream_output(
            &mut child,
            &progress,
            None,
            Duration::from_millis(800),
            Duration::from_secs(10),
        )
        .await
        .expect("progressing command must not hit stall timeout");
        assert!(status.success());

        // Silent hung script: emits one line then sleeps 5s (> 250ms stall limit).
        let hung = dir.path().join("hung");
        std::fs::write(&hung, "#!/bin/sh\necho start\nsleep 5\n").unwrap();
        std::fs::set_permissions(&hung, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut child2 = crate::runtime::command_for_bin(&hung)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let err = stream_output(
            &mut child2,
            &progress,
            None,
            Duration::from_millis(250),
            Duration::from_secs(10),
        )
        .await
        .expect_err("silent hung command must hit stall timeout");
        assert!(matches!(err, StreamError::Stalled(_)));
    }
}
