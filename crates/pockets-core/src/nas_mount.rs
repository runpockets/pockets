//! Direct SMB/CIFS NAS share validation, owner-only credential storage, and
//! Podman Linux VM mounting.
//!
//! On macOS, Podman's `libkrun` virtiofs cannot traverse `smbfs` network shares
//! mounted under `/Volumes`. Mounting the SMB share directly inside the Podman
//! Linux VM via its built-in `cifs` kernel driver (`mount.cifs`) bypasses
//! virtiofs completely, keeps read-only enforcement at both CIFS and container
//! bind-mount layers, and delivers credentials strictly over stdin into a
//! short-lived `0600` temp file inside the VM (never in argv, `ps`, or manifests).

use std::collections::BTreeMap;
use std::net::ToSocketAddrs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::engine::{ContainerRuntime, EngineKind};
use crate::manifest::FolderAccess;
use crate::projects::validate_project_id;
use crate::runtime_settings::Environment;
use crate::storage_grants::StorageGrant;

const VM_NAS_MOUNT_ROOT: &str = "/run/pockets-nas";
const NAS_MOUNT_TIMEOUT: Duration = Duration::from_secs(20);

/// Validated, normalized SMB/CIFS share address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSmbShare {
    pub host: String,
    pub share: String,
    pub subpath: Option<String>,
    /// Normalized UNC path (`//host/share` or `//host/share/subpath`).
    pub unc: String,
    /// Last path segment (e.g. `Movies` or `Plex_`) for container mount naming.
    pub leaf_name: String,
}

/// Parses and strictly validates a user-entered SMB share URL/UNC path.
///
/// Accepts:
/// - `smb://nas.local/Plex_/Movies`
/// - `//192.168.1.10/Plex_/Movies`
/// - `\\nas.local\Plex_\Movies`
///
/// Rejects embedded credentials (`user:pass@host`), path traversal (`..`),
/// commas, quotes, shell metacharacters, and control characters.
pub fn parse_smb_share_url(raw: &str) -> Result<ParsedSmbShare, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Enter an SMB share path such as smb://nas.local/Media/Movies.".to_owned());
    }
    if trimmed.chars().any(|c| {
        c.is_control()
            || matches!(
                c,
                '\'' | '"' | '`' | '$' | ';' | '|' | '&' | '<' | '>' | ','
            )
    }) {
        return Err(
            "SMB share path contains disallowed characters (quotes, commas, or shell metacharacters)."
                .to_owned(),
        );
    }

    let normalized = trimmed.replace('\\', "/");
    let without_scheme = if let Some(rest) = normalized
        .strip_prefix("smb://")
        .or_else(|| normalized.strip_prefix("SMB://"))
        .or_else(|| normalized.strip_prefix("cifs://"))
        .or_else(|| normalized.strip_prefix("CIFS://"))
    {
        rest
    } else if let Some(rest) = normalized.strip_prefix("//") {
        rest
    } else {
        return Err(
            "SMB share path must start with `smb://` or `//` (for example `smb://nas.local/Media/Movies`)."
                .to_owned(),
        );
    };

    let without_trailing = without_scheme.trim_end_matches('/');
    let mut parts = without_trailing.split('/').filter(|s| !s.is_empty());
    let Some(host) = parts.next() else {
        return Err("SMB share path is missing the NAS host or IP address.".to_owned());
    };
    if host.contains('@') {
        return Err(
            "Enter your NAS username and password in the separate fields rather than inside the share path."
                .to_owned(),
        );
    }
    if host.chars().any(|c| c.is_whitespace()) || host == "." || host == ".." {
        return Err(format!("Invalid NAS host {host:?}."));
    }

    let Some(share) = parts.next() else {
        return Err(format!(
            "SMB share path for {host} is missing a share name (for example `smb://{host}/Media`)."
        ));
    };
    if share == "." || share == ".." {
        return Err("SMB share name must not be `.` or `..`.".to_owned());
    }

    let mut sub_segments: Vec<&str> = Vec::new();
    for seg in parts {
        if seg == "." || seg == ".." {
            return Err(
                "SMB share path must not contain `.` or `..` traversal segments.".to_owned(),
            );
        }
        sub_segments.push(seg);
    }

    let subpath = if sub_segments.is_empty() {
        None
    } else {
        Some(sub_segments.join("/"))
    };
    let unc = match &subpath {
        Some(sub) => format!("//{host}/{share}/{sub}"),
        None => format!("//{host}/{share}"),
    };
    let leaf_name = sub_segments.last().copied().unwrap_or(share).to_owned();

    Ok(ParsedSmbShare {
        host: host.to_owned(),
        share: share.to_owned(),
        subpath,
        unc,
        leaf_name,
    })
}

/// Deterministic VM-side mountpoint path for one NAS share grant.
pub fn vm_mount_path(project_id: &str, grant_name: &str) -> PathBuf {
    PathBuf::from(format!("{VM_NAS_MOUNT_ROOT}/{project_id}/{grant_name}"))
}

/// Environment-scoped VM-side mountpoint path for one NAS share grant so
/// Preview and Installed shares never collide.
pub fn vm_mount_path_for_env(project_id: &str, env: Environment, grant_name: &str) -> PathBuf {
    let env_seg = match env {
        Environment::Preview => "preview",
        Environment::Installed => "installed",
    };
    PathBuf::from(format!(
        "{VM_NAS_MOUNT_ROOT}/{project_id}/{env_seg}/{grant_name}"
    ))
}

