//! Engine-independent container runtime abstraction for Pockets.
//!
//! Isolates Podman-specific and Docker-specific CLI flags, JSON output formats,
//! secret delivery mechanisms, volume export/import semantics, and local VM
//! lifecycle behind a single [`ContainerRuntime`] surface.
//!
//! Security & data-safety invariants:
//! - Only local container engines and local VM providers (Docker Desktop,
//!   OrbStack, Colima, Rancher Desktop, Podman Machine, native Linux engines)
//!   are supported; remote `ssh://` / `tcp://` / `http(s)://` endpoints are
//!   rejected.
//! - Each installed Pocket pins its engine **instance identity** (e.g. Docker's
//!   daemon `info.ID` UUID or Podman's machine identity / graph root). Pockets
//!   never silently switches engines or creates empty replacement volumes when
//!   the pinned engine instance is unavailable or swapped.
//! - All runtime commands execute as fixed argument arrays with bounded
//!   timeouts and `kill_on_drop(true)` — never through a shell.

pub mod docker;
pub mod podman;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::builder::BuildProgressHandle;
use crate::runtime::{self, DetectionReport, RuntimeState};

pub use docker::DockerAdapter;
pub use podman::PodmanAdapter;

const RUNTIME_CONFIG_FILE: &str = "runtime-config.json";
const MAX_RUNTIME_CONFIG_BYTES: usize = 32 * 1024;

/// Compressed download size and layer map inspected from a remote OCI/Docker
/// manifest before pulling an image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteManifestSummary {
    pub total_bytes: u64,
    pub layer_count: u32,
    /// Lowercase hex layer digest (without `sha256:`) -> compressed byte size.
    pub layer_sizes: HashMap<String, u64>,
}

const REMOTE_MANIFEST_TIMEOUT: Duration = Duration::from_secs(8);
const REMOTE_MANIFEST_CACHE_TTL: Duration = Duration::from_secs(5 * 60);

#[derive(Clone)]
struct CachedManifestEntry {
    fetched_at: Instant,
    summary: Option<RemoteManifestSummary>,
}

static REMOTE_MANIFEST_CACHE: OnceLock<Mutex<HashMap<(EngineKind, String), CachedManifestEntry>>> =
    OnceLock::new();

fn remote_manifest_cache() -> &'static Mutex<HashMap<(EngineKind, String), CachedManifestEntry>> {
    REMOTE_MANIFEST_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn host_container_arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "arm64"
    } else if cfg!(target_arch = "x86_64") {
        "amd64"
    } else {
        std::env::consts::ARCH
    }
}

/// Strips a `:tag` or `@sha256:...` suffix from an image reference so a
/// platform-specific `@sha256:...` digest can be appended cleanly.
#[cfg(test)]
fn image_repository_without_ref(image_ref: &str) -> &str {
    let without_digest = image_ref
        .split_once('@')
        .map_or(image_ref, |(repo, _)| repo);
    let last_slash = without_digest.rfind('/');
    let last_colon = without_digest.rfind(':');
    match (last_slash, last_colon) {
        (_, Some(colon)) if last_slash.is_none_or(|slash| colon > slash) => {
            &without_digest[..colon]
        }
        _ => without_digest,
    }
}

/// Supported local container engines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EngineKind {
    Podman,
    Docker,
}

impl EngineKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Podman => "podman",
            Self::Docker => "docker",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Podman => "Podman",
            Self::Docker => "Docker",
        }
    }
}

impl std::fmt::Display for EngineKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.display_name())
    }
}

/// How runtime secrets are delivered into containers on a given engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SecretsDeliveryMode {
    /// Podman native `--secret=<ref>,type=env,target=<NAME>` (not visible in `inspect`).
    NativeEngineSecrets,
    /// Docker ephemeral `0600` `--env-file` deleted immediately after container creation
    /// (Docker persists env in daemon container metadata so `--restart` works).
    EphemeralEnvFile,
}

/// Concrete identity of a local container engine instance.
///
/// Persisted per installed Pocket so provider switches (e.g. Docker Desktop ->
/// OrbStack or recreating a Podman machine) are detected instead of silently
/// provisioning empty replacement volumes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeIdentity {
    pub engine: EngineKind,
    /// Engine-level unique instance identifier:
    /// - Docker: daemon `info.ID` UUID
    /// - Podman (macOS VM): `<machine_name>:<created_timestamp>` (plus graph root)
    /// - Podman (native Linux): `native-v2:<hash of machine ID and graph root>`,
    ///   or `native:<graph_root>` in records from older versions
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    /// Human-readable provider classification (e.g. `podman-machine-libkrun`,
    /// `podman-native`, `docker-desktop`, `orbstack`, `colima`, `rancher-desktop`,
    /// `docker-engine`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Active Docker context name or Podman machine name, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    /// Local Unix socket endpoint, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// Path to the CLI binary that reached this engine.
    pub binary_path: PathBuf,
}

impl RuntimeIdentity {
    pub fn display_provider(&self) -> String {
        match self.provider.as_deref() {
            Some("docker-desktop") => "Docker Desktop".to_owned(),
            Some("orbstack") => "OrbStack".to_owned(),
            Some("colima") => "Colima".to_owned(),
            Some("rancher-desktop") => "Rancher Desktop".to_owned(),
            Some("docker-engine") => "Docker Engine".to_owned(),
            Some("podman-native") => "Podman (native)".to_owned(),
            Some(p) if p.starts_with("podman-machine") => format!("Podman Machine ({p})"),
            Some(other) => other.to_owned(),
            None => self.engine.display_name().to_owned(),
        }
    }
}

/// Persisted engine binding stored on an installed [`crate::projects::Project`].
///
/// Legacy records without this field default to [`PocketRuntimeBinding::legacy_podman`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PocketRuntimeBinding {
    pub engine: EngineKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
}

const AWAITING_RECOVERY: &str = "awaiting-recovery";

impl PocketRuntimeBinding {
    /// Default binding for pre-existing `project.json` records created before
    /// multi-runtime support existed.
    pub fn legacy_podman() -> Self {
        Self {
            engine: EngineKind::Podman,
            instance_id: None,
            provider: None,
            context: None,
        }
    }

    /// A Pocket brought back from a backup whose data has not been restored
    /// yet. It matches no engine, so nothing can start it before then.
    pub(crate) fn awaiting_recovery(engine: EngineKind) -> Self {
        Self {
            engine,
            instance_id: Some(AWAITING_RECOVERY.to_owned()),
            provider: None,
            context: None,
        }
    }

    pub(crate) fn is_awaiting_recovery(&self) -> bool {
        self.instance_id.as_deref() == Some(AWAITING_RECOVERY)
    }

    /// Captures the exact live engine instance identity for a newly installed Pocket.
    pub fn from_identity(identity: &RuntimeIdentity) -> Self {
        Self {
            engine: identity.engine,
            instance_id: identity.instance_id.clone(),
            provider: identity.provider.clone(),
            context: identity.context.clone(),
        }
    }

    /// Verifies that `live` is the exact same engine instance where this Pocket's
    /// containers and persistent volumes live. Refuses engine swaps and provider
    /// swaps (e.g. Docker Desktop -> OrbStack or a recreated Podman VM) rather
    /// than silently creating empty replacement volumes.
    pub fn verify_against(&self, live: &RuntimeIdentity) -> Result<(), String> {
        if self.is_awaiting_recovery() {
            return Err(
                "This Pocket came from a backup and has not been recovered yet. Recover it before using it."
                    .to_owned(),
            );
        }
        if self.engine != live.engine {
            return Err(format!(
                "This Pocket is installed on {}, not {}. Pockets will not switch engines \
                 automatically because your saved data lives in {}.",
                self.engine.display_name(),
                live.engine.display_name(),
                self.engine.display_name()
            ));
        }

        if let (Some(expected_provider), Some(actual_provider)) =
            (self.provider.as_deref(), live.provider.as_deref())
        {
            if expected_provider != actual_provider {
                return Err(format!(
                    "This Pocket's saved data belongs to {} ({expected_provider}), but {} is \
                     currently connected to {} ({actual_provider}). Switch back to the original \
                     one, or recover this Pocket here.",
                    self.engine.display_name(),
                    self.engine.display_name(),
                    live.display_provider(),
                ));
            }
        }

        if let (Some(expected_id), Some(actual_id)) =
            (self.instance_id.as_deref(), live.instance_id.as_deref())
        {
            if expected_id != actual_id {
                return Err(format!(
                    "This Pocket's saved data belongs to a different {} instance ({}) than the \
                     one running now ({}). Switch back to the original one, or recover this \
                     Pocket here.",
                    self.engine.display_name(),
                    self.provider.as_deref().unwrap_or(expected_id),
                    live.display_provider(),
                ));
            }
        }

        Ok(())
    }
}

/// Detected capabilities and security profile of a container runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeCapabilities {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_cores: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_cpu_cores: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_memory_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rootless: Option<bool>,
    pub vm_isolated: bool,
    pub secrets_mode: SecretsDeliveryMode,
    pub native_volume_transfer: bool,
    pub offline_internal_loopback_supported: bool,
    /// On macOS Podman Machine, whether `/Volumes` (external drives & NAS shares)
    /// is currently shared into the Linux VM. `None` when not applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_drives_shared: Option<bool>,
}

