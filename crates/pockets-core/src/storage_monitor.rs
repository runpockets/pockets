//! Non-blocking host mountpoint inspection, anti-library-wipe pre-flight
//! sentinel, database-on-NAS/SMB/exFAT advisories, and runtime disconnection
//! monitoring with sleep/wake debounce.
//!
//! Mount table queries read strictly from the kernel's in-memory mount table
//! (`/proc/mounts` on Linux; `/sbin/mount` -> `getfsstat(..., MNT_NOWAIT)` on
//! macOS) so monitoring never wakes sleeping external drives and never hangs on
//! unresponsive SMB/NFS mounts.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::engine::{ContainerRuntime, MountVisibilityReport};
use crate::manifest::{FolderAccess, WorkloadKind};
use crate::storage_grants::{
    is_removable_mount_root, unix_device_id, StorageGrant, StorageGrantStore,
};

/// One entry from the OS kernel's active mount table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveMount {
    pub mount_point: PathBuf,
    pub fs_type: String,
}

/// Pre-flight or live health result for one [`StorageGrant`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GrantHealthReport {
    pub name: String,
    pub service: String,
    pub mount_target: String,
    pub host_path: PathBuf,
    pub state: GrantHealthState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fs_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum GrantHealthState {
    Ready,
    Disconnected,
    PermissionDenied,
    VmNotShared,
}

/// Reads the OS kernel's active mount table without performing blocking disk
/// or network I/O against mounted filesystems.
pub fn read_active_mounts() -> Vec<ActiveMount> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/mounts")
            .map(|text| parse_proc_mounts(&text))
            .unwrap_or_default()
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("/sbin/mount")
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| parse_macos_mount_output(&String::from_utf8_lossy(&out.stdout)))
            .unwrap_or_default()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Vec::new()
    }
}

/// Parses Linux `/proc/mounts` lines (`<dev> <mountpoint> <fstype> <opts> ...`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn parse_proc_mounts(text: &str) -> Vec<ActiveMount> {
    let mut out = Vec::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(_dev) = parts.next() else {
            continue;
        };
        let Some(raw_mp) = parts.next() else {
            continue;
        };
        let Some(fs_type) = parts.next() else {
            continue;
        };
        // Unescape octal `\040` spaces used by the Linux kernel in /proc/mounts.
        let mp = raw_mp.replace("\\040", " ").replace("\\011", "\t");
        out.push(ActiveMount {
            mount_point: PathBuf::from(mp),
            fs_type: fs_type.to_ascii_lowercase(),
        });
    }
    out
}

/// Parses macOS `/sbin/mount` output:
/// `<dev> on <mountpoint> (<fstype>, <opt1>, ...)`
#[cfg(any(target_os = "macos", test))]
pub(crate) fn parse_macos_mount_output(text: &str) -> Vec<ActiveMount> {
    let mut out = Vec::new();
    for line in text.lines() {
        let Some((_, rest)) = line.split_once(" on ") else {
            continue;
        };
        let Some((mp_str, paren)) = rest.rsplit_once(" (") else {
            continue;
        };
        let fs_type = paren
            .trim_end_matches(')')
            .split(',')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !mp_str.is_empty() && !fs_type.is_empty() {
            out.push(ActiveMount {
                mount_point: PathBuf::from(mp_str),
                fs_type,
            });
        }
    }
    out
}

/// Finds the deepest (longest-prefix) active mount containing `path`.
pub fn longest_mount_for<'a>(path: &Path, mounts: &'a [ActiveMount]) -> Option<&'a ActiveMount> {
    mounts
        .iter()
        .filter(|m| path == m.mount_point || path.starts_with(&m.mount_point))
        .max_by_key(|m| m.mount_point.as_os_str().len())
}

/// Returns the detected filesystem type for `path` (e.g. `apfs`, `ext4`, `smbfs`, `exfat`).
pub fn detect_filesystem_type(path: &Path) -> Option<String> {
    let mounts = read_active_mounts();
    longest_mount_for(path, &mounts).map(|m| m.fs_type.clone())
}

