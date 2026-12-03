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

/// Ensures a `GrantKind::NetworkShare` grant is mounted and readable inside the
/// Podman Linux VM. Idempotent: if already mounted and readable, returns immediately.
pub async fn ensure_network_share_mounted(
    rt: &ContainerRuntime,
    grant: &StorageGrant,
    creds: &NasCredentials,
) -> Result<(), String> {
    if rt.kind() != EngineKind::Podman || !cfg!(target_os = "macos") {
        return Err(
            "Direct SMB NAS mounts in Pockets are currently supported on macOS Podman Pockets. \
             On Docker Desktop or Linux, mount the NAS on the host and add it via `+ Add folder…`."
                .to_owned(),
        );
    }
    let raw_share = grant
        .share_url
        .as_deref()
        .ok_or_else(|| format!("NAS grant {:?} is missing its SMB share URL.", grant.name))?;
    let parsed = parse_smb_share_url(raw_share)?;
    let mount_dir = grant
        .host_path
        .to_str()
        .ok_or("NAS mount path is not valid UTF-8.")?;
    if !mount_dir.starts_with(VM_NAS_MOUNT_ROOT) {
        return Err(format!("Unexpected NAS mount path {mount_dir:?}."));
    }

    let host_for_dns = parsed.host.clone();
    let resolved_ip = tokio::task::spawn_blocking(move || resolve_nas_host_ip(&host_for_dns))
        .await
        .ok()
        .flatten();
    let cred_payload = build_cifs_credentials_payload(creds);
    let base_opts =
        build_cifs_mount_options(grant.access, resolved_ip.as_deref(), cred_payload.is_some());

    // Run a short, self-cleaning script inside the Podman VM. Credentials travel
    // strictly via stdin into a 0600 mktemp file removed by `trap` on exit.
    let script = r#"
set -eu
MNT="$1"
UNC="$2"
OPTS="$3"
HAS_CREDS="$4"

sudo -n mkdir -p "$MNT"
if findmnt -M "$MNT" >/dev/null 2>&1; then
  if ls "$MNT" >/dev/null 2>&1; then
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
        &[mount_dir, &parsed.unc, &base_opts, has_creds],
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
/// readable inside the Podman VM (non-mutating health check).
pub async fn check_network_share_mounted(rt: &ContainerRuntime, grant: &StorageGrant) -> bool {
    if rt.kind() != EngineKind::Podman || !cfg!(target_os = "macos") {
        return false;
    }
    let Some(mount_dir) = grant.host_path.to_str() else {
        return false;
    };
    if !mount_dir.starts_with(VM_NAS_MOUNT_ROOT) {
        return false;
    }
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

/// Best-effort unmount of a `GrantKind::NetworkShare` mountpoint inside the
/// Podman VM (never touches the remote NAS files!).
pub async fn unmount_network_share(rt: &ContainerRuntime, mount_path: &Path) {
    if rt.kind() != EngineKind::Podman || !cfg!(target_os = "macos") {
        return;
    }
    let Some(mount_dir) = mount_path.to_str() else {
        return;
    };
    if !mount_dir.starts_with(VM_NAS_MOUNT_ROOT) {
        return;
    }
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
}
