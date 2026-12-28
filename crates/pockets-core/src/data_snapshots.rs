//! Automatic pre-update data volume snapshots with bounded retention.
//!
//! Before replacing an installed Pocket container on Update, Pockets exports a
//! `.tar` snapshot of its Podman data volume under `<data_dir>/backups/<id>/`
//! (owner-only `0700` dir / `0600` files, capped at 4 GiB, retaining the last
//! 2 snapshots). While updates keep failing, the snapshot from before the first
//! failure is one of those two. A restore keeps one more archive here: the data
//! it replaced, so that it can be undone. An update stops if its snapshot fails, unless the owner chose to
//! go ahead without one. If a code update introduces an incompatible database schema
//! change, the user can restore data from a pre-update snapshot in one click.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::pocket::{self, Target};
use crate::projects::{validate_project_id, Project, Store};

/// Maximum size of an automatic pre-update snapshot, the same as a manual backup.
pub const MAX_AUTO_SNAPSHOT_BYTES: u64 = pocket::MAX_BACKUP_ARCHIVE_BYTES;

/// Disk space a snapshot never uses, so the computer keeps working.
const DISK_RESERVE_BYTES: u64 = 256 * 1024 * 1024;

/// Number of automatic pre-update snapshots retained per Pocket.
pub const MAX_RETAINED_SNAPSHOTS: usize = 2;

const INDEX_FILE: &str = "snapshots.json";
const MAX_INDEX_BYTES: usize = 64 * 1024;
const ATTEMPT_FILE: &str = "last-update.json";
const MAX_ATTEMPT_ERROR_CHARS: usize = 1000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DataSnapshot {
    pub id: String,
    pub created_at_seconds: i64,
    pub bytes: u64,
    /// Legacy snapshots can still be checked structurally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_id: Option<String>,
    pub reason: String,
    /// Found on disk after the snapshot list was lost or damaged. Pockets
    /// never prunes these automatically because it cannot vouch for them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub recovered: bool,
    /// The update after this snapshot has not finished: it failed, was
    /// interrupted, or is still running.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub update_pending: bool,
    /// The data the last restore replaced, kept so that restore can be undone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub undo: bool,
    /// Volumes that did not exist yet when an undo copy was saved. Undoing
    /// removes them again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub absent_volumes: Vec<String>,
}

/// What happened to the automatic snapshot during one update.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum SnapshotOutcome {
    Saved,
    /// No data exists that Pockets snapshots automatically.
    NothingToSave,
    /// The owner chose to update without one.
    Skipped,
    Failed,
}

/// Whether an update may go ahead without a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotPolicy {
    /// A failed snapshot stops the update.
    Required,
    /// Try to save one, but continue without it.
    BestEffort,
    /// The owner chose to update without one, this time only.
    Skip,
}

/// The snapshot result of a Pocket's most recent update, kept beside its
/// snapshots so the owner can still see it after the update log is gone.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotAttempt {
    pub id: String,
    pub at_seconds: i64,
    pub outcome: SnapshotOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The failure stopped the update, leaving the installed version as it was.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub update_stopped: bool,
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

/// The stored snapshot list, or one rebuilt from the archives on disk.
struct LoadedIndex {
    index: SnapshotIndex,
    rebuilt: bool,
}

/// Reads the snapshot list. A list that is missing or damaged is rebuilt from
/// the archives beside it, so older snapshots are never forgotten. A list that
/// cannot be read right now is an error instead: it may still be intact.
fn read_index(dir: &Path) -> Result<LoadedIndex, String> {
    use std::io::Read;

    let path = dir.join(INDEX_FILE);
    let unreadable = |err: std::io::Error| format!("Could not read the data snapshot list: {err}");
    let stored = match std::fs::symlink_metadata(&path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(unreadable(err)),
        Ok(meta) if !meta.is_file() => None,
        Ok(_) => {
            let mut bytes = Vec::new();
            std::fs::File::open(&path)
                .and_then(|file| {
                    file.take((MAX_INDEX_BYTES + 1) as u64)
                        .read_to_end(&mut bytes)
                })
                .map_err(unreadable)?;
            (bytes.len() <= MAX_INDEX_BYTES)
                .then(|| serde_json::from_slice::<SnapshotIndex>(&bytes).ok())
                .flatten()
        }
    };
    if let Some(index) = stored {
        return Ok(LoadedIndex {
            index,
            rebuilt: false,
        });
    }
    let snapshots = find_archives(dir)
        .map_err(|err| format!("Could not look for stored data snapshots: {err}"))?;
    Ok(LoadedIndex {
        index: SnapshotIndex {
            version: 1,
            snapshots,
        },
        rebuilt: true,
    })
}

