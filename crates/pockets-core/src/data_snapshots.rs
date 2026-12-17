//! Automatic pre-update data volume snapshots with bounded retention.
//!
//! Before replacing an installed Pocket container on Update, Pockets exports a
//! `.tar` snapshot of its Podman data volume under `<data_dir>/backups/<id>/`
//! (owner-only `0700` dir / `0600` files, capped at 500 MiB, retaining the last
//! 3 snapshots). If a code update introduces an incompatible database schema
//! change, the user can restore data from a pre-update snapshot in one click.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::pocket::{self, Target};
use crate::projects::{validate_project_id, Project, Store};

/// Maximum volume export size for automatic pre-update snapshots (500 MiB).
/// Larger volumes are skipped with a warning; manual backups still support 4 GiB.
pub const MAX_AUTO_SNAPSHOT_BYTES: u64 = 500 * 1024 * 1024;

/// Number of automatic pre-update snapshots retained per Pocket.
pub const MAX_RETAINED_SNAPSHOTS: usize = 3;

const INDEX_FILE: &str = "snapshots.json";
const MAX_INDEX_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DataSnapshot {
    pub id: String,
    pub created_at_seconds: i64,
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_id: Option<String>,
    pub reason: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotIndex {
    version: u8,
    snapshots: Vec<DataSnapshot>,
}

fn validate_snapshot_id(id: &str) -> Result<(), String> {
    if id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        Ok(())
    } else {
        Err("Invalid data snapshot ID.".to_owned())
    }
}

fn backups_root(store: &Store) -> PathBuf {
    let base = store.root().parent().unwrap_or_else(|| store.root());
    base.join("backups")
}

fn project_backup_dir(store: &Store, project_id: &str) -> Result<PathBuf, String> {
    validate_project_id(project_id)?;
    Ok(backups_root(store).join(project_id))
}

fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    if let Ok(meta) = std::fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err("Data snapshot directory is not a regular directory.".to_owned());
        }
    } else {
        std::fs::create_dir_all(dir)
            .map_err(|err| format!("Could not create data snapshot directory: {err}"))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(|err| {
            format!("Could not secure data snapshot directory permissions: {err}")
        })?;
    }
    Ok(())
}

fn is_regular_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_file())
}

fn read_index(dir: &Path) -> SnapshotIndex {
    use std::io::Read;

    let path = dir.join(INDEX_FILE);
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        return SnapshotIndex {
            version: 1,
            snapshots: Vec::new(),
        };
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        eprintln!(
            "pockets: ignoring non-regular data snapshot index at {}",
            path.display()
        );
        return SnapshotIndex {
            version: 1,
            snapshots: Vec::new(),
        };
    }
    let Ok(file) = std::fs::File::open(&path) else {
        return SnapshotIndex {
            version: 1,
            snapshots: Vec::new(),
        };
    };
    let mut bytes = Vec::new();
    if file
        .take((MAX_INDEX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() > MAX_INDEX_BYTES
    {
        eprintln!(
            "pockets: ignoring oversized or unreadable data snapshot index at {}",
            path.display()
        );
        return SnapshotIndex {
            version: 1,
            snapshots: Vec::new(),
        };
    }
    match serde_json::from_slice(&bytes) {
        Ok(index) => index,
        Err(err) => {
            eprintln!(
                "pockets: ignoring malformed data snapshot index at {}: {err}",
                path.display()
            );
            SnapshotIndex {
                version: 1,
                snapshots: Vec::new(),
            }
        }
    }
}

fn write_index(dir: &Path, index: &SnapshotIndex) -> Result<(), String> {
    ensure_private_dir(dir)?;
    let path = dir.join(INDEX_FILE);
    let temp = dir.join(format!(".snapshots-{}.tmp", Uuid::new_v4().simple()));
    let bytes = serde_json::to_vec_pretty(index)
        .map_err(|err| format!("Could not encode data snapshot index: {err}"))?;
    {
        use std::io::Write;
        #[cfg(unix)]
        use std::os::unix::fs::OpenOptionsExt;

        let mut opts = std::fs::OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut file = opts
            .open(&temp)
            .map_err(|err| format!("Could not write data snapshot index: {err}"))?;
        file.write_all(&bytes)
            .and_then(|()| file.sync_all())
            .map_err(|err| {
                let _ = std::fs::remove_file(&temp);
                format!("Could not flush data snapshot index: {err}")
            })?;
    }
    std::fs::rename(&temp, &path).map_err(|err| {
        let _ = std::fs::remove_file(&temp);
        format!("Could not save data snapshot index: {err}")
    })
}

/// Lists surviving automatic pre-update data snapshots for a project, newest first.
pub fn list(store: &Store, project_id: &str) -> Result<Vec<DataSnapshot>, String> {
    let dir = project_backup_dir(store, project_id)?;
    let Ok(dir_meta) = std::fs::symlink_metadata(&dir) else {
        return Ok(Vec::new());
    };
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return Ok(Vec::new());
    }
    let index = read_index(&dir);
    let mut surviving: Vec<DataSnapshot> = index
        .snapshots
        .into_iter()
        .filter(|entry| {
            validate_snapshot_id(&entry.id).is_ok()
                && is_regular_file(&dir.join(format!("{}.tar", entry.id)))
        })
        .collect();
    surviving.sort_by_key(|entry| std::cmp::Reverse(entry.created_at_seconds));
    Ok(surviving)
}

