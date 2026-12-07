//! Local storage grant store, bidirectional host-path security validation,
//! nested mount conflict checks, preview/production isolation, and update
//! permission-escalation detection.
//!
//! Grants live strictly in `<data_dir>/storage-grants/<id>__<env>.json` with
//! `0700`/`0600` permissions — never in `pocket.yaml`, source snapshots, or
//! Pockets Hub catalogs.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::app_plan::{AppPlan, ServiceMount};
use crate::manifest::{FolderAccess, VolumeType, WorkloadKind};
use crate::projects::validate_project_id;
use crate::runtime_settings::Environment;

/// Kind of host storage grant recorded for a Pocket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GrantKind {
    /// Tier B: User-selected persistent directory backing a named volume (e.g. external SSD/NAS).
    UserSelectedVolume,
    /// Tier C: Existing host folder granted read-only or read-write access.
    ExternalFolder,
    /// Direct SMB/CIFS network share mounted inside the container runtime VM.
    NetworkShare,
}

/// One user-approved host directory grant scoped to `(project, environment, service, mount_target)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageGrant {
    pub kind: GrantKind,
    /// Logical volume name (Tier B), external folder name (Tier C), or NAS grant name.
    pub name: String,
    /// Service name(s) scoped to receive this mount.
    pub service: String,
    /// Container mount target path (e.g. `/media` or `/usr/src/app/upload`).
    pub mount_target: String,
    /// Canonical absolute host directory path (or VM mount path for `NetworkShare`).
    pub host_path: PathBuf,
    /// Approved access mode (`read-only` or `read-write`).
    pub access: FolderAccess,
    /// Optional workload hint (`database`, `media`, etc.) for filesystem advisories.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload: Option<WorkloadKind>,
    /// Unix device ID (`st_dev`) observed when the grant was approved, used to
    /// detect disconnected removable/network volumes without false stub mounts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount_dev: Option<u64>,
    /// Filesystem type recorded when approved (e.g. `apfs`, `ext4`, `smbfs`, `cifs`, `exfat`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fs_type: Option<String>,
    /// Whether the path resides under a removable/network mount root (`/Volumes`, `/mnt`, `/media`).
    #[serde(default)]
    pub is_removable_mount: bool,
    /// Normalized SMB/CIFS share URL (e.g. `//nas.local/Plex_/Movies`) for `NetworkShare` grants.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share_url: Option<String>,
    /// Optional SMB username for `NetworkShare` grants (passwords are NEVER stored here).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share_username: Option<String>,
    /// Unix timestamp (seconds) when the user approved this grant.
    pub granted_at_seconds: i64,
}

/// Persisted per-project, per-environment storage grant collection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrantFile {
    pub project_id: String,
    pub environment: String,
    #[serde(default)]
    pub grants: Vec<StorageGrant>,
}

/// Permission escalation report returned when a Pocket update adds new external
/// folder requests or escalates existing access (`read-only` -> `read-write`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionEscalation {
    pub added_folders: Vec<String>,
    pub escalated_to_read_write: Vec<String>,
    pub added_services_or_targets: Vec<String>,
}

impl PermissionEscalation {
    pub fn requires_approval(&self) -> bool {
        !self.added_folders.is_empty()
            || !self.escalated_to_read_write.is_empty()
            || !self.added_services_or_targets.is_empty()
    }
}

/// File-backed local storage grant store rooted at `<data_dir>/storage-grants/`.
#[derive(Debug, Clone)]
pub struct StorageGrantStore {
    data_dir: PathBuf,
}

impl StorageGrantStore {
    pub fn new(data_dir: PathBuf) -> Self {
        Self { data_dir }
    }

    fn grants_dir(&self) -> PathBuf {
        self.data_dir.join("storage-grants")
    }

    fn file_path(&self, project_id: &str, env: Environment) -> Result<PathBuf, String> {
        validate_project_id(project_id)?;
        let env_str = match env {
            Environment::Preview => "preview",
            Environment::Installed => "installed",
        };
        Ok(self
            .grants_dir()
            .join(format!("{project_id}__{env_str}.json")))
    }

    /// Loads all grants for `(project_id, env)`, returning an empty list if none exist.
    pub fn load(&self, project_id: &str, env: Environment) -> Result<Vec<StorageGrant>, String> {
        let path = self.file_path(project_id, env)?;
        match std::fs::read(&path) {
            Ok(bytes) => {
                let parsed: GrantFile = serde_json::from_slice(&bytes)
                    .map_err(|e| format!("Invalid storage grant record {}: {e}", path.display()))?;
                Ok(parsed.grants)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(err) => Err(format!(
                "Could not read storage grants {}: {err}",
                path.display()
            )),
        }
    }

    /// Lists all persisted grants across all projects and environments.
    pub fn load_all(&self) -> Result<Vec<(String, Environment, Vec<StorageGrant>)>, String> {
        let dir = self.grants_dir();
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let Some((proj_id, env_str)) = stem.split_once("__") else {
                continue;
            };
            let env = match env_str {
                "preview" => Environment::Preview,
                "installed" => Environment::Installed,
                _ => continue,
            };
            if validate_project_id(proj_id).is_err() {
                continue;
            }
            if let Ok(grants) = self.load(proj_id, env) {
                out.push((proj_id.to_owned(), env, grants));
            }
        }
        Ok(out)
    }

