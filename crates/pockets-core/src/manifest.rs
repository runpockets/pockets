//! Parsing and validation for `pockets.dev/v1alpha1` and `pockets.dev/v1alpha2`
//! Pocket manifests.
//!
//! `v1alpha1` remains the simplest single-container format and is preserved
//! verbatim for backwards compatibility. `v1alpha2` adds optional multi-service
//! declarations, Compose-backed Pockets, 3-tier persistent storage policies,
//! external folder declarations, and bounded per-service resource/security
//! controls.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use crate::engine::EngineKind;

/// Legacy single-container `apiVersion`.
pub const API_VERSION: &str = "pockets.dev/v1alpha1";

/// Next-generation multi-service / Compose-backed `apiVersion`.
pub const API_VERSION_V2: &str = "pockets.dev/v1alpha2";

/// The only accepted value of `kind`.
pub const KIND: &str = "Pocket";

/// Maximum length of an ID or storage name, per the schema `maxLength`.
pub(crate) const MAX_ID_LEN: usize = 63;
pub(crate) const MAX_PREVIEW_APIS: usize = 16;
pub(crate) const MAX_SERVICES: usize = 16;
pub(crate) const MAX_SOURCES: usize = 16;
pub(crate) const MAX_SNAPSHOT_INCLUDES: usize = 32;

/// Narrow Linux capability allowlist permitted for well-known official container
/// entrypoints (e.g. Postgres/MariaDB/Paperless `gosu`/`su-exec` privilege drop).
pub const ALLOWED_CAPABILITIES: &[&str] = &["CHOWN", "DAC_OVERRIDE", "FOWNER", "SETGID", "SETUID"];

/// The fixed bundled first-party manifest. M1 restricts execution to exactly
/// this manifest, so it is embedded at compile time.
const BUNDLED_MANIFEST: &str = include_str!("../../../examples/hello-pocket/pocket.yaml");

/// A parsed Pocket manifest (`v1alpha1` or `v1alpha2`).
///
/// For `v1alpha2` manifests, `runtime`, `web`, and `storage` are populated as
/// safe projections of the entrypoint/compatibility/primary storage so existing
/// callers (`local_sites`, `health`, Hub metadata, dashboard cards) continue
/// working seamlessly while `v2` retains the full multi-service / Compose spec.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    #[serde(rename = "apiVersion")]
    pub api_version: String,
    pub kind: String,
    pub metadata: Metadata,
    pub runtime: Runtime,
    pub web: Web,
    pub storage: Storage,
    #[serde(rename = "previewApis", default, skip_serializing_if = "Vec::is_empty")]
    pub preview_apis: Vec<PreviewApi>,
    #[serde(
        rename = "runtimeVariables",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub runtime_variables: Vec<RuntimeVariable>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<SnapshotConfig>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sources: BTreeMap<String, SourceSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v2: Option<ManifestV2>,
}

/// External public GitHub repository tracked alongside this Pocket for
/// upstream update monitoring and optional pinned `--build-arg` injection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct SourceSpec {
    /// Public GitHub repository slug in `owner/repo` form.
    pub repo: String,
    /// Optional upstream branch to monitor for new commits (e.g. `main`, `master`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Pinned lowercase hexadecimal Git commit SHA (7..=40 chars). Mutually exclusive with `tag`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// Pinned release or Git tag. Mutually exclusive with `commit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    /// Optional Docker/Podman `--build-arg` name populated with the pinned `commit` or `tag`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_arg: Option<String>,
}

impl SourceSpec {
    /// Returns the pinned ref (`commit` or `tag`) if declared.
    pub fn pinned_ref(&self) -> Option<&str> {
        self.commit.as_deref().or(self.tag.as_deref())
    }
}

/// Optional snapshot capture overrides (for example, allowing safe hidden
/// build asset directories such as `.github/assets` while still hard-blocking
/// `.git`, `.env*`, and credential files).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotConfig {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include: Vec<String>,
}

/// Strict `v1alpha1` wire representation enforcing `deny_unknown_fields`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifestV1 {
    #[serde(rename = "apiVersion")]
    api_version: String,
    kind: String,
    metadata: Metadata,
    runtime: Runtime,
    web: Web,
    storage: Storage,
    #[serde(rename = "previewApis", default)]
    preview_apis: Vec<PreviewApi>,
    #[serde(rename = "runtimeVariables", default)]
    runtime_variables: Vec<RuntimeVariable>,
    #[serde(default)]
    snapshot: Option<SnapshotConfig>,
    #[serde(default)]
    sources: BTreeMap<String, SourceSpec>,
}

/// Strict `v1alpha2` wire representation enforcing `deny_unknown_fields`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifestV2 {
    #[serde(rename = "apiVersion")]
    api_version: String,
    kind: String,
    metadata: Metadata,
    compatibility: Compatibility,
    #[serde(default)]
    entrypoint: Option<Entrypoint>,
    #[serde(default)]
    services: BTreeMap<String, ServiceSpec>,
    #[serde(default)]
    volumes: BTreeMap<String, VolumeSpec>,
    #[serde(rename = "externalFolders", default)]
    external_folders: BTreeMap<String, ExternalFolderSpec>,
    #[serde(default)]
    networks: BTreeMap<String, NetworkSpec>,
    #[serde(default)]
    compose: Option<ComposeSpec>,
    #[serde(rename = "previewApis", default)]
    preview_apis: Vec<PreviewApi>,
    #[serde(rename = "runtimeVariables", default)]
    runtime_variables: Vec<RuntimeVariable>,
    #[serde(default)]
    snapshot: Option<SnapshotConfig>,
    #[serde(default)]
    sources: BTreeMap<String, SourceSpec>,
}

/// Full lossless `pockets.dev/v1alpha2` specification stored on [`Manifest::v2`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestV2 {
    pub compatibility: Compatibility,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<Entrypoint>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub services: BTreeMap<String, ServiceSpec>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub volumes: BTreeMap<String, VolumeSpec>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub external_folders: BTreeMap<String, ExternalFolderSpec>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub networks: BTreeMap<String, NetworkSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compose: Option<ComposeSpec>,
}

/// Platform and runtime compatibility declaration for `v1alpha2`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Compatibility {
    pub architectures: Vec<Architecture>,
    /// Soft preference (e.g. `docker` for upstream Compose stacks). Never forces
    /// installing or starting a second engine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_preference: Option<EngineKind>,
    /// Hard engine requirement (only set when truly incompatible with the other).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_runtime: Option<EngineKind>,
}

/// Primary HTTP entrypoint exposed through Pockets' single Pocket URL & QR code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entrypoint {
    pub service: String,
    pub port: u16,
    pub healthcheck: String,
}

/// Native `v1alpha2` service declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ServiceSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<BuildSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub environment: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub depends_on: BTreeMap<String, DependencySpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<ServiceVolumeMount>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub external_folders: Vec<ServiceExternalFolderMount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub healthcheck: Option<HealthcheckSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<ServiceResources>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub security: Option<ServiceSecurity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_grace_period: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart: Option<RestartPolicy>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub networks: Vec<String>,
}

/// Local container build configuration inside the validated source snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildSpec {
    #[serde(default = "default_build_context")]
    pub context: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub containerfile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dockerfile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub args: BTreeMap<String, String>,
}

fn default_build_context() -> String {
    ".".to_owned()
}

