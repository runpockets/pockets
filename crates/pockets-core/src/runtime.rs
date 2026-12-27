//! Native Podman discovery, bounded command execution and detection reporting.
//!
//! Discovery looks in `PATH` plus well-known macOS install locations. Detection
//! runs read-only probe commands (`--version`, `info --format json`); it never
//! starts or modifies a machine/VM. All commands run as argument arrays without
//! a shell and are killed if they exceed [`COMMAND_TIMEOUT`].

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::{OnceLock, RwLock};
use std::time::Duration;

use serde::Serialize;
use tokio::process::Command;

/// Hard limit for every runtime command, including engine probes.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum number of bytes of command output surfaced to users.
const MAX_USER_MESSAGE_BYTES: usize = 2 * 1024;

const PODMAN_EXE: &str = "podman";

/// Well-known install locations checked in addition to `PATH`.
const KNOWN_LOCATIONS: [&str; 5] = [
    "/opt/homebrew/bin/podman",
    "/usr/local/bin/podman",
    "/opt/podman/bin/podman",
    "/usr/bin/podman",
    "/bin/podman",
];

/// Lifecycle state of the local Podman runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RuntimeState {
    /// The `podman` executable was not found anywhere.
    Missing,
    /// The executable exists but cannot be run, or the engine is not responding.
    Unavailable,
    /// The executable runs and the container engine answered.
    Ready,
}

/// Serializable result of a runtime detection pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DetectionReport {
    pub state: RuntimeState,
    pub message: String,
    pub version: Option<String>,
    /// Number of virtual CPU cores available to the container engine, when reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_cores: Option<u32>,
    /// Number of logical CPU cores on the host machine, when readable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_cpu_cores: Option<u32>,
    /// Active container engine kind (`podman` or `docker`), when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine: Option<crate::engine::EngineKind>,
    /// Human-readable runtime provider (e.g. `Docker Desktop`, `OrbStack`, `Podman Machine`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Total memory in bytes available to the container engine / VM, when reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
    /// Whether the engine runs rootless, when reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rootless: Option<bool>,
    /// Secret delivery mechanism supported by this engine.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secrets_mode: Option<crate::engine::SecretsDeliveryMode>,
}

impl DetectionReport {
    fn new(state: RuntimeState, message: impl Into<String>) -> Self {
        Self {
            state,
            message: message.into(),
            version: None,
            cpu_cores: None,
            host_cpu_cores: None,
            engine: None,
            provider: None,
            memory_bytes: None,
            rootless: None,
            secrets_mode: None,
        }
    }
}

/// Last `podman` executable confirmed to have a responding engine (or chosen
/// during machine bootstrap), so multi-install setups (e.g. Homebrew Podman
/// alongside Podman Desktop) consistently route commands to the active binary.
static PREFERRED_PODMAN: OnceLock<RwLock<Option<PathBuf>>> = OnceLock::new();
static ENGINE_CPU_CORES: OnceLock<RwLock<Option<u32>>> = OnceLock::new();

fn preferred_podman() -> Option<PathBuf> {
    let lock = PREFERRED_PODMAN.get_or_init(|| RwLock::new(None));
    let guard = lock.read().ok()?;
    guard.clone().filter(|path| is_executable_file(path))
}

fn set_preferred_podman(path: Option<PathBuf>) {
    let lock = PREFERRED_PODMAN.get_or_init(|| RwLock::new(None));
    if let Ok(mut guard) = lock.write() {
        *guard = path;
    }
}

pub(crate) fn detected_engine_cpu_cores() -> Option<u32> {
    let lock = ENGINE_CPU_CORES.get_or_init(|| RwLock::new(None));
    *lock.read().ok()?
}

pub(crate) async fn ensure_engine_cpu_cores(bin: &Path) -> Option<u32> {
    if let Some(cores) = detected_engine_cpu_cores() {
        return Some(cores);
    }
    let output = run(bin, &["info", "--format", "json"]).await.ok()?;
    let cores = parse_cpu_cores(&output.stdout);
    if cores.is_some() {
        set_detected_engine_cpu_cores(cores);
    }
    cores
}

fn set_detected_engine_cpu_cores(cores: Option<u32>) {
    let lock = ENGINE_CPU_CORES.get_or_init(|| RwLock::new(None));
    if let Ok(mut guard) = lock.write() {
        *guard = cores;
    }
}

/// Locate the `podman` executable in `PATH` plus [`KNOWN_LOCATIONS`],
/// preferring a binary previously confirmed to be ready by [`detect_runtime`].
pub fn find_podman() -> Option<PathBuf> {
    if let Some(preferred) = preferred_podman() {
        return Some(preferred);
    }
    first_executable(&candidate_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ))
}

/// Locate all distinct executable `podman` binaries in `PATH` plus [`KNOWN_LOCATIONS`].
pub fn find_all_podman() -> Vec<PathBuf> {
    all_executables(&candidate_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ))
}

/// OS-specific Podman installation guidance when `podman` is not found.
pub fn missing_podman_message() -> String {
    #[cfg(target_os = "macos")]
    {
        "Podman was not found on this Mac. Run `brew install podman` if you want to use Podman, or use Docker.".to_owned()
    }
    #[cfg(not(target_os = "macos"))]
    {
        "Podman was not found on this computer. Install it via your package manager (e.g. `sudo apt install podman` or `sudo dnf install podman`) if you want to use Podman, or use Docker.".to_owned()
    }
}