/// Resolves and validates the `.tar` archive path for one stored snapshot.
pub fn archive_path(store: &Store, project_id: &str, snapshot_id: &str) -> Result<PathBuf, String> {
    validate_snapshot_id(snapshot_id)?;
    let dir = project_backup_dir(store, project_id)?;
    let path = dir.join(format!("{snapshot_id}.tar"));
    let meta = std::fs::symlink_metadata(&path)
        .map_err(|_| "That data snapshot could not be found.".to_owned())?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err("That data snapshot is not a regular archive file.".to_owned());
    }
    Ok(path)
}

/// Removes all stored automatic snapshots for a deleted project.
pub fn remove_all(store: &Store, project_id: &str) -> Result<(), String> {
    let dir = project_backup_dir(store, project_id)?;
    let meta = match std::fs::symlink_metadata(&dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(format!("Could not inspect stored data snapshots: {err}")),
    };
    if meta.file_type().is_symlink() {
        return Err("Stored data snapshot path is a symlink; refusing to remove it.".to_owned());
    }
    std::fs::remove_dir_all(&dir)
        .map_err(|err| format!("Could not remove stored data snapshots: {err}"))
}

/// Captures an automatic pre-update `.tar` snapshot of the target's owned data
/// volume, pruning older snapshots beyond [`MAX_RETAINED_SNAPSHOTS`]. Returns
/// `Ok(None)` if the project has no data volume yet.
#[cfg(test)]
pub(crate) async fn capture_pre_update(
    store: &Store,
    bin: &Path,
    project: &Project,
    target: &Target,
) -> Result<Option<DataSnapshot>, String> {
    capture_pre_update_with_runtime(
        store,
        &crate::engine::ContainerRuntime::podman(bin),
        project,
        target,
    )
    .await
}

pub(crate) async fn capture_pre_update_with_runtime(
    store: &Store,
    rt: &crate::engine::ContainerRuntime,
    project: &Project,
    target: &Target,
) -> Result<Option<DataSnapshot>, String> {
    capture_pre_update_with_limit(store, rt, project, target, MAX_AUTO_SNAPSHOT_BYTES).await
}

pub(crate) async fn capture_pre_update_v2_with_runtime(
    store: &Store,
    rt: &crate::engine::ContainerRuntime,
    project: &Project,
    source_dir: &Path,
) -> Result<Option<DataSnapshot>, String> {
    capture_pre_update_v2_with_limit(store, rt, project, source_dir, MAX_AUTO_SNAPSHOT_BYTES).await
}