impl BuildSpec {
    /// Returns the relative Containerfile/Dockerfile path inside `context`.
    pub fn file_name(&self) -> Option<&str> {
        self.containerfile.as_deref().or(self.dockerfile.as_deref())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DependencyCondition {
    #[default]
    Started,
    Healthy,
    Completed,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DependencySpec {
    #[serde(default)]
    pub condition: DependencyCondition,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ServiceVolumeMount {
    pub source: String,
    pub target: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceExternalFolderMount {
    pub source: String,
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<FolderAccess>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct HealthcheckSpec {
    pub test: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retries: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_period: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ServiceResources {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pids: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shm_size: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ServiceSecurity {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only_rootfs: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RestartPolicy {
    No,
    Always,
    #[default]
    UnlessStopped,
    OnFailure,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VolumeType {
    #[default]
    Managed,
    UserSelected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackupPolicy {
    #[default]
    Auto,
    Manual,
    Exclude,
    External,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkloadKind {
    #[default]
    Generic,
    Database,
    Media,
    Cache,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct VolumeSpec {
    #[serde(rename = "type", default)]
    pub volume_type: VolumeType,
    #[serde(default)]
    pub backup_policy: BackupPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload: Option<WorkloadKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FolderAccess {
    #[default]
    ReadOnly,
    ReadWrite,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalFolderSpec {
    pub description: String,
    #[serde(default)]
    pub access: FolderAccess,
    #[serde(default)]
    pub required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkSpec {
    #[serde(default)]
    pub internal: bool,
}

/// Compose-backed `v1alpha2` configuration referencing an upstream Compose file
/// inside the Pocket source snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ComposeSpec {
    pub file: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub override_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub profiles: Vec<String>,
    pub entrypoint: Entrypoint,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub volume_bindings: BTreeMap<String, VolumeSpec>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub external_folder_bindings: BTreeMap<String, ComposeExternalFolderBinding>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ComposeExternalFolderBinding {
    pub service: String,
    pub mount_target: String,
    pub description: String,
    #[serde(default)]
    pub access: FolderAccess,
    #[serde(default)]
    pub required: bool,
}

/// Source-controlled declaration of an environment variable accepted by the
/// Pocket. Values never appear in the manifest; Pockets stores them locally per
/// environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct RuntimeVariable {
    pub name: String,
    pub kind: crate::runtime_settings::VariableKind,
    pub purpose: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub required: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_generate: bool,
}

/// Source-controlled declaration. Desktop checks its separate per-folder
/// authorization before any of these hosts can be used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviewApi {
    pub host: String,
    pub name: String,
    pub purpose: String,
}

pub(crate) fn validate_preview_host(host: &str) -> Result<(), String> {
    let valid_labels = host.split('.').all(|label| {
        let alphanumeric = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
        label.len() <= 63
            && label.starts_with(alphanumeric)
            && label.ends_with(alphanumeric)
            && label
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
    });
    if host.len() > 253
        || !valid_labels
        || !host.rsplit_once('.').is_some_and(|(_, tld)| {
            tld.starts_with(|c: char| c.is_ascii_lowercase())
                && !matches!(tld, "localhost" | "local" | "internal" | "test" | "invalid")
        })
        || host.ends_with(".home.arpa")
    {
        return Err("Use exact public hostnames such as api.example.com. Omit schemes, ports, paths, and wildcards.".into());
    }
    Ok(())
}

fn is_hidden_display_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        )
}

fn validate_display_line(field: &str, value: &str, limit: usize) -> Result<(), String> {
    if value.trim().is_empty()
        || value.chars().count() > limit
        || value.chars().any(is_hidden_display_char)
    {
        return Err(format!(
            "{field} must be a single line of up to {limit} characters."
        ));
    }
    Ok(())
}

fn validate_preview_apis(apis: &[PreviewApi]) -> Result<(), String> {
    if apis.len() > MAX_PREVIEW_APIS {
        return Err(format!(
            "previewApis supports up to {MAX_PREVIEW_APIS} hostnames."
        ));
    }
    let mut hosts = BTreeSet::new();
    for api in apis {
        validate_preview_host(&api.host)
            .map_err(|error| format!("Invalid previewApis.host. {error}"))?;
        if !hosts.insert(&api.host) {
            return Err("Each previewApis hostname must appear only once.".into());
        }
        validate_display_line("previewApis.name", &api.name, 80)?;
        validate_display_line("previewApis.purpose", &api.purpose, 240)?;
    }
    Ok(())
}

fn validate_runtime_variables(variables: &[RuntimeVariable]) -> Result<(), String> {
    let max = crate::runtime_settings::MAX_VARIABLES;
    if variables.len() > max {
        return Err(format!("runtimeVariables supports up to {max} variables."));
    }
    let mut names = BTreeSet::new();
    for variable in variables {
        crate::runtime_settings::validate_name(&variable.name)
            .map_err(|error| format!("Invalid runtimeVariables.name. {error}"))?;
        if !names.insert(&variable.name) {
            return Err("Each runtimeVariables name must appear only once.".into());
        }
        validate_display_line("runtimeVariables.purpose", &variable.purpose, 240)?;
        if variable.auto_generate && variable.kind != crate::runtime_settings::VariableKind::Secret
        {
            return Err("runtimeVariables.autoGenerate is only supported for kind: secret.".into());
        }
    }
    Ok(())
}

/// Sensitive directories, VCS metadata, and build/local data directories that
/// may never be re-enabled via `snapshot.include`.
pub(crate) const FORBIDDEN_SNAPSHOT_SEGMENTS: &[&str] = &[
    ".git",
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".docker",
    ".npmrc",
    ".netrc",
    ".pypirc",
    ".venv",
    "node_modules",
    "venv",
    "__pycache__",
    "data",
    "dist",
    "target",
    "credentials.json",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
];

pub(crate) fn is_forbidden_snapshot_segment(segment: &str) -> bool {
    let lower = segment.to_ascii_lowercase();
    if FORBIDDEN_SNAPSHOT_SEGMENTS.contains(&lower.as_str()) {
        return true;
    }
    if lower == ".env"
        || (lower.starts_with(".env.") && lower != ".env.defaults" && lower != ".env.example")
    {
        return true;
    }
    if let Some((_, ext)) = lower.rsplit_once('.') {
        if matches!(ext, "pem" | "key" | "p12" | "pfx") {
            return true;
        }
    }
    false
}

/// Validates and normalizes one `snapshot.include` entry, stripping an optional
/// trailing `/**` or `/` and rejecting traversal, wildcards, and sensitive paths.
pub(crate) fn normalize_snapshot_include(raw: &str) -> Result<String, String> {
    let stripped = raw.strip_suffix("/**").unwrap_or(raw).trim_end_matches('/');
    if stripped.is_empty()
        || stripped.len() > 240
        || stripped.starts_with('/')
        || stripped.contains('\\')
        || stripped.contains(':')
        || stripped.contains('*')
        || stripped.contains('?')
        || stripped
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(format!(
            "Invalid snapshot.include entry {raw:?}. Use a safe relative path (with optional trailing '/**')."
        ));
    }
    for segment in stripped.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(format!(
                "Invalid snapshot.include entry {raw:?}: empty, '.', and '..' segments are not allowed."
            ));
        }
        if is_forbidden_snapshot_segment(segment) {
            return Err(format!(
                "snapshot.include cannot allow sensitive or excluded path component {segment:?}."
            ));
        }
    }
    Ok(stripped.to_owned())
}

fn validate_snapshot_config(snapshot: &SnapshotConfig) -> Result<(), String> {
    if snapshot.include.len() > MAX_SNAPSHOT_INCLUDES {
        return Err(format!(
            "snapshot.include supports up to {MAX_SNAPSHOT_INCLUDES} entries."
        ));
    }
    let mut seen = BTreeSet::new();
    for raw in &snapshot.include {
        let normalized = normalize_snapshot_include(raw)?;
        if !seen.insert(normalized) {
            return Err(format!(
                "Each snapshot.include path must appear only once (duplicate {raw:?})."
            ));
        }
    }
    Ok(())
}

fn validate_source_repo(field: &str, raw: &str) -> Result<(), String> {
    if raw.ends_with(".git")
        || raw.contains("://")
        || raw.contains('@')
        || raw.starts_with("github.com/")
    {
        return Err(format!(
            "{field} must be a public GitHub slug in `owner/repo` form (without scheme, branch, or `.git`), found {raw:?}."
        ));
    }
    let parsed = crate::github_install::parse_github_repo(raw).map_err(|_| {
        format!(
            "{field} must be a valid public GitHub repository in `owner/repo` form, found {raw:?}."
        )
    })?;
    if parsed.branch.is_some() || format!("{}/{}", parsed.owner, parsed.repo) != raw {
        return Err(format!(
            "{field} must be a clean `owner/repo` slug, found {raw:?}."
        ));
    }
    Ok(())
}

fn validate_source_commit(field: &str, value: &str) -> Result<(), String> {
    let valid = (7..=40).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if valid {
        Ok(())
    } else {
        Err(format!(
            "{field} must be a 7 to 40 character lowercase hexadecimal Git commit SHA, found {value:?}."
        ))
    }
}

fn validate_source_tag(field: &str, value: &str) -> Result<(), String> {
    let valid = !value.is_empty()
        && value.len() <= 128
        && !value.starts_with('-')
        && !value.starts_with('/')
        && !value.ends_with('/')
        && !value.contains("..")
        && !value
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '?' | '#' | '%' | '\\'));
    if valid {
        Ok(())
    } else {
        Err(format!(
            "{field} must be a valid Git tag or release name (1-128 chars, no whitespace or traversal), found {value:?}."
        ))
    }
}

fn validate_sources(sources: &BTreeMap<String, SourceSpec>) -> Result<(), String> {
    if sources.len() > MAX_SOURCES {
        return Err(format!(
            "sources supports at most {MAX_SOURCES} repositories (found {}).",
            sources.len()
        ));
    }
    let mut seen_build_args = BTreeSet::new();
    for (name, spec) in sources {
        validate_resource_name("sources key", name)?;
        validate_source_repo(&format!("sources.{name}.repo"), &spec.repo)?;
        if let Some(branch) = &spec.branch {
            if !crate::github_install::valid_branch_ref(branch) {
                return Err(format!(
                    "sources.{name}.branch must be a valid Git branch name, found {branch:?}."
                ));
            }
        }
        if spec.commit.is_some() && spec.tag.is_some() {
            return Err(format!(
                "sources.{name} cannot specify both `commit` and `tag`; choose one."
            ));
        }
        if let Some(commit) = &spec.commit {
            validate_source_commit(&format!("sources.{name}.commit"), commit)?;
        }
        if let Some(tag) = &spec.tag {
            validate_source_tag(&format!("sources.{name}.tag"), tag)?;
        }
        if let Some(build_arg) = &spec.build_arg {
            crate::runtime_settings::validate_name(build_arg)
                .map_err(|err| format!("Invalid sources.{name}.buildArg: {err}"))?;
            if spec.pinned_ref().is_none() {
                return Err(format!(
                    "sources.{name}.buildArg requires a pinned `commit` or `tag`."
                ));
            }
            if !seen_build_args.insert(build_arg.as_str()) {
                return Err(format!(
                    "sources.{name}.buildArg {build_arg:?} must appear only once across sources."
                ));
            }
        }
    }
    Ok(())
}

/// Identity and display metadata. All strings must be nonempty.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Metadata {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
}

/// Container runtime reference. A manifest never supplies a host port, host
/// mount, executable, arbitrary command, environment secret, or privilege
/// flag; the schema rejects any attempt via `deny_unknown_fields`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Runtime {
    pub image: String,
    pub architectures: Vec<Architecture>,
}

/// Web exposure of the single HTTP container.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Web {
    pub port: u16,
    pub healthcheck: String,
}

/// The single engine-managed storage mount.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Storage {
    pub name: String,
    pub path: String,
}

/// Architectures supported by the runtime. The schema enum is the only way to
/// name an architecture, so unsupported values fail deserialization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Architecture {
    #[serde(rename = "arm64")]
    Arm64,
    #[serde(rename = "amd64")]
    Amd64,
}

impl Architecture {
    /// The manifest spelling of this architecture.
    pub fn as_str(self) -> &'static str {
        match self {
            Architecture::Arm64 => "arm64",
            Architecture::Amd64 => "amd64",
        }
    }

    /// The architecture of the current host, mapped from
    /// `std::env::consts::ARCH`. Errors for anything other than
    /// `aarch64` (arm64) or `x86_64` (amd64).
    pub fn from_host() -> Result<Self, String> {
        match std::env::consts::ARCH {
            "aarch64" => Ok(Architecture::Arm64),
            "x86_64" => Ok(Architecture::Amd64),
            other => Err(format!("unsupported host architecture: {other}")),
        }
    }
}

/// Parses and validates the fixed bundled manifest.
pub fn bundled_manifest() -> Result<Manifest, String> {
    parse_manifest(BUNDLED_MANIFEST)
}

/// Parses manifest YAML (`pockets.dev/v1alpha1` or `pockets.dev/v1alpha2`)
/// and applies all documented structural and value constraints.
pub fn parse_manifest(yaml: &str) -> Result<Manifest, String> {
    #[derive(Deserialize)]
    struct VersionProbe {
        #[serde(rename = "apiVersion", default)]
        api_version: String,
    }
    let probe: VersionProbe =
        serde_yaml_ng::from_str(yaml).map_err(|err| format!("invalid manifest: {err}"))?;
    let manifest = match probe.api_version.as_str() {
        API_VERSION => {
            let raw: RawManifestV1 =
                serde_yaml_ng::from_str(yaml).map_err(|err| format!("invalid manifest: {err}"))?;
            Manifest {
                api_version: raw.api_version,
                kind: raw.kind,
                metadata: raw.metadata,
                runtime: raw.runtime,
                web: raw.web,
                storage: raw.storage,
                preview_apis: raw.preview_apis,
                runtime_variables: raw.runtime_variables,
                snapshot: raw.snapshot,
                sources: raw.sources,
                v2: None,
            }
        }
        API_VERSION_V2 => {
            let raw: RawManifestV2 =
                serde_yaml_ng::from_str(yaml).map_err(|err| format!("invalid manifest: {err}"))?;
            raw.into_manifest()?
        }
        other => {
            return Err(format!(
                "apiVersion must be {API_VERSION} or {API_VERSION_V2}, found {other:?}"
            ));
        }
    };
    manifest.validate()?;
    Ok(manifest)
}

impl RawManifestV2 {
    fn into_manifest(self) -> Result<Manifest, String> {
        let has_compose = self.compose.is_some();
        let has_services = !self.services.is_empty();
        if has_compose && has_services {
            return Err(
                "v1alpha2 manifest cannot define both `compose` and `services`; choose one."
                    .to_owned(),
            );
        }
        if !has_compose && !has_services {
            return Err(
                "v1alpha2 manifest must define either `services` (with `entrypoint`) or `compose`."
                    .to_owned(),
            );
        }
        if has_compose && self.entrypoint.is_some() {
            return Err(
                "v1alpha2 Compose manifest must specify `compose.entrypoint`, not top-level `entrypoint`."
                    .to_owned(),
            );
        }
        let ep = if let Some(compose) = &self.compose {
            &compose.entrypoint
        } else {
            self.entrypoint
                .as_ref()
                .ok_or("v1alpha2 manifest with `services` must specify `entrypoint`.".to_owned())?
        };
        let projected_image = if let Some(svc) = self.services.get(&ep.service) {
            svc.image
                .clone()
                .unwrap_or_else(|| format!("localhost/pockets-{}:local", self.metadata.id))
        } else {
            format!("localhost/pockets-compose-{}:managed", self.metadata.id)
        };
        let projected_storage = self
            .services
            .get(&ep.service)
            .and_then(|svc| svc.volumes.first())
            .map(|mount| Storage {
                name: mount.source.clone(),
                path: mount.target.clone(),
            })
            .unwrap_or_else(|| Storage {
                name: "data".to_owned(),
                path: "/data".to_owned(),
            });
        Ok(Manifest {
            api_version: self.api_version,
            kind: self.kind,
            metadata: self.metadata,
            runtime: Runtime {
                image: projected_image,
                architectures: self.compatibility.architectures.clone(),
            },
            web: Web {
                port: ep.port,
                healthcheck: ep.healthcheck.clone(),
            },
            storage: projected_storage,
            preview_apis: self.preview_apis,
            runtime_variables: self.runtime_variables,
            snapshot: self.snapshot,
            sources: self.sources,
            v2: Some(ManifestV2 {
                compatibility: self.compatibility,
                entrypoint: self.entrypoint,
                services: self.services,
                volumes: self.volumes,
                external_folders: self.external_folders,
                networks: self.networks,
                compose: self.compose,
            }),
        })
    }
}

impl Manifest {
    /// Returns true if this manifest uses the `pockets.dev/v1alpha2` schema.
    pub fn is_v2(&self) -> bool {
        self.api_version == API_VERSION_V2 && self.v2.is_some()
    }