/// Probe a single `podman` binary without starting or modifying anything.
async fn probe_binary(bin: &Path) -> DetectionReport {
    let version = match run(bin, &["--version"]).await {
        Ok(output) => parse_version(&output.stdout),
        Err(err) => {
            return DetectionReport::new(
                RuntimeState::Unavailable,
                format!("Podman at {} could not be run. {err}", bin.display()),
            );
        }
    };

    let info_output = match run(bin, &["info", "--format", "json"]).await {
        Ok(output) => output,
        Err(err) => {
            let label = version.as_deref().unwrap_or("Podman");
            return DetectionReport {
                state: RuntimeState::Unavailable,
                message: format!(
                    "{label} is installed but the container engine is not responding. \
                     If you use a Podman machine, start it and try again. {err}"
                ),
                version,
                cpu_cores: None,
                host_cpu_cores: host_cpu_cores(),
                engine: Some(crate::engine::EngineKind::Podman),
                provider: None,
                memory_bytes: None,
                rootless: None,
                secrets_mode: Some(crate::engine::SecretsDeliveryMode::NativeEngineSecrets),
            };
        }
    };

    let cpu_cores = parse_cpu_cores(&info_output.stdout);

    DetectionReport {
        state: RuntimeState::Ready,
        message: match &version {
            Some(v) => format!("Podman {v} is ready."),
            None => "Podman is ready.".to_owned(),
        },
        version,
        cpu_cores,
        host_cpu_cores: host_cpu_cores(),
        engine: Some(crate::engine::EngineKind::Podman),
        provider: None,
        memory_bytes: None,
        rootless: None,
        secrets_mode: Some(crate::engine::SecretsDeliveryMode::NativeEngineSecrets),
    }
}

/// Probe all discovered executable candidates in order and select the first one
/// whose container engine responds, falling back to the first failure report.
async fn detect_from_candidates(candidates: &[PathBuf]) -> (Option<PathBuf>, DetectionReport) {
    let executables = all_executables(candidates);
    if executables.is_empty() {
        return (
            None,
            DetectionReport::new(RuntimeState::Missing, missing_podman_message()),
        );
    }

    let mut first_failure: Option<DetectionReport> = None;
    for bin in executables {
        let report = probe_binary(&bin).await;
        if report.state == RuntimeState::Ready {
            return (Some(bin), report);
        }
        if first_failure.is_none() {
            first_failure = Some(report);
        }
    }

    (
        None,
        first_failure.unwrap_or_else(|| {
            DetectionReport::new(RuntimeState::Missing, missing_podman_message())
        }),
    )
}

/// Probe the runtime without starting or modifying anything.
///
/// Checks every discovered `podman` binary (e.g. Homebrew and Podman Desktop
/// installs), runs `podman --version` and `podman info --format json`, and
/// remembers the first binary whose container engine responds.
pub async fn detect_runtime() -> DetectionReport {
    let candidates = candidate_paths(&std::env::var_os("PATH").unwrap_or_default());
    let (ready_bin, report) = detect_from_candidates(&candidates).await;
    set_preferred_podman(ready_bin);
    set_detected_engine_cpu_cores(report.cpu_cores);
    report
}

/// Best-effort detection of host physical RAM in bytes (for sizing new VMs
/// and capping user-requested Podman VM memory safely below host RAM).
pub(crate) fn host_memory_bytes() -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", "hw.memsize"])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse::<u64>()
            .ok()
    }
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/meminfo").ok()?;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                let kb = rest.split_whitespace().next()?.parse::<u64>().ok()?;
                return kb.checked_mul(1024);
            }
        }
        None
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

/// Recommends a default Podman VM memory size in MiB for brand-new macOS VMs:
/// 4096 MiB on Macs with >= 16 GiB physical RAM (avoiding cramped 2 GiB defaults
/// for real self-hosted Compose apps), leaving Podman's default on smaller Macs.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn recommended_podman_vm_memory_mib(host_bytes: Option<u64>) -> Option<u64> {
    let bytes = host_bytes?;
    const SIXTEEN_GIB: u64 = 16 * 1024 * 1024 * 1024;
    if bytes >= SIXTEEN_GIB {
        Some(4096)
    } else {
        None
    }
}

/// Builds the `-v <src>:<dst>` arguments for `podman machine init` on macOS.
///
/// Passing `-v` to `podman machine init` replaces Podman's default mount array,
/// so we always preserve all standard macOS mounts (`/Users`, `/private`,
/// `/var/folders`, and `$HOME/.config/containers`) and append `/Volumes:/Volumes`
/// when `include_volumes` is `true`.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn macos_podman_init_volume_args(
    home: Option<&str>,
    include_volumes: bool,
) -> Vec<String> {
    let mut mounts = vec![
        "/Users:/Users".to_owned(),
        "/private:/private".to_owned(),
        "/var/folders:/var/folders".to_owned(),
    ];
    if let Some(h) = home.filter(|s| !s.trim().is_empty()) {
        let trimmed = h.trim_end_matches('/');
        mounts.push(format!("{trimmed}/.config/containers:/etc/containers"));
    }
    if include_volumes {
        mounts.push("/Volumes:/Volumes".to_owned());
    }
    let mut args = Vec::with_capacity(mounts.len() * 2);
    for m in mounts {
        args.push("-v".to_owned());
        args.push(m);
    }
    args
}