/// Deterministic Docker CIFS named volume for one NAS share grant.
pub fn docker_nas_volume_name(project_id: &str, grant_name: &str) -> String {
    let sanitized: String = grant_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = sanitized.trim_matches('-');
    let slug = if trimmed.is_empty() { "share" } else { trimmed };
    format!("pockets-nas-{project_id}-{slug}")
}

fn is_safe_nas_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg.len() <= 64
        && seg != "."
        && seg != ".."
        && seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn split_vm_mount_path(mount_path: &Path) -> Option<(String, String)> {
    let raw = mount_path.to_str()?;
    let rest = raw.strip_prefix(VM_NAS_MOUNT_ROOT)?.strip_prefix('/')?;
    let segments: Vec<&str> = rest.split('/').collect();
    match segments.as_slice() {
        [project_id, grant_name] => {
            if crate::projects::validate_project_id(project_id).is_err()
                || !is_safe_nas_segment(grant_name)
            {
                return None;
            }
            Some(((*project_id).to_owned(), (*grant_name).to_owned()))
        }
        [project_id, env_seg, grant_name] if matches!(*env_seg, "preview" | "installed") => {
            if crate::projects::validate_project_id(project_id).is_err()
                || !is_safe_nas_segment(grant_name)
            {
                return None;
            }
            Some(((*project_id).to_owned(), format!("{env_seg}-{grant_name}")))
        }
        _ => None,
    }
}

/// Validates that `mount_path` is strictly an owned `/run/pockets-nas/<id>[/<env>]/<grant>`
/// path with no `..` traversal or unexpected path components.
fn validate_vm_mount_path(mount_path: &Path) -> Result<&str, String> {
    let raw = mount_path
        .to_str()
        .ok_or("NAS mount path is not valid UTF-8.")?;
    if split_vm_mount_path(mount_path).is_none() {
        return Err(format!("Unexpected NAS mount path {raw:?}."));
    }
    Ok(raw)
}

/// Derives the Docker CIFS volume name from a persisted NAS `vm_mount_path`.
pub fn docker_nas_volume_name_from_mount_path(mount_path: &Path) -> Option<String> {
    let (project_id, grant_name) = split_vm_mount_path(mount_path)?;
    Some(docker_nas_volume_name(&project_id, &grant_name))
}

/// Validates that an optional SMB username or password contains no line breaks
/// or NUL bytes (preventing injection into line-oriented CIFS credentials files).
pub fn validate_smb_credential_field(label: &str, value: &str) -> Result<(), String> {
    if value.contains('\n') || value.contains('\r') || value.contains('\0') {
        return Err(format!(
            "{label} must not contain newline or NUL characters."
        ));
    }
    Ok(())
}

/// Saved owner-only SMB credentials for one grant.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NasCredentials {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CredentialFile {
    project_id: String,
    environment: String,
    #[serde(default)]
    entries: BTreeMap<String, NasCredentials>,
}

/// Owner-only (`0700`/`0600`) store for NAS share credentials under
/// `<data_dir>/storage-credentials/`. Never returned to the frontend and never
/// included in backups or source snapshots.
#[derive(Debug, Clone)]
pub struct NasCredentialStore {
    data_dir: PathBuf,
}

impl NasCredentialStore {
    pub fn new(data_dir: PathBuf) -> Self {
        Self { data_dir }
    }

    fn dir(&self) -> PathBuf {
        self.data_dir.join("storage-credentials")
    }

    fn file_path(&self, project_id: &str, env: Environment) -> Result<PathBuf, String> {
        validate_project_id(project_id)?;
        let env_str = match env {
            Environment::Preview => "preview",
            Environment::Installed => "installed",
        };
        Ok(self.dir().join(format!("{project_id}__{env_str}.json")))
    }