/// Lists complete snapshot archives in a Pocket's private backup folder.
fn find_archives(dir: &Path) -> std::io::Result<Vec<DataSnapshot>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let Some(id) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".tar"))
            .filter(|id| validate_snapshot_id(id).is_ok())
        else {
            continue;
        };
        if !is_regular_file(&path) || !is_complete_tar(&path)? {
            continue;
        }
        let meta = std::fs::metadata(&path)?;
        found.push(DataSnapshot {
            id: id.to_owned(),
            created_at_seconds: meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|age| age.as_secs() as i64)
                .unwrap_or(0),
            bytes: meta.len(),
            sha256: None,
            version: None,
            revision_id: None,
            reason: "Recovered snapshot".to_owned(),
            recovered: true,
            update_pending: false,
            undo: false,
            absent_volumes: Vec::new(),
        });
    }
    Ok(found)
}

/// Whether a tar ends with its closing zero blocks, which an export cut short
/// by a crash does not have.
pub(crate) fn is_complete_tar(path: &Path) -> std::io::Result<bool> {
    use std::io::{Read, Seek, SeekFrom};

    let mut file = std::fs::File::open(path)?;
    let bytes = file.metadata()?.len();
    if bytes < 1024 || bytes % 512 != 0 {
        return Ok(false);
    }
    file.seek(SeekFrom::End(-1024))?;
    let mut end = [0u8; 1024];
    file.read_exact(&mut end)?;
    Ok(end.iter().all(|byte| *byte == 0))
}

/// Adds a finished archive to the list, then prunes the oldest snapshots over
/// the limit. On failure the new archive is removed and older ones are kept.
fn commit_snapshot(dir: &Path, archive: &Path, snapshot: DataSnapshot) -> Result<(), String> {
    let evicted = add_to_index(dir, snapshot).inspect_err(|_| {
        let _ = std::fs::remove_file(archive);
    })?;
    // The new list is already saved, so a failed delete only leaves an unused file.
    for id in evicted {
        if validate_snapshot_id(&id).is_ok() {
            let _ = std::fs::remove_file(dir.join(format!("{id}.tar")));
        }
    }
    Ok(())
}

fn add_to_index(dir: &Path, snapshot: DataSnapshot) -> Result<Vec<String>, String> {
    let LoadedIndex { mut index, rebuilt } = read_index(dir)?;
    if rebuilt {
        let path = dir.join(INDEX_FILE);
        if std::fs::symlink_metadata(&path).is_ok() {
            let aside = dir.join(format!(
                "snapshots.damaged-{}.json",
                Uuid::new_v4().simple()
            ));
            std::fs::rename(&path, &aside)
                .map_err(|err| format!("Could not set aside the damaged snapshot list: {err}"))?;
        }
    }
    index.version = 1;
    index.snapshots.retain(|entry| entry.id != snapshot.id);
    // The index is in commit order. Wall clocks can move backwards.
    index.snapshots.insert(0, snapshot);
    let evicted = over_limit(&index.snapshots);
    index.snapshots.retain(|entry| !evicted.contains(&entry.id));
    write_index(dir, &index)?;
    Ok(evicted)
}

/// Which snapshots, given newest first, no longer fit the limit. While updates
/// keep failing, the one from before the first failure outlasts later ones,
/// because every later one may hold data a failed update already changed.
fn over_limit(snapshots: &[DataSnapshot]) -> Vec<String> {
    let counted: Vec<_> = snapshots
        .iter()
        .filter(|entry| !entry.recovered && !entry.undo)
        .collect();
    let before_failures = counted
        .iter()
        .enumerate()
        .skip(1)
        .take_while(|(_, entry)| entry.update_pending)
        .last()
        .map(|(position, _)| position)
        .filter(|position| *position >= MAX_RETAINED_SNAPSHOTS);
    let newest = MAX_RETAINED_SNAPSHOTS - usize::from(before_failures.is_some());
    counted
        .iter()
        .enumerate()
        .filter(|(position, _)| *position >= newest && Some(*position) != before_failures)
        .map(|(_, entry)| entry.id.clone())
        .collect()
}