impl RuntimeCapabilities {
    pub fn empty(engine: EngineKind) -> Self {
        let vm_isolated = cfg!(target_os = "macos");
        Self {
            version: None,
            cpu_cores: None,
            host_cpu_cores: runtime::host_cpu_cores(),
            memory_bytes: None,
            host_memory_bytes: runtime::host_memory_bytes(),
            rootless: None,
            vm_isolated,
            secrets_mode: match engine {
                EngineKind::Podman => SecretsDeliveryMode::NativeEngineSecrets,
                EngineKind::Docker => SecretsDeliveryMode::EphemeralEnvFile,
            },
            native_volume_transfer: matches!(engine, EngineKind::Podman),
            offline_internal_loopback_supported: matches!(engine, EngineKind::Podman),
            external_drives_shared: None,
        }
    }
}

/// Detection report for one container engine (Podman or Docker).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineDetection {
    pub engine: EngineKind,
    pub state: RuntimeState,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity: Option<RuntimeIdentity>,
    pub capabilities: RuntimeCapabilities,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

impl EngineDetection {
    /// Projects this engine report into the backwards-compatible [`DetectionReport`]
    /// shape expected by existing CLI/UI callers.
    pub fn to_legacy_report(&self) -> DetectionReport {
        DetectionReport {
            state: self.state,
            message: self.message.clone(),
            version: self.capabilities.version.clone(),
            cpu_cores: self.capabilities.cpu_cores,
            host_cpu_cores: self.capabilities.host_cpu_cores,
            engine: Some(self.engine),
            provider: self
                .identity
                .as_ref()
                .map(RuntimeIdentity::display_provider),
            memory_bytes: self.capabilities.memory_bytes,
            rootless: self.capabilities.rootless,
            secrets_mode: Some(self.capabilities.secrets_mode),
        }
    }
}

/// Complete multi-engine discovery snapshot surfaced to Runtime Settings UI and `pockets doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeOverview {
    /// Active default engine chosen for new Pockets (persisted preference or
    /// auto-selected on first run).
    pub default_engine: EngineKind,
    /// Explicitly persisted default engine from `runtime-config.json`, if saved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub configured_default: Option<EngineKind>,
    /// Detection status for every supported engine (`podman`, `docker`).
    pub engines: Vec<EngineDetection>,
    /// Detection status for the active `default_engine`.
    pub active: EngineDetection,
    /// Optional non-fatal guidance (e.g. macOS dual-VM RAM warning).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

impl RuntimeOverview {
    pub fn engine(&self, kind: EngineKind) -> Option<&EngineDetection> {
        self.engines.iter().find(|e| e.engine == kind)
    }
}

/// Persisted installation-level runtime configuration (`<data_dir>/runtime-config.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeConfig {
    pub version: u8,
    pub default_engine: EngineKind,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub known_identities: BTreeMap<EngineKind, RuntimeIdentity>,
}

impl RuntimeConfig {
    pub fn config_path(data_dir: &Path) -> PathBuf {
        data_dir.join(RUNTIME_CONFIG_FILE)
    }

    /// Loads `runtime-config.json` if present and valid. Returns `Ok(None)` if
    /// not yet created; errors on symlinks or corrupted files.
    pub fn load(data_dir: &Path) -> Result<Option<Self>, String> {
        use std::io::Read;

        let path = Self::config_path(data_dir);
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(format!("Could not inspect runtime configuration: {err}")),
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err("Runtime configuration path is not a regular file.".to_owned());
        }
        let file = std::fs::File::open(&path)
            .map_err(|err| format!("Could not read runtime configuration: {err}"))?;
        let mut bytes = Vec::new();
        file.take((MAX_RUNTIME_CONFIG_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|err| format!("Could not read runtime configuration: {err}"))?;
        if bytes.len() > MAX_RUNTIME_CONFIG_BYTES {
            return Err("Runtime configuration file exceeds maximum allowed size.".to_owned());
        }
        let config: Self = serde_json::from_slice(&bytes)
            .map_err(|err| format!("Could not parse runtime configuration: {err}"))?;
        if config.version != 1 {
            return Err(format!(
                "Unsupported runtime configuration version {}.",
                config.version
            ));
        }
        Ok(Some(config))
    }

    /// Saves `runtime-config.json` atomically with owner-only `0600` permissions.
    pub fn save(&self, data_dir: &Path) -> Result<(), String> {
        use std::io::Write;
        #[cfg(unix)]
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        std::fs::create_dir_all(data_dir)
            .map_err(|err| format!("Could not create Pockets data directory: {err}"))?;
        #[cfg(unix)]
        {
            let _ = std::fs::set_permissions(data_dir, std::fs::Permissions::from_mode(0o700));
        }
        let path = Self::config_path(data_dir);
        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err("Refusing to overwrite non-regular runtime configuration.".to_owned());
            }
        }
        let temp = data_dir.join(format!(".runtime-config-{}.tmp", Uuid::new_v4().simple()));
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|err| format!("Could not encode runtime configuration: {err}"))?;
        let mut opts = std::fs::OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut file = opts
            .open(&temp)
            .map_err(|err| format!("Could not write runtime configuration: {err}"))?;
        file.write_all(&bytes)
            .and_then(|()| file.sync_all())
            .map_err(|err| {
                let _ = std::fs::remove_file(&temp);
                format!("Could not flush runtime configuration: {err}")
            })?;
        std::fs::rename(&temp, &path).map_err(|err| {
            let _ = std::fs::remove_file(&temp);
            format!("Could not save runtime configuration: {err}")
        })
    }
}

/// Selects the initial default engine on first run when no `runtime-config.json`
/// exists yet:
/// - If only Podman is installed -> Podman
/// - If only Docker is installed -> Docker
/// - If both are installed -> Podman (unless Docker is Ready and Podman is Missing)
/// - If neither is installed -> Podman (default bootstrap engine)
pub fn select_initial_default(engines: &[EngineDetection]) -> EngineKind {
    let podman = engines
        .iter()
        .find(|e| e.engine == EngineKind::Podman)
        .map(|e| e.state)
        .unwrap_or(RuntimeState::Missing);
    let docker = engines
        .iter()
        .find(|e| e.engine == EngineKind::Docker)
        .map(|e| e.state)
        .unwrap_or(RuntimeState::Missing);

    match (podman, docker) {
        (RuntimeState::Missing, RuntimeState::Ready | RuntimeState::Unavailable) => {
            EngineKind::Docker
        }
        _ => EngineKind::Podman,
    }
}

/// Warns on macOS when both Podman and Docker VMs are active simultaneously, or
/// when switching/using a second VM engine while another VM engine is running.
pub fn dual_vm_warning(overview: &RuntimeOverview) -> Option<String> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let podman_ready = overview
        .engine(EngineKind::Podman)
        .is_some_and(|e| e.state == RuntimeState::Ready);
    let docker_ready = overview
        .engine(EngineKind::Docker)
        .is_some_and(|e| e.state == RuntimeState::Ready);
    if podman_ready && docker_ready {
        Some(
            "Both Podman and Docker virtual machines are currently running on this Mac. \
             Running two Linux container VMs at the same time uses extra memory."
                .to_owned(),
        )
    } else {
        None
    }
}

/// Validates that a container engine endpoint is local (Unix domain socket
/// URI, bare absolute Unix socket path, or empty/default local socket).
/// Rejects remote `ssh://`, `tcp://`, `http://`, and `https://` endpoints.
pub fn is_local_endpoint(endpoint: &str) -> bool {
    let trimmed = endpoint.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("unix://") {
        return true;
    }
    // Native Podman `info --format json` reports `host.remoteSocket.path` as a
    // bare absolute filesystem path (e.g. `/run/user/1000/podman/podman.sock`
    // or `/run/podman/podman.sock`) rather than a `unix://` URI. Accept
    // single-slash absolute paths only (reject `//host/...` and any `://`).
    trimmed.starts_with('/') && !trimmed.starts_with("//") && !trimmed.contains("://")
}

// ---------------------------------------------------------------------------
// Engine-neutral operational models
// ---------------------------------------------------------------------------

/// Normalized container row returned by `list_containers`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerSummary {
    pub id: String,
    pub names: Vec<String>,
    pub labels: HashMap<String, String>,
    pub state: String,
}

impl ContainerSummary {
    pub fn has_name(&self, exact: &str) -> bool {
        self.names
            .iter()
            .any(|c| c == exact || c.strip_prefix('/') == Some(exact))
    }

    pub fn label(&self, key: &str) -> Option<&str> {
        self.labels.get(key).map(String::as_str)
    }
}

/// Normalized live CPU/memory metrics for one running container.
#[derive(Debug, Clone, PartialEq)]
pub struct ContainerStats {
    pub cpu_percent: Option<f64>,
    pub memory_bytes: Option<u64>,
    pub memory_limit_bytes: Option<u64>,
}

/// Normalized network inspection result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkInspect {
    pub id: String,
    pub name: String,
    pub driver: String,
    pub internal: bool,
    pub dns_enabled: Option<bool>,
    pub labels: BTreeMap<String, String>,
    pub ipv4_subnets: Vec<String>,
}

/// Normalized volume inspection result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeInspect {
    pub name: String,
    pub labels: BTreeMap<String, String>,
}

/// Parameters for creating an engine network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkCreateSpec {
    pub name: String,
    pub internal: bool,
    pub disable_dns: bool,
    pub labels: BTreeMap<String, String>,
}

/// Parameters for building a container image.
#[derive(Debug, Clone)]
pub struct BuildSpec {
    pub context: PathBuf,
    pub containerfile: PathBuf,
    pub tag: String,
    pub iidfile: PathBuf,
    pub target: Option<String>,
    pub build_args: BTreeMap<String, String>,
}

/// Parameters for creating a dual-homed preview HTTPS egress gateway.
#[derive(Debug, Clone)]
pub struct DualNetworkGatewaySpec {
    pub container_name: String,
    pub internal_network: String,
    pub internal_subnet: Option<String>,
    pub ingress_target: Option<String>,
    pub ownership_label: String,
    pub image: String,
    pub gateway_script: String,
    pub hosts_json: String,
}