    /// Returns true if this manifest is backed by an upstream Compose file.
    pub fn is_compose(&self) -> bool {
        self.v2.as_ref().is_some_and(|v2| v2.compose.is_some())
    }

    /// Returns true if this Pocket uses multiple services (or Compose).
    pub fn is_multi_service(&self) -> bool {
        match &self.v2 {
            None => false,
            Some(v2) => v2.compose.is_some() || v2.services.len() > 1,
        }
    }

    /// Returns true if the source folder must contain a root `Containerfile`.
    /// True for all `v1alpha1` manifests; false for `v1alpha2` manifests that
    /// rely on prebuilt images, custom build paths, or Compose.
    pub fn requires_root_containerfile(&self) -> bool {
        !self.is_v2()
    }

    /// Soft engine preference (`docker` or `podman`) if declared.
    pub fn runtime_preference(&self) -> Option<EngineKind> {
        self.v2
            .as_ref()
            .and_then(|v2| v2.compatibility.runtime_preference)
    }

    /// Hard engine requirement (`docker` or `podman`) if declared.
    pub fn required_runtime(&self) -> Option<EngineKind> {
        self.v2
            .as_ref()
            .and_then(|v2| v2.compatibility.required_runtime)
    }

    /// Returns pinned `--build-arg` entries declared via `sources.<name>.buildArg`.
    pub fn source_build_args(&self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        for spec in self.sources.values() {
            if let (Some(arg), Some(pinned)) = (spec.build_arg.as_ref(), spec.pinned_ref()) {
                out.insert(arg.clone(), pinned.to_owned());
            }
        }
        out
    }