/// Returns an advisory warning if a `database` workload is placed on a network
/// or non-POSIX filesystem where SQLite/PostgreSQL file locking or permissions
/// are unreliable (`smbfs`, `cifs`, `nfs`, `exfat`, `msdos`, `vfat`, `ntfs`, `fuse`).
pub fn database_filesystem_warning(
    workload: Option<WorkloadKind>,
    fs_type: Option<&str>,
    host_path: &Path,
) -> Option<String> {
    if workload != Some(WorkloadKind::Database) {
        return None;
    }
    let fs = fs_type?.to_ascii_lowercase();
    let risky = matches!(
        fs.as_str(),
        "smbfs"
            | "cifs"
            | "nfs"
            | "nfs4"
            | "exfat"
            | "msdos"
            | "vfat"
            | "fat32"
            | "ntfs"
            | "webdav"
    ) || fs.starts_with("fuse");
    if risky {
        Some(format!(
            "Database storage at {} is on a `{fs}` filesystem. Running PostgreSQL or SQLite on \
             network shares or exFAT/FAT drives can cause file-locking or corruption issues; \
             managed local storage on APFS/ext4 is strongly recommended for databases.",
            host_path.display()
        ))
    } else {
        None
    }
}

/// Pre-flight host-side verification of a single [`StorageGrant`] (anti-library-wipe sentinel).
pub fn verify_grant_on_host(grant: &StorageGrant, mounts: &[ActiveMount]) -> GrantHealthReport {
    if grant.kind == crate::storage_grants::GrantKind::NetworkShare {
        return GrantHealthReport {
            name: grant.name.clone(),
            service: grant.service.clone(),
            mount_target: grant.mount_target.clone(),
            host_path: grant.host_path.clone(),
            state: GrantHealthState::Disconnected,
            fs_type: Some("cifs".to_owned()),
            message: Some(format!(
                "NAS share {} is waiting for the Podman VM to mount it.",
                grant
                    .share_url
                    .as_deref()
                    .unwrap_or(&grant.host_path.display().to_string())
            )),
            warnings: Vec::new(),
        };
    }

    let mut warnings = Vec::new();
    let active_mount = longest_mount_for(&grant.host_path, mounts);
    let fs_type = active_mount
        .map(|m| m.fs_type.clone())
        .or_else(|| grant.fs_type.clone());

    if let Some(warn) =
        database_filesystem_warning(grant.workload, fs_type.as_deref(), &grant.host_path)
    {
        warnings.push(warn);
    }

    // 1. If the grant lives under `/Volumes/<name>`, `/mnt/<name>`, or `/media/<name>`,
    // verify the volume is ACTUALLY mounted in the kernel mount table (not an empty stub dir on `/`)!
    if grant.is_removable_mount || is_removable_mount_root(&grant.host_path) {
        let mounted_distinct = active_mount.is_some_and(|m| {
            m.mount_point != Path::new("/")
                && m.mount_point != Path::new("/Volumes")
                && m.mount_point != Path::new("/mnt")
                && m.mount_point != Path::new("/media")
        });
        if !mounted_distinct {
            return GrantHealthReport {
                name: grant.name.clone(),
                service: grant.service.clone(),
                mount_target: grant.mount_target.clone(),
                host_path: grant.host_path.clone(),
                state: GrantHealthState::Disconnected,
                fs_type,
                message: Some(format!(
                    "Storage disconnected — {} is not currently mounted. Reconnect the drive or \
                     network share, or relocate this folder in Storage settings before starting.",
                    grant.host_path.display()
                )),
                warnings,
            };
        }
    }

    // 2. Check directory existence and read permission (catching macOS TCC EPERM/EACCES cleanly).
    match std::fs::metadata(&grant.host_path) {
        Ok(meta) if meta.is_dir() => {
            if let Err(err) = std::fs::read_dir(&grant.host_path) {
                if err.kind() == std::io::ErrorKind::PermissionDenied {
                    return GrantHealthReport {
                        name: grant.name.clone(),
                        service: grant.service.clone(),
                        mount_target: grant.mount_target.clone(),
                        host_path: grant.host_path.clone(),
                        state: GrantHealthState::PermissionDenied,
                        fs_type,
                        message: Some(mac_tcc_permission_message(&grant.host_path)),
                        warnings,
                    };
                }
            }
            // Also verify non-root device ID for removable mounts if we can inspect the parent root.
            if grant.is_removable_mount {
                let root_dev = unix_device_id(Path::new("/"));
                let path_dev = unix_device_id(&grant.host_path);
                if root_dev.is_some() && path_dev == root_dev {
                    return GrantHealthReport {
                        name: grant.name.clone(),
                        service: grant.service.clone(),
                        mount_target: grant.mount_target.clone(),
                        host_path: grant.host_path.clone(),
                        state: GrantHealthState::Disconnected,
                        fs_type,
                        message: Some(format!(
                            "Storage disconnected — {} appears to be an empty stub on the root \
                             disk rather than the mounted drive. Reconnect the drive before starting.",
                            grant.host_path.display()
                        )),
                        warnings,
                    };
                }
            }
            GrantHealthReport {
                name: grant.name.clone(),
                service: grant.service.clone(),
                mount_target: grant.mount_target.clone(),
                host_path: grant.host_path.clone(),
                state: GrantHealthState::Ready,
                fs_type,
                message: None,
                warnings,
            }
        }
        Ok(_) => GrantHealthReport {
            name: grant.name.clone(),
            service: grant.service.clone(),
            mount_target: grant.mount_target.clone(),
            host_path: grant.host_path.clone(),
            state: GrantHealthState::Disconnected,
            fs_type,
            message: Some(format!(
                "Storage path {} is no longer a directory.",
                grant.host_path.display()
            )),
            warnings,
        },
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => GrantHealthReport {
            name: grant.name.clone(),
            service: grant.service.clone(),
            mount_target: grant.mount_target.clone(),
            host_path: grant.host_path.clone(),
            state: GrantHealthState::PermissionDenied,
            fs_type,
            message: Some(mac_tcc_permission_message(&grant.host_path)),
            warnings,
        },
        Err(_) => GrantHealthReport {
            name: grant.name.clone(),
            service: grant.service.clone(),
            mount_target: grant.mount_target.clone(),
            host_path: grant.host_path.clone(),
            state: GrantHealthState::Disconnected,
            fs_type,
            message: Some(format!(
                "Storage disconnected — {} could not be found. Reconnect the drive or relocate \
                 this folder before starting.",
                grant.host_path.display()
            )),
            warnings,
        },
    }
}