    /// Saves `grants` atomically with `0700` dir / `0600` file permissions.
    pub fn save(
        &self,
        project_id: &str,
        env: Environment,
        grants: &[StorageGrant],
    ) -> Result<(), String> {
        let path = self.file_path(project_id, env)?;
        let dir = self.grants_dir();
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("Could not create storage-grants directory: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }

        let payload = GrantFile {
            project_id: project_id.to_owned(),
            environment: match env {
                Environment::Preview => "preview".to_owned(),
                Environment::Installed => "installed".to_owned(),
            },
            grants: grants.to_vec(),
        };
        let json = serde_json::to_vec_pretty(&payload)
            .map_err(|e| format!("Could not serialize storage grants: {e}"))?;

        let tmp_name = format!(
            ".{}.{}.tmp",
            path.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("grants.json"),
            uuid::Uuid::new_v4().simple()
        );
        let tmp_path = path.with_file_name(tmp_name);
        {
            use std::io::Write;
            #[cfg(unix)]
            use std::os::unix::fs::OpenOptionsExt;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            opts.mode(0o600);
            let mut file = opts
                .open(&tmp_path)
                .map_err(|e| format!("Could not write storage grants: {e}"))?;
            file.write_all(&json)
                .map_err(|e| format!("Could not write storage grants: {e}"))?;
            file.sync_all()
                .map_err(|e| format!("Could not flush storage grants: {e}"))?;
        }
        if let Err(e) = std::fs::rename(&tmp_path, &path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(format!("Could not commit storage grants: {e}"));
        }
        Ok(())
    }

    /// Validates and persists one storage grant for `(project_id, env)`.
    /// Enforces bidirectional path security, nested mount rules, and
    /// preview/production writable storage isolation.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_grant(
        &self,
        project_id: &str,
        env: Environment,
        kind: GrantKind,
        name: &str,
        service: &str,
        mount_target: &str,
        raw_host_path: &Path,
        access: FolderAccess,
        workload: Option<WorkloadKind>,
    ) -> Result<StorageGrant, String> {
        validate_container_mount_target(mount_target)?;
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let canonical = validate_host_storage_path(raw_host_path, &self.data_dir, home.as_deref())?;

        // Prevent preview environments from ever sharing writable production storage
        // regardless of grant creation order!
        if env == Environment::Preview && access == FolderAccess::ReadWrite {
            self.enforce_preview_production_isolation(&canonical)?;
        } else if env == Environment::Installed {
            self.enforce_installed_not_overlapping_preview_rw(&canonical)?;
        }

        let mount_dev = unix_device_id(&canonical);
        let fs_type = crate::storage_monitor::detect_filesystem_type(&canonical);
        let is_removable = is_removable_mount_root(&canonical);

        let grant = StorageGrant {
            kind,
            name: name.to_owned(),
            service: service.to_owned(),
            mount_target: mount_target.to_owned(),
            host_path: canonical,
            access,
            workload,
            mount_dev,
            fs_type,
            is_removable_mount: is_removable,
            share_url: None,
            share_username: None,
            granted_at_seconds: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64,
        };

        let mut current = self.load(project_id, env)?;
        current.retain(|g| {
            !(g.kind == kind
                && g.name == name
                && g.service == service
                && g.mount_target == mount_target)
        });
        current.push(grant.clone());

        validate_grant_set_no_nested_conflicts(&current)?;
        self.save(project_id, env, &current)?;
        Ok(grant)
    }