/// Result of probing whether a host path is visible inside the container engine VM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MountVisibilityReport {
    pub visible: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub writable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Read-only inventory of Pockets-managed vs foreign resources on one engine.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EngineInventory {
    pub engine: Option<EngineKind>,
    pub engine_reachable: bool,
    pub pockets_containers: Vec<String>,
    pub other_containers: Vec<String>,
    pub pockets_volumes: Vec<String>,
    pub other_volumes: Vec<String>,
    pub pockets_networks: Vec<String>,
    pub pockets_secrets: Vec<String>,
    pub pockets_images: Vec<String>,
}

impl EngineInventory {
    pub fn has_other_workloads(&self) -> bool {
        !self.other_containers.is_empty() || !self.other_volumes.is_empty()
    }

    pub fn has_pockets_resources(&self) -> bool {
        !self.pockets_containers.is_empty()
            || !self.pockets_volumes.is_empty()
            || !self.pockets_networks.is_empty()
            || !self.pockets_secrets.is_empty()
            || !self.pockets_images.is_empty()
    }
}

// ---------------------------------------------------------------------------
// Unified ContainerRuntime dispatcher
// ---------------------------------------------------------------------------

/// Runtime-independent handle onto a concrete container engine adapter.
#[derive(Debug, Clone)]
pub enum ContainerRuntime {
    Podman(PodmanAdapter),
    Docker(DockerAdapter),
}

impl ContainerRuntime {
    pub fn podman(bin: impl Into<PathBuf>) -> Self {
        Self::Podman(PodmanAdapter::new(bin.into()))
    }

    pub fn docker(bin: impl Into<PathBuf>) -> Self {
        Self::Docker(DockerAdapter::new(bin.into()))
    }

    pub fn kind(&self) -> EngineKind {
        match self {
            Self::Podman(_) => EngineKind::Podman,
            Self::Docker(_) => EngineKind::Docker,
        }
    }

    pub fn binary(&self) -> &Path {
        match self {
            Self::Podman(a) => a.binary(),
            Self::Docker(a) => a.binary(),
        }
    }