/// Changes a stored list in place. A missing or damaged one is left alone.
fn edit_index(dir: &Path, edit: impl FnOnce(&mut Vec<DataSnapshot>)) -> Result<(), String> {
    if !is_regular_file(&dir.join(INDEX_FILE)) {
        return Ok(());
    }
    let LoadedIndex { mut index, rebuilt } = read_index(dir)?;
    let before = index.snapshots.clone();
    edit(&mut index.snapshots);
    if rebuilt || index.snapshots == before {
        return Ok(());
    }
    write_index(dir, &index)
}

/// Notes that an update finished, so its snapshots follow the usual limit.
pub(crate) fn update_finished(store: &Store, project_id: &str) {
    let result = project_backup_dir(store, project_id).and_then(|dir| {
        edit_index(&dir, |snapshots| {
            for entry in snapshots {
                entry.update_pending = false;
            }
        })
    });
    if let Err(err) = result {
        // Only makes Pockets keep an older snapshot for longer.
        eprintln!("pockets: could not mark the update of {project_id} finished: {err}");
    }
}

/// The copy of current data a restore saves before replacing it. It doubles as
/// the restore's own rollback archive, then stays so the owner can undo it.
pub(crate) struct UndoCopy {
    protected_rollbacks: Vec<PathBuf>,
    pub(crate) binding: crate::engine::PocketRuntimeBinding,
    dir: PathBuf,
    id: String,
    version: String,
    revision_id: Option<String>,
}

impl UndoCopy {
    pub(crate) fn prepare(store: &Store, project: &Project) -> Result<Self, String> {
        let dir = project_backup_dir(store, &project.id)?;
        ensure_private_dir(&backups_root(store))?;
        ensure_private_dir(&dir)?;
        // An interrupted move to another destination can still need its
        // rollback even when it is no longer this engine's undo copy.
        let original =
            crate::backup_v2::read_tx_journal(&Store::new(store.root().to_owned()), &project.id)?;
        let protected_rollbacks = crate::recovery::destination_journals(store, &project.id)?
            .into_iter()
            .map(|(_, tx)| tx)
            .chain(original)
            .filter_map(|tx| tx.rollback_bundle_path)
            .collect();
        Ok(Self {
            protected_rollbacks,
            binding: project.effective_runtime_binding(),
            dir,
            id: Uuid::new_v4().simple().to_string(),
            version: project.installed_manifest().metadata.version.clone(),
            revision_id: project
                .installed
                .as_ref()
                .and_then(|installed| installed.revision_id.clone()),
        })
    }

    pub(crate) fn path(&self) -> PathBuf {
        self.dir.join(format!("{}.tar", self.id))
    }

    /// The most this copy may take, up to `max`, when saving it briefly needs
    /// room for `copies` of it.
    pub(crate) fn limit(&self, copies: u64, max: u64) -> u64 {
        room_for(free_bytes(&self.dir), copies).min(max)
    }

    /// Explains why the copy could not be saved, before anything was replaced.
    pub(crate) fn explain(error: &str, limit: u64) -> String {
        let engine_cap = error.contains(&MAX_AUTO_SNAPSHOT_BYTES.to_string());
        let reason = if is_size_error(error) && !engine_cap {
            format!(
                "There is not enough free disk space: it needs more than the {} MiB available. Free up some space and try again.",
                limit / (1024 * 1024)
            )
        } else {
            error.to_owned()
        };
        format!("Nothing was restored and your data was not changed, because a copy of it could not be saved first. {reason}")
    }