/// Attempts to bring Podman into a ready state without prompting.
///
/// When initializing a **brand-new** Podman VM on macOS (none exists yet),
/// includes `/Volumes:/Volumes` alongside standard macOS VM mounts so external
/// drives and NAS shares work out of the box when the user explicitly grants a
/// folder. Existing Podman VMs are never modified or recreated automatically.
pub async fn bootstrap_runtime() -> DetectionReport {
    bootstrap_podman_with_volumes_consent(true).await
}

/// Initializes (if no machine exists yet) and starts Podman.
/// When `share_volumes_consent` is `true` on macOS AND no Podman machine
/// exists yet, passes standard macOS mounts plus `-v /Volumes:/Volumes` to
/// `podman machine init` (falling back cleanly if unsupported). Never recreates
/// an existing machine.
pub async fn bootstrap_podman_with_volumes_consent(share_volumes_consent: bool) -> DetectionReport {
    #[cfg(not(target_os = "macos"))]
    let _ = share_volumes_consent;
    let initial = detect_runtime().await;
    if initial.state == RuntimeState::Ready || initial.state == RuntimeState::Missing {
        return initial;
    }

    #[cfg(target_os = "macos")]
    {
        let binaries = find_all_podman();
        if binaries.is_empty() {
            return initial;
        }

        // Prefer a binary that already has an initialized Podman machine so we
        // reuse an existing Podman Desktop / installer VM instead of creating a
        // duplicate one.
        let mut chosen_bin: Option<PathBuf> = None;
        let mut has_machine = false;
        for candidate in &binaries {
            let machines = run(candidate, &["machine", "list", "--format", "json"]).await;
            let candidate_has_machine = machines
                .as_ref()
                .ok()
                .and_then(|out| serde_json::from_slice::<serde_json::Value>(&out.stdout).ok())
                .and_then(|val| val.as_array().map(|arr| !arr.is_empty()))
                .unwrap_or(false);
            if candidate_has_machine {
                chosen_bin = Some(candidate.clone());
                has_machine = true;
                break;
            }
        }

        let bin = chosen_bin.unwrap_or_else(|| binaries[0].clone());
        set_preferred_podman(Some(bin.clone()));

        if !has_machine {
            // Initial machine setup may download a ~500MB VM image on first run.
            let recommended_mem_str =
                recommended_podman_vm_memory_mib(host_memory_bytes()).map(|m| m.to_string());
            let init_res = if share_volumes_consent {
                let home = std::env::var_os("HOME").and_then(|h| h.into_string().ok());
                let vol_args = macos_podman_init_volume_args(home.as_deref(), true);
                let mut full_args: Vec<&str> = vec!["machine", "init"];
                if let Some(ref mem) = recommended_mem_str {
                    full_args.push("--memory");
                    full_args.push(mem.as_str());
                }
                full_args.extend(vol_args.iter().map(String::as_str));
                let with_volumes =
                    run_detached_with_timeout(&bin, &full_args, Duration::from_secs(300)).await;
                match with_volumes {
                    Ok(out) => Ok(out),
                    Err(_) => {
                        run_detached_with_timeout(
                            &bin,
                            &["machine", "init"],
                            Duration::from_secs(300),
                        )
                        .await
                    }
                }
            } else {
                let mut args: Vec<&str> = vec!["machine", "init"];
                if let Some(ref mem) = recommended_mem_str {
                    args.push("--memory");
                    args.push(mem.as_str());
                }
                run_detached_with_timeout(&bin, &args, Duration::from_secs(300)).await
            };
            if let Err(err) = init_res {
                return DetectionReport {
                    state: RuntimeState::Unavailable,
                    message: format!("Could not initialize the Podman VM automatically. {err}"),
                    version: initial.version,
                    cpu_cores: None,
                    host_cpu_cores: host_cpu_cores(),
                    engine: Some(crate::engine::EngineKind::Podman),
                    provider: None,
                    memory_bytes: None,
                    rootless: None,
                    secrets_mode: Some(crate::engine::SecretsDeliveryMode::NativeEngineSecrets),
                };
            }
        }

        if let Err(err) =
            run_detached_with_timeout(&bin, &["machine", "start"], Duration::from_secs(120)).await
        {
            return DetectionReport {
                state: RuntimeState::Unavailable,
                message: format!("Could not start the Podman VM automatically. {err}"),
                version: initial.version,
                cpu_cores: None,
                host_cpu_cores: host_cpu_cores(),
                engine: Some(crate::engine::EngineKind::Podman),
                provider: None,
                memory_bytes: None,
                rootless: None,
                secrets_mode: Some(crate::engine::SecretsDeliveryMode::NativeEngineSecrets),
            };
        }
    }

    detect_runtime().await
}