    fn load_map(
        &self,
        project_id: &str,
        env: Environment,
    ) -> Result<BTreeMap<String, NasCredentials>, String> {
        let path = self.file_path(project_id, env)?;
        match std::fs::read(&path) {
            Ok(bytes) => {
                let parsed: CredentialFile = serde_json::from_slice(&bytes).map_err(|e| {
                    format!("Invalid NAS credential record {}: {e}", path.display())
                })?;
                Ok(parsed.entries)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(err) => Err(format!(
                "Could not read NAS credentials {}: {err}",
                path.display()
            )),
        }
    }

    fn save_map(
        &self,
        project_id: &str,
        env: Environment,
        entries: &BTreeMap<String, NasCredentials>,
    ) -> Result<(), String> {
        let path = self.file_path(project_id, env)?;
        if entries.is_empty() {
            if path.exists() {
                let _ = std::fs::remove_file(&path);
            }
            return Ok(());
        }
        let dir = self.dir();
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("Could not create storage-credentials directory: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }

        let payload = CredentialFile {
            project_id: project_id.to_owned(),
            environment: match env {
                Environment::Preview => "preview".to_owned(),
                Environment::Installed => "installed".to_owned(),
            },
            entries: entries.clone(),
        };
        let json = serde_json::to_vec_pretty(&payload)
            .map_err(|e| format!("Could not serialize NAS credentials: {e}"))?;
        let tmp_path = path.with_extension("json.tmp");
        {
            use std::io::Write;
            #[cfg(unix)]
            use std::os::unix::fs::OpenOptionsExt;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            #[cfg(unix)]
            opts.mode(0o600);
            let mut file = opts
                .open(&tmp_path)
                .map_err(|e| format!("Could not write NAS credentials: {e}"))?;
            file.write_all(&json)
                .map_err(|e| format!("Could not write NAS credentials: {e}"))?;
            file.sync_all()
                .map_err(|e| format!("Could not flush NAS credentials: {e}"))?;
        }
        std::fs::rename(&tmp_path, &path)
            .map_err(|e| format!("Could not commit NAS credentials: {e}"))?;
        Ok(())
    }

    pub fn get(
        &self,
        project_id: &str,
        env: Environment,
        grant_name: &str,
    ) -> Result<NasCredentials, String> {
        Ok(self
            .load_map(project_id, env)?
            .remove(grant_name)
            .unwrap_or_default())
    }

    pub fn set(
        &self,
        project_id: &str,
        env: Environment,
        grant_name: &str,
        creds: NasCredentials,
    ) -> Result<(), String> {
        let mut map = self.load_map(project_id, env)?;
        if creds.username.is_none() && creds.password.is_none() {
            map.remove(grant_name);
        } else {
            map.insert(grant_name.to_owned(), creds);
        }
        self.save_map(project_id, env, &map)
    }

    pub fn remove(
        &self,
        project_id: &str,
        env: Environment,
        grant_name: &str,
    ) -> Result<(), String> {
        let mut map = self.load_map(project_id, env)?;
        if map.remove(grant_name).is_some() {
            self.save_map(project_id, env, &map)?;
        }
        Ok(())
    }

    pub fn forget_project(&self, project_id: &str) -> Result<(), String> {
        for env in [Environment::Preview, Environment::Installed] {
            let path = self.file_path(project_id, env)?;
            if path.exists() {
                let _ = std::fs::remove_file(&path);
            }
        }
        Ok(())
    }
}

/// Resolves a NAS hostname to an IPv4 (preferred) or IPv6 address on the host
/// so `.local` mDNS hostnames work seamlessly inside the Podman Linux VM.
fn resolve_nas_host_ip(host: &str) -> Option<String> {
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return Some(ip.to_string());
    }
    let addrs: Vec<_> = (host, 445).to_socket_addrs().ok()?.collect();
    addrs
        .iter()
        .find(|a| a.is_ipv4())
        .or_else(|| addrs.first())
        .map(|a| a.ip().to_string())
}

fn build_cifs_credentials_payload(creds: &NasCredentials) -> Option<String> {
    let user = creds
        .username
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let mut out = format!("username={user}\n");
    if let Some(pass) = creds.password.as_deref() {
        out.push_str(&format!("password={pass}\n"));
    } else {
        out.push_str("password=\n");
    }
    Some(out)
}

fn build_cifs_mount_options(
    access: FolderAccess,
    resolved_ip: Option<&str>,
    use_credentials_file: bool,
) -> String {
    let mut opts: Vec<String> = Vec::new();
    match access {
        FolderAccess::ReadOnly => {
            opts.push("ro".to_owned());
            opts.push("file_mode=0444".to_owned());
            opts.push("dir_mode=0555".to_owned());
        }
        FolderAccess::ReadWrite => {
            opts.push("rw".to_owned());
            opts.push("file_mode=0666".to_owned());
            opts.push("dir_mode=0777".to_owned());
        }
    }
    if !use_credentials_file {
        opts.push("guest".to_owned());
    }
    if let Some(ip) = resolved_ip {
        opts.push(format!("ip={ip}"));
    }
    opts.push("noserverino".to_owned());
    opts.push("nobrl".to_owned());
    opts.push("soft".to_owned());
    opts.push("context=system_u:object_r:container_file_t:s0".to_owned());
    opts.join(",")
}

fn sh_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn build_podman_ssh_script_command(script: &str, label: &str, args: &[&str]) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(script.as_bytes());
    let mut cmd = format!(
        "sh -c \"$(printf %s {encoded} | base64 -d)\" {}",
        sh_single_quote(label)
    );
    for arg in args {
        cmd.push(' ');
        cmd.push_str(&sh_single_quote(arg));
    }
    cmd
}

fn build_docker_cifs_mount_options(
    access: FolderAccess,
    resolved_ip: &str,
    creds: &NasCredentials,
) -> Result<String, String> {
    let mut opts: Vec<String> = vec![format!("addr={resolved_ip}")];
    match access {
        FolderAccess::ReadOnly => {
            opts.push("ro".to_owned());
            opts.push("file_mode=0444".to_owned());
            opts.push("dir_mode=0555".to_owned());
        }
        FolderAccess::ReadWrite => {
            opts.push("rw".to_owned());
            opts.push("file_mode=0666".to_owned());
            opts.push("dir_mode=0777".to_owned());
        }
    }
    if let Some(user) = creds
        .username
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        validate_smb_credential_field("Username", user)?;
        if user.contains(',') {
            return Err(
                "NAS username must not contain commas (`,`) when mounting on Docker.".to_owned(),
            );
        }
        opts.push(format!("username={user}"));
        let pass = creds.password.as_deref().unwrap_or("");
        if !pass.is_empty() {
            validate_smb_credential_field("Password", pass)?;
        }
        if pass.contains(',') {
            return Err(
                "NAS password must not contain commas (`,`) when mounting on Docker.".to_owned(),
            );
        }
        opts.push(format!("password={pass}"));
    } else {
        opts.push("guest".to_owned());
    }
    opts.push("noserverino".to_owned());
    opts.push("nobrl".to_owned());
    opts.push("soft".to_owned());
    Ok(opts.join(","))
}

