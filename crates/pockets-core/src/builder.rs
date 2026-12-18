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

use std::collections::HashSet;
use std::ffi::OsString;
use std::io::Read as _;
use std::path::Path;
use std::process::ExitStatus;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::io::AsyncReadExt;

/// Hard limit for a whole build: spawn, output streaming, exit and ID read.
const BUILD_TIMEOUT: Duration = Duration::from_secs(10 * 60);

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
    /// Total image layers discovered so far when announced upfront (e.g. Docker).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_layers: Option<u32>,
    /// Layers downloaded / copied so far.
    pub downloaded_layers: u32,
    /// Layers fully extracted / ready so far.
    pub completed_layers: u32,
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

    pub(crate) fn start_pull(&self, image: &str, service: Option<&str>) {
        self.update_inner(|inner| {
            if inner.started_at.is_none() {
                inner.started_at = Some(Instant::now());
            }
            inner.progress.state = BuildState::Running;
            inner.progress.pull = Some(PullProgress {
                image: image.to_owned(),
                service: service.map(str::to_owned),
                total_layers: None,
                downloaded_layers: 0,
                completed_layers: 0,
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

    let (status, cmd_log) =
        tokio::time::timeout(BUILD_TIMEOUT, stream_output(&mut child, progress, None))
            .await
            .map_err(|_| {
                format!(
                    "{engine_label} build timed out after {} seconds and was stopped.",
                    BUILD_TIMEOUT.as_secs()
                )
            })?
            .map_err(|err| format!("{engine_label} build could not be run: {err}"))?;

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
pub(crate) async fn run_pull_command(
    bin: &Path,
    args: &[String],
    timeout: Duration,
    engine_label: &str,
    image_ref: &str,
    service: Option<&str>,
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
    progress.start_pull(image_ref, service);

    let mut tracker = PullTracker::new(image_ref, service);
    let started = Instant::now();
    let result = tokio::time::timeout(
        timeout,
        stream_output(&mut child, progress, Some(&mut tracker)),
    )
    .await;
    progress.finish_pull();

    let (status, cmd_log) = result
        .map_err(|_| {
            format!(
                "{engine_label} pull timed out after {} seconds and was stopped.",
                timeout.as_secs()
            )
        })?
        .map_err(|err| format!("{engine_label} pull could not be run: {err}"))?;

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
    run_build_command(bin, &args, &[], &iidfile, "Podman", progress).await
}

/// Stream stdout and stderr in fixed-size reads into the shared progress log
/// until both close, then reap the child. Returns both the exit status and a
/// bounded log of this specific command's output for error reporting.
async fn stream_output(
    child: &mut tokio::process::Child,
    progress: &BuildProgressHandle,
    mut pull_tracker: Option<&mut PullTracker>,
) -> Result<(ExitStatus, BoundedLog), std::io::Error> {
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("stdout was not piped"))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| std::io::Error::other("stderr was not piped"))?;

    let mut cmd_log = BoundedLog::default();
    let mut out_buf = vec![0u8; READ_CHUNK_BYTES];
    let mut err_buf = vec![0u8; READ_CHUNK_BYTES];
    let (mut out_open, mut err_open) = (true, true);
    let heartbeat = tokio::time::sleep(PULL_HEARTBEAT_INTERVAL);
    tokio::pin!(heartbeat);

    // At least one branch is always enabled while the loop runs, and each
    // `read` is cancellation-safe, so switching between streams loses nothing.
    while out_open || err_open {
        let heartbeat_enabled = pull_tracker.is_some();
        tokio::select! {
            result = stdout.read(&mut out_buf), if out_open => {
                match result {
                    Ok(0) => out_open = false,
                    Ok(n) => {
                        record(&mut cmd_log, &out_buf[..n], progress, pull_tracker.as_deref_mut());
                        if heartbeat_enabled {
                            heartbeat.as_mut().reset(tokio::time::Instant::now() + PULL_HEARTBEAT_INTERVAL);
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
                        if heartbeat_enabled {
                            heartbeat.as_mut().reset(tokio::time::Instant::now() + PULL_HEARTBEAT_INTERVAL);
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
        }
    }

    if let Some(tracker) = pull_tracker {
        tracker.flush(progress);
    }

    let status = child.wait().await?;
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

/// Tracks layer and blob progress lines emitted by `docker pull` and `podman pull`.
struct PullTracker {
    image: String,
    service: Option<String>,
    started_at: Instant,
    partial_line: String,
    known_layers: HashSet<String>,
    downloaded_layers: HashSet<String>,
    completed_layers: HashSet<String>,
    total_layers_known: bool,
    last_status: Option<String>,
}

impl PullTracker {
    fn new(image: &str, service: Option<&str>) -> Self {
        Self {
            image: image.to_owned(),
            service: service.map(str::to_owned),
            started_at: Instant::now(),
            partial_line: String::new(),
            known_layers: HashSet::new(),
            downloaded_layers: HashSet::new(),
            completed_layers: HashSet::new(),
            total_layers_known: false,
            last_status: None,
        }
    }

    fn feed(&mut self, chunk: &str, progress: &BuildProgressHandle) {
        let cleaned = sanitize_stream_chunk(chunk);
        let mut changed = false;
        for ch in cleaned.chars() {
            if ch == '\n' || ch == '\r' {
                if !self.partial_line.is_empty() {
                    let line = std::mem::take(&mut self.partial_line);
                    if self.observe_line(&line) {
                        changed = true;
                    }
                }
            } else if self.partial_line.len() < 512 {
                self.partial_line.push(ch);
            }
        }
        if changed {
            progress.update_pull(self.snapshot());
        }
    }

    fn flush(&mut self, progress: &BuildProgressHandle) {
        if !self.partial_line.is_empty() {
            let line = std::mem::take(&mut self.partial_line);
            if self.observe_line(&line) {
                progress.update_pull(self.snapshot());
            }
        }
    }

    fn snapshot(&self) -> PullProgress {
        let total_layers = if self.total_layers_known && !self.known_layers.is_empty() {
            Some(self.known_layers.len() as u32)
        } else {
            None
        };
        PullProgress {
            image: self.image.clone(),
            service: self.service.clone(),
            total_layers,
            downloaded_layers: self.downloaded_layers.len() as u32,
            completed_layers: self.completed_layers.len() as u32,
            last_status: self.last_status.clone(),
        }
    }

    fn heartbeat_line(&self) -> String {
        let elapsed = format_elapsed(self.started_at.elapsed());
        let completed = self.completed_layers.len();
        let downloaded = self.downloaded_layers.len();
        if self.total_layers_known && !self.known_layers.is_empty() {
            let total = self.known_layers.len();
            if downloaded > completed {
                format!(
                    "[pockets] Still pulling {}... ({elapsed} elapsed; {completed}/{total} layers complete, {downloaded}/{total} downloaded)",
                    self.image
                )
            } else {
                format!(
                    "[pockets] Still pulling {}... ({elapsed} elapsed; {completed}/{total} layers complete)",
                    self.image
                )
            }
        } else if completed > 0 {
            format!(
                "[pockets] Still pulling {}... ({elapsed} elapsed; {completed} layers copied)",
                self.image
            )
        } else {
            format!(
                "[pockets] Still pulling {}... ({elapsed} elapsed)",
                self.image
            )
        }
    }

    fn observe_line(&mut self, raw_line: &str) -> bool {
        let trimmed = raw_line.trim().trim_end_matches('|').trim();
        if trimmed.is_empty() {
            return false;
        }

        // Podman format: "Copying blob <id> ..." / "Copying config <id> ..." / "Trying to pull ..."
        if let Some(rest) = trimmed.strip_prefix("Copying blob ") {
            let mut parts = rest.split_whitespace();
            if let Some(id) = parts.next() {
                let id_owned = id.to_owned();
                self.known_layers.insert(id_owned.clone());
                let lower = rest.to_ascii_lowercase();
                if lower.contains("done")
                    || lower.contains("skipped")
                    || lower.contains("already exists")
                {
                    self.downloaded_layers.insert(id_owned.clone());
                    self.completed_layers.insert(id_owned);
                }
            }
            self.last_status = Some(trimmed.to_owned());
            return true;
        }
        if trimmed.starts_with("Trying to pull ")
            || trimmed.starts_with("Getting image source signatures")
            || trimmed.starts_with("Copying config ")
            || trimmed.starts_with("Writing manifest ")
        {
            self.last_status = Some(trimmed.to_owned());
            return true;
        }

        // Docker format: "<layer-hex-id>: <status>"
        if let Some((prefix, rest)) = trimmed.split_once(':') {
            let id = prefix.trim();
            let status = rest.trim();
            if is_docker_layer_id(id) && !status.is_empty() {
                let id_owned = id.to_owned();
                let lower = status.to_ascii_lowercase();
                self.known_layers.insert(id_owned.clone());
                self.total_layers_known = true;
                if lower.starts_with("already exists") || lower.starts_with("pull complete") {
                    self.downloaded_layers.insert(id_owned.clone());
                    self.completed_layers.insert(id_owned);
                } else if lower.starts_with("download complete")
                    || lower.starts_with("verifying checksum")
                    || lower.starts_with("extracting")
                {
                    self.downloaded_layers.insert(id_owned);
                }
                self.last_status = Some(trimmed.to_owned());
                return true;
            }
            if id == "Digest" || id == "Status" || status.starts_with("Pulling from ") {
                self.last_status = Some(trimmed.to_owned());
                return true;
            }
        }

        false
    }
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
#[derive(Default)]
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
        handle.start_pull("ghcr.io/open-webui/open-webui:main", Some("open-webui"));
        let mut tracker =
            PullTracker::new("ghcr.io/open-webui/open-webui:main", Some("open-webui"));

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
        handle.start_pull("ghcr.io/open-webui/open-webui:main", Some("open-webui"));
        let mut tracker =
            PullTracker::new("ghcr.io/open-webui/open-webui:main", Some("open-webui"));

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
}