/// Builds a [`Command`] for `bin` with `PATH` augmented to include `bin`'s own
/// directory (and its canonical symlink target directory, plus standard macOS
/// helper locations).
///
/// Under minimal service environments like Homebrew `launchd` (`brew services`),
/// `PATH` omits `/usr/local/bin` and `/Applications/Docker.app/Contents/Resources/bin`,
/// causing `docker pull` / `docker build` to fail looking up `docker-credential-desktop`.
pub(crate) fn command_for_bin(bin: &Path) -> Command {
    let mut command = Command::new(bin);
    if let Some(augmented) = augmented_path_for_bin(bin, std::env::var_os("PATH").as_deref()) {
        command.env("PATH", augmented);
    }
    command
}

fn augmented_path_for_bin(bin: &Path, existing_path: Option<&OsStr>) -> Option<std::ffi::OsString> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut push_dir = |dir: PathBuf| {
        if !dir.as_os_str().is_empty() && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    };
    if let Some(parent) = bin.parent() {
        push_dir(parent.to_path_buf());
    }
    if let Ok(canonical) = std::fs::canonicalize(bin) {
        if let Some(parent) = canonical.parent() {
            push_dir(parent.to_path_buf());
        }
    }
    if let Some(existing) = existing_path {
        for dir in std::env::split_paths(existing) {
            push_dir(dir);
        }
    }
    #[cfg(target_os = "macos")]
    {
        for fallback in [
            "/Applications/Docker.app/Contents/Resources/bin",
            "/usr/local/bin",
            "/opt/homebrew/bin",
        ] {
            let candidate = PathBuf::from(fallback);
            if candidate.is_dir() {
                push_dir(candidate);
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        for fallback in ["/usr/local/bin", "/usr/bin", "/bin", "/usr/sbin", "/sbin"] {
            let candidate = PathBuf::from(fallback);
            if candidate.is_dir() {
                push_dir(candidate);
            }
        }
    }
    std::env::join_paths(dirs).ok()
}

/// Spawns `command`, briefly retrying on Linux `ETXTBSY` (`os error 26`), which
/// can occur transiently when one thread writes and immediately executes a
/// freshly created script while another thread forks a subprocess before
/// `O_CLOEXEC` closes inherited writable file descriptors.
pub(crate) async fn spawn_retrying_etxtbsy(
    command: &mut Command,
) -> std::io::Result<tokio::process::Child> {
    #[cfg(target_os = "linux")]
    {
        const ETXTBSY: i32 = 26;
        let mut attempts = 0u32;
        loop {
            match command.spawn() {
                Ok(child) => return Ok(child),
                Err(err) if err.raw_os_error() == Some(ETXTBSY) && attempts < 10 => {
                    attempts += 1;
                    tokio::time::sleep(Duration::from_millis(10 * u64::from(attempts))).await;
                }
                Err(err) => return Err(err),
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        command.spawn()
    }
}

/// Runs a runtime command inside its own process group (`process_group(0)` on
/// Unix) so long-lived VM daemons it spawns (such as macOS `krunkit` and
/// `gvproxy` during `podman machine start`) are never killed when the parent
/// `pockets` CLI or `npm run dev` receives `SIGINT` / `SIGTERM`.
#[cfg(target_os = "macos")]
pub(crate) async fn run_detached_with_timeout(
    bin: &Path,
    args: &[&str],
    timeout: Duration,
) -> Result<Output, String> {
    let label = command_label(bin, args);
    let mut command = command_for_bin(bin);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let child = spawn_retrying_etxtbsy(&mut command)
        .await
        .map_err(|err| format!("{label} could not be started: {err}"))?;
    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| format!("{label} timed out after {} seconds.", timeout.as_secs()))?
        .map_err(|err| format!("{label} could not be started: {err}"))?;
    if !output.status.success() {
        return Err(failure_message(&label, &output));
    }
    Ok(output)
}

pub(crate) async fn run_with_timeout(
    bin: &Path,
    args: &[&str],
    timeout: Duration,
) -> Result<Output, String> {
    let label = command_label(bin, args);
    let mut command = command_for_bin(bin);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let child = spawn_retrying_etxtbsy(&mut command)
        .await
        .map_err(|err| format!("{label} could not be started: {err}"))?;
    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| format!("{label} timed out after {} seconds.", timeout.as_secs()))?
        .map_err(|err| format!("{label} could not be started: {err}"))?;
    if !output.status.success() {
        return Err(failure_message(&label, &output));
    }
    Ok(output)
}

/// Run a runtime command with a bounded lifetime: no shell, killed on drop,
/// and aborted with an error if it exceeds [`COMMAND_TIMEOUT`].
///
/// Errors on spawn failure, timeout, or a non-zero exit status with a
/// truncated, user-safe message built from the command's stderr.
pub(crate) async fn run(bin: &Path, args: &[&str]) -> Result<Output, String> {
    run_with_env(bin, args, &[]).await
}

pub(crate) async fn run_with_env(
    bin: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> Result<Output, String> {
    let label = command_label(bin, args);

    let mut command = command_for_bin(bin);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    for (key, value) in extra_env {
        command.env(key, value);
    }

    let child = spawn_retrying_etxtbsy(&mut command)
        .await
        .map_err(|err| format!("{label} could not be started: {err}"))?;

    // Dropping the timeout future drops the child, which `kill_on_drop` kills.
    let output = tokio::time::timeout(COMMAND_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| {
            format!(
                "{label} timed out after {} seconds.",
                COMMAND_TIMEOUT.as_secs()
            )
        })?
        .map_err(|err| format!("{label} could not be started: {err}"))?;

    if !output.status.success() {
        return Err(failure_message(&label, &output));
    }
    Ok(output)
}

/// Canonical error message returned when a backup export is cancelled.
pub(crate) const BACKUP_EXPORT_CANCELLED: &str = "Backup export cancelled.";

/// Run a volume export and stream its tar output into `destination` via
/// a sibling temporary file with owner-only (`0600` on Unix) permissions,
/// atomically replacing `destination` only after the command succeeds. Cleans
/// up the temp file on any spawn, I/O, size-limit, timeout, or non-zero exit
/// error so a failed export never leaves a half-written backup.
#[allow(dead_code)]
pub(crate) async fn run_to_file(
    bin: &Path,
    args: &[&str],
    destination: &Path,
    timeout: Duration,
    max_bytes: Option<u64>,
) -> Result<(), String> {
    run_to_file_cancellable(bin, args, destination, timeout, max_bytes, None).await
}

/// Like [`run_to_file`], additionally aborting immediately when `cancel` is
/// triggered: kills and reaps the child process and removes the temporary file.
pub(crate) async fn run_to_file_cancellable(
    bin: &Path,
    args: &[&str],
    destination: &Path,
    timeout: Duration,
    max_bytes: Option<u64>,
    cancel: Option<&crate::CancelToken>,
) -> Result<(), String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    if cancel.is_some_and(crate::CancelToken::is_cancelled) {
        return Err(BACKUP_EXPORT_CANCELLED.to_owned());
    }

    let label = command_label(bin, args);
    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .ok_or_else(|| "Could not determine the destination folder for the backup.".to_owned())?;
    let temp_path = parent.join(format!(
        ".pockets-export-{}-{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));

    let mut command = command_for_bin(bin);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    let mut child = spawn_retrying_etxtbsy(&mut command)
        .await
        .map_err(|err| format!("{label} could not be started: {err}"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| format!("{label} did not expose stdout."))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| format!("{label} did not expose stderr."))?;

    let mut open_opts = tokio::fs::OpenOptions::new();
    open_opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        open_opts.mode(0o600);
    }
    let mut file = open_opts
        .open(&temp_path)
        .await
        .map_err(|err| format!("Could not create the backup file: {err}"))?;
    let mut temp_guard = TempFileGuard::new(temp_path.clone());

    let mut err_task = Some(tokio::spawn(async move {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        while let Ok(n) = stderr.read(&mut chunk).await {
            if n == 0 {
                break;
            }
            if buf.len() < MAX_USER_MESSAGE_BYTES * 2 {
                let take = (MAX_USER_MESSAGE_BYTES * 2 - buf.len()).min(n);
                buf.extend_from_slice(&chunk[..take]);
            }
        }
        buf
    }));

    let result: Result<(), String> = {
        let work = async {
            let copy_res: Result<u64, String> = async {
                let mut buf = vec![0u8; 64 * 1024];
                let mut written: u64 = 0;
                loop {
                    let n = stdout
                        .read(&mut buf)
                        .await
                        .map_err(|err| format!("Could not read exported backup data: {err}"))?;
                    if n == 0 {
                        break;
                    }
                    let next = written.saturating_add(n as u64);
                    if let Some(limit) = max_bytes {
                        if next > limit {
                            return Err(format!(
                                "Backup archive exceeds the maximum supported size of {limit} bytes."
                            ));
                        }
                    }
                    file.write_all(&buf[..n])
                        .await
                        .map_err(|err| format!("Could not write the backup file: {err}"))?;
                    written = next;
                }
                Ok(written)
            }
            .await;

            if let Err(err) = copy_res {
                let _ = child.kill().await;
                if let Some(task) = err_task.take() {
                    task.abort();
                }
                return Err(err);
            }

            let status = child
                .wait()
                .await
                .map_err(|err| format!("{label} failed while finishing: {err}"))?;
            let err_bytes = match err_task.take() {
                Some(task) => task.await.unwrap_or_default(),
                None => Vec::new(),
            };
            if !status.success() {
                let output = Output {
                    status,
                    stdout: Vec::new(),
                    stderr: err_bytes,
                };
                return Err(failure_message(&label, &output));
            }
            file.flush()
                .await
                .map_err(|err| format!("Could not flush the backup file: {err}"))?;
            file.sync_all()
                .await
                .map_err(|err| format!("Could not sync the backup file: {err}"))?;
            Ok(())
        };

        let cancel_fut = async {
            if let Some(token) = cancel {
                token.cancelled().await;
            } else {
                std::future::pending::<()>().await;
            }
        };

        tokio::select! {
            biased;
            _ = cancel_fut => Err(BACKUP_EXPORT_CANCELLED.to_owned()),
            timed = tokio::time::timeout(timeout, work) => match timed {
                Ok(inner) => inner,
                Err(_) => Err(format!(
                    "{label} timed out after {} seconds.",
                    timeout.as_secs()
                )),
            },
        }
    };

    if result.is_err() {
        if let Some(task) = err_task.take() {
            task.abort();
        }
        let _ = child.kill().await;
    }
    drop(file);

    if let Err(err) = result {
        let _ = tokio::fs::remove_file(&temp_path).await;
        return Err(err);
    }

    if cancel.is_some_and(crate::CancelToken::is_cancelled) {
        let _ = tokio::fs::remove_file(&temp_path).await;
        return Err(BACKUP_EXPORT_CANCELLED.to_owned());
    }

    // An engine may exit successfully with an incomplete stream. Check the
    // staged archive before replacing any existing file or listing a snapshot.
    crate::pocket::validate_tar_backup(&temp_path)?;
    if !crate::data_snapshots::is_complete_tar(&temp_path)
        .map_err(|e| format!("Could not check the exported volume: {e}"))?
    {
        return Err("The exported volume archive is incomplete.".into());
    }
    if let Err(err) = tokio::fs::rename(&temp_path, destination).await {
        let _ = tokio::fs::remove_file(&temp_path).await;
        return Err(format!("Could not save the backup file: {err}"));
    }
    temp_guard.disarm();
    Ok(())
}

struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Run a runtime command and stream `source` into its stdin, bounded by
/// `timeout`. Errors on open failure, spawn failure, timeout, or non-zero exit.
pub(crate) async fn run_from_file(
    bin: &Path,
    args: &[&str],
    source: &Path,
    timeout: Duration,
) -> Result<(), String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let label = command_label(bin, args);
    let mut file = tokio::fs::File::open(source)
        .await
        .map_err(|err| format!("Could not open the backup file: {err}"))?;

    let mut command = command_for_bin(bin);
    command
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    let mut child = spawn_retrying_etxtbsy(&mut command)
        .await
        .map_err(|err| format!("{label} could not be started: {err}"))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| format!("{label} did not expose stdin."))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| format!("{label} did not expose stdout."))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| format!("{label} did not expose stderr."))?;

    let work = async {
        let write_in = async {
            let copied = tokio::io::copy(&mut file, &mut stdin).await;
            let _ = stdin.shutdown().await;
            drop(stdin);
            copied
        };
        let read_out = async {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            while let Ok(n) = stdout.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                if buf.len() < MAX_USER_MESSAGE_BYTES * 2 {
                    let take = (MAX_USER_MESSAGE_BYTES * 2 - buf.len()).min(n);
                    buf.extend_from_slice(&chunk[..take]);
                }
            }
            buf
        };
        let read_err = async {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            while let Ok(n) = stderr.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                if buf.len() < MAX_USER_MESSAGE_BYTES * 2 {
                    let take = (MAX_USER_MESSAGE_BYTES * 2 - buf.len()).min(n);
                    buf.extend_from_slice(&chunk[..take]);
                }
            }
            buf
        };
        let (write_res, out_bytes, err_bytes) = tokio::join!(write_in, read_out, read_err);
        let status = child
            .wait()
            .await
            .map_err(|err| format!("{label} failed while finishing: {err}"))?;
        if !status.success() {
            let output = Output {
                status,
                stdout: out_bytes,
                stderr: err_bytes,
            };
            return Err(failure_message(&label, &output));
        }
        write_res.map_err(|err| format!("Could not send the backup file to Podman: {err}"))?;
        Ok(())
    };

    match tokio::time::timeout(timeout, work).await {
        Ok(inner) => inner,
        Err(_) => Err(format!(
            "{label} timed out after {} seconds.",
            timeout.as_secs()
        )),
    }
}