fn mac_tcc_permission_message(path: &Path) -> String {
    if cfg!(target_os = "macos") {
        format!(
            "macOS denied Pockets access to {}. Open System Settings -> Privacy & Security -> \
             Files & Folders (or Full Disk Access) and allow Pockets, then try again.",
            path.display()
        )
    } else {
        format!(
            "Permission denied reading {}. Check directory ownership and permissions, then try again.",
            path.display()
        )
    }
}

/// Full pre-flight verification: checks host mountpoint health AND probes
/// visibility inside the container runtime VM!
pub async fn verify_grant_full(
    rt: &ContainerRuntime,
    grant: &StorageGrant,
    mounts: &[ActiveMount],
) -> GrantHealthReport {
    if grant.kind == crate::storage_grants::GrantKind::NetworkShare {
        let label = grant
            .share_url
            .as_deref()
            .map(str::to_owned)
            .unwrap_or_else(|| grant.host_path.display().to_string());
        if crate::nas_mount::check_network_share_mounted(rt, grant).await {
            return GrantHealthReport {
                name: grant.name.clone(),
                service: grant.service.clone(),
                mount_target: grant.mount_target.clone(),
                host_path: grant.host_path.clone(),
                state: GrantHealthState::Ready,
                fs_type: Some("cifs".to_owned()),
                message: None,
                warnings: Vec::new(),
            };
        }
        let runtime_label = match rt.kind() {
            crate::engine::EngineKind::Docker => "Docker",
            crate::engine::EngineKind::Podman => "the Podman VM",
        };
        return GrantHealthReport {
            name: grant.name.clone(),
            service: grant.service.clone(),
            mount_target: grant.mount_target.clone(),
            host_path: grant.host_path.clone(),
            state: GrantHealthState::Disconnected,
            fs_type: Some("cifs".to_owned()),
            message: Some(format!(
                "NAS share {label} is not currently connected in {runtime_label}. Pockets will reconnect it automatically when you start this Pocket."
            )),
            warnings: Vec::new(),
        };
    }

    let mut report = verify_grant_on_host(grant, mounts);
    if report.state != GrantHealthState::Ready {
        return report;
    }

    let check_rw = grant.access == FolderAccess::ReadWrite;
    let vm_probe: MountVisibilityReport = rt
        .probe_host_mount_visibility(&grant.host_path, check_rw)
        .await;
    if !vm_probe.visible {
        report.state = GrantHealthState::VmNotShared;
        let is_network_fs = report
            .fs_type
            .as_deref()
            .is_some_and(|fs| matches!(fs, "smbfs" | "cifs" | "nfs" | "nfs4" | "webdav"));
        if cfg!(target_os = "macos")
            && rt.kind() == crate::engine::EngineKind::Podman
            && is_network_fs
            && grant.host_path.starts_with("/Volumes/")
        {
            report.message = Some(format!(
                "Podman's macOS VM (virtiofs) cannot traverse macOS network shares (`{}`) mounted \
                 under `/Volumes` (such as {}). Local USB/SSD drives under `/Volumes` work once \
                 external drives are enabled, while NAS shares under `/Volumes` require Docker \
                 Desktop / OrbStack with `/Volumes` shared.",
                report.fs_type.as_deref().unwrap_or("network"),
                grant.host_path.display()
            ));
        } else {
            report.message = Some(vm_probe.message.unwrap_or_else(|| {
                format!(
                    "{} cannot see {} inside its Linux container VM. Add this path to your container \
                     engine's file-sharing settings and try again.",
                    rt.kind().display_name(),
                    grant.host_path.display()
                )
            }));
        }
    } else if check_rw && vm_probe.writable == Some(false) {
        report.state = GrantHealthState::PermissionDenied;
        report.message = Some(vm_probe.message.unwrap_or_else(|| {
            format!(
                "{} can read {} but cannot write to it inside the container VM.",
                rt.kind().display_name(),
                grant.host_path.display()
            )
        }));
    }
    report
}