    /// Enforces all value constraints for `v1alpha1` and `v1alpha2`.
    pub fn validate(&self) -> Result<(), String> {
        if self.api_version != API_VERSION && self.api_version != API_VERSION_V2 {
            return Err(format!(
                "apiVersion must be {API_VERSION} or {API_VERSION_V2}, found {:?}",
                self.api_version
            ));
        }
        if self.kind != KIND {
            return Err(format!("kind must be {KIND}, found {:?}", self.kind));
        }

        validate_id("metadata.id", &self.metadata.id)?;
        validate_nonempty("metadata.name", &self.metadata.name)?;
        validate_nonempty("metadata.version", &self.metadata.version)?;
        validate_nonempty("metadata.description", &self.metadata.description)?;

        validate_architectures(&self.runtime.architectures)?;

        if self.web.port == 0 {
            return Err("web.port must be between 1 and 65535".to_string());
        }
        validate_healthcheck("web.healthcheck", &self.web.healthcheck)?;
        validate_preview_apis(&self.preview_apis)?;
        validate_runtime_variables(&self.runtime_variables)?;
        if let Some(snapshot) = &self.snapshot {
            validate_snapshot_config(snapshot)?;
        }
        validate_sources(&self.sources)?;

        if let Some(v2) = &self.v2 {
            if self.api_version != API_VERSION_V2 {
                return Err(format!(
                    "v2 manifest payload requires apiVersion {API_VERSION_V2}"
                ));
            }
            validate_v2(v2, &self.runtime_variables)?;
        } else {
            if self.api_version != API_VERSION {
                return Err(format!(
                    "apiVersion {API_VERSION_V2} requires v2 manifest fields"
                ));
            }
            validate_image("runtime.image", &self.runtime.image)?;
            validate_id("storage.name", &self.storage.name)?;
            validate_storage_path("storage.path", &self.storage.path)?;
        }

        Ok(())
    }

    /// Checks that the manifest supports the current host architecture.
    /// Separate from [`Manifest::validate`] so parsing stays
    /// architecture-neutral.
    pub fn validate_host(&self) -> Result<(), String> {
        let host = Architecture::from_host()?;
        if self.runtime.architectures.contains(&host) {
            Ok(())
        } else {
            let supported: Vec<&str> = self
                .runtime
                .architectures
                .iter()
                .map(|arch| arch.as_str())
                .collect();
            Err(format!(
                "manifest supports only [{}], host is {}",
                supported.join(", "),
                host.as_str()
            ))
        }
    }
}

/// Schema `^[a-z0-9]+(-[a-z0-9]+)*$` with `maxLength` 63: lowercase ASCII
/// alphanumeric segments joined by single hyphens.
pub(crate) fn validate_id(field: &str, value: &str) -> Result<(), String> {
    let valid = !value.is_empty()
        && value.len() <= MAX_ID_LEN
        && !value.starts_with('-')
        && !value.ends_with('-')
        && !value.contains("--")
        && value
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-');
    if valid {
        Ok(())
    } else {
        Err(format!(
            "{field} must be at most {MAX_ID_LEN} characters of lowercase ASCII \
             alphanumeric words separated by single hyphens, found {value:?}"
        ))
    }
}

fn validate_nonempty(field: &str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        Err(format!("{field} must not be empty"))
    } else {
        Ok(())
    }
}

/// Resource identifier for services, volumes, external folders, and Compose
/// networks/configs: lowercase ASCII alphanumeric, hyphen, or underscore,
/// starting with alphanumeric, max 63 chars.
pub(crate) fn validate_resource_name(field: &str, value: &str) -> Result<(), String> {
    let valid = !value.is_empty()
        && value.len() <= MAX_ID_LEN
        && value
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
    if valid {
        Ok(())
    } else {
        Err(format!(
            "{field} must start with a lowercase letter or digit and contain only lowercase \
             letters, digits, hyphens, or underscores (max {MAX_ID_LEN} chars), found {value:?}"
        ))
    }
}

/// Validates a relative path staying strictly inside the Pocket source snapshot
/// (no leading `/`, no `..`, no NUL, no backslashes, no CSV/URL/control chars).
pub(crate) fn validate_relative_snapshot_path(field: &str, value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.starts_with('/')
        || value.contains('\\')
        || value.bytes().any(|b| b < 0x20 || b == 0x7f)
        || value
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '?' | '#' | '%' | ',' | '"' | '\'' | '='))
    {
        return Err(format!(
            "{field} must be a clean relative path inside the Pocket folder, found {value:?}"
        ));
    }
    if value == "." {
        return Ok(());
    }
    let normalized = value.strip_prefix("./").unwrap_or(value);
    if normalized.is_empty() {
        return Err(format!(
            "{field} must be a clean relative path inside the Pocket folder, found {value:?}"
        ));
    }
    for seg in normalized.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(format!(
                "{field} must not escape the Pocket folder or contain empty or '.' segments, found {value:?}"
            ));
        }
    }
    Ok(())
}

/// Validates and normalizes a Linux capability against Pockets' narrow
/// entrypoint allowlist (`CHOWN`, `DAC_OVERRIDE`, `FOWNER`, `SETGID`, `SETUID`).
pub(crate) fn normalize_allowed_capability(field: &str, raw: &str) -> Result<String, String> {
    let upper = raw.trim().to_ascii_uppercase();
    let stripped = upper.strip_prefix("CAP_").unwrap_or(&upper);
    if ALLOWED_CAPABILITIES.contains(&stripped) {
        Ok(stripped.to_owned())
    } else {
        Err(format!(
            "{field} requests capability {raw:?}, which is not permitted by Pockets. \
             Only narrow entrypoint capabilities ({}) are allowed.",
            ALLOWED_CAPABILITIES.join(", ")
        ))
    }
}