/// Runtime commands that may handle application credentials must never echo
/// the arguments, input, or engine diagnostics on failure.
pub(crate) async fn run_private(bin: &Path, args: &[&str], input: Option<&[u8]>) -> bool {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;

    let operation = async {
        let mut command = command_for_bin(bin);
        command
            .args(args)
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = spawn_retrying_etxtbsy(&mut command).await?;
        if let Some((data, mut stdin)) = input.zip(child.stdin.take()) {
            stdin.write_all(data).await?;
        }
        child.wait().await
    };
    matches!(tokio::time::timeout(COMMAND_TIMEOUT, operation).await, Ok(Ok(status)) if status.success())
}

/// Build the ordered, de-duplicated candidate list from a raw `PATH` value.
fn candidate_paths(path_env: &OsStr) -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    for dir in std::env::split_paths(path_env) {
        let candidate = dir.join(PODMAN_EXE);
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }
    for known in KNOWN_LOCATIONS {
        let candidate = PathBuf::from(known);
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }
    candidates
}

/// First candidate that is an existing file with the executable bit set.
fn first_executable(candidates: &[PathBuf]) -> Option<PathBuf> {
    candidates
        .iter()
        .find(|path| is_executable_file(path))
        .cloned()
}

/// All distinct executable candidates in order, de-duplicated by canonical path
/// so symlinked aliases (e.g. `/usr/local/bin/podman -> /opt/podman/bin/podman`)
/// are only probed once.
pub(crate) fn all_executables(candidates: &[PathBuf]) -> Vec<PathBuf> {
    let mut executables = Vec::new();
    let mut seen_canonical = Vec::new();
    for path in candidates {
        if !is_executable_file(path) {
            continue;
        }
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        if seen_canonical.contains(&canonical) {
            continue;
        }
        seen_canonical.push(canonical);
        executables.push(path.clone());
    }
    executables
}