// ---------------------------------------------------------------------------
// Non-Blocking Runtime Disconnection Monitor (with sleep/wake debounce)
// ---------------------------------------------------------------------------

/// Tracks consecutive missing-mount observations across polling ticks so brief
/// macOS sleep/wake transitions never trigger false stops, while genuine drive
/// ejects or folder removals safely stop affected Pockets.
#[derive(Debug)]
pub struct StorageDisconnectMonitor {
    debounce_min_span: Duration,
    /// `(project_id, grant_name)` -> timestamp of first observed disconnection.
    first_seen_missing: HashMap<(String, String), Instant>,
}

impl Default for StorageDisconnectMonitor {
    fn default() -> Self {
        Self::new(Duration::from_secs(3))
    }
}

impl StorageDisconnectMonitor {
    pub fn new(debounce_min_span: Duration) -> Self {
        Self {
            debounce_min_span,
            first_seen_missing: HashMap::new(),
        }
    }

    /// Evaluates all installed storage grants against the current kernel mount
    /// table without waking sleeping drives. Returns `(project_id, reason)` for
    /// every project that has been continuously disconnected past the debounce
    /// window.
    pub fn poll_disconnected(&mut self, grant_store: &StorageGrantStore) -> Vec<(String, String)> {
        let Ok(all) = grant_store.load_all() else {
            self.first_seen_missing.clear();
            return Vec::new();
        };
        let has_local_installed = all.iter().any(|(_, env, grants)| {
            *env == crate::runtime_settings::Environment::Installed
                && grants
                    .iter()
                    .any(|g| g.kind != crate::storage_grants::GrantKind::NetworkShare)
        });
        if !has_local_installed {
            self.first_seen_missing.clear();
            return Vec::new();
        }
        let mounts = read_active_mounts();
        self.poll_disconnected_with_mounts(grant_store, &mounts, Instant::now())
    }