    /// Validates and persists one direct SMB/CIFS NAS share grant.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_network_share_grant(
        &self,
        project_id: &str,
        env: Environment,
        name: &str,
        service: &str,
        mount_target: &str,
        vm_mount_path: PathBuf,
        share_url: String,
        share_username: Option<String>,
        access: FolderAccess,
    ) -> Result<StorageGrant, String> {
        validate_container_mount_target(mount_target)?;
        if env == Environment::Preview && access == FolderAccess::ReadWrite {
            self.enforce_preview_production_share_isolation(&share_url)?;
        } else if env == Environment::Installed {
            self.enforce_installed_not_overlapping_preview_rw_share(&share_url)?;
        }
        let grant = StorageGrant {
            kind: GrantKind::NetworkShare,
            name: name.to_owned(),
            service: service.to_owned(),
            mount_target: mount_target.to_owned(),
            host_path: vm_mount_path,
            access,
            workload: None,
            mount_dev: None,
            fs_type: Some("cifs".to_owned()),
            is_removable_mount: true,
            share_url: Some(share_url),
            share_username,
            granted_at_seconds: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64,
        };

        let mut current = self.load(project_id, env)?;
        current.retain(|g| {
            !(g.kind == GrantKind::NetworkShare
                && g.name == name
                && g.service == service
                && g.mount_target == mount_target)
        });
        current.push(grant.clone());

        validate_grant_set_no_nested_conflicts(&current)?;
        self.save(project_id, env, &current)?;
        Ok(grant)
    }

    /// Revokes a single grant by `(kind, name, service, mount_target)`, returning
    /// the removed grant if one existed. Never deletes or touches the host directory.
    pub fn revoke_grant_returning(
        &self,
        project_id: &str,
        env: Environment,
        kind: GrantKind,
        name: &str,
        service: &str,
        mount_target: &str,
    ) -> Result<Option<StorageGrant>, String> {
        let mut current = self.load(project_id, env)?;
        let Some(idx) = current.iter().position(|g| {
            g.kind == kind
                && g.name == name
                && g.service == service
                && g.mount_target == mount_target
        }) else {
            return Ok(None);
        };
        let removed = current.remove(idx);
        self.save(project_id, env, &current)?;
        Ok(Some(removed))
    }

    /// Revokes a single grant by `(kind, name, service, mount_target)`. Never
    /// deletes or touches the host directory itself.
    pub fn revoke_grant(
        &self,
        project_id: &str,
        env: Environment,
        kind: GrantKind,
        name: &str,
        service: &str,
        mount_target: &str,
    ) -> Result<bool, String> {
        Ok(self
            .revoke_grant_returning(project_id, env, kind, name, service, mount_target)?
            .is_some())
    }

    /// Removes grant metadata files for a deleted project. NEVER deletes user host folders!
    pub fn forget_project(&self, project_id: &str) -> Result<(), String> {
        for env in [Environment::Preview, Environment::Installed] {
            let path = self.file_path(project_id, env)?;
            if path.exists() {
                let _ = std::fs::remove_file(&path);
            }
        }
        crate::nas_mount::NasCredentialStore::new(self.data_dir.clone())
            .forget_project(project_id)?;
        Ok(())
    }

    /// Rejects granting a Preview environment writable access to any path that
    /// equals, contains, or is inside any Installed production grant.
    fn enforce_preview_production_isolation(&self, preview_path: &Path) -> Result<(), String> {
        for (other_id, other_env, grants) in self.load_all()? {
            if other_env != Environment::Installed {
                continue;
            }
            for g in grants {
                if g.kind == GrantKind::NetworkShare {
                    continue;
                }
                if paths_overlap(preview_path, &g.host_path) {
                    return Err(format!(
                        "Preview environments cannot be granted writable access to {} because it \
                         overlaps with installed production storage ({} on Pocket {other_id}). \
                         Use read-only access or a separate preview folder.",
                        preview_path.display(),
                        g.host_path.display()
                    ));
                }
            }
        }
        Ok(())
    }

    /// Symmetrically prevents adding an Installed production grant that overlaps an
    /// already-granted writable Preview folder.
    fn enforce_installed_not_overlapping_preview_rw(
        &self,
        installed_path: &Path,
    ) -> Result<(), String> {
        for (other_id, other_env, grants) in self.load_all()? {
            if other_env != Environment::Preview {
                continue;
            }
            for g in grants {
                if g.kind == GrantKind::NetworkShare || g.access != FolderAccess::ReadWrite {
                    continue;
                }
                if paths_overlap(installed_path, &g.host_path) {
                    return Err(format!(
                        "Cannot grant production access to {} because Preview on Pocket {other_id} \
                         already has writable access to {}. Revoke or change the Preview grant to read-only first.",
                        installed_path.display(),
                        g.host_path.display()
                    ));
                }
            }
        }
        Ok(())
    }

    fn enforce_preview_production_share_isolation(&self, share_url: &str) -> Result<(), String> {
        let share_path = Path::new(share_url);
        for (other_id, other_env, grants) in self.load_all()? {
            if other_env != Environment::Installed {
                continue;
            }
            for g in grants {
                if let Some(other_url) = g.share_url.as_deref() {
                    if paths_overlap(share_path, Path::new(other_url)) {
                        return Err(format!(
                            "Preview environments cannot be granted writable access to NAS share {share_url} \
                             because it overlaps with production NAS share {other_url} on Pocket {other_id}."
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    fn enforce_installed_not_overlapping_preview_rw_share(
        &self,
        share_url: &str,
    ) -> Result<(), String> {
        let share_path = Path::new(share_url);
        for (other_id, other_env, grants) in self.load_all()? {
            if other_env != Environment::Preview {
                continue;
            }
            for g in grants {
                if g.access != FolderAccess::ReadWrite {
                    continue;
                }
                if let Some(other_url) = g.share_url.as_deref() {
                    if paths_overlap(share_path, Path::new(other_url)) {
                        return Err(format!(
                            "Cannot grant production access to NAS share {share_url} because Preview on \
                             Pocket {other_id} already has writable access to {other_url}."
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Bidirectional Host Path & Symlink Security Validator
// ---------------------------------------------------------------------------

/// Validates a user-chosen host storage directory with strict **bidirectional**
/// protection against protected system roots, sensitive user credential dirs,
/// Pockets' own `<data_dir>`, symlinks into blocked roots, and engine sockets.
pub fn validate_host_storage_path(
    raw_path: &Path,
    data_dir: &Path,
    home_dir: Option<&Path>,
) -> Result<PathBuf, String> {
    let raw_str = raw_path
        .to_str()
        .ok_or("Selected host path is not valid UTF-8.")?;
    if raw_str.is_empty()
        || raw_str.bytes().any(|b| b < 0x20 || b == 0x7f)
        || raw_str.contains(',')
        || raw_str.contains('"')
    {
        return Err(
            "Selected host path must not be empty or contain commas, quotes, or control characters."
                .to_owned(),
        );
    }
    if !raw_path.is_absolute() {
        return Err(format!(
            "Host storage path must be an absolute path, got {raw_str:?}."
        ));
    }
    for comp in raw_path.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(format!(
                "Host storage path must not contain '..' traversal segments: {raw_str:?}."
            ));
        }
    }

    let lower = raw_str.to_ascii_lowercase();
    if lower.contains("docker.sock") || lower.contains("podman.sock") {
        return Err(
            "Mounting container engine sockets into Pockets is strictly forbidden.".to_owned(),
        );
    }

    // Resolve symlinks to obtain canonical real host path.
    let canonical = std::fs::canonicalize(raw_path).map_err(|err| {
        format!(
            "Selected folder {} does not exist or cannot be accessed: {err}",
            raw_path.display()
        )
    })?;
    let meta = std::fs::metadata(&canonical).map_err(|err| {
        format!(
            "Selected folder {} could not be inspected: {err}",
            canonical.display()
        )
    })?;
    if !meta.is_dir() {
        return Err(format!(
            "Selected path {} is not a directory.",
            canonical.display()
        ));
    }

    let canon_str = canonical
        .to_str()
        .ok_or("Selected canonical host path is not valid UTF-8.")?;
    if canon_str.bytes().any(|b| b < 0x20 || b == 0x7f)
        || canon_str.contains(',')
        || canon_str.contains('"')
    {
        return Err(
            "Selected host path resolves to a path containing commas, quotes, or control characters."
                .to_owned(),
        );
    }

    // Also check canonicalized path for socket names.
    let canon_lower = canon_str.to_ascii_lowercase();
    if canon_lower.contains("docker.sock") || canon_lower.contains("podman.sock") {
        return Err(
            "Mounting container engine sockets into Pockets is strictly forbidden.".to_owned(),
        );
    }

    // Reject root `/` unconditionally.
    if canonical == Path::new("/") {
        return Err("Granting access to the filesystem root `/` is strictly forbidden.".to_owned());
    }

    // Build bidirectional protected paths list:
    // Reject if `canonical` is INSIDE a protected path OR is an ANCESTOR of a protected path!
    let mut protected: Vec<PathBuf> = vec![
        PathBuf::from("/System"),
        PathBuf::from("/Library"),
        PathBuf::from("/Applications"),
        PathBuf::from("/etc"),
        PathBuf::from("/private/etc"),
        PathBuf::from("/var"),
        PathBuf::from("/private/var"),
        PathBuf::from("/run"),
        PathBuf::from("/boot"),
        PathBuf::from("/usr"),
        PathBuf::from("/bin"),
        PathBuf::from("/sbin"),
        PathBuf::from("/proc"),
        PathBuf::from("/sys"),
        PathBuf::from("/dev"),
        PathBuf::from("/root"),
    ];
    let canon_data_dir = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
    protected.push(canon_data_dir);

    if let Some(home) = home_dir {
        let canon_home = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
        // Cannot grant `$HOME` itself (or an ancestor like `/Users`) because that exposes `.ssh`, `.aws`, `Library`, etc.
        if canonical == canon_home || canon_home.starts_with(&canonical) {
            return Err(format!(
                "Granting access to {} is not allowed because it encompasses your entire home \
                 directory and sensitive credentials. Choose a specific subfolder instead.",
                canonical.display()
            ));
        }
        for sensitive in [
            "Library",
            ".ssh",
            ".gnupg",
            ".aws",
            ".kube",
            ".docker",
            ".colima",
            ".lima",
            ".rd",
            ".config/gh",
            ".config/containers",
            ".local/share/containers",
            ".orbstack",
        ] {
            protected.push(canon_home.join(sensitive));
        }
    }

    // Note: on macOS `/tmp` -> `/private/tmp` and `TempDir` -> `/private/var/folders/...`.
    // Wait: `/var/folders` / `/private/var/folders` is macOS's per-user temp root (used by
    // isolated tests), whereas `/var/run`, `/var/db`, `/var/root`, `/private/var/db`, etc.
    // are system paths! Check `/private/var` carefully so macOS `/private/var/folders`
    // is NOT accidentally blocked ONLY if explicitly in tests? No — in production users never
    // store data in `/var/folders`, so keep `/var` and `/private/var` blocked in production,
    // and let tests use directories under a custom temp root or explicit allowlist if needed.
    // Wait: let's check if macOS `/private/tmp` is safe: `/private/tmp` is NOT under `/private/var`!
    // So tests using `tempfile::tempdir_in("/tmp")` (or `std::env::temp_dir()` on Linux `/tmp`)
    // work cleanly while `/var` and `/private/var` stay 100% blocked!

    for blocked in &protected {
        let canon_blocked = std::fs::canonicalize(blocked).unwrap_or_else(|_| blocked.clone());
        if canonical == canon_blocked || canonical.starts_with(&canon_blocked) {
            return Err(format!(
                "Access to {} is blocked because it lies within protected path {}.",
                canonical.display(),
                canon_blocked.display()
            ));
        }
        if canon_blocked.starts_with(&canonical) {
            return Err(format!(
                "Access to {} is blocked because it is a parent directory containing protected path {}.",
                canonical.display(),
                canon_blocked.display()
            ));
        }
    }

    // Check mount roots themselves (cannot grant all of `/Volumes`, `/mnt`, or `/media`; must pick a specific drive or subfolder).
    for mount_root in ["/Volumes", "/mnt", "/media"] {
        if canonical == Path::new(mount_root) {
            return Err(format!(
                "Granting access to all of {mount_root} is not allowed. Choose a specific drive or subfolder."
            ));
        }
    }

    Ok(canonical)
}

/// Rejects nested or conflicting container mount targets or nested host paths
/// where read-only guarantees could be bypassed by an overlapping writable mount.
pub fn validate_grant_set_no_nested_conflicts(grants: &[StorageGrant]) -> Result<(), String> {
    for (i, a) in grants.iter().enumerate() {
        for b in &grants[i + 1..] {
            // Same service: container mount targets must never nest (`ro` inside `rw` or `rw` inside `ro` or duplicate).
            if a.service == b.service {
                let pa = Path::new(&a.mount_target);
                let pb = Path::new(&b.mount_target);
                if paths_overlap(pa, pb) {
                    return Err(format!(
                        "Conflicting nested container mounts on service {:?}: {:?} and {:?}. \
                         Nested mounts cannot guarantee strict read-only isolation.",
                        a.service, a.mount_target, b.mount_target
                    ));
                }
            }
            // Same or overlapping host path with conflicting access modes (RO vs RW) in the same Pocket!
            if a.access != b.access && paths_overlap(&a.host_path, &b.host_path) {
                return Err(format!(
                    "Conflicting read-only and read-write grants on overlapping host paths {} and {}.",
                    a.host_path.display(),
                    b.host_path.display()
                ));
            }
        }
    }
    Ok(())
}

/// Compares previous and candidate [`AppPlan`]s to detect any external folder
/// permission additions or `read-only` -> `read-write` escalations on update.
pub fn diff_storage_permissions(previous: &AppPlan, candidate: &AppPlan) -> PermissionEscalation {
    let mut esc = PermissionEscalation::default();

    for (name, cand_folder) in &candidate.external_folders {
        match previous.external_folders.get(name) {
            None => esc.added_folders.push(name.clone()),
            Some(prev_folder) => {
                if prev_folder.access == FolderAccess::ReadOnly
                    && cand_folder.access == FolderAccess::ReadWrite
                {
                    esc.escalated_to_read_write.push(name.clone());
                }
            }
        }
    }

    // Check per-service external folder mount bindings for newly added services, targets, or RO->RW escalation.
    let prev_mounts = collect_external_mount_bindings(previous);
    let cand_mounts = collect_external_mount_bindings(candidate);
    for ((svc, target, folder), cand_access) in cand_mounts {
        match prev_mounts.get(&(svc.clone(), target.clone(), folder.clone())) {
            None => {
                if !esc.added_folders.contains(&folder) {
                    esc.added_services_or_targets
                        .push(format!("{folder} -> {svc}:{target}"));
                }
            }
            Some(&prev_access) => {
                if prev_access == FolderAccess::ReadOnly
                    && cand_access == FolderAccess::ReadWrite
                    && !esc.escalated_to_read_write.contains(&folder)
                {
                    esc.escalated_to_read_write.push(folder);
                }
            }
        }
    }
    esc
}

fn collect_external_mount_bindings(
    plan: &AppPlan,
) -> BTreeMap<(String, String, String), FolderAccess> {
    let mut map = BTreeMap::new();
    for (svc_name, svc) in &plan.services {
        for mount in &svc.mounts {
            if let ServiceMount::ExternalFolder {
                folder_name,
                target,
                access,
            } = mount
            {
                map.insert(
                    (svc_name.clone(), target.clone(), folder_name.clone()),
                    *access,
                );
            }
        }
    }
    map
}

/// One Tier B (`user-selected` volume) or Tier C (`externalFolders`) storage
/// slot declared by a Pocket's compiled `AppPlan`, surfaced to the UI so the
/// owner can pick and approve a local host folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeclaredStorageSlot {
    pub kind: GrantKind,
    pub name: String,
    pub service: String,
    pub mount_target: String,
    pub access: FolderAccess,
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload: Option<WorkloadKind>,
}

/// Extracts all user-selectable volume and external-folder slots from an `AppPlan`.
pub fn declared_storage_slots(plan: &AppPlan) -> Vec<DeclaredStorageSlot> {
    let mut slots = Vec::new();
    for (svc_name, svc) in &plan.services {
        for mount in &svc.mounts {
            match mount {
                ServiceMount::Volume {
                    volume_name,
                    target,
                    read_only,
                } => {
                    if let Some(vol) = plan.volumes.get(volume_name) {
                        if vol.volume_type == VolumeType::UserSelected {
                            slots.push(DeclaredStorageSlot {
                                kind: GrantKind::UserSelectedVolume,
                                name: volume_name.clone(),
                                service: svc_name.clone(),
                                mount_target: target.clone(),
                                access: if *read_only {
                                    FolderAccess::ReadOnly
                                } else {
                                    FolderAccess::ReadWrite
                                },
                                required: true,
                                description: vol.description.clone(),
                                workload: Some(vol.workload),
                            });
                        }
                    }
                }
                ServiceMount::ExternalFolder {
                    folder_name,
                    target,
                    access,
                } => {
                    let meta = plan.external_folders.get(folder_name);
                    slots.push(DeclaredStorageSlot {
                        kind: GrantKind::ExternalFolder,
                        name: folder_name.clone(),
                        service: svc_name.clone(),
                        mount_target: target.clone(),
                        access: *access,
                        required: meta.is_some_and(|m| m.required),
                        description: meta.map(|m| m.description.clone()),
                        workload: None,
                    });
                }
                ServiceMount::ReadOnlyConfig { .. } => {}
            }
        }
    }
    slots
}

/// One user-added host folder or NAS share mount attached to a service in
/// addition to the slots declared in `pocket.yaml` / `compose.yaml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtraBindMount {
    pub name: String,
    pub host_path: PathBuf,
    pub target: String,
    pub access: FolderAccess,
    pub is_network_share: bool,
}

/// Resolved Tier B (`user-selected` volumes), declared Tier C (`externalFolders`),
/// and user-added extra host folder mounts ready for [`crate::orchestrator::start_plan`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedPlanGrants {
    pub user_volumes: BTreeMap<String, PathBuf>,
    pub external_folders: BTreeMap<String, PathBuf>,
    /// Scoped declared external folder grants keyed by `(service, mount_target, folder_name)`
    /// carrying the user-approved [`FolderAccess`] so manifests cannot escalate RO -> RW or
    /// bind a grant into an unapproved service/target.
    pub external_folder_slots: BTreeMap<(String, String, String), (PathBuf, FolderAccess)>,
    /// Per-service extra host folder mounts keyed by service name.
    pub extra_service_mounts: BTreeMap<String, Vec<ExtraBindMount>>,
}

/// Validates that a container mount target path is clean, absolute, non-root,
/// free of `..` traversal, and safe to serialize into a `--mount` CSV spec.
pub fn validate_container_mount_target(target: &str) -> Result<(), String> {
    if target.is_empty() || target.contains('\0') {
        return Err("Container mount target must not be empty or contain NUL bytes.".to_owned());
    }
    if target.contains(',') {
        return Err(format!(
            "Container mount target {target:?} must not contain commas."
        ));
    }
    let path = Path::new(target);
    if !path.is_absolute() {
        return Err(format!(
            "Container mount target must be an absolute path, got {target:?}."
        ));
    }
    if path == Path::new("/") {
        return Err(
            "Mounting a host folder directly at container root `/` is forbidden.".to_owned(),
        );
    }
    for comp in path.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(format!(
                "Container mount target must not contain '..' traversal segments: {target:?}."
            ));
        }
    }
    Ok(())
}

/// Returns true when `grant` matches a Tier B or Tier C slot explicitly declared
/// on `plan`. Grants that return false are treated as user-added extra folders.
pub fn matches_declared_slot(plan: &AppPlan, grant: &StorageGrant) -> bool {
    let Some(svc) = plan.services.get(&grant.service) else {
        return false;
    };
    svc.mounts.iter().any(|m| match (grant.kind, m) {
        (
            GrantKind::UserSelectedVolume,
            ServiceMount::Volume {
                volume_name,
                target,
                ..
            },
        ) => volume_name == &grant.name && target == &grant.mount_target,
        (
            GrantKind::ExternalFolder,
            ServiceMount::ExternalFolder {
                folder_name,
                target,
                ..
            },
        ) => folder_name == &grant.name && target == &grant.mount_target,
        _ => false,
    })
}

fn slugify_folder_name(host_path: &Path) -> String {
    let raw = host_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("folder");
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !slug.is_empty() && !last_dash {
            slug.push('-');
            last_dash = true;
        }
        if slug.len() >= 40 {
            break;
        }
    }
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        "folder".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Allocates a unique, non-nested `(name, mount_target)` pair for an extra
/// user-added host folder on `service` (for example `("movies", "/mnt/movies")`
/// or `("movies-2", "/mnt/movies-2")`).
pub fn allocate_extra_folder_slot(
    plan: &AppPlan,
    existing_grants: &[StorageGrant],
    service: &str,
    host_path: &Path,
) -> Result<(String, String), String> {
    let svc = plan
        .services
        .get(service)
        .ok_or_else(|| format!("Unknown service {service:?} in this Pocket."))?;

    let mut existing_targets: Vec<PathBuf> = svc
        .mounts
        .iter()
        .map(|m| match m {
            ServiceMount::Volume { target, .. }
            | ServiceMount::ExternalFolder { target, .. }
            | ServiceMount::ReadOnlyConfig { target, .. } => PathBuf::from(target),
        })
        .collect();
    for g in existing_grants {
        if g.service == service {
            existing_targets.push(PathBuf::from(&g.mount_target));
        }
    }

    let mut used_names: BTreeSet<String> = BTreeSet::new();
    for k in plan.external_folders.keys() {
        used_names.insert(k.clone());
    }
    for k in plan.volumes.keys() {
        used_names.insert(k.clone());
    }
    for g in existing_grants {
        used_names.insert(g.name.clone());
    }

    // Choose a sibling root prefix that is not itself inside any existing mount.
    let prefix = ["/mnt", "/extra", "/pockets-folders"]
        .into_iter()
        .find(|root| {
            let root_path = Path::new(root);
            existing_targets
                .iter()
                .all(|t| t != root_path && !root_path.starts_with(t))
        })
        .ok_or_else(|| {
            format!(
                "Could not find an available container mount prefix for service {service:?} without nesting inside an existing mount."
            )
        })?;

    let base_slug = slugify_folder_name(host_path);
    for suffix in 1u32..=9999 {
        let candidate_name = if suffix == 1 {
            base_slug.clone()
        } else {
            format!("{base_slug}-{suffix}")
        };
        let candidate_target = format!("{prefix}/{candidate_name}");
        let candidate_path = Path::new(&candidate_target);
        if used_names.contains(&candidate_name) {
            continue;
        }
        if existing_targets
            .iter()
            .any(|t| paths_overlap(t, candidate_path))
        {
            continue;
        }
        return Ok((candidate_name, candidate_target));
    }

    Err(format!(
        "Could not allocate a unique container mount path for {}.",
        host_path.display()
    ))
}

/// Validates that `grants` have valid container mount targets and do not nest
/// inside any declared volume, external folder, config mount, or other grant
/// on the same service. Does NOT require all required slots to be granted yet.
pub fn validate_grants_against_plan_mounts(
    plan: &AppPlan,
    grants: &[StorageGrant],
) -> Result<(), String> {
    validate_grant_set_no_nested_conflicts(grants)?;

    let mut extra_targets_by_service: BTreeMap<&str, Vec<PathBuf>> = BTreeMap::new();
    for g in grants {
        validate_container_mount_target(&g.mount_target)?;
        if matches_declared_slot(plan, g) {
            continue;
        }
        if matches!(g.kind, GrantKind::ExternalFolder | GrantKind::NetworkShare)
            && plan.services.contains_key(&g.service)
        {
            extra_targets_by_service
                .entry(g.service.as_str())
                .or_default()
                .push(PathBuf::from(&g.mount_target));
        }
    }

    // Verify container-level nested mount conflicts across ALL mounts
    // (managed + user-selected + declared external + config + user-added extra folders).
    for (svc_name, svc) in &plan.services {
        let mut target_paths: BTreeSet<PathBuf> = BTreeSet::new();
        for mount in &svc.mounts {
            let target = match mount {
                ServiceMount::Volume { target, .. }
                | ServiceMount::ExternalFolder { target, .. }
                | ServiceMount::ReadOnlyConfig { target, .. } => PathBuf::from(target),
            };
            for existing in &target_paths {
                if paths_overlap(existing, &target) {
                    return Err(format!(
                        "Service {svc_name:?} has overlapping nested mount targets {} and {}; \
                         rejecting to preserve read-only mount guarantees.",
                        existing.display(),
                        target.display()
                    ));
                }
            }
            target_paths.insert(target);
        }
        if let Some(extras) = extra_targets_by_service.get(svc_name.as_str()) {
            for target in extras {
                for existing in &target_paths {
                    if paths_overlap(existing, target) {
                        return Err(format!(
                            "Service {svc_name:?} has overlapping nested mount targets {} and {}; \
                             rejecting to preserve read-only mount guarantees.",
                            existing.display(),
                            target.display()
                        ));
                    }
                }
                target_paths.insert(target.clone());
            }
        }
    }

    Ok(())
}

/// Checks whether a candidate `AppPlan` has all required Tier B (`user-selected`)
/// and Tier C (`externalFolders`) grants satisfied, and resolves them (along with
/// any user-added extra host folders) into lookup maps ready for
/// [`crate::orchestrator::start_plan`].
pub fn resolve_plan_grants(
    plan: &AppPlan,
    grants: &[StorageGrant],
) -> Result<ResolvedPlanGrants, String> {
    validate_grants_against_plan_mounts(plan, grants)?;

    let mut resolved = ResolvedPlanGrants::default();

    for g in grants {
        match g.kind {
            GrantKind::UserSelectedVolume => {
                resolved
                    .user_volumes
                    .insert(g.name.clone(), g.host_path.clone());
            }
            GrantKind::ExternalFolder => {
                if matches_declared_slot(plan, g) {
                    resolved
                        .external_folders
                        .insert(g.name.clone(), g.host_path.clone());
                    resolved.external_folder_slots.insert(
                        (g.service.clone(), g.mount_target.clone(), g.name.clone()),
                        (g.host_path.clone(), g.access),
                    );
                } else if plan.external_folders.contains_key(&g.name) && g.service.is_empty() {
                    // Legacy folder-name-only grant without service scoping.
                    resolved
                        .external_folders
                        .insert(g.name.clone(), g.host_path.clone());
                    for (svc_name, svc) in &plan.services {
                        for mount in &svc.mounts {
                            if let ServiceMount::ExternalFolder {
                                folder_name,
                                target,
                                ..
                            } = mount
                            {
                                if folder_name == &g.name {
                                    resolved.external_folder_slots.insert(
                                        (svc_name.clone(), target.clone(), g.name.clone()),
                                        (g.host_path.clone(), g.access),
                                    );
                                }
                            }
                        }
                    }
                } else if plan.services.contains_key(&g.service) {
                    resolved
                        .extra_service_mounts
                        .entry(g.service.clone())
                        .or_default()
                        .push(ExtraBindMount {
                            name: g.name.clone(),
                            host_path: g.host_path.clone(),
                            target: g.mount_target.clone(),
                            access: g.access,
                            is_network_share: false,
                        });
                }
            }
            GrantKind::NetworkShare => {
                if plan.services.contains_key(&g.service) {
                    resolved
                        .extra_service_mounts
                        .entry(g.service.clone())
                        .or_default()
                        .push(ExtraBindMount {
                            name: g.name.clone(),
                            host_path: g.host_path.clone(),
                            target: g.mount_target.clone(),
                            access: g.access,
                            is_network_share: true,
                        });
                }
            }
        }
    }

    // Verify all declared external folder mounts respect user-approved access
    // and that every required slot has an approved grant for its service/target.
    let mut missing = Vec::new();
    for (svc_name, svc) in &plan.services {
        for mount in &svc.mounts {
            if let ServiceMount::ExternalFolder {
                folder_name,
                target,
                access,
            } = mount
            {
                let key = (svc_name.clone(), target.clone(), folder_name.clone());
                if let Some((_, approved_access)) = resolved.external_folder_slots.get(&key) {
                    if *access == FolderAccess::ReadWrite
                        && *approved_access == FolderAccess::ReadOnly
                    {
                        return Err(format!(
                            "External folder {folder_name:?} on service {svc_name:?} ({target}) \
                             requests read-write access, but the approved grant is read-only. \
                             Re-approve read-write access before starting."
                        ));
                    }
                } else if let Some(folder) = plan.external_folders.get(folder_name) {
                    if folder.required {
                        missing.push(format!(
                            "external folder {folder_name:?} for service {svc_name:?} ({})",
                            folder.description
                        ));
                    }
                }
            }
        }
    }
    for (name, folder) in &plan.external_folders {
        if folder.required && !resolved.external_folders.contains_key(name) {
            let entry = format!("external folder {name:?} ({})", folder.description);
            if !missing.iter().any(|m| m.contains(&format!("{name:?}"))) {
                missing.push(entry);
            }
        }
    }
    // Verify all user-selected volumes have chosen host paths.
    for (name, vol) in &plan.volumes {
        if vol.volume_type == VolumeType::UserSelected && !resolved.user_volumes.contains_key(name)
        {
            missing.push(format!("storage location for volume {name:?}"));
        }
    }
    if !missing.is_empty() {
        return Err(format!(
            "This Pocket needs user-approved storage before starting: {}.",
            missing.join(", ")
        ));
    }

    Ok(resolved)
}

pub(crate) fn paths_overlap(a: &Path, b: &Path) -> bool {
    a == b || a.starts_with(b) || b.starts_with(a)
}

pub(crate) fn is_removable_mount_root(path: &Path) -> bool {
    path.starts_with("/Volumes/") || path.starts_with("/mnt/") || path.starts_with("/media/")
}

#[cfg(unix)]
pub(crate) fn unix_device_id(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| m.dev())
}

#[cfg(not(unix))]
pub(crate) fn unix_device_id(_path: &Path) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn safe_temp_root() -> tempfile::TempDir {
        // Use `/tmp` (resolves to `/private/tmp` on macOS, outside `/private/var`).
        tempfile::Builder::new()
            .prefix("pockets-grants-test-")
            .tempdir_in("/tmp")
            .expect("tempdir in /tmp")
    }

    #[test]
    fn bidirectional_path_validator_blocks_sensitive_and_ancestor_paths() {
        let tmp = safe_temp_root();
        let data_dir = tmp.path().join("pockets-data");
        let fake_home = tmp.path().join("home");
        let ssh = fake_home.join(".ssh");
        let media = fake_home.join("Media/Movies");
        let nested_in_data = data_dir.join("projects");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::create_dir_all(&media).unwrap();
        std::fs::create_dir_all(&nested_in_data).unwrap();

        // Allowed subfolder inside home
        let ok = validate_host_storage_path(&media, &data_dir, Some(&fake_home))
            .expect("Media/Movies must be allowed");
        assert!(ok.ends_with("Media/Movies"));

        // Blocked: root `/`
        assert!(validate_host_storage_path(Path::new("/"), &data_dir, Some(&fake_home)).is_err());
        // Blocked: `$HOME` itself (ancestor of `.ssh` & `Library`)
        assert!(validate_host_storage_path(&fake_home, &data_dir, Some(&fake_home)).is_err());
        // Blocked: parent of `$HOME` and `data_dir`
        assert!(validate_host_storage_path(tmp.path(), &data_dir, Some(&fake_home)).is_err());
        // Blocked: inside `~/.ssh`
        assert!(validate_host_storage_path(&ssh, &data_dir, Some(&fake_home)).is_err());
        // Blocked: Pockets `<data_dir>` and subdirectory inside it
        assert!(validate_host_storage_path(&data_dir, &data_dir, Some(&fake_home)).is_err());
        assert!(validate_host_storage_path(&nested_in_data, &data_dir, Some(&fake_home)).is_err());
        // Blocked: `/etc`
        assert!(
            validate_host_storage_path(Path::new("/etc"), &data_dir, Some(&fake_home)).is_err()
        );
        // Blocked: symlink pointing into `~/.ssh`
        let sneak_link = fake_home.join("harmless-looking");
        std::os::unix::fs::symlink(&ssh, &sneak_link).unwrap();
        assert!(
            validate_host_storage_path(&sneak_link, &data_dir, Some(&fake_home)).is_err(),
            "symlink to ~/.ssh must be blocked"
        );
        // Blocked: relative path & traversal
        assert!(
            validate_host_storage_path(Path::new("relative/dir"), &data_dir, Some(&fake_home))
                .is_err()
        );
        assert!(
            validate_host_storage_path(Path::new("/tmp/../etc"), &data_dir, Some(&fake_home))
                .is_err()
        );
    }

    #[test]
    fn rejects_preview_sharing_writable_production_storage() {
        let tmp = safe_temp_root();
        let data_dir = tmp.path().join("pockets-data");
        let prod_dir = tmp.path().join("user-photos");
        let sub_dir = prod_dir.join("2026");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&sub_dir).unwrap();

        let store = StorageGrantStore::new(data_dir);
        let proj_id = "a".repeat(32);

        // Grant installed production read-write to `user-photos`.
        store
            .upsert_grant(
                &proj_id,
                Environment::Installed,
                GrantKind::UserSelectedVolume,
                "upload",
                "app",
                "/uploads",
                &prod_dir,
                FolderAccess::ReadWrite,
                None,
            )
            .expect("installed grant succeeds");

        // Attempting writable preview on same path OR child path MUST fail!
        let err = store
            .upsert_grant(
                &proj_id,
                Environment::Preview,
                GrantKind::ExternalFolder,
                "upload",
                "app",
                "/uploads",
                &sub_dir,
                FolderAccess::ReadWrite,
                None,
            )
            .expect_err("preview rw overlap with prod must be rejected");
        assert!(
            err.contains("overlaps with installed production storage"),
            "got: {err}"
        );

        // Read-only preview on a separate or production folder is allowed.
        store
            .upsert_grant(
                &proj_id,
                Environment::Preview,
                GrantKind::ExternalFolder,
                "upload",
                "app",
                "/uploads",
                &sub_dir,
                FolderAccess::ReadOnly,
                None,
            )
            .expect("read-only preview grant is safe");
    }

    #[test]
    fn rejects_nested_ro_rw_container_and_host_mounts() {
        let tmp = safe_temp_root();
        let data_dir = tmp.path().join("pockets-data");
        let dir_a = tmp.path().join("library");
        let dir_b = dir_a.join("incoming");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();

        let store = StorageGrantStore::new(data_dir);
        let proj_id = "b".repeat(32);

        store
            .upsert_grant(
                &proj_id,
                Environment::Installed,
                GrantKind::ExternalFolder,
                "lib",
                "app",
                "/media",
                &dir_a,
                FolderAccess::ReadOnly,
                None,
            )
            .unwrap();

        // Nested RW container mount inside RO `/media` must fail!
        let err = store
            .upsert_grant(
                &proj_id,
                Environment::Installed,
                GrantKind::ExternalFolder,
                "incoming",
                "app",
                "/media/incoming",
                &dir_b,
                FolderAccess::ReadWrite,
                None,
            )
            .expect_err("nested mount must be rejected");
        assert!(err.contains("Conflicting nested"), "got: {err}");
    }

    #[test]
    fn detects_permission_escalation_on_manifest_update() {
        let prev_yaml = r#"
apiVersion: pockets.dev/v1alpha2
kind: Pocket
metadata:
  id: media-app
  name: Media
  version: "1.0.0"
  description: Media server
compatibility:
  architectures: [arm64, amd64]
entrypoint:
  service: app
  port: 8080
  healthcheck: /health
services:
  app:
    image: docker.io/library/alpine:3.20
    externalFolders:
      - source: media
        target: /media
externalFolders:
  media:
    description: Media library
    access: read-only
    required: true
"#;
        let escalated_yaml = prev_yaml.replace("access: read-only", "access: read-write");
        let prev =
            AppPlan::from_manifest(&crate::manifest::parse_manifest(prev_yaml).unwrap()).unwrap();
        let cand =
            AppPlan::from_manifest(&crate::manifest::parse_manifest(&escalated_yaml).unwrap())
                .unwrap();

        let diff = diff_storage_permissions(&prev, &cand);
        assert!(diff.requires_approval());
        assert_eq!(diff.escalated_to_read_write, vec!["media"]);
    }

    #[test]
    fn allocate_extra_folder_slot_deduplicates_basenames_and_avoids_nested_mounts() {
        let yaml = r#"
apiVersion: pockets.dev/v1alpha2
kind: Pocket
metadata:
  id: media-app
  name: Media
  version: "1.0.0"
  description: Media server
compatibility:
  architectures: [arm64, amd64]
entrypoint:
  service: jellyfin
  port: 8096
  healthcheck: /health
services:
  jellyfin:
    image: docker.io/library/alpine:3.20
    volumes:
      - source: config
        target: /config
    externalFolders:
      - source: media
        target: /media
volumes:
  config:
    type: managed
externalFolders:
  media:
    description: Primary media
    access: read-only
    required: false
"#;
        let plan = AppPlan::from_manifest(&crate::manifest::parse_manifest(yaml).unwrap()).unwrap();
        let mut grants = vec![StorageGrant {
            kind: GrantKind::ExternalFolder,
            name: "media".to_owned(),
            service: "jellyfin".to_owned(),
            mount_target: "/media".to_owned(),
            host_path: PathBuf::from("/Users/alice/Movies"),
            access: FolderAccess::ReadOnly,
            workload: None,
            mount_dev: None,
            fs_type: None,
            is_removable_mount: false,
            share_url: None,
            share_username: None,
            granted_at_seconds: 1,
        }];

        let (name1, target1) = allocate_extra_folder_slot(
            &plan,
            &grants,
            "jellyfin",
            Path::new("/Volumes/SSD/Movies"),
        )
        .unwrap();
        assert_eq!(name1, "movies");
        assert_eq!(target1, "/mnt/movies");

        grants.push(StorageGrant {
            kind: GrantKind::ExternalFolder,
            name: name1,
            service: "jellyfin".to_owned(),
            mount_target: target1,
            host_path: PathBuf::from("/Volumes/SSD/Movies"),
            access: FolderAccess::ReadOnly,
            workload: None,
            mount_dev: None,
            fs_type: None,
            is_removable_mount: true,
            share_url: None,
            share_username: None,
            granted_at_seconds: 2,
        });

        let (name2, target2) = allocate_extra_folder_slot(
            &plan,
            &grants,
            "jellyfin",
            Path::new("/Volumes/Archive/Movies"),
        )
        .unwrap();
        assert_eq!(name2, "movies-2");
        assert_eq!(target2, "/mnt/movies-2");

        let (name3, target3) = allocate_extra_folder_slot(
            &plan,
            &grants,
            "jellyfin",
            Path::new("/Users/alice/TV Shows"),
        )
        .unwrap();
        assert_eq!(name3, "tv-shows");
        assert_eq!(target3, "/mnt/tv-shows");

        // When a manifest already mounts `/mnt`, extra folders fall back to `/extra/<slug>`.
        let mnt_yaml = yaml.replace("target: /media", "target: /mnt");
        let mnt_plan =
            AppPlan::from_manifest(&crate::manifest::parse_manifest(&mnt_yaml).unwrap()).unwrap();
        let (fallback_name, fallback_target) = allocate_extra_folder_slot(
            &mnt_plan,
            &[],
            "jellyfin",
            Path::new("/Volumes/SSD/Movies"),
        )
        .unwrap();
        assert_eq!(fallback_name, "movies");
        assert_eq!(fallback_target, "/extra/movies");
    }

    #[test]
    fn resolve_plan_grants_includes_extra_folders_and_rejects_nested_targets() {
        let yaml = r#"
apiVersion: pockets.dev/v1alpha2
kind: Pocket
metadata:
  id: media-app
  name: Media
  version: "1.0.0"
  description: Media server
compatibility:
  architectures: [arm64, amd64]
entrypoint:
  service: jellyfin
  port: 8096
  healthcheck: /health
services:
  jellyfin:
    image: docker.io/library/alpine:3.20
    volumes:
      - source: config
        target: /config
    externalFolders:
      - source: media
        target: /media
volumes:
  config:
    type: managed
externalFolders:
  media:
    description: Primary media
    access: read-only
    required: true
"#;
        let plan = AppPlan::from_manifest(&crate::manifest::parse_manifest(yaml).unwrap()).unwrap();
        let declared_grant = StorageGrant {
            kind: GrantKind::ExternalFolder,
            name: "media".to_owned(),
            service: "jellyfin".to_owned(),
            mount_target: "/media".to_owned(),
            host_path: PathBuf::from("/Users/alice/Movies"),
            access: FolderAccess::ReadOnly,
            workload: None,
            mount_dev: None,
            fs_type: None,
            is_removable_mount: false,
            share_url: None,
            share_username: None,
            granted_at_seconds: 1,
        };
        let extra_grant = StorageGrant {
            kind: GrantKind::ExternalFolder,
            name: "ssd-movies".to_owned(),
            service: "jellyfin".to_owned(),
            mount_target: "/mnt/ssd-movies".to_owned(),
            host_path: PathBuf::from("/Volumes/SSD/Movies"),
            access: FolderAccess::ReadOnly,
            workload: None,
            mount_dev: None,
            fs_type: None,
            is_removable_mount: true,
            share_url: None,
            share_username: None,
            granted_at_seconds: 2,
        };

        let resolved =
            resolve_plan_grants(&plan, &[declared_grant.clone(), extra_grant]).expect("resolves");
        assert_eq!(
            resolved.external_folders.get("media"),
            Some(&PathBuf::from("/Users/alice/Movies"))
        );
        let extras = resolved
            .extra_service_mounts
            .get("jellyfin")
            .expect("extra mounts for jellyfin");
        assert_eq!(extras.len(), 1);
        assert_eq!(extras[0].target, "/mnt/ssd-movies");
        assert_eq!(extras[0].host_path, PathBuf::from("/Volumes/SSD/Movies"));
        assert_eq!(extras[0].access, FolderAccess::ReadOnly);

        // An extra grant attempting to nest under `/config` must be rejected.
        let nested_under_config = StorageGrant {
            kind: GrantKind::ExternalFolder,
            name: "bad".to_owned(),
            service: "jellyfin".to_owned(),
            mount_target: "/config/nested".to_owned(),
            host_path: PathBuf::from("/Volumes/SSD/Other"),
            access: FolderAccess::ReadOnly,
            workload: None,
            mount_dev: None,
            fs_type: None,
            is_removable_mount: true,
            share_url: None,
            share_username: None,
            granted_at_seconds: 3,
        };
        let err = resolve_plan_grants(&plan, &[declared_grant, nested_under_config])
            .expect_err("nested extra mount under /config must fail");
        assert!(
            err.contains("overlapping nested mount targets"),
            "got: {err}"
        );
    }
}