/// Validates a container `user` specification (`uid`, `uid:gid`, `name`, `name:group`).
pub(crate) fn validate_user_spec(field: &str, value: &str) -> Result<(), String> {
    let ok = !value.is_empty()
        && value.len() <= 64
        && !value.starts_with('-')
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-'));
    if ok {
        Ok(())
    } else {
        Err(format!(
            "{field} must be a valid container user specification (e.g. \"1000:1000\"), found {value:?}"
        ))
    }
}

/// Parses human memory/size strings (`512m`, `512mb`, `2g`, `128Mi`, `1048576`)
/// into exact bytes.
pub fn parse_byte_size(field: &str, raw: &str) -> Result<u64, String> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return Err(format!("{field} must not be empty"));
    }
    let split = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(s.len());
    let (num_str, unit) = s.split_at(split);
    let num: f64 = num_str
        .parse()
        .map_err(|_| format!("{field} has invalid numeric size {raw:?}"))?;
    if !num.is_finite() || num <= 0.0 {
        return Err(format!("{field} must be a positive size, found {raw:?}"));
    }
    let mult: f64 = match unit {
        "" | "b" => 1.0,
        "k" | "kb" | "kib" => 1024.0,
        "m" | "mb" | "mib" => 1024.0 * 1024.0,
        "g" | "gb" | "gib" => 1024.0 * 1024.0 * 1024.0,
        _ => return Err(format!("{field} has unsupported unit in {raw:?}")),
    };
    let bytes = num * mult;
    if !bytes.is_finite() || bytes > u64::MAX as f64 {
        return Err(format!("{field} overflows byte size: {raw:?}"));
    }
    Ok(bytes.round() as u64)
}

/// Parses Compose/Go-style durations (`5s`, `30s`, `1m30s`, `2m`, `500ms`, or plain seconds).
pub fn parse_duration_secs(field: &str, raw: &str) -> Result<u32, String> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return Err(format!("{field} must not be empty"));
    }
    if let Ok(plain) = s.parse::<u32>() {
        return Ok(plain);
    }
    let mut total_ms: u64 = 0;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let num_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == num_start {
            return Err(format!("{field} has invalid duration {raw:?}"));
        }
        let val: u64 = s[num_start..i]
            .parse()
            .map_err(|_| format!("{field} has invalid duration {raw:?}"))?;
        let unit_start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        let unit = &s[unit_start..i];
        let ms = match unit {
            "ms" => val,
            "s" => val.saturating_mul(1_000),
            "m" => val.saturating_mul(60_000),
            "h" => val.saturating_mul(3_600_000),
            _ => return Err(format!("{field} has unsupported duration unit in {raw:?}")),
        };
        total_ms = total_ms.saturating_add(ms);
    }
    let secs = total_ms.div_ceil(1_000);
    u32::try_from(secs).map_err(|_| format!("{field} duration too large: {raw:?}"))
}