pub(crate) fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
}

/// Extract a version token ("5.2.0") from `podman --version` or `docker --version` output.
pub(crate) fn parse_version(stdout: &[u8]) -> Option<String> {
    String::from_utf8_lossy(stdout)
        .split_whitespace()
        .find_map(|token| {
            let trimmed = token.trim_end_matches(',');
            trimmed
                .starts_with(|c: char| c.is_ascii_digit())
                .then(|| trimmed.to_owned())
        })
}

/// Extract `.host.cpus` from `podman info --format json` output.
/// Returns `None` if the JSON is unreadable or the field is missing/zero.
pub(crate) fn parse_cpu_cores(stdout: &[u8]) -> Option<u32> {
    let value: serde_json::Value = serde_json::from_slice(stdout).ok()?;
    let cpus = value.get("host")?.get("cpus")?.as_u64()?;
    u32::try_from(cpus).ok().filter(|&count| count > 0)
}

/// Logical CPU count on the host machine.
pub(crate) fn host_cpu_cores() -> Option<u32> {
    std::thread::available_parallelism()
        .ok()
        .and_then(|count| u32::try_from(count.get()).ok())
        .filter(|&count| count > 0)
}

fn command_label(bin: &Path, args: &[&str]) -> String {
    let name = bin
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| bin.display().to_string());
    if args.is_empty() {
        name
    } else {
        format!("{name} {}", args.join(" "))
    }
}