    /// Lists the finished copy. Called before any data is replaced, so a list
    /// that cannot be saved stops the restore. Older copies stay for now.
    pub(crate) fn record(
        &self,
        absent_volumes: Vec<String>,
        sha256: Option<String>,
    ) -> Result<(), String> {
        let bytes = std::fs::metadata(self.path())
            .map_err(|err| format!("Could not check the copy of current data: {err}"))?
            .len();
        let created_at_seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs() as i64)
            .unwrap_or(0);
        commit_snapshot(
            &self.dir,
            &self.path(),
            DataSnapshot {
                id: self.id.clone(),
                created_at_seconds,
                bytes,
                sha256,
                version: Some(self.version.clone()),
                revision_id: self.revision_id.clone(),
                reason: "Before restore".to_owned(),
                recovered: false,
                update_pending: false,
                undo: true,
                absent_volumes,
            },
        )
    }

    /// The restore finished, so this copy replaces any older one.
    pub(crate) fn keep(&self) {
        let mut older = Vec::new();
        let result = edit_index(&self.dir, |snapshots| {
            snapshots.retain(|entry| {
                let keep = !entry.undo || entry.id == self.id;
                if !keep {
                    older.push(entry.id.clone());
                }
                keep
            });
        });
        match result {
            Ok(()) => {
                for id in older.iter().filter(|id| validate_snapshot_id(id).is_ok()) {
                    let path = self.dir.join(format!("{id}.tar"));
                    if !self.protected_rollbacks.contains(&path) {
                        let _ = std::fs::remove_file(path);
                    }
                }
            }
            Err(err) => eprintln!("pockets: could not drop an older undo copy: {err}"),
        }
    }

    /// The restore changed nothing after all, so there is nothing to undo.
    pub(crate) fn discard(&self) {
        let _ = std::fs::remove_file(self.path());
        // Without its file the entry is never offered, so this is only tidying.
        let _ = edit_index(&self.dir, |snapshots| {
            snapshots.retain(|entry| entry.id != self.id);
        });
    }
}

/// Finds one stored snapshot whose archive is still there.
pub(crate) fn find(
    store: &Store,
    project_id: &str,
    snapshot_id: &str,
) -> Result<DataSnapshot, String> {
    validate_snapshot_id(snapshot_id)?;
    list(store, project_id)?
        .into_iter()
        .find(|entry| entry.id == snapshot_id)
        .ok_or_else(|| "That data snapshot could not be found.".to_owned())
}

fn write_index(dir: &Path, index: &SnapshotIndex) -> Result<(), String> {
    write_private_json(dir, INDEX_FILE, index)
}