fn validate_v2(v2: &ManifestV2, runtime_variables: &[RuntimeVariable]) -> Result<(), String> {
    if let (Some(pref), Some(req)) = (
        v2.compatibility.runtime_preference,
        v2.compatibility.required_runtime,
    ) {
        if pref != req {
            return Err(format!(
                "compatibility.runtimePreference ({pref}) conflicts with compatibility.requiredRuntime ({req})."
            ));
        }
    }

    let declared_vars: BTreeSet<&str> = runtime_variables.iter().map(|v| v.name.as_str()).collect();

    if let Some(compose) = &v2.compose {
        if !v2.services.is_empty() {
            return Err(
                "v1alpha2 manifest cannot define both `compose` and `services`.".to_owned(),
            );
        }
        validate_relative_snapshot_path("compose.file", &compose.file)?;
        if compose.file == "." {
            return Err(
                "compose.file must name a Compose file inside the Pocket folder.".to_owned(),
            );
        }
        for (idx, ov) in compose.override_files.iter().enumerate() {
            validate_relative_snapshot_path(&format!("compose.overrideFiles[{idx}]"), ov)?;
            if ov == "." {
                return Err(format!(
                    "compose.overrideFiles[{idx}] must name a Compose file inside the Pocket folder."
                ));
            }
        }
        for (idx, profile) in compose.profiles.iter().enumerate() {
            validate_resource_name(&format!("compose.profiles[{idx}]"), profile)?;
        }
        validate_resource_name("compose.entrypoint.service", &compose.entrypoint.service)?;
        if compose.entrypoint.port == 0 {
            return Err("compose.entrypoint.port must be between 1 and 65535".to_owned());
        }
        validate_healthcheck(
            "compose.entrypoint.healthcheck",
            &compose.entrypoint.healthcheck,
        )?;
        for (vol_name, vol_spec) in &compose.volume_bindings {
            validate_resource_name("compose.volumeBindings key", vol_name)?;
            if let Some(desc) = &vol_spec.description {
                validate_display_line(
                    &format!("compose.volumeBindings.{vol_name}.description"),
                    desc,
                    240,
                )?;
            }
        }
        for (folder_name, binding) in &compose.external_folder_bindings {
            validate_resource_name("compose.externalFolderBindings key", folder_name)?;
            validate_resource_name(
                &format!("compose.externalFolderBindings.{folder_name}.service"),
                &binding.service,
            )?;
            validate_storage_path(
                &format!("compose.externalFolderBindings.{folder_name}.mountTarget"),
                &binding.mount_target,
            )?;
            validate_display_line(
                &format!("compose.externalFolderBindings.{folder_name}.description"),
                &binding.description,
                240,
            )?;
        }
        return Ok(());
    }

    // Native multi-service v1alpha2 validation
    let ep = v2
        .entrypoint
        .as_ref()
        .ok_or("v1alpha2 manifest with `services` requires `entrypoint`.")?;
    validate_resource_name("entrypoint.service", &ep.service)?;
    if ep.port == 0 {
        return Err("entrypoint.port must be between 1 and 65535".to_owned());
    }
    validate_healthcheck("entrypoint.healthcheck", &ep.healthcheck)?;
    if v2.services.is_empty() {
        return Err("v1alpha2 manifest must define at least one service.".to_owned());
    }
    if v2.services.len() > MAX_SERVICES {
        return Err(format!(
            "Pockets supports at most {MAX_SERVICES} services per Pocket (found {}).",
            v2.services.len()
        ));
    }
    if !v2.services.contains_key(&ep.service) {
        return Err(format!(
            "entrypoint.service {:?} does not match any declared service.",
            ep.service
        ));
    }
    for (vol_name, vol_spec) in &v2.volumes {
        validate_resource_name("volumes key", vol_name)?;
        if let Some(desc) = &vol_spec.description {
            validate_display_line(&format!("volumes.{vol_name}.description"), desc, 240)?;
        }
    }
    for (folder_name, folder_spec) in &v2.external_folders {
        validate_resource_name("externalFolders key", folder_name)?;
        validate_display_line(
            &format!("externalFolders.{folder_name}.description"),
            &folder_spec.description,
            240,
        )?;
    }
    for net_name in v2.networks.keys() {
        validate_resource_name("networks key", net_name)?;
    }

    for (svc_name, svc) in &v2.services {
        validate_resource_name("services key", svc_name)?;
        if svc.image.is_none() && svc.build.is_none() {
            return Err(format!(
                "services.{svc_name} must specify either `image` or `build`."
            ));
        }
        if let Some(image) = &svc.image {
            validate_image(&format!("services.{svc_name}.image"), image)?;
        }
        if let Some(build) = &svc.build {
            validate_relative_snapshot_path(
                &format!("services.{svc_name}.build.context"),
                &build.context,
            )?;
            if let Some(cf) = build.file_name() {
                validate_relative_snapshot_path(
                    &format!("services.{svc_name}.build.containerfile"),
                    cf,
                )?;
                if cf == "." {
                    return Err(format!(
                        "services.{svc_name}.build containerfile must name a file."
                    ));
                }
            }
            if let Some(target) = &build.target {
                validate_nonempty(&format!("services.{svc_name}.build.target"), target)?;
            }
        }
        if let Some(wd) = &svc.working_dir {
            validate_storage_path(&format!("services.{svc_name}.workingDir"), wd)?;
        }
        if let Some(user) = &svc.user {
            validate_user_spec(&format!("services.{svc_name}.user"), user)?;
        }
        for key in svc.environment.keys() {
            crate::runtime_settings::validate_name(key)
                .map_err(|e| format!("Invalid services.{svc_name}.environment key {key:?}: {e}"))?;
        }
        for secret in &svc.secrets {
            if !declared_vars.contains(secret.as_str()) {
                return Err(format!(
                    "services.{svc_name}.secrets references {secret:?}, which is not declared in runtimeVariables."
                ));
            }
        }
        for dep_name in svc.depends_on.keys() {
            if dep_name == svc_name {
                return Err(format!("services.{svc_name} cannot depend on itself."));
            }
            if !v2.services.contains_key(dep_name) {
                return Err(format!(
                    "services.{svc_name}.dependsOn references unknown service {dep_name:?}."
                ));
            }
        }
        let mut mounted_targets = BTreeSet::new();
        for mount in &svc.volumes {
            validate_resource_name(
                &format!("services.{svc_name}.volumes.source"),
                &mount.source,
            )?;
            validate_storage_path(
                &format!("services.{svc_name}.volumes.target"),
                &mount.target,
            )?;
            if !v2.volumes.contains_key(&mount.source) {
                return Err(format!(
                    "services.{svc_name}.volumes references undeclared volume {:?}.",
                    mount.source
                ));
            }
            if !mounted_targets.insert(mount.target.clone()) {
                return Err(format!(
                    "services.{svc_name} mounts duplicate target path {:?}.",
                    mount.target
                ));
            }
        }
        for ext in &svc.external_folders {
            validate_resource_name(
                &format!("services.{svc_name}.externalFolders.source"),
                &ext.source,
            )?;
            validate_storage_path(
                &format!("services.{svc_name}.externalFolders.target"),
                &ext.target,
            )?;
            let Some(declared) = v2.external_folders.get(&ext.source) else {
                return Err(format!(
                    "services.{svc_name}.externalFolders references undeclared external folder {:?}.",
                    ext.source
                ));
            };
            if ext.access == Some(FolderAccess::ReadWrite)
                && declared.access == FolderAccess::ReadOnly
            {
                return Err(format!(
                    "services.{svc_name}.externalFolders.{0} cannot request read-write when top-level externalFolders.{0} is read-only.",
                    ext.source
                ));
            }
            if !mounted_targets.insert(ext.target.clone()) {
                return Err(format!(
                    "services.{svc_name} mounts duplicate target path {:?}.",
                    ext.target
                ));
            }
        }
        if let Some(hc) = &svc.healthcheck {
            if hc.test.is_empty() {
                return Err(format!(
                    "services.{svc_name}.healthcheck.test must not be empty."
                ));
            }
            if let Some(v) = &hc.interval {
                parse_duration_secs(&format!("services.{svc_name}.healthcheck.interval"), v)?;
            }
            if let Some(v) = &hc.timeout {
                parse_duration_secs(&format!("services.{svc_name}.healthcheck.timeout"), v)?;
            }
            if let Some(v) = &hc.start_period {
                parse_duration_secs(&format!("services.{svc_name}.healthcheck.startPeriod"), v)?;
            }
        }
        if let Some(res) = &svc.resources {
            if let Some(mem) = &res.memory {
                let bytes = parse_byte_size(&format!("services.{svc_name}.resources.memory"), mem)?;
                if !(16 * 1024 * 1024..=64 * 1024 * 1024 * 1024).contains(&bytes) {
                    return Err(format!(
                        "services.{svc_name}.resources.memory must be between 16m and 64g (got {mem:?})."
                    ));
                }
            }
            if let Some(shm) = &res.shm_size {
                let bytes =
                    parse_byte_size(&format!("services.{svc_name}.resources.shmSize"), shm)?;
                if !(4 * 1024 * 1024..=2 * 1024 * 1024 * 1024).contains(&bytes) {
                    return Err(format!(
                        "services.{svc_name}.resources.shmSize must be between 4m and 2g (got {shm:?})."
                    ));
                }
            }
            if let Some(pids) = res.pids {
                if !(16..=4096).contains(&pids) {
                    return Err(format!(
                        "services.{svc_name}.resources.pids must be between 16 and 4096 (got {pids})."
                    ));
                }
            }
            if let Some(cpus) = &res.cpus {
                let parsed: f64 = cpus.parse().map_err(|_| {
                    format!("services.{svc_name}.resources.cpus must be a positive number (got {cpus:?}).")
                })?;
                if !parsed.is_finite() || parsed <= 0.0 || parsed > 16.0 {
                    return Err(format!(
                        "services.{svc_name}.resources.cpus must be between 0 and 16 (got {cpus:?})."
                    ));
                }
            }
        }
        if let Some(sec) = &svc.security {
            for cap in &sec.capabilities {
                normalize_allowed_capability(
                    &format!("services.{svc_name}.security.capabilities"),
                    cap,
                )?;
            }
        }
        if let Some(grace) = &svc.stop_grace_period {
            let secs = parse_duration_secs(&format!("services.{svc_name}.stopGracePeriod"), grace)?;
            if secs > 60 {
                return Err(format!(
                    "services.{svc_name}.stopGracePeriod must be at most 60s (got {grace:?})."
                ));
            }
        }
        for net in &svc.networks {
            if net != "default" && !v2.networks.contains_key(net) {
                return Err(format!(
                    "services.{svc_name}.networks references undeclared network {net:?}."
                ));
            }
        }
    }

    Ok(())
}

/// Use the same image grammar as the manifest tools for Compose and Containerfiles.
pub(crate) fn validate_image(field: &str, value: &str) -> Result<(), String> {
    static IMAGE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        let schema: serde_json::Value = serde_json::from_str(include_str!(
            "../../../packages/pocket-spec/pocket.schema.json"
        ))
        .expect("valid embedded Pocket schema");
        regex::Regex::new(
            schema["$defs"]["imageRef"]["pattern"]
                .as_str()
                .expect("image pattern"),
        )
        .expect("valid image pattern")
    });
    if IMAGE.is_match(value) {
        return Ok(());
    }
    if let Some((_, digest)) = value.split_once('@') {
        if let Some(hex) = digest.strip_prefix("sha256:") {
            if hex.len() != 64
                || !hex
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            {
                return Err(format!(
                    "{field} has an invalid SHA-256 digest. Expected sha256: followed by exactly 64 lowercase hexadecimal characters."
                ));
            }
        }
    }
    Err(format!(
        "{field} is not a valid container image reference. Expected [registry[:port]/]repository[:tag][@digest] with a lowercase repository name."
    ))
}

/// Classification of a container image reference with respect to explicit registry qualification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ImageRefQualification {
    /// Already carries an explicit registry hostname (e.g. `docker.io/...`,
    /// `ghcr.io/...`, `localhost:5000/...`, `localhost/...`, `[::1]:5000/...`).
    Qualified,
    /// Non-pullable, local image ID/digest, `scratch`, or dynamic `$VAR` name
    /// that must neither be rewritten nor warned about.
    Exempt,
    /// Unqualified Docker Hub short-name omitting an explicit registry hostname,
    /// paired with its canonical Docker Hub qualified reference.
    Unqualified { qualified: String },
}