/// Collapse stderr to a single truncated line suitable for display.
fn failure_message(label: &str, output: &Output) -> String {
    let detail = sanitize_text(&output.stderr);
    let reason = output
        .status
        .code()
        .map(|code| code.to_string())
        .unwrap_or_else(|| "terminated by signal".to_owned());
    if detail.is_empty() {
        format!("{label} failed (exit {reason}).")
    } else {
        format!("{label} failed (exit {reason}): {detail}")
    }
}

fn sanitize_text(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.len() <= MAX_USER_MESSAGE_BYTES {
        collapsed
    } else {
        let mut end = MAX_USER_MESSAGE_BYTES - 3;
        while end > 0 && !collapsed.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &collapsed[..end])
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("pockets-runtime-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn write_fake_podman(dir: &Path, mode: u32) -> PathBuf {
        let path = dir.join(PODMAN_EXE);
        std::fs::write(&path, b"#!/bin/sh\nexit 0\n").expect("write fake podman");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))
            .expect("chmod fake podman");
        path
    }

    #[test]
    fn candidate_paths_lists_path_dirs_then_known_locations_without_duplicates() {
        let path_env = std::env::join_paths(["/custom/bin", "/opt/homebrew/bin"]).unwrap();
        let candidates = candidate_paths(&path_env);

        assert_eq!(
            candidates,
            vec![
                PathBuf::from("/custom/bin").join(PODMAN_EXE),
                PathBuf::from("/opt/homebrew/bin").join(PODMAN_EXE),
                PathBuf::from("/usr/local/bin/podman"),
                PathBuf::from("/opt/podman/bin/podman"),
                PathBuf::from("/usr/bin/podman"),
                PathBuf::from("/bin/podman"),
            ],
        );
    }

    #[test]
    fn resolution_skips_non_executables_and_prefers_earlier_path_dirs() {
        let shadowed = temp_dir("shadowed");
        let picked = temp_dir("picked");

        let blocked = write_fake_podman(&shadowed, 0o644); // not executable
        let chosen = write_fake_podman(&picked, 0o755);

        let path_env = std::env::join_paths([&shadowed, &picked]).unwrap();
        // Non-executable first candidate is skipped.
        assert_eq!(
            first_executable(&candidate_paths(OsStr::new(&path_env))),
            Some(chosen.clone()),
        );

        // Once executable, the earlier `PATH` directory wins deterministically.
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            first_executable(&candidate_paths(OsStr::new(&path_env))),
            Some(blocked.clone()),
        );

        let _ = std::fs::remove_dir_all(&shadowed);
        let _ = std::fs::remove_dir_all(&picked);
    }

    fn write_script_podman(dir: &Path, script: &str) -> PathBuf {
        let path = dir.join(PODMAN_EXE);
        std::fs::write(&path, script).expect("write fake podman script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake podman script");
        path
    }

    #[test]
    fn all_executables_deduplicates_symlinks_to_same_binary() {
        let real_dir = temp_dir("symlink-real");
        let alias_dir = temp_dir("symlink-alias");
        let real_bin = write_fake_podman(&real_dir, 0o755);
        let alias_bin = alias_dir.join(PODMAN_EXE);
        std::os::unix::fs::symlink(&real_bin, &alias_bin).expect("symlink fake podman");

        let found = all_executables(&[alias_bin.clone(), real_bin.clone()]);
        assert_eq!(found, vec![alias_bin]);

        let _ = std::fs::remove_dir_all(&real_dir);
        let _ = std::fs::remove_dir_all(&alias_dir);
    }

    #[tokio::test]
    async fn detect_from_candidates_falls_back_to_ready_binary() {
        let broken_dir = temp_dir("fallback-broken");
        let healthy_dir = temp_dir("fallback-healthy");

        let broken = write_script_podman(
            &broken_dir,
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'podman version 6.2.0'; exit 0; fi\necho 'Cannot connect to Podman' >&2\nexit 125\n",
        );
        let healthy = write_script_podman(
            &healthy_dir,
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'podman version 5.4.1'; exit 0; fi\necho '{\"host\":{\"cpus\":6}}'\nexit 0\n",
        );

        let (selected, report) = detect_from_candidates(&[broken, healthy.clone()]).await;
        assert_eq!(selected, Some(healthy));
        assert_eq!(report.state, RuntimeState::Ready);
        assert_eq!(report.version.as_deref(), Some("5.4.1"));
        assert_eq!(report.cpu_cores, Some(6));
        assert!(report.host_cpu_cores.is_some());

        let _ = std::fs::remove_dir_all(&broken_dir);
        let _ = std::fs::remove_dir_all(&healthy_dir);
    }

    #[test]
    fn parse_cpu_cores_extracts_positive_host_cpus() {
        assert_eq!(parse_cpu_cores(br#"{"host":{"cpus":9}}"#), Some(9));
        assert_eq!(parse_cpu_cores(br#"{"host":{"cpus":1}}"#), Some(1));
        assert_eq!(parse_cpu_cores(br#"{"host":{"cpus":0}}"#), None);
        assert_eq!(parse_cpu_cores(br#"{"host":{"cpus":-2}}"#), None);
        assert_eq!(parse_cpu_cores(br#"{"host":{"cpus":"4"}}"#), None);
        assert_eq!(parse_cpu_cores(br#"{"host":{}}"#), None);
        assert_eq!(parse_cpu_cores(b"not json"), None);
    }

    #[tokio::test]
    async fn detect_from_candidates_returns_first_failure_when_none_ready() {
        let first_dir = temp_dir("all-fail-first");
        let second_dir = temp_dir("all-fail-second");

        let first = write_script_podman(
            &first_dir,
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'podman version 6.2.0'; exit 0; fi\necho 'first machine stopped' >&2\nexit 125\n",
        );
        let second = write_script_podman(
            &second_dir,
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'podman version 5.4.1'; exit 0; fi\necho 'second machine stopped' >&2\nexit 125\n",
        );

        let (selected, report) = detect_from_candidates(&[first, second]).await;
        assert_eq!(selected, None);
        assert_eq!(report.state, RuntimeState::Unavailable);
        assert_eq!(report.version.as_deref(), Some("6.2.0"));
        assert!(report.message.contains("first machine stopped"));

        let _ = std::fs::remove_dir_all(&first_dir);
        let _ = std::fs::remove_dir_all(&second_dir);
    }

    #[test]
    fn recommended_podman_vm_memory_scales_for_16gb_hosts() {
        assert_eq!(recommended_podman_vm_memory_mib(None), None);
        assert_eq!(
            recommended_podman_vm_memory_mib(Some(8 * 1024 * 1024 * 1024)),
            None
        );
        assert_eq!(
            recommended_podman_vm_memory_mib(Some(16 * 1024 * 1024 * 1024)),
            Some(4096)
        );
        assert_eq!(
            recommended_podman_vm_memory_mib(Some(32 * 1024 * 1024 * 1024)),
            Some(4096)
        );
    }

    #[test]
    fn augmented_path_prepends_binary_and_symlink_target_dirs() {
        let dir = temp_dir("augmented-path");
        let real_bin_dir = dir.join("app-bin");
        let link_bin_dir = dir.join("usr-local-bin");
        std::fs::create_dir_all(&real_bin_dir).unwrap();
        std::fs::create_dir_all(&link_bin_dir).unwrap();

        let real_docker = real_bin_dir.join("docker");
        std::fs::write(&real_docker, "#!/bin/sh\n").unwrap();
        let linked_docker = link_bin_dir.join("docker");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real_docker, &linked_docker).unwrap();

        let joined = augmented_path_for_bin(&linked_docker, Some(OsStr::new("/usr/bin:/bin")))
            .expect("augmented PATH");
        let parts: Vec<PathBuf> = std::env::split_paths(&joined).collect();

        assert_eq!(parts[0], link_bin_dir);
        let canonical_real_dir = std::fs::canonicalize(&real_bin_dir).unwrap();
        assert!(
            parts.contains(&canonical_real_dir),
            "symlink target dir must be in PATH so credential helpers resolve: {parts:?}"
        );
        assert!(parts.contains(&PathBuf::from("/usr/bin")));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn run_to_file_cancellable_kills_child_and_removes_temp_files() {
        let dir = temp_dir("run-to-file-cancel");
        let script = write_script_podman(&dir, "#!/bin/sh\nprintf 'partial-data'\nsleep 30\n");
        let dest = dir.join("backup.tar");
        let cancel = crate::CancelToken::new();
        let cancel_trigger = cancel.clone();

        let killer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            cancel_trigger.cancel();
        });

        let started = std::time::Instant::now();
        let err = run_to_file_cancellable(
            &script,
            &[],
            &dest,
            Duration::from_secs(30),
            None,
            Some(&cancel),
        )
        .await
        .expect_err("export should abort when cancelled");
        killer.await.unwrap();

        assert_eq!(err, BACKUP_EXPORT_CANCELLED);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "cancellation must abort promptly instead of waiting for child exit"
        );
        assert!(
            !dest.exists(),
            "cancelled export must not create destination"
        );
        let leftover_temps: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with(".pockets-export-"))
            })
            .collect();
        assert!(
            leftover_temps.is_empty(),
            "cancelled export must clean up temp files: {leftover_temps:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