    pub fn default_bridge_network(&self) -> &'static str {
        match self {
            Self::Podman(_) => "podman",
            Self::Docker(_) => "bridge",
        }
    }

    pub fn supports_engine_secrets(&self) -> bool {
        matches!(self, Self::Podman(_))
    }

    pub fn supports_disable_dns_flag(&self) -> bool {
        matches!(self, Self::Podman(_))
    }

    pub async fn detect(&self) -> EngineDetection {
        match self {
            Self::Podman(a) => a.detect().await,
            Self::Docker(a) => a.detect().await,
        }
    }

    pub async fn image_exists(&self, image_ref: &str) -> Result<bool, String> {
        match self {
            Self::Podman(a) => a.image_exists(image_ref).await,
            Self::Docker(a) => a.image_exists(image_ref).await,
        }
    }

    pub async fn pull_image(&self, image_ref: &str, timeout: Duration) -> Result<(), String> {
        match self {
            Self::Podman(a) => a.pull_image(image_ref, timeout).await,
            Self::Docker(a) => a.pull_image(image_ref, timeout).await,
        }
    }

    pub async fn pull_image_with_progress(
        &self,
        image_ref: &str,
        stall_timeout: Duration,
        service: Option<&str>,
        manifest_hint: Option<&RemoteManifestSummary>,
        progress: &BuildProgressHandle,
    ) -> Result<(), String> {
        match self {
            Self::Podman(a) => {
                a.pull_image_with_progress(
                    image_ref,
                    stall_timeout,
                    service,
                    manifest_hint,
                    progress,
                )
                .await
            }
            Self::Docker(a) => {
                a.pull_image_with_progress(
                    image_ref,
                    stall_timeout,
                    service,
                    manifest_hint,
                    progress,
                )
                .await
            }
        }
    }

    /// Best-effort remote manifest inspection returning compressed download size
    /// and layer breakdown for the host architecture, cached for 5 minutes.
    /// Never blocks or fails a build if the registry is unreachable or private.
    pub async fn inspect_remote_image_manifest(
        &self,
        image_ref: &str,
    ) -> Option<RemoteManifestSummary> {
        let trimmed = image_ref.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("scratch") {
            return None;
        }
        let cache_key = (self.kind(), trimmed.to_owned());
        if let Ok(guard) = remote_manifest_cache().lock() {
            if let Some(entry) = guard.get(&cache_key) {
                if entry.fetched_at.elapsed() < REMOTE_MANIFEST_CACHE_TTL {
                    return entry.summary.clone();
                }
            }
        }

        let summary = self.fetch_remote_image_manifest(trimmed).await;
        if let Ok(mut guard) = remote_manifest_cache().lock() {
            guard.insert(
                cache_key,
                CachedManifestEntry {
                    fetched_at: Instant::now(),
                    summary: summary.clone(),
                },
            );
        }
        summary
    }

    async fn fetch_remote_image_manifest(&self, image_ref: &str) -> Option<RemoteManifestSummary> {
        let arch = host_container_arch();
        // Fast, engine-independent OCI Distribution v2 HTTP inspect works for
        // both single-arch manifests and multi-arch indexes (Podman's `manifest
        // inspect` rejects single-arch digests).
        if let Some(summary) = fetch_oci_manifest_via_http(image_ref, arch).await {
            return Some(summary);
        }
        // Fallback for private registries with local Docker credentials.
        if matches!(self, Self::Docker(_)) {
            let out = runtime::run_with_timeout(
                self.binary(),
                &["manifest", "inspect", "-v", image_ref],
                REMOTE_MANIFEST_TIMEOUT,
            )
            .await
            .ok()?;
            if let Some(ParsedRemoteManifest::Summary(summary)) =
                parse_remote_manifest_inspect(&out.stdout, arch)
            {
                return Some(summary);
            }
        }
        None
    }

    /// Normalizes a Podman or Docker image ID into canonical `sha256:<64 lowercase hex>`.
    pub(crate) fn normalize_image_id(raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        let hex = trimmed.strip_prefix("sha256:").unwrap_or(trimmed);
        if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            Some(format!("sha256:{}", hex.to_ascii_lowercase()))
        } else {
            None
        }
    }

    /// Inspects a local image reference and returns its canonical `sha256:<64 hex>` ID.
    pub async fn image_inspect_id(&self, image_ref: &str) -> Result<String, String> {
        let (id, _) = self.image_inspect_id_and_size(image_ref).await?;
        Ok(id)
    }

    /// Inspects a local image reference and returns its canonical `sha256:<64 hex>` ID
    /// along with its reported byte size when available.
    pub async fn image_inspect_id_and_size(
        &self,
        image_ref: &str,
    ) -> Result<(String, Option<u64>), String> {
        let primary_ref = match self {
            Self::Podman(_) => crate::manifest::normalize_podman_image_ref(image_ref),
            Self::Docker(_) => std::borrow::Cow::Borrowed(image_ref),
        };
        let out = match runtime::run(
            self.binary(),
            &[
                "image",
                "inspect",
                "--format",
                "{{.Id}} {{.Size}}",
                primary_ref.as_ref(),
            ],
        )
        .await
        {
            Ok(out) => out,
            Err(_) if primary_ref.as_ref() != image_ref => {
                runtime::run(
                    self.binary(),
                    &[
                        "image",
                        "inspect",
                        "--format",
                        "{{.Id}} {{.Size}}",
                        image_ref,
                    ],
                )
                .await?
            }
            Err(err) => return Err(err),
        };
        let raw = String::from_utf8_lossy(&out.stdout);
        let mut parts = raw.split_whitespace();
        let id_raw = parts.next().unwrap_or("");
        let size = parts
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&bytes| bytes > 0);
        let id = Self::normalize_image_id(id_raw).ok_or_else(|| {
            format!(
                "{} returned unexpected image id {raw:?} for {image_ref:?}",
                self.kind().display_name()
            )
        })?;
        Ok((id, size))
    }

    /// Inspects a deduplicated batch of local image IDs and returns a map of
    /// canonical `sha256:<64 hex>` ID -> reported byte size. Missing images
    /// are omitted rather than failing the whole batch.
    pub async fn image_sizes(&self, image_ids: &[String]) -> Result<HashMap<String, u64>, String> {
        let mut unique: Vec<String> = Vec::new();
        for id in image_ids {
            if let Some(norm) = Self::normalize_image_id(id) {
                if !unique.contains(&norm) {
                    unique.push(norm);
                }
            }
        }
        if unique.is_empty() {
            return Ok(HashMap::new());
        }
        let mut args: Vec<&str> = vec!["image", "inspect", "--format", "{{.Id}} {{.Size}}"];
        args.extend(unique.iter().map(String::as_str));
        if let Ok(out) = runtime::run(self.binary(), &args).await {
            return Ok(parse_image_inspect_sizes(&out.stdout));
        }
        // One or more images may have been pruned externally; inspect each ID
        // individually so other Pockets still get their exact sizes.
        let mut sizes = HashMap::new();
        for id in &unique {
            if let Ok((norm, Some(bytes))) = self.image_inspect_id_and_size(id).await {
                sizes.insert(norm, bytes);
            }
        }
        Ok(sizes)
    }

    pub async fn start_container(&self, id_or_name: &str) -> Result<(), String> {
        runtime::run(self.binary(), &["start", id_or_name])
            .await
            .map(|_| ())
    }

    pub async fn build_image(
        &self,
        spec: &BuildSpec,
        progress: &BuildProgressHandle,
    ) -> Result<String, String> {
        let mut base_image_manifests = HashMap::new();
        if let Ok(cf_text) = std::fs::read_to_string(&spec.containerfile) {
            let base_images = crate::builder::extract_containerfile_base_images(&cf_text);
            let mut uncached = Vec::new();
            for img in base_images {
                if !self.image_exists(&img).await.unwrap_or(false) {
                    uncached.push(img);
                }
            }
            if !uncached.is_empty() {
                let mut total_download = 0u64;
                let mut known_count = 0usize;
                for img in &uncached {
                    if let Some(summary) = self.inspect_remote_image_manifest(img).await {
                        total_download = total_download.saturating_add(summary.total_bytes);
                        known_count += 1;
                        progress.append_line(&format!(
                            "[pockets] Base image {img} requires ~{} download ({} layers).",
                            crate::builder::format_download_bytes(summary.total_bytes),
                            summary.layer_count
                        ));
                        base_image_manifests.insert(img.clone(), summary);
                    }
                }
                if known_count > 1 && total_download > 0 {
                    progress.append_line(&format!(
                        "[pockets] Estimated base image download: ~{} across {} images.",
                        crate::builder::format_download_bytes(total_download),
                        known_count
                    ));
                }
            }
        }
        match self {
            Self::Podman(a) => a.build_image(spec, &base_image_manifests, progress).await,
            Self::Docker(a) => a.build_image(spec, &base_image_manifests, progress).await,
        }
    }

    pub async fn list_containers(
        &self,
        name_filter: Option<&str>,
    ) -> Result<Vec<ContainerSummary>, String> {
        match self {
            Self::Podman(a) => a.list_containers(name_filter).await,
            Self::Docker(a) => a.list_containers(name_filter).await,
        }
    }

    pub async fn inspect_container_raw(&self, id_or_name: &str) -> Result<Vec<u8>, String> {
        match self {
            Self::Podman(a) => a.inspect_container_raw(id_or_name).await,
            Self::Docker(a) => a.inspect_container_raw(id_or_name).await,
        }
    }

    pub async fn container_stats(
        &self,
        container_ids: &[String],
    ) -> Result<HashMap<String, ContainerStats>, String> {
        match self {
            Self::Podman(a) => a.container_stats(container_ids).await,
            Self::Docker(a) => a.container_stats(container_ids).await,
        }
    }

    pub async fn stop_container(&self, id: &str, timeout_secs: u32) -> Result<(), String> {
        match self {
            Self::Podman(a) => a.stop_container(id, timeout_secs).await,
            Self::Docker(a) => a.stop_container(id, timeout_secs).await,
        }
    }

    pub async fn restart_container(&self, id: &str, timeout_secs: u32) -> Result<(), String> {
        match self {
            Self::Podman(a) => a.restart_container(id, timeout_secs).await,
            Self::Docker(a) => a.restart_container(id, timeout_secs).await,
        }
    }

    pub async fn remove_container(&self, id: &str, force: bool) -> Result<(), String> {
        match self {
            Self::Podman(a) => a.remove_container(id, force).await,
            Self::Docker(a) => a.remove_container(id, force).await,
        }
    }

    pub async fn container_logs(&self, id: &str, tail: u32) -> Result<String, String> {
        match self {
            Self::Podman(a) => a.container_logs(id, tail).await,
            Self::Docker(a) => a.container_logs(id, tail).await,
        }
    }

    pub async fn exec_command(&self, id: &str, args: &[&str]) -> Result<Output, String> {
        match self {
            Self::Podman(a) => a.exec_command(id, args).await,
            Self::Docker(a) => a.exec_command(id, args).await,
        }
    }

    pub async fn volume_list(&self, name_filter: Option<&str>) -> Result<Vec<String>, String> {
        match self {
            Self::Podman(a) => a.volume_list(name_filter).await,
            Self::Docker(a) => a.volume_list(name_filter).await,
        }
    }

    pub async fn volume_list_detailed(&self) -> Result<Vec<VolumeInspect>, String> {
        match self {
            Self::Podman(a) => a.volume_list_detailed().await,
            Self::Docker(a) => a.volume_list_detailed().await,
        }
    }

    pub async fn volume_sizes(&self) -> Result<HashMap<String, u64>, String> {
        match self {
            Self::Podman(a) => a.volume_sizes().await,
            Self::Docker(a) => a.volume_sizes().await,
        }
    }

    pub async fn volume_inspect(&self, name: &str) -> Result<VolumeInspect, String> {
        match self {
            Self::Podman(a) => a.volume_inspect(name).await,
            Self::Docker(a) => a.volume_inspect(name).await,
        }
    }

    pub async fn volume_create(
        &self,
        name: &str,
        labels: &BTreeMap<String, String>,
    ) -> Result<(), String> {
        match self {
            Self::Podman(a) => a.volume_create(name, labels).await,
            Self::Docker(a) => a.volume_create(name, labels).await,
        }
    }

    pub async fn volume_remove(&self, name: &str) -> Result<(), String> {
        match self {
            Self::Podman(a) => a.volume_remove(name).await,
            Self::Docker(a) => a.volume_remove(name).await,
        }
    }

    pub async fn volume_export(
        &self,
        name: &str,
        destination: &Path,
        timeout: Duration,
        max_bytes: Option<u64>,
    ) -> Result<(), String> {
        self.volume_export_cancellable(name, destination, timeout, max_bytes, None)
            .await
    }

    pub async fn volume_export_cancellable(
        &self,
        name: &str,
        destination: &Path,
        timeout: Duration,
        max_bytes: Option<u64>,
        cancel: Option<&crate::CancelToken>,
    ) -> Result<(), String> {
        match self {
            Self::Podman(a) => {
                a.volume_export_cancellable(name, destination, timeout, max_bytes, cancel)
                    .await
            }
            Self::Docker(a) => {
                a.volume_export_cancellable(name, destination, timeout, max_bytes, cancel)
                    .await
            }
        }
    }

    pub async fn volume_import(
        &self,
        name: &str,
        source: &Path,
        timeout: Duration,
    ) -> Result<(), String> {
        match self {
            Self::Podman(a) => a.volume_import(name, source, timeout).await,
            Self::Docker(a) => a.volume_import(name, source, timeout).await,
        }
    }

    pub async fn network_list(&self, name_filter: Option<&str>) -> Result<Vec<String>, String> {
        match self {
            Self::Podman(a) => a.network_list(name_filter).await,
            Self::Docker(a) => a.network_list(name_filter).await,
        }
    }

    pub async fn network_inspect(&self, name: &str) -> Result<NetworkInspect, String> {
        match self {
            Self::Podman(a) => a.network_inspect(name).await,
            Self::Docker(a) => a.network_inspect(name).await,
        }
    }

    pub async fn network_create(&self, spec: &NetworkCreateSpec) -> Result<(), String> {
        match self {
            Self::Podman(a) => a.network_create(spec).await,
            Self::Docker(a) => a.network_create(spec).await,
        }
    }

    pub async fn network_connect(&self, network: &str, container: &str) -> Result<(), String> {
        match self {
            Self::Podman(a) => a.network_connect(network, container).await,
            Self::Docker(a) => a.network_connect(network, container).await,
        }
    }

    pub async fn network_connect_with_alias(
        &self,
        network: &str,
        container: &str,
        alias: &str,
    ) -> Result<(), String> {
        runtime::run(
            self.binary(),
            &["network", "connect", "--alias", alias, network, container],
        )
        .await
        .map(|_| ())
    }

    pub async fn network_remove(&self, name: &str) -> Result<(), String> {
        match self {
            Self::Podman(a) => a.network_remove(name).await,
            Self::Docker(a) => a.network_remove(name).await,
        }
    }

    pub async fn start_dual_network_gateway(
        &self,
        spec: &DualNetworkGatewaySpec,
    ) -> Result<(), String> {
        match self {
            Self::Podman(a) => a.start_dual_network_gateway(spec).await,
            Self::Docker(a) => a.start_dual_network_gateway(spec).await,
        }
    }

    /// Probes whether `host_path` is visible (and optionally writable) inside
    /// the container engine's Linux VM/runtime using an ephemeral, offline,
    /// zero-capability probe container.
    pub async fn probe_host_mount_visibility(
        &self,
        host_path: &Path,
        check_writable: bool,
    ) -> MountVisibilityReport {
        const PROBE_IMAGE: &str = "docker.io/library/alpine:3.20";
        let Some(host_str) = host_path.to_str() else {
            return MountVisibilityReport {
                visible: false,
                writable: None,
                message: Some("Host storage path is not valid UTF-8.".to_owned()),
            };
        };
        if !self.image_exists(PROBE_IMAGE).await.unwrap_or(false) {
            if let Err(err) = self.pull_image(PROBE_IMAGE, Duration::from_secs(120)).await {
                return MountVisibilityReport {
                    visible: false,
                    writable: None,
                    message: Some(format!(
                        "Could not prepare storage probe helper image ({PROBE_IMAGE}): {err}"
                    )),
                };
            }
        }
        if host_str.is_empty()
            || host_str.bytes().any(|b| b < 0x20 || b == 0x7f)
            || host_str.contains(',')
            || host_str.contains('"')
        {
            return MountVisibilityReport {
                visible: false,
                writable: None,
                message: Some(
                    "Host storage path contains unsupported characters (commas, quotes, or control characters)."
                        .to_owned(),
                ),
            };
        }
        let mount_spec = if check_writable {
            format!("type=bind,source={host_str},target=/probe")
        } else {
            format!("type=bind,source={host_str},target=/probe,readonly")
        };
        let cmd = if check_writable {
            "test -d /probe && test -r /probe && if test -w /probe; then echo RW; else echo RO; fi"
        } else {
            "test -d /probe && test -r /probe && echo RO"
        };
        let args = [
            "run",
            "--rm",
            "--network=none",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges",
            "--mount",
            mount_spec.as_str(),
            PROBE_IMAGE,
            "sh",
            "-c",
            cmd,
        ];
        match runtime::run_with_timeout(self.binary(), &args, Duration::from_secs(20)).await {
            Ok(out) => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                let token = stdout.trim();
                let writable = if check_writable {
                    Some(token == "RW")
                } else {
                    Some(false)
                };
                MountVisibilityReport {
                    visible: true,
                    writable,
                    message: if check_writable && token != "RW" {
                        Some(format!(
                            "{} can read {} but the container user does not have write permission.",
                            self.kind().display_name(),
                            host_path.display()
                        ))
                    } else {
                        None
                    },
                }
            }
            Err(err) => {
                let is_mac_volumes =
                    cfg!(target_os = "macos") && host_path.starts_with("/Volumes/");
                let msg = if is_mac_volumes {
                    match self.kind() {
                        EngineKind::Podman => format!(
                            "Podman Machine cannot access {} inside its Linux VM. Pockets never \
                             recreates an existing Podman machine automatically. To share external \
                             drives under /Volumes, back up your Pockets first and initialize a \
                             Podman machine with `-v $HOME:$HOME -v /Volumes:/Volumes`, or use \
                             Docker with /Volumes file sharing enabled.",
                            host_path.display()
                        ),
                        EngineKind::Docker => format!(
                            "Docker cannot access {} inside its Linux VM. Open Docker Desktop -> \
                             Settings -> Resources -> File Sharing (or your Docker provider's \
                             mount settings) and allow `/Volumes` or this folder, then try again.",
                            host_path.display()
                        ),
                    }
                } else {
                    format!(
                        "{} cannot mount {} inside its container runtime: {err}",
                        self.kind().display_name(),
                        host_path.display()
                    )
                };
                MountVisibilityReport {
                    visible: false,
                    writable: None,
                    message: Some(msg),
                }
            }
        }
    }

    /// Launches a container with `run` args plus engine-appropriate secret delivery.
    ///
    /// On Podman, expects secret references already prepared in `podman secret`
    /// and passes `--secret=<ref>,type=env,target=<NAME>`.
    /// On Docker, writes an ephemeral `0600` `--env-file` inside `staging_dir`
    /// and removes it immediately after `docker run` returns.
    pub async fn run_with_env_values(
        &self,
        base_args: Vec<String>,
        values: &BTreeMap<String, String>,
        staging_dir: &Path,
    ) -> Result<(), String> {
        match self {
            Self::Podman(a) => a.run_with_plain_args(base_args).await,
            Self::Docker(a) => {
                a.run_with_ephemeral_env_file(base_args, values, staging_dir)
                    .await
            }
        }
    }

    pub async fn inventory_pockets_resources(&self) -> EngineInventory {
        match self {
            Self::Podman(a) => a.inventory_pockets_resources().await,
            Self::Docker(a) => a.inventory_pockets_resources().await,
        }
    }
}