/// Returns `true` when `raw` is a bare OCI digest (`sha256:<64 hex>`,
/// `sha384:<96 hex>`, `sha512:<128 hex>`) or a bare 64-hex image ID.
pub(crate) fn is_bare_image_digest(raw: &str) -> bool {
    let trimmed = raw.trim();
    if let Some((alg, hex)) = trimmed.split_once(':') {
        let expected_len = match alg.to_ascii_lowercase().as_str() {
            "sha256" => Some(64),
            "sha384" => Some(96),
            "sha512" => Some(128),
            _ => None,
        };
        if let Some(len) = expected_len {
            return hex.len() == len && hex.bytes().all(|b| b.is_ascii_hexdigit());
        }
    }
    trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Classifies a container image reference according to Docker / Podman
/// short-name rules (`containers/image` / `distribution/reference`):
///
/// - A leading path segment is an explicit registry hostname iff it contains
///   `.`, contains `:`, or equals `localhost` (case-insensitively).
/// - Single-segment unqualified names (`redis:7-alpine`, `node@sha256:...`)
///   qualify to `docker.io/library/<ref>`.
/// - Multi-segment unqualified names (`itzg/minecraft-server:latest`,
///   `library/redis:7-alpine`) qualify to `docker.io/<ref>`.
/// - Already-qualified refs (`docker.io/...`, `ghcr.io/...`,
///   `localhost:5000/...`, `localhost/...`), bare digests (`sha256:...`),
///   `scratch`, and refs whose repository name contains `$` are left untouched.
pub(crate) fn classify_image_ref(raw: &str) -> ImageRefQualification {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains(char::is_whitespace)
        || trimmed.contains("://")
        || trimmed.eq_ignore_ascii_case("scratch")
        || is_bare_image_digest(trimmed)
    {
        return ImageRefQualification::Exempt;
    }

    let name_and_tag = trimmed
        .split_once('@')
        .map_or(trimmed, |(before, _)| before);
    if name_and_tag.is_empty() {
        return ImageRefQualification::Exempt;
    }

    let last_slash = name_and_tag.rfind('/');
    let last_colon = name_and_tag.rfind(':');
    let name_part = match (last_slash, last_colon) {
        (_, Some(colon)) if last_slash.is_none_or(|slash| colon > slash) => &name_and_tag[..colon],
        _ => name_and_tag,
    };
    if name_part.is_empty() || name_part.contains('$') {
        return ImageRefQualification::Exempt;
    }

    match name_part.split_once('/') {
        None => ImageRefQualification::Unqualified {
            qualified: format!("docker.io/library/{trimmed}"),
        },
        Some((first, rest)) => {
            if first.is_empty() || rest.is_empty() {
                return ImageRefQualification::Exempt;
            }
            if first.contains('.') || first.contains(':') || first.eq_ignore_ascii_case("localhost")
            {
                ImageRefQualification::Qualified
            } else {
                ImageRefQualification::Unqualified {
                    qualified: format!("docker.io/{trimmed}"),
                }
            }
        }
    }
}

/// Normalizes an unqualified Docker Hub image reference for Podman commands
/// (`redis:7-alpine` -> `docker.io/library/redis:7-alpine`,
/// `itzg/minecraft-server:latest` -> `docker.io/itzg/minecraft-server:latest`),
/// leaving already-qualified references, bare digests, `scratch`, and dynamic
/// refs untouched.
pub fn normalize_podman_image_ref(image_ref: &str) -> std::borrow::Cow<'_, str> {
    match classify_image_ref(image_ref) {
        ImageRefQualification::Unqualified { qualified } => std::borrow::Cow::Owned(qualified),
        ImageRefQualification::Qualified | ImageRefQualification::Exempt => {
            std::borrow::Cow::Borrowed(image_ref)
        }
    }
}

/// Nonempty, unique list; membership in the supported set is guaranteed by
/// the [`Architecture`] enum during deserialization.
fn validate_architectures(values: &[Architecture]) -> Result<(), String> {
    if values.is_empty() {
        return Err("runtime.architectures must not be empty".to_string());
    }
    for (index, arch) in values.iter().enumerate() {
        if values[index + 1..].contains(arch) {
            return Err(format!(
                "runtime.architectures must be unique, {} appears twice",
                arch.as_str()
            ));
        }
    }
    Ok(())
}

/// Schema `^/(?!/)[^\s?#]*$`: one leading slash, no whitespace, no query or
/// fragment.
fn validate_healthcheck(field: &str, value: &str) -> Result<(), String> {
    if !value.starts_with('/') || value.get(1..2) == Some("/") {
        return Err(format!(
            "{field} must begin with exactly one slash, found {value:?}"
        ));
    }
    if value.chars().any(char::is_whitespace) {
        return Err(format!(
            "{field} must not contain whitespace, found {value:?}"
        ));
    }
    if value.contains('?') || value.contains('#') {
        return Err(format!(
            "{field} must not contain a query string or fragment, found {value:?}"
        ));
    }
    Ok(())
}