#[cfg(test)]
fn redact_cifs_password(text: &str) -> String {
    redact_cifs_password_with_secret(text, None)
}

fn redact_cifs_password_with_secret(text: &str, secret: Option<&str>) -> String {
    let replaced_secret;
    let source = if let Some(s) = secret.filter(|s| !s.is_empty()) {
        replaced_secret = text.replace(s, "***");
        replaced_secret.as_str()
    } else {
        text
    };
    let mut out = String::with_capacity(source.len());
    let mut rest = source;
    while let Some(idx) = rest.find("password=") {
        out.push_str(&rest[..idx + "password=".len()]);
        let after = &rest[idx + "password=".len()..];
        let end = after.find([',', '\n', '\r']).unwrap_or(after.len());
        out.push_str("***");
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

enum SmbTcpStatus {
    Reachable,
    /// On macOS 15+, background LaunchAgents (`brew services`) are denied direct
    /// LAN sockets by macOS Local Network Privacy (`EHOSTUNREACH` / `os error 65`
    /// or `EPERM` / `EACCES`), even when Docker Desktop.app itself can reach the NAS.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    BlockedByHostPrivacy,
    Unreachable(String),
}

fn is_macos_local_network_privacy_errno(raw_os_error: Option<i32>) -> bool {
    // macOS: EHOSTUNREACH = 65, EPERM = 1, EACCES = 13.
    matches!(raw_os_error, Some(65 | 1 | 13))
}

async fn check_smb_tcp_status(ip_str: &str, timeout: Duration) -> SmbTcpStatus {
    let Ok(ip) = ip_str.parse::<std::net::IpAddr>() else {
        return SmbTcpStatus::Unreachable(format!("Invalid resolved NAS IP address {ip_str:?}."));
    };
    let addr = std::net::SocketAddr::new(ip, 445);
    match tokio::time::timeout(timeout, tokio::net::TcpStream::connect(addr)).await {
        Ok(Ok(_)) => SmbTcpStatus::Reachable,
        Ok(Err(err)) => {
            if cfg!(target_os = "macos") && is_macos_local_network_privacy_errno(err.raw_os_error())
            {
                return SmbTcpStatus::BlockedByHostPrivacy;
            }
            SmbTcpStatus::Unreachable(format!(
                "Could not reach SMB port 445 on {ip_str}: {err}. Check that the NAS is online and SMB file sharing is enabled."
            ))
        }
        Err(_) => SmbTcpStatus::Unreachable(format!(
            "Timed out connecting to SMB port 445 on {ip_str}. Check the NAS IP/hostname and network."
        )),
    }
}

fn docker_cifs_probe_succeeded(exit_success: bool, stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    let mount_failed = lower.contains("failed to mount local volume")
        || lower.contains("error while mounting volume")
        || lower.contains("failed to populate volume");
    if mount_failed {
        return false;
    }
    exit_success || stderr.contains("pockets-cifs-probe-nonexistent")
}

/// Live-verifies a Docker CIFS volume mount using any already-present local
/// image (zero pulls). Returns `Ok(true)` if Docker mounted the volume cleanly,
/// `Ok(false)` if no local image was available to probe with, or `Err(msg)` if
/// Docker failed or timed out mounting the SMB share.
async fn probe_docker_cifs_volume(
    rt: &ContainerRuntime,
    vol_name: &str,
    unc: &str,
    timeout: Duration,
    secret: Option<&str>,
) -> Result<bool, String> {
    let local_image = tokio::time::timeout(
        Duration::from_secs(5),
        crate::runtime::command_for_bin(rt.binary())
            .args(["images", "--format", "{{.ID}}"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .filter(|o| o.status.success())
    .and_then(|o| {
        String::from_utf8_lossy(&o.stdout)
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(str::to_owned)
    });

    let Some(img_id) = local_image else {
        return Ok(false);
    };

    let mount_spec = format!("type=volume,source={vol_name},target=/pockets-probe,readonly");
    let probe_out = tokio::time::timeout(
        timeout,
        crate::runtime::command_for_bin(rt.binary())
            .args([
                "run",
                "--rm",
                "--entrypoint",
                "/pockets-cifs-probe-nonexistent",
                "--mount",
                &mount_spec,
                &img_id,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| {
        format!(
            "Timed out mounting NAS share {unc} in Docker. Check the NAS IP/hostname and credentials."
        )
    })?
    .map_err(|e| format!("Could not probe Docker NAS mount: {e}"))?;

    let stderr = String::from_utf8_lossy(&probe_out.stderr);
    if !docker_cifs_probe_succeeded(probe_out.status.success(), &stderr) {
        let sanitized = redact_cifs_password_with_secret(stderr.trim(), secret);
        let first_line = sanitized
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("check the share path, username, and password");
        return Err(format!(
            "Could not mount NAS share {unc} in Docker: {first_line}"
        ));
    }
    Ok(true)
}

async fn ensure_docker_cifs_volume(
    rt: &ContainerRuntime,
    grant: &StorageGrant,
    creds: &NasCredentials,
) -> Result<(), String> {
    let raw_share = grant
        .share_url
        .as_deref()
        .ok_or_else(|| format!("NAS grant {:?} is missing its SMB share URL.", grant.name))?;
    let parsed = parse_smb_share_url(raw_share)?;
    let (project_id, grant_name) = split_vm_mount_path(&grant.host_path)
        .ok_or_else(|| format!("Unexpected NAS mount path {:?}.", grant.host_path))?;
    let vol_name = docker_nas_volume_name(&project_id, &grant_name);

    let host_for_dns = parsed.host.clone();
    let resolved_ip = tokio::task::spawn_blocking(move || resolve_nas_host_ip(&host_for_dns))
        .await
        .ok()
        .flatten()
        .ok_or_else(|| {
            format!(
                "Could not resolve NAS host {:?}. Check the hostname or enter its IP address (e.g. smb://192.168.1.10/Share).",
                parsed.host
            )
        })?;

    let mount_opts = build_docker_cifs_mount_options(grant.access, &resolved_ip, creds)?;

    // Check whether an identical Docker CIFS volume already exists.
    let mut needs_create = true;
    let inspect_out = tokio::time::timeout(
        Duration::from_secs(6),
        crate::runtime::command_for_bin(rt.binary())
            .args([
                "volume",
                "inspect",
                "--format",
                "{{.Options.device}}\n{{.Options.o}}",
                &vol_name,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()
    .and_then(Result::ok);

    if let Some(out) = inspect_out {
        if out.status.success() {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let mut lines = stdout.lines();
            let existing_device = lines.next().unwrap_or("");
            let existing_opts = lines.next().unwrap_or("");
            if existing_device == parsed.unc && existing_opts == mount_opts {
                needs_create = false;
            } else {
                // Remove stale volume definition before recreating with updated options.
                let _ = tokio::time::timeout(
                    Duration::from_secs(6),
                    crate::runtime::command_for_bin(rt.binary())
                        .args(["volume", "rm", &vol_name])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .kill_on_drop(true)
                        .status(),
                )
                .await;
            }
        }
    }

    if needs_create {
        let managed_label = format!(
            "{}={}{}",
            crate::pocket::OWNERSHIP_LABEL,
            crate::pocket::MANAGED_OWNERSHIP_PREFIX,
            project_id
        );
        let device_opt = format!("device={}", parsed.unc);
        let o_opt = format!("o={mount_opts}");
        let create_out = tokio::time::timeout(
            NAS_MOUNT_TIMEOUT,
            crate::runtime::command_for_bin(rt.binary())
                .args([
                    "volume",
                    "create",
                    "--driver",
                    "local",
                    "--label",
                    &managed_label,
                    "--label",
                    "dev.pockets.nas=1",
                    "--opt",
                    "type=cifs",
                    "--opt",
                    &device_opt,
                    "--opt",
                    &o_opt,
                    &vol_name,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .output(),
        )
        .await
        .map_err(|_| {
            format!(
                "Timed out creating Docker CIFS volume for NAS share {}.",
                parsed.unc
            )
        })?
        .map_err(|e| format!("Could not invoke Docker to create NAS volume: {e}"))?;

        if !create_out.status.success() {
            let detail = redact_cifs_password_with_secret(
                &String::from_utf8_lossy(&create_out.stderr),
                creds.password.as_deref(),
            );
            return Err(format!(
                "Could not configure Docker NAS share {}: {}",
                parsed.unc,
                detail.trim()
            ));
        }
    }

    // Live-verify the kernel CIFS mount inside Docker itself (bypassing macOS
    // launchd Local Network Privacy restrictions on the pockets daemon).
    match probe_docker_cifs_volume(
        rt,
        &vol_name,
        &parsed.unc,
        NAS_MOUNT_TIMEOUT,
        creds.password.as_deref(),
    )
    .await
    {
        Ok(true) => Ok(()),
        Ok(false) => {
            // No local Docker image exists yet to probe with (e.g. before first
            // Build & start); do a best-effort host TCP check unless blocked by
            // macOS Local Network Privacy.
            match check_smb_tcp_status(&resolved_ip, Duration::from_secs(5)).await {
                SmbTcpStatus::Reachable | SmbTcpStatus::BlockedByHostPrivacy => Ok(()),
                SmbTcpStatus::Unreachable(msg) => {
                    if needs_create {
                        let _ = tokio::time::timeout(
                            Duration::from_secs(6),
                            crate::runtime::command_for_bin(rt.binary())
                                .args(["volume", "rm", &vol_name])
                                .stdin(Stdio::null())
                                .stdout(Stdio::null())
                                .stderr(Stdio::null())
                                .kill_on_drop(true)
                                .status(),
                        )
                        .await;
                    }
                    Err(msg)
                }
            }
        }
        Err(err) => {
            if needs_create {
                let _ = tokio::time::timeout(
                    Duration::from_secs(6),
                    crate::runtime::command_for_bin(rt.binary())
                        .args(["volume", "rm", &vol_name])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .kill_on_drop(true)
                        .status(),
                )
                .await;
            }
            Err(err)
        }
    }
}

/// Ensures a `GrantKind::NetworkShare` grant is mounted and readable inside the
/// container engine (Podman Linux VM via `mount.cifs`, or Docker via its native
/// `local` CIFS volume driver). Idempotent when already configured and reachable.
pub async fn ensure_network_share_mounted(
    rt: &ContainerRuntime,
    grant: &StorageGrant,
    creds: &NasCredentials,
) -> Result<(), String> {
    if rt.kind() == EngineKind::Docker {
        return ensure_docker_cifs_volume(rt, grant, creds).await;
    }
    if rt.kind() != EngineKind::Podman || !cfg!(target_os = "macos") {
        return Err(
            "Direct SMB NAS mounts in Pockets are supported on Docker and macOS Podman Pockets. \
             On Linux Podman, mount the NAS on the host and add it via `+ Add a folder`."
                .to_owned(),
        );
    }
    let raw_share = grant
        .share_url
        .as_deref()
        .ok_or_else(|| format!("NAS grant {:?} is missing its SMB share URL.", grant.name))?;
    let parsed = parse_smb_share_url(raw_share)?;
    let mount_dir = validate_vm_mount_path(&grant.host_path)?;

    let host_for_dns = parsed.host.clone();
    let resolved_ip = tokio::task::spawn_blocking(move || resolve_nas_host_ip(&host_for_dns))
        .await
        .ok()
        .flatten();
    let cred_payload = build_cifs_credentials_payload(creds);
    let base_opts =
        build_cifs_mount_options(grant.access, resolved_ip.as_deref(), cred_payload.is_some());
    let expected_mode = match grant.access {
        FolderAccess::ReadOnly => "ro",
        FolderAccess::ReadWrite => "rw",
    };

    // Run a short, self-cleaning script inside the Podman VM. Credentials travel
    // strictly via stdin into a 0600 mktemp file removed by `trap` on exit.
    let script = r#"
set -eu
MNT="$1"
UNC="$2"
OPTS="$3"
HAS_CREDS="$4"
EXPECTED_MODE="$5"

sudo -n mkdir -p "$MNT"
if findmnt -M "$MNT" >/dev/null 2>&1; then
  CUR_SRC="$(findmnt -n -o SOURCE -M "$MNT" 2>/dev/null || true)"
  CUR_OPTS="$(findmnt -n -o OPTIONS -M "$MNT" 2>/dev/null || true)"
  if [ "$CUR_SRC" = "$UNC" ] && printf ',%s,' "$CUR_OPTS" | grep -q ",${EXPECTED_MODE}," && ls "$MNT" >/dev/null 2>&1; then
    exit 0
  fi
  sudo -n umount -l "$MNT" >/dev/null 2>&1 || true
fi

if [ "$HAS_CREDS" = "1" ]; then
  CRED="$(mktemp /tmp/pockets-cifs.XXXXXX)"
  trap 'rm -f "$CRED"' EXIT INT TERM
  chmod 600 "$CRED"
  cat > "$CRED"
  sudo -n mount -t cifs "$UNC" "$MNT" -o "${OPTS},credentials=${CRED}"
else
  sudo -n mount -t cifs "$UNC" "$MNT" -o "$OPTS"
fi

ls "$MNT" >/dev/null
"#;

    let has_creds = if cred_payload.is_some() { "1" } else { "0" };
    let remote_cmd = build_podman_ssh_script_command(
        script,
        "pockets-nas-mount",
        &[mount_dir, &parsed.unc, &base_opts, has_creds, expected_mode],
    );

    let mut child = Command::new(rt.binary())
        .args(["machine", "ssh", "--", &remote_cmd])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("Could not invoke Podman VM to mount NAS share: {e}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        if let Some(payload) = cred_payload {
            let _ = stdin.write_all(payload.as_bytes()).await;
        }
        let _ = stdin.shutdown().await;
    }

    let out = tokio::time::timeout(NAS_MOUNT_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| {
            format!(
                "Timed out connecting to NAS share {} after {} seconds. Check the NAS IP/hostname and network.",
                parsed.unc,
                NAS_MOUNT_TIMEOUT.as_secs()
            )
        })?
        .map_err(|e| format!("Could not wait for Podman VM NAS mount: {e}"))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        let detail = if stderr.is_empty() {
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        } else {
            stderr
        };
        return Err(format!(
            "Could not mount NAS share {} inside Podman VM: {}",
            parsed.unc,
            if detail.is_empty() {
                "check the share path, username, and password".to_owned()
            } else {
                detail
            }
        ));
    }

    Ok(())
}

/// Checks whether a `GrantKind::NetworkShare` mount is currently active and
/// reachable (non-mutating health check).
pub async fn check_network_share_mounted(rt: &ContainerRuntime, grant: &StorageGrant) -> bool {
    if rt.kind() == EngineKind::Docker {
        let Some(vol_name) = docker_nas_volume_name_from_mount_path(&grant.host_path) else {
            return false;
        };
        let exists = tokio::time::timeout(
            Duration::from_secs(5),
            crate::runtime::command_for_bin(rt.binary())
                .args(["volume", "inspect", &vol_name])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .status(),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .is_some_and(|s| s.success());
        if !exists {
            return false;
        }
        let Some(raw_share) = grant.share_url.as_deref() else {
            return true;
        };
        let Ok(parsed) = parse_smb_share_url(raw_share) else {
            return false;
        };
        let host = parsed.host.clone();
        let resolved_ip = tokio::task::spawn_blocking(move || resolve_nas_host_ip(&host))
            .await
            .ok()
            .flatten();
        let Some(ip) = resolved_ip else {
            return false;
        };
        return match check_smb_tcp_status(&ip, Duration::from_secs(2)).await {
            SmbTcpStatus::Reachable => true,
            SmbTcpStatus::BlockedByHostPrivacy => {
                // On macOS 15+, brew services LaunchAgents cannot open LAN
                // sockets directly; verify the CIFS volume through Docker itself.
                probe_docker_cifs_volume(rt, &vol_name, &parsed.unc, Duration::from_secs(8), None)
                    .await
                    .is_ok()
            }
            SmbTcpStatus::Unreachable(_) => false,
        };
    }
    if rt.kind() != EngineKind::Podman || !cfg!(target_os = "macos") {
        return false;
    }
    let Ok(mount_dir) = validate_vm_mount_path(&grant.host_path) else {
        return false;
    };
    let script = r#"findmnt -M "$1" >/dev/null 2>&1 && ls "$1" >/dev/null 2>&1"#;
    let remote_cmd = build_podman_ssh_script_command(script, "pockets-nas-check", &[mount_dir]);
    let Ok(mut child) = Command::new(rt.binary())
        .args(["machine", "ssh", "--", &remote_cmd])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    else {
        return false;
    };
    tokio::time::timeout(Duration::from_secs(6), child.wait())
        .await
        .ok()
        .and_then(Result::ok)
        .is_some_and(|s| s.success())
}

/// Best-effort unmount/removal of a `GrantKind::NetworkShare` mount definition
/// (never touches the remote NAS files!).
pub async fn unmount_network_share(rt: &ContainerRuntime, mount_path: &Path) {
    if rt.kind() == EngineKind::Docker {
        if let Some(vol_name) = docker_nas_volume_name_from_mount_path(mount_path) {
            let _ = tokio::time::timeout(
                Duration::from_secs(6),
                crate::runtime::command_for_bin(rt.binary())
                    .args(["volume", "rm", &vol_name])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .kill_on_drop(true)
                    .status(),
            )
            .await;
        }
        return;
    }
    if rt.kind() != EngineKind::Podman || !cfg!(target_os = "macos") {
        return;
    }
    let Ok(mount_dir) = validate_vm_mount_path(mount_path) else {
        return;
    };
    let script = r#"sudo -n umount -l "$1" >/dev/null 2>&1 || true; sudo -n rmdir "$1" >/dev/null 2>&1 || true"#;
    let remote_cmd = build_podman_ssh_script_command(script, "pockets-nas-umount", &[mount_dir]);
    if let Ok(mut child) = Command::new(rt.binary())
        .args(["machine", "ssh", "--", &remote_cmd])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    {
        let _ = tokio::time::timeout(Duration::from_secs(6), child.wait()).await;
    }
}

/// Best-effort unmount of all Pockets CIFS/SMB mounts under `/run/pockets-nas/`
/// inside the Podman VM before stopping or restarting the VM (prevents Linux
/// systemd shutdown from stalling for 60–90s on active CIFS mounts).
pub async fn unmount_all_network_shares(podman_bin: &Path) {
    if !cfg!(target_os = "macos") {
        return;
    }
    let script = r#"
set -u
findmnt -rn -o TARGET 2>/dev/null | while IFS= read -r target; do
  case "$target" in
    /run/pockets-nas/*) sudo -n umount -l "$target" >/dev/null 2>&1 || true ;;
  esac
done
"#;
    let remote_cmd = build_podman_ssh_script_command(script, "pockets-nas-umount-all", &[]);
    if let Ok(mut child) = Command::new(podman_bin)
        .args(["machine", "ssh", "--", &remote_cmd])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    {
        let _ = tokio::time::timeout(Duration::from_secs(8), child.wait()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_smb_share_urls_and_rejects_unsafe_input() {
        let p1 = parse_smb_share_url("smb://nas.local/Plex_/Movies/").unwrap();
        assert_eq!(p1.host, "nas.local");
        assert_eq!(p1.share, "Plex_");
        assert_eq!(p1.subpath.as_deref(), Some("Movies"));
        assert_eq!(p1.unc, "//nas.local/Plex_/Movies");
        assert_eq!(p1.leaf_name, "Movies");

        let p2 = parse_smb_share_url(r"\\192.168.1.50\Media\TV Shows").unwrap();
        assert_eq!(p2.unc, "//192.168.1.50/Media/TV Shows");
        assert_eq!(p2.leaf_name, "TV Shows");

        let p3 = parse_smb_share_url("//10.0.0.5/Plex_").unwrap();
        assert_eq!(p3.unc, "//10.0.0.5/Plex_");
        assert_eq!(p3.leaf_name, "Plex_");

        // Rejects embedded creds, traversal, missing share, commas, shell chars.
        assert!(parse_smb_share_url("smb://user:pass@nas.local/Media").is_err());
        assert!(parse_smb_share_url("smb://nas.local/Media/../Secrets").is_err());
        assert!(parse_smb_share_url("smb://nas.local").is_err());
        assert!(parse_smb_share_url("smb://nas.local/Media,rw").is_err());
        assert!(parse_smb_share_url("smb://nas.local/Media;rm -rf /").is_err());
        assert!(parse_smb_share_url("/Volumes/Plex_/Movies").is_err());
    }

    #[test]
    fn credential_store_round_trips_and_forgets_project() {
        let tmp = tempfile::tempdir().unwrap();
        let store = NasCredentialStore::new(tmp.path().to_path_buf());
        let pid = "a".repeat(32);

        store
            .set(
                &pid,
                Environment::Installed,
                "movies",
                NasCredentials {
                    username: Some("ryan".into()),
                    password: Some("s3cret!".into()),
                },
            )
            .unwrap();

        let loaded = store.get(&pid, Environment::Installed, "movies").unwrap();
        assert_eq!(loaded.username.as_deref(), Some("ryan"));
        assert_eq!(loaded.password.as_deref(), Some("s3cret!"));

        store
            .remove(&pid, Environment::Installed, "movies")
            .unwrap();
        let after = store.get(&pid, Environment::Installed, "movies").unwrap();
        assert!(after.username.is_none());
        assert!(after.password.is_none());
    }

    #[test]
    fn cifs_mount_options_enforce_ro_and_selinux_context() {
        let ro_guest = build_cifs_mount_options(FolderAccess::ReadOnly, Some("192.168.1.5"), false);
        assert!(ro_guest.contains("ro,file_mode=0444,dir_mode=0555"));
        assert!(ro_guest.contains("guest"));
        assert!(ro_guest.contains("ip=192.168.1.5"));
        assert!(ro_guest.contains("context=system_u:object_r:container_file_t:s0"));

        let rw_auth = build_cifs_mount_options(FolderAccess::ReadWrite, None, true);
        assert!(rw_auth.contains("rw,file_mode=0666,dir_mode=0777"));
        assert!(!rw_auth.contains("guest"));
    }

    #[test]
    fn docker_nas_volume_names_round_trip_vm_mount_path() {
        let pid = "a".repeat(32);
        let path = vm_mount_path(&pid, "Media_Library");
        let expected = format!("pockets-nas-{pid}-media_library");
        assert_eq!(docker_nas_volume_name(&pid, "Media_Library"), expected);
        assert_eq!(
            docker_nas_volume_name_from_mount_path(&path).as_deref(),
            Some(expected.as_str())
        );
        assert!(docker_nas_volume_name_from_mount_path(Path::new("/Volumes/Media")).is_none());
    }

    #[test]
    fn docker_cifs_mount_options_omit_selinux_and_reject_commas() {
        let ro_guest = build_docker_cifs_mount_options(
            FolderAccess::ReadOnly,
            "192.168.1.50",
            &NasCredentials::default(),
        )
        .unwrap();
        assert!(ro_guest.contains("addr=192.168.1.50"));
        assert!(ro_guest.contains("ro,file_mode=0444,dir_mode=0555"));
        assert!(ro_guest.contains("guest"));
        assert!(!ro_guest.contains("context="));

        let rw_auth = build_docker_cifs_mount_options(
            FolderAccess::ReadWrite,
            "192.168.1.50",
            &NasCredentials {
                username: Some("alice".into()),
                password: Some("s3cret!".into()),
            },
        )
        .unwrap();
        assert!(rw_auth.contains("rw,file_mode=0666,dir_mode=0777"));
        assert!(rw_auth.contains("username=alice,password=s3cret!"));
        assert!(!rw_auth.contains("guest"));

        let bad_pass = build_docker_cifs_mount_options(
            FolderAccess::ReadOnly,
            "192.168.1.50",
            &NasCredentials {
                username: Some("alice".into()),
                password: Some("bad,pass".into()),
            },
        );
        assert!(bad_pass.is_err());
    }

    #[test]
    fn redacts_cifs_passwords_in_docker_error_output() {
        let raw = "failed to mount local volume: mount //nas/media, data: addr=10.0.0.5,username=alice,password=TopSecret123!,soft: permission denied";
        let redacted = redact_cifs_password(raw);
        assert!(!redacted.contains("TopSecret123!"));
        assert!(redacted.contains("username=alice,password=***,soft"));
    }

    #[test]
    fn classifies_docker_cifs_probe_results_and_macos_local_network_errnos() {
        assert!(docker_cifs_probe_succeeded(
            false,
            "docker: Error response from daemon: failed to create task for container: exec: \"/pockets-cifs-probe-nonexistent\": stat /pockets-cifs-probe-nonexistent: no such file or directory"
        ));
        assert!(!docker_cifs_probe_succeeded(
            false,
            "docker: Error response from daemon: failed to mount local volume: mount //192.168.50.34/Plex_, data: addr=192.168.50.34: permission denied"
        ));
        assert!(!docker_cifs_probe_succeeded(
            false,
            "docker: Cannot connect to the Docker daemon"
        ));

        assert!(is_macos_local_network_privacy_errno(Some(65)));
        assert!(is_macos_local_network_privacy_errno(Some(1)));
        assert!(!is_macos_local_network_privacy_errno(Some(61)));
    }
}