// ---------------------------------------------------------------------------
// Multi-engine discovery, persistence, and resolution
// ---------------------------------------------------------------------------

/// Short-lived cache for engine probes so back-to-back startup calls
/// (`detect_runtime` + `detect_runtime_overview`) share a single CLI burst
/// instead of spawning duplicate `podman`/`docker` subprocesses.
type EngineProbeCacheEntry = Option<(std::time::Instant, Vec<EngineDetection>)>;

static ENGINE_PROBE_CACHE: std::sync::OnceLock<std::sync::Mutex<EngineProbeCacheEntry>> =
    std::sync::OnceLock::new();

const ENGINE_PROBE_CACHE_TTL_READY: Duration = Duration::from_millis(1500);
const ENGINE_PROBE_CACHE_TTL_UNAVAILABLE: Duration = Duration::from_millis(350);

pub(crate) fn invalidate_engine_probe_cache() {
    if let Some(lock) = ENGINE_PROBE_CACHE.get() {
        if let Ok(mut guard) = lock.lock() {
            *guard = None;
        }
    }
}

/// Probes all supported local container engines without starting or mutating
/// any VM or daemon.
pub async fn detect_all_engines() -> Vec<EngineDetection> {
    let cache = ENGINE_PROBE_CACHE.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some((at, engines)) = guard.as_ref() {
            let ttl = if engines.iter().any(|e| e.state == RuntimeState::Unavailable) {
                ENGINE_PROBE_CACHE_TTL_UNAVAILABLE
            } else {
                ENGINE_PROBE_CACHE_TTL_READY
            };
            if at.elapsed() < ttl {
                return engines.clone();
            }
        }
    }
    let (podman, docker) = tokio::join!(podman::detect_podman(), docker::detect_docker());
    let engines = vec![podman, docker];
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((std::time::Instant::now(), engines.clone()));
    }
    engines
}

/// Detects all installed engines and combines them with the persisted default
/// engine in `<data_dir>/runtime-config.json`.
///
/// Never silently switches away from an explicitly configured default engine
/// when that engine becomes unavailable.
pub async fn detect_overview(data_dir: &Path) -> RuntimeOverview {
    let engines = detect_all_engines().await;
    let configured = RuntimeConfig::load(data_dir).ok().flatten();
    let configured_default = configured.as_ref().map(|c| c.default_engine);
    let default_engine = configured_default.unwrap_or_else(|| select_initial_default(&engines));

    // Persist first-run auto-selection only when a compatible engine was found,
    // or update known identities when engines are Ready.
    let mut next_config = configured.unwrap_or_else(|| RuntimeConfig {
        version: 1,
        default_engine,
        known_identities: BTreeMap::new(),
    });
    let mut changed =
        configured_default.is_none() && engines.iter().any(|e| e.state != RuntimeState::Missing);
    for det in &engines {
        if det.state == RuntimeState::Ready {
            if let Some(id) = &det.identity {
                if next_config.known_identities.get(&det.engine) != Some(id) {
                    next_config.known_identities.insert(det.engine, id.clone());
                    changed = true;
                }
            }
        }
    }
    if changed {
        let _ = next_config.save(data_dir);
    }

    let active = engines
        .iter()
        .find(|e| e.engine == default_engine)
        .cloned()
        .unwrap_or_else(|| EngineDetection {
            engine: default_engine,
            state: RuntimeState::Missing,
            message: format!("{} was not found on this computer.", default_engine),
            identity: None,
            capabilities: RuntimeCapabilities::empty(default_engine),
            warnings: Vec::new(),
        });

    let mut overview = RuntimeOverview {
        default_engine,
        configured_default: configured_default.or(if changed {
            Some(default_engine)
        } else {
            None
        }),
        engines,
        active,
        warnings: Vec::new(),
    };
    if let Some(warn) = dual_vm_warning(&overview) {
        overview.warnings.push(warn);
    }
    overview
}

/// Changes the default engine for newly installed Pockets in `runtime-config.json`.
/// Does not migrate or modify existing installed Pockets.
pub async fn set_default_engine(
    data_dir: &Path,
    engine: EngineKind,
) -> Result<RuntimeOverview, String> {
    invalidate_engine_probe_cache();
    let engines = detect_all_engines().await;
    let selected = engines
        .iter()
        .find(|e| e.engine == engine)
        .ok_or_else(|| format!("Unsupported engine {engine}."))?;
    if selected.state == RuntimeState::Missing {
        return Err(format!(
            "{} is not installed on this computer. {}",
            engine.display_name(),
            selected.message
        ));
    }
    let mut config = RuntimeConfig::load(data_dir)?.unwrap_or(RuntimeConfig {
        version: 1,
        default_engine: engine,
        known_identities: BTreeMap::new(),
    });
    config.default_engine = engine;
    if let Some(id) = &selected.identity {
        config.known_identities.insert(engine, id.clone());
    }
    config.save(data_dir)?;
    Ok(detect_overview(data_dir).await)
}

/// Resolves a ready [`ContainerRuntime`] for `engine`, returning an actionable
/// diagnostic error when the engine is missing or unavailable.
pub async fn resolve_runtime(
    engine: EngineKind,
) -> Result<(ContainerRuntime, EngineDetection), String> {
    let detection = match engine {
        EngineKind::Podman => podman::detect_podman().await,
        EngineKind::Docker => docker::detect_docker().await,
    };
    if detection.state != RuntimeState::Ready {
        return Err(detection.message);
    }
    let identity = detection.identity.as_ref().ok_or_else(|| {
        format!(
            "{} responded without a valid local engine identity.",
            engine.display_name()
        )
    })?;
    let rt = match engine {
        EngineKind::Podman => ContainerRuntime::podman(identity.binary_path.clone()),
        EngineKind::Docker => ContainerRuntime::docker(identity.binary_path.clone()),
    };
    Ok((rt, detection))
}

/// Resolves the pinned [`ContainerRuntime`] for an installed Pocket and verifies
/// that the live engine instance matches `binding`. Never silently switches
/// engines or accepts a swapped VM/provider instance.
pub async fn resolve_runtime_for_binding(
    binding: &PocketRuntimeBinding,
) -> Result<(ContainerRuntime, RuntimeIdentity), String> {
    let (rt, detection) = resolve_runtime(binding.engine).await?;
    let identity = detection.identity.ok_or_else(|| {
        format!(
            "{} did not report a verifiable runtime identity.",
            binding.engine.display_name()
        )
    })?;
    binding.verify_against(&identity)?;
    Ok((rt, identity))
}