fn write_private_json(dir: &Path, name: &str, value: &impl Serialize) -> Result<(), String> {
    ensure_private_dir(dir)?;
    let path = dir.join(name);
    let temp = dir.join(format!(".snapshots-{}.tmp", Uuid::new_v4().simple()));
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|err| format!("Could not encode data snapshot record: {err}"))?;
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
            .map_err(|err| format!("Could not write data snapshot record: {err}"))?;
        file.write_all(&bytes)
            .and_then(|()| file.sync_all())
            .map_err(|err| {
                let _ = std::fs::remove_file(&temp);
                format!("Could not flush data snapshot record: {err}")
            })?;
    }
    std::fs::rename(&temp, &path).map_err(|err| {
        let _ = std::fs::remove_file(&temp);
        format!("Could not save data snapshot record: {err}")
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
    let surviving: Vec<DataSnapshot> = read_index(&dir)?
        .index
        .snapshots
        .into_iter()
        .filter(|entry| {
            validate_snapshot_id(&entry.id).is_ok()
                && is_regular_file(&dir.join(format!("{}.tar", entry.id)))
        })
        .collect();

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
    let entry = find(store, project_id, snapshot_id)?;
    if meta.len() != entry.bytes {
        return Err("The data snapshot size has changed. Nothing was restored.".into());
    }
    if let Some(expected) = entry.sha256 {
        let (_, actual) = crate::backup_v2::file_size_and_sha256_cancellable(&path, None)?;
        if expected != actual {
            return Err("This data snapshot is damaged. Nothing was restored.".into());
        }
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
    if project.installed_manifest().is_v2() {
        let source_dir = crate::project_lifecycle::installed_snapshot_dir(store, project)?;
        return capture_pre_update_v2_with_runtime(store, rt, project, &source_dir).await;
    }
    let limit = snapshot_limit(free_bytes(&backups_root(store)), 1);
    capture_pre_update_with_limit(store, rt, project, target, limit)
        .await
        .map_err(|err| explain_size_error(err, limit))
}

pub(crate) async fn capture_pre_update_v2_with_runtime(
    store: &Store,
    rt: &crate::engine::ContainerRuntime,
    project: &Project,
    source_dir: &Path,
) -> Result<Option<DataSnapshot>, String> {
    // Volumes are staged beside the finished bundle until it is packed.
    let limit = snapshot_limit(free_bytes(&backups_root(store)), 2);
    capture_pre_update_v2_with_limit(store, rt, project, source_dir, limit)
        .await
        .map_err(|err| explain_size_error(err, limit))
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
    let bytes = archive_size(&dest).await?;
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
        sha256: None,
        id: snapshot_id,
        created_at_seconds,
        bytes,
        version: Some(version),
        revision_id,
        reason: "Before update".to_owned(),
        recovered: false,
        update_pending: true,
        undo: false,
        absent_volumes: Vec::new(),
    };
    let committed = entry.clone();
    tokio::task::spawn_blocking(move || commit_snapshot(&dir, &dest, committed))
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

    let bytes = archive_size(&dest).await?;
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

    let file = dest.clone();
    let sha256 = tokio::task::spawn_blocking(move || {
        crate::backup_v2::file_size_and_sha256_cancellable(&file, None)
    })
    .await
    .map_err(|_| "Checking snapshot was interrupted.")?
    .inspect_err(|_| {
        let _ = std::fs::remove_file(&dest);
    })?
    .1;
    let snapshot = DataSnapshot {
        sha256: Some(sha256),
        id: snapshot_id,
        created_at_seconds,
        bytes,
        version,
        revision_id,
        reason: "Before update".to_owned(),
        recovered: false,
        update_pending: true,
        undo: false,
        absent_volumes: Vec::new(),
    };

    let committed = snapshot.clone();
    tokio::task::spawn_blocking(move || commit_snapshot(&dir, &dest, committed))
        .await
        .map_err(|_| "Recording data snapshot index was interrupted.".to_owned())??;
    Ok(Some(snapshot))
}

/// The largest snapshot allowed when the disk has `free` bytes left and saving
/// one briefly needs room for `copies` of it.
fn snapshot_limit(free: Option<u64>, copies: u64) -> u64 {
    room_for(free, copies).min(MAX_AUTO_SNAPSHOT_BYTES)
}

fn room_for(free: Option<u64>, copies: u64) -> u64 {
    free.map_or(u64::MAX, |free| {
        free.saturating_sub(DISK_RESERVE_BYTES) / copies
    })
}

const TOO_LARGE: &str = "limit for one backup";

/// The most a backup may take when making it briefly needs room for `copies`
/// of data measured at `bytes`. One that could not be finished is refused, so
/// call this before stopping the Pocket.
pub(crate) fn backup_limit(
    bytes: Option<u64>,
    free: Option<u64>,
    copies: u64,
) -> Result<u64, String> {
    let limit = room_for(free, copies).min(pocket::MAX_BACKUP_ARCHIVE_BYTES);
    let bytes = bytes.unwrap_or(0);
    // Engines round sizes, so one that is only just over may still fit.
    if limit == 0 || bytes - bytes / 50 > limit {
        return Err(backup_does_not_fit(limit));
    }
    Ok(limit)
}

fn backup_does_not_fit(limit: u64) -> String {
    if limit < pocket::MAX_BACKUP_ARCHIVE_BYTES {
        format!(
            "There is not enough free disk space on this computer to prepare this backup, which has room for {} MiB of data. Free up some space, then try again.",
            limit / (1024 * 1024)
        )
    } else {
        format!(
            "This Pocket's data is over the {} GiB {TOO_LARGE}.",
            pocket::MAX_BACKUP_ARCHIVE_BYTES >> 30
        )
    }
}

/// Explains an export that hit the limit from [`backup_limit`].
pub(crate) fn explain_backup_size(error: String, limit: u64) -> String {
    if is_size_error(&error) {
        backup_does_not_fit(limit)
    } else {
        error
    }
}

/// Whether a backup failed in a way that trying again soon cannot fix.
pub(crate) fn is_over_backup_limit(error: &str) -> bool {
    error.contains(TOO_LARGE)
}

fn is_size_error(error: &str) -> bool {
    [
        "exceeds the maximum supported size",
        "total size limit",
        "limit including archive overhead",
        "Automatic pre-update snapshot exceeded",
    ]
    .iter()
    .any(|text| error.contains(text))
}

/// Says whether data was too big for the fixed limit or for the disk.
fn explain_size_error(error: String, limit: u64) -> String {
    if !is_size_error(&error) {
        error
    } else if limit < MAX_AUTO_SNAPSHOT_BYTES {
        format!(
            "There is not enough free disk space: this Pocket's data needs more than the {} MiB available for a snapshot. Free up some space and try again.",
            limit / (1024 * 1024)
        )
    } else {
        format!(
            "This Pocket's data is larger than the {} GiB snapshot limit.",
            MAX_AUTO_SNAPSHOT_BYTES / (1024 * 1024 * 1024)
        )
    }
}

/// Free bytes for this user on the disk holding `path` or its nearest
/// existing parent, or `None` if that cannot be measured.
pub(crate) fn free_bytes(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let existing = path.ancestors().find(|dir| dir.exists())?;
        let path = std::ffi::CString::new(existing.as_os_str().as_bytes()).ok()?;
        let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: `path` is NUL-terminated and `stats` is a valid out-pointer,
        // read only after the call reports that it filled it in.
        let stats = unsafe {
            if libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) != 0 {
                return None;
            }
            stats.assume_init()
        };
        #[allow(clippy::unnecessary_cast)] // Field widths differ by platform.
        Some((stats.f_bavail as u64).saturating_mul(stats.f_frsize as u64))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// Removes archives an interrupted snapshot left half-written. Finished
/// snapshots never use these names.
pub(crate) fn sweep_partial_archives(data_dir: &Path) {
    let Ok(projects) = std::fs::read_dir(data_dir.join("backups")) else {
        return;
    };
    for dir in projects.flatten().filter(|entry| {
        entry.file_type().is_ok_and(|kind| kind.is_dir())
            && entry
                .file_name()
                .to_str()
                .is_some_and(|id| validate_project_id(id).is_ok())
    }) {
        for entry in std::fs::read_dir(dir.path())
            .into_iter()
            .flatten()
            .flatten()
        {
            let name = entry.file_name();
            let partial = name
                .to_str()
                .is_some_and(|name| name.starts_with('.') && name.ends_with(".tmp"));
            if partial && is_regular_file(&entry.path()) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

async fn archive_size(archive: &Path) -> Result<u64, String> {
    match tokio::fs::metadata(archive).await {
        Ok(meta) => Ok(meta.len()),
        Err(err) => {
            let _ = tokio::fs::remove_file(archive).await;
            Err(format!("Could not check the saved data snapshot: {err}"))
        }
    }
}

/// Records what happened to an update's automatic snapshot and reports it in
/// the update log. Under [`SnapshotPolicy::Required`] a failure stops the update.
pub(crate) async fn record_attempt(
    store: &Store,
    project_id: &str,
    result: Result<Option<DataSnapshot>, String>,
    policy: SnapshotPolicy,
    progress: Option<&crate::builder::BuildProgressHandle>,
) -> SnapshotAttempt {
    let (outcome, error, line) = match result {
        _ if policy == SnapshotPolicy::Skip => (
            SnapshotOutcome::Skipped,
            None,
            "Updating without a data snapshot, as requested.".to_owned(),
        ),
        Ok(Some(_)) => (
            SnapshotOutcome::Saved,
            None,
            "Saved a data snapshot.".to_owned(),
        ),
        Ok(None) => (
            SnapshotOutcome::NothingToSave,
            None,
            "No data to snapshot.".to_owned(),
        ),
        Err(err) => {
            eprintln!("pockets: automatic pre-update data snapshot failed for {project_id}: {err}");
            let next = if policy == SnapshotPolicy::Required {
                "stopping the update"
            } else {
                "continuing without one"
            };
            let line = format!("Data snapshot failed; {next}: {err}");
            let error = err.chars().take(MAX_ATTEMPT_ERROR_CHARS).collect();
            (SnapshotOutcome::Failed, Some(error), line)
        }
    };
    if let Some(progress) = progress {
        progress.append_line(&format!("[pockets] {line}"));
    }
    let attempt = SnapshotAttempt {
        id: Uuid::new_v4().simple().to_string(),
        at_seconds: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs() as i64)
            .unwrap_or(0),
        outcome,
        error,
        update_stopped: outcome == SnapshotOutcome::Failed && policy == SnapshotPolicy::Required,
    };
    let saved = match project_backup_dir(store, project_id) {
        Ok(dir) => {
            let root = backups_root(store);
            let record = attempt.clone();
            tokio::task::spawn_blocking(move || {
                ensure_private_dir(&root)?;
                write_private_json(&dir, ATTEMPT_FILE, &record).inspect_err(|_| {
                    // An older result must not pass for this update's.
                    let _ = std::fs::remove_file(dir.join(ATTEMPT_FILE));
                })
            })
            .await
            .unwrap_or_else(|_| Err("the write was interrupted".to_owned()))
        }
        Err(err) => Err(err),
    };
    if let Err(err) = saved {
        eprintln!("pockets: could not record the snapshot result for {project_id}: {err}");
    }
    attempt
}

/// Reads the snapshot result of the Pocket's most recent update, if any.
pub fn last_attempt(store: &Store, project_id: &str) -> Option<SnapshotAttempt> {
    use std::io::Read;

    let path = project_backup_dir(store, project_id)
        .ok()?
        .join(ATTEMPT_FILE);
    if !is_regular_file(&path) {
        return None;
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_INDEX_BYTES as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    serde_json::from_slice(&bytes).ok()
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
        let export = crate::backup_safety_tests::export_script(dir, payload.as_bytes());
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
{export}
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
    async fn pre_update_snapshots_retain_the_latest_two_and_enforce_size_cap() {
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
            update_finished(&store, &project.id);
            ids.push(snap.id);
        }

        let listed = list(&store, &project.id).unwrap();
        assert_eq!(listed.len(), 2);
        for (n, id) in ids.iter().enumerate() {
            let kept = archive_path(&store, &project.id, id).is_ok();
            assert_eq!(kept, n >= 2, "only the latest two stay on disk");
        }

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

    #[test]
    fn backups_that_cannot_fit_are_refused() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let plenty = Some(100 * GIB);
        assert_eq!(backup_limit(Some(GIB), plenty, 2), Ok(4 * GIB));
        assert_eq!(backup_limit(None, None, 2), Ok(4 * GIB), "unmeasured");
        // Podman shows data of just under 4 GiB as 4.3GB.
        assert_eq!(backup_limit(Some(4_300_000_000), plenty, 2), Ok(4 * GIB));
        let large = backup_limit(Some(5 * GIB), plenty, 2).unwrap_err();
        assert!(is_over_backup_limit(&large), "{large}");

        let little = Some(3 * GIB + DISK_RESERVE_BYTES);
        assert_eq!(backup_limit(Some(GIB), little, 2), Ok(3 * GIB / 2));
        for bytes in [Some(2 * GIB), Some(5 * GIB)] {
            let full = backup_limit(bytes, little, 2).unwrap_err();
            assert!(full.contains("free disk space"), "{full}");
            assert!(!is_over_backup_limit(&full), "{full}");
        }
        assert!(backup_limit(None, Some(DISK_RESERVE_BYTES), 1).is_err());

        let hit = "Backup exceeded the 4096 MiB total size limit.".to_owned();
        assert!(is_over_backup_limit(&explain_backup_size(hit, 4 * GIB)));
        assert_eq!(
            explain_backup_size("engine error".into(), 1),
            "engine error"
        );
    }

    #[test]
    fn the_snapshot_limit_is_4_gib_unless_the_disk_has_less_room() {
        const GIB: u64 = 1024 * 1024 * 1024;
        assert_eq!(snapshot_limit(Some(100 * GIB), 1), 4 * GIB);
        assert_eq!(snapshot_limit(None, 1), 4 * GIB);
        assert_eq!(
            snapshot_limit(Some(2 * GIB), 1),
            2 * GIB - DISK_RESERVE_BYTES
        );
        // A multi-volume snapshot is staged first, so it needs room twice.
        assert_eq!(
            snapshot_limit(Some(2 * GIB), 2),
            (2 * GIB - DISK_RESERVE_BYTES) / 2
        );
        assert_eq!(snapshot_limit(Some(1024), 1), 0);

        let too_big = "Backup archive exceeds the maximum supported size of 9 bytes.";
        let full = explain_size_error(too_big.to_owned(), 4 * GIB);
        assert!(full.contains("4 GiB"), "{full}");
        let short = explain_size_error(too_big.to_owned(), GIB);
        assert!(short.contains("free disk space"), "{short}");
        assert_eq!(
            explain_size_error("engine error".to_owned(), GIB),
            "engine error"
        );

        let here = tempfile::tempdir().unwrap();
        assert!(free_bytes(here.path()).is_some_and(|bytes| bytes > 0));
    }

    #[test]
    fn startup_removes_half_written_archives_and_nothing_else() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("backups").join("a".repeat(32));
        seed_archive(&dir, &"b".repeat(32), &complete_tar(1));
        let partial = [
            ".pockets-export-1-2.tmp".to_owned(),
            format!(".{}.tar.x.tmp", "c".repeat(32)),
        ];
        for name in &partial {
            std::fs::write(dir.join(name), "cut short").unwrap();
        }
        std::fs::write(dir.join(INDEX_FILE), "{}").unwrap();
        sweep_partial_archives(temp.path());
        assert!(partial.iter().all(|name| !dir.join(name).exists()));
        assert!(dir.join(format!("{}.tar", "b".repeat(32))).exists());
        assert!(dir.join(INDEX_FILE).exists());
    }

    /// The smallest archive a complete tar writer produces, tagged by `fill`.
    fn complete_tar(fill: u8) -> Vec<u8> {
        let mut bytes = vec![fill; 512];
        bytes.extend([0; 1024]);
        bytes
    }

    fn seed_archive(dir: &Path, id: &str, bytes: &[u8]) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(format!("{id}.tar")), bytes).unwrap();
    }

    fn capture_fixture() -> (tempfile::TempDir, Store, Project, Target, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().join("projects"));
        let project = sample_project(&store);
        let target = Target::managed(
            project.installed_manifest(),
            &project.id,
            project.built_image_id.as_deref().unwrap(),
        )
        .unwrap();
        let bin = fake_export_podman(temp.path(), &project.id, "new-snapshot");
        let dir = project_backup_dir(&store, &project.id).unwrap();
        (temp, store, project, target, bin, dir)
    }

    #[tokio::test]
    async fn damaged_lists_keep_older_snapshots_available_through_later_updates() {
        for damage in ["{ not json", "", "missing"] {
            let (_temp, store, project, target, bin, dir) = capture_fixture();
            let old: Vec<String> = (1..=4u8).map(|n| format!("{n:032x}")).collect();
            for (n, id) in old.iter().enumerate() {
                seed_archive(&dir, id, &complete_tar(n as u8 + 1));
            }
            // An export cut short by a crash is kept on disk but never offered.
            let partial = "f".repeat(32);
            seed_archive(&dir, &partial, b"cut short");
            if damage != "missing" {
                std::fs::write(dir.join(INDEX_FILE), damage).unwrap();
            }

            let listed = list(&store, &project.id).unwrap();
            assert_eq!(listed.len(), 4, "{damage:?}");
            assert!(listed.iter().all(|entry| entry.recovered));

            for _ in 0..5 {
                capture_pre_update(&store, &bin, &project, &target)
                    .await
                    .unwrap()
                    .unwrap();
            }
            let listed = list(&store, &project.id).unwrap();
            for id in &old {
                assert!(listed.iter().any(|entry| &entry.id == id), "{damage:?}");
                assert!(archive_path(&store, &project.id, id).is_ok());
            }
            assert_eq!(
                listed.iter().filter(|entry| !entry.recovered).count(),
                MAX_RETAINED_SNAPSHOTS
            );
            assert!(!listed.iter().any(|entry| entry.id == partial));
            assert!(dir.join(format!("{partial}.tar")).exists());
            // The damaged file is set aside rather than destroyed.
            let kept = std::fs::read_dir(&dir).unwrap().any(|entry| {
                let entry = entry.unwrap();
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("snapshots.damaged-")
                    && std::fs::read_to_string(entry.path()).unwrap() == damage
            });
            assert_eq!(kept, damage != "missing");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_unreadable_list_fails_the_snapshot_without_replacing_anything() {
        use std::os::unix::fs::PermissionsExt;
        let (_temp, store, project, target, bin, dir) = capture_fixture();
        capture_pre_update(&store, &bin, &project, &target)
            .await
            .unwrap();
        let index = dir.join(INDEX_FILE);
        let before = std::fs::read(&index).unwrap();
        std::fs::set_permissions(&index, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&index).is_ok() {
            return; // Running as root: permissions cannot make it unreadable.
        }
        assert!(list(&store, &project.id).is_err());
        assert!(capture_pre_update(&store, &bin, &project, &target)
            .await
            .is_err());
        std::fs::set_permissions(&index, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(std::fs::read(&index).unwrap(), before);
        assert_eq!(list(&store, &project.id).unwrap().len(), 1);
    }
}