    pub(crate) fn poll_disconnected_with_mounts(
        &mut self,
        grant_store: &StorageGrantStore,
        mounts: &[ActiveMount],
        now: Instant,
    ) -> Vec<(String, String)> {
        let Ok(all) = grant_store.load_all() else {
            return Vec::new();
        };
        let mut confirmed = Vec::new();
        let mut still_missing_keys = Vec::new();

        for (project_id, env, grants) in all {
            if env != crate::runtime_settings::Environment::Installed {
                continue;
            }
            for grant in grants {
                let key = (project_id.clone(), grant.name.clone());
                let disconnected = is_grant_disconnected_nonblocking(&grant, mounts);
                if disconnected {
                    still_missing_keys.push(key.clone());
                    let first = *self.first_seen_missing.entry(key).or_insert(now);
                    if now.duration_since(first) >= self.debounce_min_span {
                        confirmed.push((
                            project_id.clone(),
                            format!(
                                "Storage {:?} ({}) disconnected while running.",
                                grant.name,
                                grant.host_path.display()
                            ),
                        ));
                    }
                } else {
                    self.first_seen_missing.remove(&key);
                }
            }
        }

        self.first_seen_missing
            .retain(|k, _| still_missing_keys.contains(k));
        confirmed
    }
}

/// Non-blocking disconnection check:
/// - For removable/network mounts (`/Volumes/...`, `/mnt/...`, `/media/...`):
///   checks ONLY the kernel mount table (`mounts`), avoiding any `stat()` call
///   that could hang on dead SMB or wake a sleeping USB drive!
/// - For local internal-disk folders: checks `host_path.is_dir()`.
fn is_grant_disconnected_nonblocking(grant: &StorageGrant, mounts: &[ActiveMount]) -> bool {
    // NetworkShare grants live inside the container VM (`/run/pockets-nas/...`) or
    // as Docker CIFS volumes, never in the host kernel's `/sbin/mount` table.
    if grant.kind == crate::storage_grants::GrantKind::NetworkShare {
        return false;
    }
    if grant.is_removable_mount || is_removable_mount_root(&grant.host_path) {
        let active = longest_mount_for(&grant.host_path, mounts);
        let mounted_distinct = active.is_some_and(|m| {
            m.mount_point != Path::new("/")
                && m.mount_point != Path::new("/Volumes")
                && m.mount_point != Path::new("/mnt")
                && m.mount_point != Path::new("/media")
        });
        !mounted_distinct
    } else {
        !grant.host_path.is_dir()
    }
}