/// Resolves the active default [`ContainerRuntime`] configured in `data_dir`.
pub async fn resolve_default_runtime(
    data_dir: &Path,
) -> Result<(ContainerRuntime, EngineDetection), String> {
    let overview = detect_overview(data_dir).await;
    if overview.active.state != RuntimeState::Ready {
        return Err(overview.active.message);
    }
    let identity = overview.active.identity.as_ref().ok_or_else(|| {
        format!(
            "{} responded without a valid local engine identity.",
            overview.default_engine.display_name()
        )
    })?;
    let rt = match overview.default_engine {
        EngineKind::Podman => ContainerRuntime::podman(identity.binary_path.clone()),
        EngineKind::Docker => ContainerRuntime::docker(identity.binary_path.clone()),
    };
    Ok((rt, overview.active))
}

/// Bootstraps the requested engine when safe to do so (on macOS, initializes
/// and starts the Podman machine; Docker VMs are never auto-mutated).
pub async fn bootstrap_engine(data_dir: &Path, engine: Option<EngineKind>) -> RuntimeOverview {
    invalidate_engine_probe_cache();
    let overview = detect_overview(data_dir).await;
    let target = engine.unwrap_or(overview.default_engine);
    match target {
        EngineKind::Podman => {
            let _ = runtime::bootstrap_runtime().await;
        }
        EngineKind::Docker => {
            // Never auto-start or mutate Docker Desktop / OrbStack / Colima VMs;
            // probing returns fresh diagnostics and remediation guidance.
            let _ = docker::detect_docker().await;
        }
    }
    invalidate_engine_probe_cache();
    detect_overview(data_dir).await
}

const OCI_MANIFEST_ACCEPT: &str = "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json";

/// Normalizes a container image reference into `(registry_host, repository, tag_or_digest)`
/// for public HTTPS OCI Distribution v2 manifest inspection. Returns `None` for
/// local/localhost references or malformed strings.
pub(crate) fn parse_oci_image_ref(raw: &str) -> Option<(String, String, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains(char::is_whitespace)
        || trimmed.contains("://")
        || trimmed.eq_ignore_ascii_case("scratch")
    {
        return None;
    }

    let (name_part, reference) = if let Some((name, digest)) = trimmed.split_once('@') {
        if digest.is_empty() {
            return None;
        }
        (name, digest.to_owned())
    } else {
        let last_slash = trimmed.rfind('/');
        let last_colon = trimmed.rfind(':');
        match (last_slash, last_colon) {
            (_, Some(colon)) if last_slash.is_none_or(|slash| colon > slash) => {
                let tag = &trimmed[colon + 1..];
                if tag.is_empty() {
                    return None;
                }
                (&trimmed[..colon], tag.to_owned())
            }
            _ => (trimmed, "latest".to_owned()),
        }
    };

    if name_part.is_empty() {
        return None;
    }

    let (registry, repo) = match name_part.split_once('/') {
        None => (
            "registry-1.docker.io".to_owned(),
            format!("library/{name_part}"),
        ),
        Some((first, rest)) if !rest.is_empty() => {
            if first.eq_ignore_ascii_case("localhost")
                || first.to_ascii_lowercase().starts_with("localhost:")
                || first.starts_with("127.")
                || first.starts_with('[')
            {
                return None;
            }
            if first.contains('.') || first.contains(':') {
                if first.eq_ignore_ascii_case("docker.io")
                    || first.eq_ignore_ascii_case("index.docker.io")
                    || first.eq_ignore_ascii_case("registry-1.docker.io")
                {
                    let normalized_repo = if rest.contains('/') {
                        rest.to_owned()
                    } else {
                        format!("library/{rest}")
                    };
                    ("registry-1.docker.io".to_owned(), normalized_repo)
                } else {
                    (first.to_ascii_lowercase(), rest.to_owned())
                }
            } else {
                ("registry-1.docker.io".to_owned(), name_part.to_owned())
            }
        }
        Some(_) => return None,
    };

    Some((registry, repo, reference))
}

/// Parses `WWW-Authenticate: Bearer realm="...",service="...",scope="..."`.
pub(crate) fn parse_bearer_challenge(
    header: &str,
) -> Option<(String, Option<String>, Option<String>)> {
    let rest = header
        .trim()
        .strip_prefix("Bearer ")
        .or_else(|| header.trim().strip_prefix("bearer "))?;
    let mut realm = None;
    let mut service = None;
    let mut scope = None;

    let mut chars = rest.chars().peekable();
    while chars.peek().is_some() {
        while chars.peek().is_some_and(|c| c.is_whitespace() || *c == ',') {
            chars.next();
        }
        let mut key = String::new();
        while let Some(&c) = chars.peek() {
            if c == '=' || c == ',' {
                break;
            }
            key.push(c);
            chars.next();
        }
        if chars.next() != Some('=') {
            break;
        }
        let mut val = String::new();
        if chars.peek() == Some(&'"') {
            chars.next();
            while let Some(c) = chars.next() {
                if c == '"' {
                    break;
                }
                if c == '\\' {
                    if let Some(escaped) = chars.next() {
                        val.push(escaped);
                    }
                } else {
                    val.push(c);
                }
            }
        } else {
            while let Some(&c) = chars.peek() {
                if c == ',' {
                    break;
                }
                val.push(c);
                chars.next();
            }
        }
        match key.trim().to_ascii_lowercase().as_str() {
            "realm" => realm = Some(val),
            "service" => service = Some(val),
            "scope" => scope = Some(val),
            _ => {}
        }
    }

    let realm = realm?;
    if !realm.starts_with("https://") {
        return None;
    }
    Some((realm, service, scope))
}

fn percent_encode_query_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

async fn fetch_bearer_token(client: &reqwest::Client, www_authenticate: &str) -> Option<String> {
    let (realm, service, scope) = parse_bearer_challenge(www_authenticate)?;
    let mut query_parts: Vec<String> = Vec::new();
    if let Some(s) = service {
        query_parts.push(format!("service={}", percent_encode_query_value(&s)));
    }
    if let Some(sc) = scope {
        query_parts.push(format!("scope={}", percent_encode_query_value(&sc)));
    }
    let url = if query_parts.is_empty() {
        realm
    } else if realm.contains('?') {
        format!("{realm}&{}", query_parts.join("&"))
    } else {
        format!("{realm}?{}", query_parts.join("&"))
    };
    let resp = client.get(&url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body = resp.bytes().await.ok()?;
    if body.len() > 64 * 1024 {
        return None;
    }
    let json: serde_json::Value = serde_json::from_slice(&body).ok()?;
    json.get("token")
        .or_else(|| json.get("access_token"))
        .and_then(serde_json::Value::as_str)
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
}

async fn get_oci_manifest_bytes(
    client: &reqwest::Client,
    url: &str,
    token: &mut Option<String>,
) -> Option<Vec<u8>> {
    let mut req = client
        .get(url)
        .header(reqwest::header::ACCEPT, OCI_MANIFEST_ACCEPT);
    if let Some(t) = token.as_deref() {
        req = req.bearer_auth(t);
    }
    let resp = req.send().await.ok()?;
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        let challenge = resp
            .headers()
            .get(reqwest::header::WWW_AUTHENTICATE)?
            .to_str()
            .ok()?
            .to_owned();
        let new_token = fetch_bearer_token(client, &challenge).await?;
        let retry = client
            .get(url)
            .header(reqwest::header::ACCEPT, OCI_MANIFEST_ACCEPT)
            .bearer_auth(&new_token)
            .send()
            .await
            .ok()?;
        if !retry.status().is_success() {
            return None;
        }
        *token = Some(new_token);
        let bytes = retry.bytes().await.ok()?;
        return (bytes.len() <= 2 * 1024 * 1024).then(|| bytes.to_vec());
    }
    if !resp.status().is_success() {
        return None;
    }
    let bytes = resp.bytes().await.ok()?;
    (bytes.len() <= 2 * 1024 * 1024).then(|| bytes.to_vec())
}