async fn capture_pre_update_v2_with_limit(
    store: &Store,
    rt: &crate::engine::ContainerRuntime,
    project: &Project,
    source_dir: &Path,
    max_bytes: u64,
) -> Result<Option<DataSnapshot>, String> {
    let plan = crate::compose::compile_app_plan(
        project.installed_manifest(),
        source_dir,
        &Default::default(),
        crate::compose::CompileMode::StaticValidation,
    )?;
    let has_auto = plan.volumes.values().any(|v| {
        v.volume_type == crate::manifest::VolumeType::Managed
            && v.backup_policy == crate::manifest::BackupPolicy::Auto
    });
    if !has_auto {
        return Ok(None);
    }
    let root_dir = backups_root(store);
    let dir = project_backup_dir(store, &project.id)?;
    let staging_dir = store
        .root()
        .parent()
        .unwrap_or_else(|| store.root())
        .join("tmp");
    let prepare_root = root_dir.clone();
    let prepare_dir = dir.clone();
    let prepare_staging = staging_dir.clone();
    tokio::task::spawn_blocking(move || {
        ensure_private_dir(&prepare_root)?;
        ensure_private_dir(&prepare_dir)?;
        ensure_private_dir(&prepare_staging)
    })
    .await
    .map_err(|_| "Preparing data snapshot directory was interrupted.".to_owned())??;

    let snapshot_id = Uuid::new_v4().simple().to_string();
    let dest = dir.join(format!("{snapshot_id}.tar"));
    match crate::backup_v2::export_plan_backup_with_limit(
        rt,
        &project.id,
        &plan,
        &dest,
        &staging_dir,
        crate::backup_v2::BackupScope::AutoPreUpdate,
        None,
        Some(max_bytes),
    )
    .await
    {
        Ok(_) => {}
        Err(err) if err.contains("no initialized managed data volumes") => {
            let _ = tokio::fs::remove_file(&dest).await;
            return Ok(None);
        }
        Err(err) => {
            let _ = tokio::fs::remove_file(&dest).await;
            return Err(err);
        }
    }
    let bytes = tokio::fs::metadata(&dest)
        .await
        .map(|meta| meta.len())
        .unwrap_or(0);
    if bytes > max_bytes {
        let _ = tokio::fs::remove_file(&dest).await;
        return Err(format!(
            "Automatic pre-update snapshot exceeded the {} MiB limit ({} MiB). Export a manual backup instead.",
            max_bytes / (1024 * 1024),
            bytes / (1024 * 1024)
        ));
    }
    let created_at_seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (version, revision_id) = match &project.installed {
        Some(installed) => (
            installed.manifest.metadata.version.clone(),
            installed.revision_id.clone(),
        ),
        None => (project.manifest.metadata.version.clone(), None),
    };
    let entry = DataSnapshot {
        id: snapshot_id,
        created_at_seconds,
        bytes,
        version: Some(version),
        revision_id,
        reason: "Before update".to_owned(),
    };
    let entry_for_index = entry.clone();
    let index_dir = dir.clone();
    let dest_for_cleanup = dest.clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let mut index = read_index(&index_dir);
        index.snapshots.push(entry_for_index);
        index
            .snapshots
            .sort_by_key(|item| std::cmp::Reverse(item.created_at_seconds));
        let mut evicted_ids = Vec::new();
        while index.snapshots.len() > MAX_RETAINED_SNAPSHOTS {
            if let Some(evicted) = index.snapshots.pop() {
                evicted_ids.push(evicted.id);
            }
        }
        // Commit index BEFORE deleting evicted snapshots so I/O failures never
        // destroy older good backups or orphan the newly written archive.
        if let Err(err) = write_index(&index_dir, &index) {
            let _ = std::fs::remove_file(&dest_for_cleanup);
            return Err(err);
        }
        for evicted_id in evicted_ids {
            if validate_snapshot_id(&evicted_id).is_ok() {
                let _ = std::fs::remove_file(index_dir.join(format!("{evicted_id}.tar")));
            }
        }
        Ok(())
    })
    .await
    .map_err(|_| "Recording data snapshot index was interrupted.".to_owned())??;
    Ok(Some(entry))
}