/// Polls for disconnected storage and safely stops any affected running Pocket
/// so it cannot write into an unmounted stub or wipe its media library index.
pub async fn handle_disconnected_storage(
    ctx: &crate::AppContext,
    monitor: &mut StorageDisconnectMonitor,
) -> Vec<(String, String)> {
    let grant_store = StorageGrantStore::new(ctx.data_dir().to_path_buf());
    let disconnected = monitor.poll_disconnected(&grant_store);
    let mut seen_projects = std::collections::HashSet::new();
    let mut stopped = Vec::new();
    for (project_id, reason) in disconnected {
        if !seen_projects.insert(project_id.clone()) {
            continue;
        }
        if let Ok(status) = crate::project_lifecycle::project_status(ctx, project_id.clone()).await
        {
            if status.status.state != crate::pocket::PocketState::Stopped {
                eprintln!(
                    "pockets: safely stopping Pocket {project_id} due to disconnected storage: {reason}"
                );
                if crate::project_lifecycle::stop_project(ctx, project_id.clone())
                    .await
                    .is_ok()
                {
                    stopped.push((project_id, reason));
                }
            }
        }
    }
    stopped
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage_grants::GrantKind;

    #[test]
    fn parses_macos_and_linux_mount_tables_and_matches_longest_prefix() {
        let mac = "\
/dev/disk3s1s1 on / (apfs, sealed, local, read-only, journaled)
//user@nas/photos on /Volumes/Photos (smbfs, nodev, nosuid, mounted by alice)
/dev/disk5s1 on /Volumes/Fast SSD (exfat, local, nodev, nosuid, noowners)
";
        let mac_mounts = parse_macos_mount_output(mac);
        assert_eq!(mac_mounts.len(), 3);
        let nas = longest_mount_for(Path::new("/Volumes/Photos/2026"), &mac_mounts).unwrap();
        assert_eq!(nas.fs_type, "smbfs");
        assert_eq!(nas.mount_point, PathBuf::from("/Volumes/Photos"));

        let ssd = longest_mount_for(Path::new("/Volumes/Fast SSD/Media"), &mac_mounts).unwrap();
        assert_eq!(ssd.fs_type, "exfat");

        let linux = "\
/dev/nvme0n1p2 / ext4 rw,relatime 0 0
//nas/media /mnt/My\\040NAS cifs rw,relatime 0 0
";
        let linux_mounts = parse_proc_mounts(linux);
        let cifs = longest_mount_for(Path::new("/mnt/My NAS/Movies"), &linux_mounts).unwrap();
        assert_eq!(cifs.fs_type, "cifs");
    }

    #[test]
    fn warns_for_database_workload_on_smb_or_exfat_only() {
        assert!(database_filesystem_warning(
            Some(WorkloadKind::Database),
            Some("smbfs"),
            Path::new("/Volumes/NAS/pgdata")
        )
        .is_some());
        assert!(database_filesystem_warning(
            Some(WorkloadKind::Database),
            Some("exfat"),
            Path::new("/Volumes/USB/pgdata")
        )
        .is_some());
        assert!(database_filesystem_warning(
            Some(WorkloadKind::Database),
            Some("apfs"),
            Path::new("/Users/alice/pgdata")
        )
        .is_none());
        assert!(database_filesystem_warning(
            Some(WorkloadKind::Media),
            Some("smbfs"),
            Path::new("/Volumes/NAS/movies")
        )
        .is_none());
    }

    #[test]
    fn detects_disconnected_removable_stub_and_debounces_before_stopping() {
        let tmp = tempfile::Builder::new()
            .prefix("pockets-mon-test-")
            .tempdir_in("/tmp")
            .unwrap();
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let store = StorageGrantStore::new(data_dir);
        let proj_id = "c".repeat(32);

        let grant = StorageGrant {
            kind: GrantKind::ExternalFolder,
            name: "media".into(),
            service: "jellyfin".into(),
            mount_target: "/media".into(),
            host_path: PathBuf::from("/Volumes/ExternalMedia/Movies"),
            access: FolderAccess::ReadOnly,
            workload: Some(WorkloadKind::Media),
            mount_dev: Some(99),
            fs_type: Some("apfs".into()),
            is_removable_mount: true,
            share_url: None,
            share_username: None,
            granted_at_seconds: 1_700_000_000,
        };
        store
            .save(
                &proj_id,
                crate::runtime_settings::Environment::Installed,
                std::slice::from_ref(&grant),
            )
            .unwrap();

        let root_only = vec![ActiveMount {
            mount_point: PathBuf::from("/"),
            fs_type: "apfs".into(),
        }];
        let mounted = vec![
            ActiveMount {
                mount_point: PathBuf::from("/"),
                fs_type: "apfs".into(),
            },
            ActiveMount {
                mount_point: PathBuf::from("/Volumes/ExternalMedia"),
                fs_type: "apfs".into(),
            },
        ];

        // Pre-flight check rejects unmounted stub!
        let health = verify_grant_on_host(&grant, &root_only);
        assert_eq!(health.state, GrantHealthState::Disconnected);

        // Runtime monitor debounces brief drop before confirming disconnect!
        let mut mon = StorageDisconnectMonitor::new(Duration::from_secs(3));
        let t0 = Instant::now();
        assert!(mon
            .poll_disconnected_with_mounts(&store, &mounted, t0)
            .is_empty());
        // First missing tick at t0+1s: debounced (not confirmed yet).
        assert!(mon
            .poll_disconnected_with_mounts(&store, &root_only, t0 + Duration::from_secs(1))
            .is_empty());
        // Still missing at t0+5s (>= 3s span): confirmed!
        let confirmed =
            mon.poll_disconnected_with_mounts(&store, &root_only, t0 + Duration::from_secs(5));
        assert_eq!(confirmed.len(), 1);
        assert_eq!(confirmed[0].0, proj_id);
    }
}