async fn fetch_oci_manifest_via_http(
    image_ref: &str,
    target_arch: &str,
) -> Option<RemoteManifestSummary> {
    let (registry, repo, reference) = parse_oci_image_ref(image_ref)?;
    let client = reqwest::Client::builder()
        .timeout(REMOTE_MANIFEST_TIMEOUT)
        .user_agent("pockets")
        .build()
        .ok()?;
    let mut token: Option<String> = None;
    let url = format!("https://{registry}/v2/{repo}/manifests/{reference}");
    let bytes = get_oci_manifest_bytes(&client, &url, &mut token).await?;
    match parse_remote_manifest_inspect(&bytes, target_arch)? {
        ParsedRemoteManifest::Summary(summary) => Some(summary),
        ParsedRemoteManifest::PlatformDigest(digest) => {
            let digest_url = format!("https://{registry}/v2/{repo}/manifests/{digest}");
            let child_bytes = get_oci_manifest_bytes(&client, &digest_url, &mut token).await?;
            match parse_remote_manifest_inspect(&child_bytes, target_arch)? {
                ParsedRemoteManifest::Summary(summary) => Some(summary),
                ParsedRemoteManifest::PlatformDigest(_) => None,
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ParsedRemoteManifest {
    Summary(RemoteManifestSummary),
    PlatformDigest(String),
}

fn summarize_manifest_layers(layers: &[serde_json::Value]) -> Option<RemoteManifestSummary> {
    if layers.is_empty() {
        return None;
    }
    let mut total_bytes = 0u64;
    let mut layer_count = 0u32;
    let mut layer_sizes = HashMap::new();
    for layer in layers {
        let Some(size) = layer.get("size").and_then(serde_json::Value::as_u64) else {
            continue;
        };
        if let Some(digest) = layer.get("digest").and_then(serde_json::Value::as_str) {
            let hex = digest
                .strip_prefix("sha256:")
                .unwrap_or(digest)
                .to_ascii_lowercase();
            if hex.len() >= 12 {
                // Container engines download each unique content-addressed blob digest once.
                // Duplicate layer digests (e.g. repeated 32-byte empty tar layers) would
                // otherwise make `layer_count` unreachable and over-count `total_bytes`.
                if layer_sizes.contains_key(&hex) {
                    continue;
                }
                layer_sizes.insert(hex, size);
            }
        }
        total_bytes = total_bytes.saturating_add(size);
        layer_count = layer_count.saturating_add(1);
    }
    (layer_count > 0).then_some(RemoteManifestSummary {
        total_bytes,
        layer_count,
        layer_sizes,
    })
}

fn platform_matches(platform: &serde_json::Value, target_arch: &str) -> bool {
    let os = platform
        .get("os")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let arch = platform
        .get("architecture")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    os.eq_ignore_ascii_case("linux") && arch.eq_ignore_ascii_case(target_arch)
}

/// Parses JSON from `podman manifest inspect` or `docker manifest inspect -v`.
pub(crate) fn parse_remote_manifest_inspect(
    stdout: &[u8],
    target_arch: &str,
) -> Option<ParsedRemoteManifest> {
    let root: serde_json::Value = serde_json::from_slice(stdout).ok()?;
    // 1. Docker `manifest inspect -v` multi-arch array of entries.
    if let Some(entries) = root.as_array() {
        let matched = entries
            .iter()
            .find(|entry| {
                entry
                    .get("Descriptor")
                    .and_then(|d| d.get("platform"))
                    .is_some_and(|p| platform_matches(p, target_arch))
            })
            .or_else(|| {
                entries.iter().find(|entry| {
                    entry
                        .get("SchemaV2Manifest")
                        .and_then(|m| m.get("layers"))
                        .and_then(serde_json::Value::as_array)
                        .is_some()
                })
            })?;
        let layers = matched
            .get("SchemaV2Manifest")
            .and_then(|m| m.get("layers"))
            .and_then(serde_json::Value::as_array)?;
        return summarize_manifest_layers(layers).map(ParsedRemoteManifest::Summary);
    }

    // 2. Docker `manifest inspect -v` single-arch wrapper object.
    if let Some(layers) = root
        .get("SchemaV2Manifest")
        .and_then(|m| m.get("layers"))
        .and_then(serde_json::Value::as_array)
    {
        return summarize_manifest_layers(layers).map(ParsedRemoteManifest::Summary);
    }

    // 3. Single-arch OCI / Docker v2 image manifest directly.
    if let Some(layers) = root.get("layers").and_then(serde_json::Value::as_array) {
        return summarize_manifest_layers(layers).map(ParsedRemoteManifest::Summary);
    }

    // 4. Multi-arch OCI Image Index / Docker Manifest List -> pick target arch digest.
    if let Some(manifests) = root.get("manifests").and_then(serde_json::Value::as_array) {
        let entry = manifests.iter().find(|m| {
            let is_attestation = m
                .get("annotations")
                .and_then(|a| a.get("vnd.docker.reference.type"))
                .and_then(serde_json::Value::as_str)
                == Some("attestation-manifest");
            !is_attestation
                && m.get("platform")
                    .is_some_and(|p| platform_matches(p, target_arch))
        })?;
        let digest = entry.get("digest").and_then(serde_json::Value::as_str)?;
        if digest.starts_with("sha256:") && digest.len() == 71 {
            return Some(ParsedRemoteManifest::PlatformDigest(digest.to_owned()));
        }
    }

    None
}

/// Parses `image inspect --format "{{.Id}} {{.Size}}"` lines into a map of
/// canonical `sha256:<64 hex>` ID -> reported byte size.
pub(crate) fn parse_image_inspect_sizes(stdout: &[u8]) -> HashMap<String, u64> {
    let mut sizes = HashMap::new();
    for line in String::from_utf8_lossy(stdout).lines() {
        let mut parts = line.split_whitespace();
        let Some(id_raw) = parts.next() else {
            continue;
        };
        let Some(size_raw) = parts.next() else {
            continue;
        };
        if let (Some(id), Ok(bytes)) = (
            ContainerRuntime::normalize_image_id(id_raw),
            size_raw.parse::<u64>(),
        ) {
            if bytes > 0 {
                sizes.insert(id, bytes);
            }
        }
    }
    sizes
}

/// Parses the `Local Volumes space usage:` section from `<engine> system df -v`
/// (shared format across both Podman and Docker) into a map of `volume_name -> bytes`.
pub(crate) fn parse_system_df_volume_sizes(
    stdout: &[u8],
    engine_name: &str,
) -> Result<HashMap<String, u64>, String> {
    let text = String::from_utf8_lossy(stdout);
    let mut in_volumes_section = false;
    let mut seen_header = false;
    let mut volumes = HashMap::new();

    for line in text.lines() {
        let trimmed = line.trim();
        if !in_volumes_section {
            if trimmed
                .to_ascii_lowercase()
                .starts_with("local volumes space usage")
            {
                in_volumes_section = true;
            }
            continue;
        }
        if !seen_header {
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.to_ascii_uppercase().starts_with("VOLUME NAME") {
                seen_header = true;
                continue;
            }
            // Unexpected section right after the volumes heading (e.g. empty section).
            if trimmed.ends_with(':') {
                break;
            }
            continue;
        }
        if trimmed.is_empty() {
            // Blank line ends the Local Volumes table (before Docker's Build Cache section).
            break;
        }
        if trimmed.ends_with(':')
            || trimmed
                .to_ascii_lowercase()
                .starts_with("build cache usage")
        {
            break;
        }
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() < 3 {
            continue;
        }
        let name = parts[0];
        let size_token = if parts.len() == 3 {
            parts[2].to_owned()
        } else {
            // Handles engines that emit a space between number and unit (e.g. "12.5 MB").
            parts[2..].join(" ")
        };
        if let Some(bytes) = docker::parse_human_bytes(&size_token) {
            volumes.insert(name.to_owned(), bytes);
        }
    }

    if !in_volumes_section {
        return Err(format!(
            "{engine_name} `system df -v` output did not include a Local Volumes space usage section."
        ));
    }
    Ok(volumes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_detection(engine: EngineKind, state: RuntimeState) -> EngineDetection {
        EngineDetection {
            engine,
            state,
            message: format!("{engine:?} is {state:?}"),
            identity: (state == RuntimeState::Ready).then(|| RuntimeIdentity {
                engine,
                instance_id: Some(format!("{}-id-1", engine.as_str())),
                provider: Some(match engine {
                    EngineKind::Podman => "podman-machine-libkrun".to_owned(),
                    EngineKind::Docker => "docker-desktop".to_owned(),
                }),
                context: Some("default".to_owned()),
                endpoint: Some("unix:///tmp/test.sock".to_owned()),
                binary_path: PathBuf::from(format!("/usr/bin/{}", engine.as_str())),
            }),
            capabilities: RuntimeCapabilities::empty(engine),
            warnings: Vec::new(),
        }
    }

    #[test]
    fn initial_default_reuses_docker_when_only_docker_is_installed() {
        let only_docker = vec![
            fake_detection(EngineKind::Podman, RuntimeState::Missing),
            fake_detection(EngineKind::Docker, RuntimeState::Ready),
        ];
        assert_eq!(select_initial_default(&only_docker), EngineKind::Docker);

        let only_docker_stopped = vec![
            fake_detection(EngineKind::Podman, RuntimeState::Missing),
            fake_detection(EngineKind::Docker, RuntimeState::Unavailable),
        ];
        assert_eq!(
            select_initial_default(&only_docker_stopped),
            EngineKind::Docker
        );
    }

    #[test]
    fn initial_default_prefers_podman_when_both_or_neither_installed() {
        let both = vec![
            fake_detection(EngineKind::Podman, RuntimeState::Ready),
            fake_detection(EngineKind::Docker, RuntimeState::Ready),
        ];
        assert_eq!(select_initial_default(&both), EngineKind::Podman);

        let neither = vec![
            fake_detection(EngineKind::Podman, RuntimeState::Missing),
            fake_detection(EngineKind::Docker, RuntimeState::Missing),
        ];
        assert_eq!(select_initial_default(&neither), EngineKind::Podman);
    }

    #[test]
    fn runtime_binding_detects_engine_provider_and_instance_mismatches() {
        let docker_desktop = RuntimeIdentity {
            engine: EngineKind::Docker,
            instance_id: Some("aaaa-1111".to_owned()),
            provider: Some("docker-desktop".to_owned()),
            context: Some("desktop-linux".to_owned()),
            endpoint: Some("unix:///Users/me/.docker/run/docker.sock".to_owned()),
            binary_path: PathBuf::from("/usr/local/bin/docker"),
        };
        let binding = PocketRuntimeBinding::from_identity(&docker_desktop);
        assert!(binding.verify_against(&docker_desktop).is_ok());

        // Switching from Docker Desktop to OrbStack must fail closed.
        let orbstack = RuntimeIdentity {
            provider: Some("orbstack".to_owned()),
            instance_id: Some("bbbb-2222".to_owned()),
            ..docker_desktop.clone()
        };
        let err = binding
            .verify_against(&orbstack)
            .expect_err("provider swap must be rejected");
        assert!(err.contains("OrbStack") || err.contains("orbstack"));

        // Same provider name but recreated VM (different instance_id) must fail closed.
        let recreated = RuntimeIdentity {
            instance_id: Some("cccc-3333".to_owned()),
            ..docker_desktop.clone()
        };
        let err = binding
            .verify_against(&recreated)
            .expect_err("instance swap must be rejected");
        assert!(err.contains("different Docker instance"));

        // Different engine must fail closed.
        let podman = RuntimeIdentity {
            engine: EngineKind::Podman,
            instance_id: Some("podman-machine-default:2026-01-01".to_owned()),
            provider: Some("podman-machine-libkrun".to_owned()),
            context: Some("podman-machine-default".to_owned()),
            endpoint: Some("unix:///tmp/podman.sock".to_owned()),
            binary_path: PathBuf::from("/opt/homebrew/bin/podman"),
        };
        let err = binding
            .verify_against(&podman)
            .expect_err("engine swap must be rejected");
        assert!(err.contains("installed on Docker, not Podman"));

        // Legacy Podman binding (without instance_id) accepts Podman but rejects Docker.
        let legacy = PocketRuntimeBinding::legacy_podman();
        assert!(legacy.verify_against(&podman).is_ok());
        assert!(legacy.verify_against(&docker_desktop).is_err());
    }

    #[test]
    fn runtime_config_roundtrips_and_rejects_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(RuntimeConfig::load(dir.path()).unwrap(), None);

        let cfg = RuntimeConfig {
            version: 1,
            default_engine: EngineKind::Docker,
            known_identities: BTreeMap::new(),
        };
        cfg.save(dir.path()).unwrap();
        let loaded = RuntimeConfig::load(dir.path()).unwrap().unwrap();
        assert_eq!(loaded, cfg);

        #[cfg(unix)]
        {
            let link_dir = tempfile::tempdir().unwrap();
            let target = link_dir.path().join("other.json");
            std::fs::write(&target, b"{}").unwrap();
            std::os::unix::fs::symlink(&target, RuntimeConfig::config_path(link_dir.path()))
                .unwrap();
            assert!(RuntimeConfig::load(link_dir.path()).is_err());
            assert!(cfg.save(link_dir.path()).is_err());
        }
    }

    #[test]
    fn rejects_remote_engine_endpoints() {
        assert!(is_local_endpoint(""));
        assert!(is_local_endpoint("unix:///var/run/docker.sock"));
        assert!(is_local_endpoint(
            "unix:///Users/me/.orbstack/run/docker.sock"
        ));
        assert!(is_local_endpoint("/run/user/1000/podman/podman.sock"));
        assert!(is_local_endpoint("/run/podman/podman.sock"));
        assert!(is_local_endpoint("/tmp/podman-run-1000/podman/podman.sock"));
        assert!(!is_local_endpoint("//remote-host/podman.sock"));
        assert!(!is_local_endpoint("relative/podman.sock"));
        assert!(!is_local_endpoint("ssh://user@remote-host"));
        assert!(!is_local_endpoint("tcp://192.168.1.50:2375"));
        assert!(!is_local_endpoint("http://127.0.0.1:2375"));
        assert!(!is_local_endpoint("https://docker.example.com:2376"));
    }

    #[test]
    fn parses_podman_and_docker_system_df_volume_sizes() {
        let podman_sample = b"\
Images space usage:\n\
\n\
REPOSITORY   TAG   IMAGE ID   CREATED   SIZE   SHARED SIZE   UNIQUE SIZE   CONTAINERS\n\
alpine       3.20  ab3fe4defd29 8 months 9.12MB 0B 9.12MB 0\n\
\n\
Containers space usage:\n\
\n\
CONTAINER ID  IMAGE  COMMAND  LOCAL VOLUMES  SIZE  CREATED  STATUS  NAMES\n\
84ee9ecc4206  c8fdc9 node     1              25.05kB 2 hours running pockets-project-abc\n\
\n\
Local Volumes space usage:\n\
\n\
VOLUME NAME                                                        LINKS       SIZE\n\
pockets-project-1929a295369e472f91b5223eb5b86142-open-webui        0           1.185GB\n\
pockets-project-fce0e8c31af64dc580adad545de9191a-data              1           12.54MB\n\
pockets-project-f58e2eda0a924145b48f1787b50ceaac-data              0           112B\n\
pockets-hello-pocket-data                                          0           0B\n\
";
        let map = parse_system_df_volume_sizes(podman_sample, "Podman").unwrap();
        assert_eq!(
            map.get("pockets-project-1929a295369e472f91b5223eb5b86142-open-webui"),
            Some(&1_185_000_000)
        );
        assert_eq!(
            map.get("pockets-project-fce0e8c31af64dc580adad545de9191a-data"),
            Some(&12_540_000)
        );
        assert_eq!(
            map.get("pockets-project-f58e2eda0a924145b48f1787b50ceaac-data"),
            Some(&112)
        );
        assert_eq!(map.get("pockets-hello-pocket-data"), Some(&0));

        let docker_sample = b"\
Local Volumes space usage:\n\
\n\
VOLUME NAME                              LINKS     SIZE\n\
pockets-project-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-data   1         42.5 MiB\n\
pockets-project-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-data   0         N/A\n\
\n\
Build Cache usage: 120MB\n\
\n\
CACHE ID   CACHE TYPE   SIZE   CREATED   LAST USED   USAGE   SHARED\n\
";
        let dmap = parse_system_df_volume_sizes(docker_sample, "Docker").unwrap();
        assert_eq!(
            dmap.get("pockets-project-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-data"),
            Some(&((42.5 * 1024.0 * 1024.0) as u64))
        );
        assert!(!dmap.contains_key("pockets-project-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-data"));
    }

    #[test]
    fn parses_batch_image_inspect_sizes() {
        let id1 = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let id2 = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
        let sample = format!("{id1} 241400000\n{id2} 866300000\ninvalid 123\n");
        let map = parse_image_inspect_sizes(sample.as_bytes());
        assert_eq!(map.get(id1), Some(&241_400_000));
        assert_eq!(map.get(&format!("sha256:{id2}")), Some(&866_300_000));
        assert_eq!(map.len(), 2);
    }

    #[test]
    fn parses_remote_manifest_index_single_manifest_and_docker_verbose() {
        let index_json = br#"{
            "schemaVersion": 2,
            "manifests": [
                {
                    "digest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "platform": { "os": "linux", "architecture": "amd64" }
                },
                {
                    "digest": "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                    "platform": { "os": "linux", "architecture": "arm64" }
                },
                {
                    "digest": "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
                    "platform": { "os": "unknown", "architecture": "unknown" },
                    "annotations": { "vnd.docker.reference.type": "attestation-manifest" }
                }
            ]
        }"#;
        assert_eq!(
            parse_remote_manifest_inspect(index_json, "arm64"),
            Some(ParsedRemoteManifest::PlatformDigest(
                "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                    .to_owned()
            ))
        );

        let single_json = br#"{
            "schemaVersion": 2,
            "layers": [
                { "digest": "sha256:1111111111111111111111111111111111111111111111111111111111111111", "size": 1000000 },
                { "digest": "sha256:2222222222222222222222222222222222222222222222222222222222222222", "size": 2500000 },
                { "digest": "sha256:1111111111111111111111111111111111111111111111111111111111111111", "size": 1000000 }
            ]
        }"#;
        match parse_remote_manifest_inspect(single_json, "arm64") {
            Some(ParsedRemoteManifest::Summary(s)) => {
                // Duplicate layer digests are deduplicated so layer_count and total_bytes
                // match the unique blobs a container engine actually downloads.
                assert_eq!(s.total_bytes, 3_500_000);
                assert_eq!(s.layer_count, 2);
                assert_eq!(s.layer_sizes.len(), 2);
                assert_eq!(
                    s.layer_sizes
                        .get("1111111111111111111111111111111111111111111111111111111111111111"),
                    Some(&1_000_000)
                );
            }
            other => panic!("expected Summary, got {other:?}"),
        }

        let docker_v_json = br#"[
            {
                "Descriptor": { "platform": { "os": "linux", "architecture": "arm64" } },
                "SchemaV2Manifest": {
                    "layers": [
                        { "digest": "sha256:3333333333333333333333333333333333333333333333333333333333333333", "size": 4200000 }
                    ]
                }
            }
        ]"#;
        match parse_remote_manifest_inspect(docker_v_json, "arm64") {
            Some(ParsedRemoteManifest::Summary(s)) => {
                assert_eq!(s.total_bytes, 4_200_000);
                assert_eq!(s.layer_count, 1);
            }
            other => panic!("expected Summary, got {other:?}"),
        }

        assert_eq!(
            image_repository_without_ref("localhost:5000/org/app:v1.2"),
            "localhost:5000/org/app"
        );
        assert_eq!(
            image_repository_without_ref("ghcr.io/foo/bar@sha256:1234"),
            "ghcr.io/foo/bar"
        );
        assert_eq!(
            parse_oci_image_ref("imresamu/postgis:17-3.5-alpine"),
            Some((
                "registry-1.docker.io".to_owned(),
                "imresamu/postgis".to_owned(),
                "17-3.5-alpine".to_owned()
            ))
        );
        assert_eq!(
            parse_oci_image_ref("alpine:3.21"),
            Some((
                "registry-1.docker.io".to_owned(),
                "library/alpine".to_owned(),
                "3.21".to_owned()
            ))
        );
        assert_eq!(
            parse_oci_image_ref("ghcr.io/open-webui/open-webui:main"),
            Some((
                "ghcr.io".to_owned(),
                "open-webui/open-webui".to_owned(),
                "main".to_owned()
            ))
        );
        assert_eq!(parse_oci_image_ref("localhost/my-app:build"), None);
        assert_eq!(
            parse_bearer_challenge(
                r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:imresamu/postgis:pull""#
            ),
            Some((
                "https://auth.docker.io/token".to_owned(),
                Some("registry.docker.io".to_owned()),
                Some("repository:imresamu/postgis:pull".to_owned()),
            ))
        );
    }
}