async fn capture_pre_update_with_limit(
    store: &Store,
    rt: &crate::engine::ContainerRuntime,
    project: &Project,
    target: &Target,
    max_bytes: u64,
) -> Result<Option<DataSnapshot>, String> {
    if project.installed_manifest().is_v2() {
        let snapshot_dir = crate::project_lifecycle::installed_snapshot_dir(store, project)?;
        return capture_pre_update_v2_with_limit(store, rt, project, &snapshot_dir, max_bytes)
            .await;
    }

    if !pocket::has_owned_volume_with_runtime(rt, target).await? {
        return Ok(None);
    }

    let root_dir = backups_root(store);
    let dir = project_backup_dir(store, &project.id)?;
    let prepare_root = root_dir.clone();
    let prepare_dir = dir.clone();
    tokio::task::spawn_blocking(move || {
        ensure_private_dir(&prepare_root)?;
        ensure_private_dir(&prepare_dir)
    })
    .await
    .map_err(|_| "Preparing data snapshot directory was interrupted.".to_owned())??;

    let snapshot_id = Uuid::new_v4().simple().to_string();
    let dest = dir.join(format!("{snapshot_id}.tar"));

    if let Err(err) = pocket::export_volume_capped_with_runtime(rt, target, &dest, max_bytes).await
    {
        let _ = tokio::fs::remove_file(&dest).await;
        return Err(err);
    }

    let bytes = tokio::fs::metadata(&dest)
        .await
        .map(|meta| meta.len())
        .unwrap_or(0);
    let created_at_seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let (version, revision_id) = match &project.installed {
        Some(installed) => (
            Some(installed.manifest.metadata.version.clone()),
            installed.revision_id.clone(),
        ),
        None => (Some(project.manifest.metadata.version.clone()), None),
    };

    let snapshot = DataSnapshot {
        id: snapshot_id,
        created_at_seconds,
        bytes,
        version,
        revision_id,
        reason: "Before update".to_owned(),
    };

    let commit_dir = dir.clone();
    let commit_dest = dest.clone();
    let commit_snapshot = snapshot.clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let mut index = read_index(&commit_dir);
        index.version = 1;
        index.snapshots.insert(0, commit_snapshot);
        index
            .snapshots
            .sort_by_key(|entry| std::cmp::Reverse(entry.created_at_seconds));

        let evicted = if index.snapshots.len() > MAX_RETAINED_SNAPSHOTS {
            index.snapshots.split_off(MAX_RETAINED_SNAPSHOTS)
        } else {
            Vec::new()
        };

        // Commit the updated index BEFORE deleting evicted archives so a write
        // failure never permanently destroys older good snapshots.
        if let Err(err) = write_index(&commit_dir, &index) {
            let _ = std::fs::remove_file(&commit_dest);
            return Err(err);
        }

        for old in evicted {
            if validate_snapshot_id(&old.id).is_ok() {
                let _ = std::fs::remove_file(commit_dir.join(format!("{}.tar", old.id)));
            }
        }
        Ok(())
    })
    .await
    .map_err(|_| "Recording data snapshot index was interrupted.".to_owned())??;

    Ok(Some(snapshot))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest;
    use crate::projects::SourceSummary;

    fn sample_project(store: &Store) -> Project {
        let summary = SourceSummary {
            files: vec!["pocket.yaml".into(), "Containerfile".into()],
            total_bytes: 128,
            containerfile: "FROM scratch\n".into(),
            source_digest: "a".repeat(64),
        };
        let mut project = store
            .create(manifest::bundled_manifest().unwrap(), summary)
            .unwrap();
        let image_id = format!("sha256:{}", "b".repeat(64));
        project.built_image_id = Some(image_id.clone());
        project.installed = Some(crate::projects::InstalledRevision {
            image_id,
            manifest: project.manifest.clone(),
            source_digest: project.source_digest.clone(),
            revision_id: Some("rev-1".into()),
            built_at_seconds: Some(1_700_000_000),
            service_images: Default::default(),
            image_sources: Default::default(),
        });
        store.save(&project).unwrap();
        project
    }

    fn fake_export_podman(dir: &Path, project_id: &str, payload: &str) -> PathBuf {
        let volume = format!("pockets-project-{project_id}-data");
        let owner = format!("project-{project_id}");
        let script = format!(
            r#"#!/bin/sh
if [ "$1" = "volume" ] && [ "$2" = "ls" ]; then
  printf '[{{"Name":"{volume}"}}]'
  exit 0
fi
if [ "$1" = "volume" ] && [ "$2" = "inspect" ]; then
  printf '[{{"Labels":{{"dev.pockets.managed":"{owner}"}}}}]'
  exit 0
fi
if [ "$1" = "volume" ] && [ "$2" = "export" ]; then
  printf '%s' '{payload}'
  exit 0
fi
exit 1
"#
        );
        let bin = dir.join("fake-podman");
        std::fs::write(&bin, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        bin
    }

    #[tokio::test]
    async fn pre_update_snapshots_retain_latest_three_and_enforce_size_cap() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("projects"));
        let project = sample_project(&store);
        let target = Target::managed(
            project.installed_manifest(),
            &project.id,
            project.built_image_id.as_deref().unwrap(),
        )
        .unwrap();
        let bin = fake_export_podman(dir.path(), &project.id, "tar-payload-bytes");

        let mut ids = Vec::new();
        for _ in 0..4 {
            let snap = capture_pre_update(&store, &bin, &project, &target)
                .await
                .expect("snapshot succeeds")
                .expect("volume exists");
            ids.push(snap.id);
        }

        let listed = list(&store, &project.id).unwrap();
        assert_eq!(listed.len(), MAX_RETAINED_SNAPSHOTS);
        assert!(
            archive_path(&store, &project.id, &ids[0]).is_err(),
            "oldest snapshot must be pruned from disk"
        );
        assert!(archive_path(&store, &project.id, &ids[3]).is_ok());

        // Oversized volume is rejected cleanly without writing a stale archive.
        let rt = crate::engine::ContainerRuntime::podman(&bin);
        let err = capture_pre_update_with_limit(&store, &rt, &project, &target, 4)
            .await
            .expect_err("oversized export must fail cap");
        assert!(
            err.contains("exceeds the maximum supported size"),
            "got {err}"
        );
        assert_eq!(
            list(&store, &project.id).unwrap().len(),
            MAX_RETAINED_SNAPSHOTS
        );

        // Project deletion cleans up all stored snapshots.
        remove_all(&store, &project.id).unwrap();
        assert!(list(&store, &project.id).unwrap().is_empty());
    }
}