/// Absolute container path of ordinary alphanumeric, underscore, dot, or
/// hyphen segments, with `.` and `..` segments prohibited.
pub(crate) fn validate_storage_path(field: &str, value: &str) -> Result<(), String> {
    let path_error = || {
        format!(
            "{field} must be an absolute container path of ordinary \
                                alphanumeric, underscore, dot, or hyphen segments without \
                                '.' or '..' segments, found {value:?}"
        )
    };
    let Some(rest) = value.strip_prefix('/') else {
        return Err(path_error());
    };
    let mut segments = rest.split('/').peekable();
    // A leading "//" leaves an empty first segment; the path must also have
    // at least one segment and no trailing slash.
    while let Some(segment) = segments.next() {
        let is_last = segments.peek().is_none();
        let ordinary = !segment.is_empty()
            && segment != "."
            && segment != ".."
            && segment
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'));
        if !ordinary {
            return Err(if is_last && segment.is_empty() && !value.is_empty() {
                format!("{field} must not end with a slash, found {value:?}")
            } else {
                path_error()
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_manifest_is_valid() {
        let manifest = bundled_manifest().expect("bundled manifest must parse");
        assert_eq!(manifest.api_version, API_VERSION);
        assert_eq!(manifest.metadata.id, "hello-pocket");
        assert_eq!(manifest.web.port, 8080);
        assert_eq!(
            manifest.runtime.architectures,
            vec![Architecture::Arm64, Architecture::Amd64]
        );
        // The bundled manifest lists both supported architectures, so the
        // host check must pass on every machine the desktop app runs on.
        manifest
            .validate_host()
            .expect("bundled manifest must support the host architecture");
    }

    #[test]
    fn unknown_fields_are_rejected() {
        let mutated = BUNDLED_MANIFEST.replace("  port: 8080", "  port: 8080\n  hostPort: 1234");
        assert_ne!(mutated, BUNDLED_MANIFEST, "mutation must apply");
        let err = parse_manifest(&mutated).expect_err("hostPort must be rejected");
        assert!(err.contains("hostPort"), "unexpected error: {err}");
    }

    #[test]
    fn security_sensitive_mutations_are_rejected() {
        let cases = [
            // Host path traversal through the container mount path.
            ("path: /data", "path: /../../etc/passwd"),
            ("path: /data", "path: /data/../secrets"),
            // Query strings could smuggle credentials into health probes.
            ("healthcheck: /health", "healthcheck: /health?token=abc"),
            // A leading hyphen could be parsed as a CLI argument.
            (
                "image: localhost/pockets-hello:0.1.0",
                "image: -localhost/pockets-hello:0.1.0",
            ),
            // Port must be 1..=65535.
            ("port: 8080", "port: 0"),
            ("port: 8080", "port: 65536"),
            // Architecture list must be unique.
            (
                "architectures: [arm64, amd64]",
                "architectures: [arm64, arm64]",
            ),
            // IDs must be lowercase ASCII with no underscores.
            ("id: hello-pocket", "id: Hello_Pocket"),
        ];
        for (from, to) in cases {
            let mutated = BUNDLED_MANIFEST.replace(from, to);
            assert_ne!(mutated, BUNDLED_MANIFEST, "mutation must apply: {from}");
            let result = parse_manifest(&mutated);
            assert!(result.is_err(), "must be rejected {to:?}, got {result:?}");
        }
    }

    #[test]
    fn runtime_variables_manifest_validation() {
        let valid = format!(
            "{BUNDLED_MANIFEST}\nruntimeVariables:\n  - name: PRICING_API_KEY\n    kind: secret\n    required: true\n    purpose: Authenticates market data lookups.\n  - name: CURRENCY\n    kind: plain\n    purpose: Default display currency.\n"
        );
        let parsed = parse_manifest(&valid).expect("valid runtimeVariables must parse");
        assert_eq!(parsed.runtime_variables.len(), 2);
        assert_eq!(parsed.runtime_variables[0].name, "PRICING_API_KEY");
        assert!(parsed.runtime_variables[0].required);
        assert_eq!(parsed.runtime_variables[1].name, "CURRENCY");
        assert!(!parsed.runtime_variables[1].required);

        let single = "  - name: PRICING_API_KEY\n    kind: secret\n    purpose: Authenticates market data lookups.\n";
        for invalid in [
            format!("{single}{single}"),
            single.replace("PRICING_API_KEY", "HOST"),
            single.replace("PRICING_API_KEY", "PORT"),
            single.replace("PRICING_API_KEY", "DATA_DIR"),
            single.replace("PRICING_API_KEY", "POCKETS_HTTPS_GATEWAY"),
            single.replace("PRICING_API_KEY", "BAD-NAME"),
            single.replace("kind: secret", "kind: token"),
            format!("{single}    value: leaked\n"),
            single.replace("Authenticates market data lookups.", "\"Line 1\\nLine 2\""),
        ] {
            let doc = format!("{BUNDLED_MANIFEST}\nruntimeVariables:\n{invalid}");
            assert!(
                parse_manifest(&doc).is_err(),
                "expected invalid runtimeVariables to be rejected:\n{invalid}"
            );
        }
    }

    #[test]
    fn sources_manifest_validation() {
        let valid = format!(
            "{BUNDLED_MANIFEST}\nsources:\n  deposit-backend:\n    repo: ethstaker/deposit-backend\n    branch: master\n    commit: 0462928a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e\n    buildArg: DEPOSIT_BACKEND_COMMIT\n  ui-kit:\n    repo: ethstaker/ui-kit\n    tag: v1.2.3\n    buildArg: UI_KIT_TAG\n  docs:\n    repo: ethstaker/docs\n"
        );
        let parsed = parse_manifest(&valid).expect("valid sources must parse");
        assert_eq!(parsed.sources.len(), 3);
        let backend = &parsed.sources["deposit-backend"];
        assert_eq!(backend.repo, "ethstaker/deposit-backend");
        assert_eq!(backend.branch.as_deref(), Some("master"));
        assert_eq!(
            backend.commit.as_deref(),
            Some("0462928a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e")
        );
        assert_eq!(backend.build_arg.as_deref(), Some("DEPOSIT_BACKEND_COMMIT"));
        let args = parsed.source_build_args();
        assert_eq!(
            args.get("DEPOSIT_BACKEND_COMMIT").map(String::as_str),
            Some("0462928a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e")
        );
        assert_eq!(args.get("UI_KIT_TAG").map(String::as_str), Some("v1.2.3"));
        assert_eq!(args.len(), 2);

        for invalid in [
            // Full URL instead of owner/repo
            "  a:\n    repo: https://github.com/ethstaker/deposit-backend\n",
            // .git suffix
            "  a:\n    repo: ethstaker/deposit-backend.git\n",
            // Both commit and tag
            "  a:\n    repo: ethstaker/deposit-backend\n    commit: 0462928\n    tag: v1.0.0\n",
            // Uppercase / invalid commit SHA
            "  a:\n    repo: ethstaker/deposit-backend\n    commit: 0462928ABCDEF\n",
            // Too-short commit SHA
            "  a:\n    repo: ethstaker/deposit-backend\n    commit: 046292\n",
            // buildArg without pinned commit/tag
            "  a:\n    repo: ethstaker/deposit-backend\n    branch: master\n    buildArg: DEPOSIT_BACKEND_COMMIT\n",
            // Reserved buildArg
            "  a:\n    repo: ethstaker/deposit-backend\n    commit: 0462928\n    buildArg: POCKETS_FOO\n",
            // Duplicate buildArg across sources
            "  a:\n    repo: ethstaker/a\n    commit: 0462928\n    buildArg: SHARED_REF\n  b:\n    repo: ethstaker/b\n    tag: v1.0.0\n    buildArg: SHARED_REF\n",
            // Invalid branch name
            "  a:\n    repo: ethstaker/deposit-backend\n    branch: HEAD\n",
            // Invalid source key
            "  Bad_Key:\n    repo: ethstaker/deposit-backend\n",
        ] {
            let doc = format!("{BUNDLED_MANIFEST}\nsources:\n{invalid}");
            assert!(
                parse_manifest(&doc).is_err(),
                "expected invalid sources to be rejected:\n{invalid}"
            );
        }
    }

    #[test]
    fn normalizes_unqualified_image_refs_and_leaves_qualified_or_exempt_untouched() {
        let hex64 = "a".repeat(64);
        let bare_sha256 = format!("sha256:{hex64}");
        let node_digest = format!("node@sha256:{hex64}");
        let node_tag_digest = format!("node:24-alpine@sha256:{hex64}");
        let itzg_digest = format!("itzg/minecraft-server@sha256:{hex64}");
        let ghcr_digest = format!("ghcr.io/owner/app@sha256:{hex64}");
        let docker_digest = format!("docker.io/library/node:24-alpine@sha256:{hex64}");

        // Single-segment Docker Hub official images -> docker.io/library/...
        assert_eq!(
            normalize_podman_image_ref("redis:7-alpine"),
            "docker.io/library/redis:7-alpine"
        );
        assert_eq!(
            normalize_podman_image_ref("node:24-alpine"),
            "docker.io/library/node:24-alpine"
        );
        assert_eq!(
            normalize_podman_image_ref("redis"),
            "docker.io/library/redis"
        );
        assert_eq!(
            normalize_podman_image_ref(&node_digest),
            format!("docker.io/library/{node_digest}")
        );
        assert_eq!(
            normalize_podman_image_ref(&node_tag_digest),
            format!("docker.io/library/{node_tag_digest}")
        );

        // Two-segment Docker Hub images -> docker.io/...
        assert_eq!(
            normalize_podman_image_ref("itzg/minecraft-server:latest"),
            "docker.io/itzg/minecraft-server:latest"
        );
        assert_eq!(
            normalize_podman_image_ref("itzg/minecraft-server"),
            "docker.io/itzg/minecraft-server"
        );
        assert_eq!(
            normalize_podman_image_ref("library/redis:7-alpine"),
            "docker.io/library/redis:7-alpine"
        );
        assert_eq!(
            normalize_podman_image_ref(&itzg_digest),
            format!("docker.io/{itzg_digest}")
        );

        // Already-qualified references must be left untouched.
        for qualified in [
            "docker.io/library/redis:7-alpine",
            "docker.io/itzg/minecraft-server:latest",
            "docker.io/redis:7-alpine",
            "ghcr.io/immich-app/immich-server:v1.132.0",
            "localhost:5000/my-app:latest",
            "localhost:5000/my-app",
            "localhost/pockets-managed-demo:build",
            "[::1]:5000/app:1.0",
            ghcr_digest.as_str(),
            docker_digest.as_str(),
        ] {
            assert_eq!(
                classify_image_ref(qualified),
                ImageRefQualification::Qualified,
                "expected qualified: {qualified}"
            );
            assert_eq!(normalize_podman_image_ref(qualified), qualified);
        }

        // Bare digests, image IDs, scratch, and dynamic build-arg refs must be left untouched.
        for exempt in [
            bare_sha256.as_str(),
            hex64.as_str(),
            "scratch",
            "SCRATCH",
            "$BASE",
            "${REGISTRY}/org/app:1",
        ] {
            assert_eq!(
                classify_image_ref(exempt),
                ImageRefQualification::Exempt,
                "expected exempt: {exempt}"
            );
            assert_eq!(normalize_podman_image_ref(exempt), exempt);
        }
    }
}
