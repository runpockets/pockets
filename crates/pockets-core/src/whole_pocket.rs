//! One file holding everything a Pocket needs to come back on another
//! computer: its record, working and installed source, settings, secrets and
//! data. Built images are left out, because recovery rebuilds them, and so is
//! anything that only means something on this computer, such as granted
//! folders, NAS passwords and the linked development folder.
//!
//! The file is a tar whose first entry is a manifest naming every other entry
//! by size and SHA-256. Contents are stored once per checksum, so identical
//! working and installed source costs nothing extra. It is not encrypted.
//!
//! A Pocket read back from such a file is locked until
//! [`crate::recovery`] has restored its data, even on the same computer.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::backup_v2::{
    bundle_size, file_size_and_sha256_cancellable, hex_lower, now_secs, pack_v2_bundle_cancellable,
    read_tar_entries, BACKUP_MANIFEST_ENTRY,
};
use crate::engine::{ContainerRuntime, PocketRuntimeBinding};
use crate::lan::LanShares;
use crate::pocket::MAX_BACKUP_ARCHIVE_BYTES;
use crate::project_lifecycle::{
    export_data_with_runtime, export_failure, BackupContents, BackupExport, BackupExportError,
};
use crate::projects::{validate_project_id, Project, Store};
use crate::recovery::create_private_dir;
use crate::runtime::BACKUP_EXPORT_CANCELLED;
use crate::runtime_settings::{self, Environment};
use crate::{revisions, source, upstream, CancelToken};

/// Data-only bundles are schema 2. Versions that predate this one refuse an
/// unknown schema instead of importing it as data.
const SCHEMA_VERSION: u64 = 3;
const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;
/// Two full source snapshots plus the small records.
const MAX_DETAIL_BYTES: u64 = (2 * source::MAX_TOTAL_MIB + 32) * 1024 * 1024;
const MAX_ENTRIES: usize = 2 * source::MAX_FILES + 16;

const RECORD: &str = "project.json";
const IMAGE_SOURCES: &str = "image-sources.json";
const REVISION: &str = "revision.json";
const UPSTREAM: &str = "upstream.json";
const DATA: &str = "data.tar";
const SOURCE_PREFIX: &str = "source/";
const REVISION_PREFIX: &str = "revision/";
const SETTINGS: [(Environment, &str); 2] = [
    (Environment::Installed, "settings/installed.json"),
    (Environment::Preview, "settings/preview.json"),
];

const DAMAGED: &str = "This backup file is damaged or incomplete. Nothing was changed.";

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Manifest {
    schema_version: u64,
    pocket_id: String,
    pocket_name: String,
    created_at_seconds: i64,
    entries: BTreeMap<String, Entry>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Entry {
    bytes: u64,
    sha256: String,
}

/// A private staging folder. It holds secrets, so it never outlives its use.
pub(crate) struct Staging(pub(crate) PathBuf);

impl Staging {
    pub(crate) fn create(staging_dir: &Path) -> Result<Self, String> {
        let name = format!("pockets-whole-{}", uuid::Uuid::new_v4().simple());
        let staging = Self(staging_dir.join(name));
        create_private_dir(&staging.0)?;
        Ok(staging)
    }

    fn blob(&self, sha256: &str) -> PathBuf {
        self.0.join(sha256)
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn blob_name(sha256: &str) -> String {
    format!("blobs/{sha256}")
}

fn new_private_file(path: &Path) -> Result<std::fs::File, String> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|err| format!("Could not write to the backup folder: {err}"))
}

/// Everything except the data, gathered before the Pocket is stopped.
struct Collected {
    staging: Staging,
    entries: BTreeMap<String, Entry>,
}

impl Collected {
    fn add(&mut self, path: impl Into<String>, bytes: &[u8]) -> Result<(), String> {
        use std::io::Write;
        let sha256 = hex_lower(&Sha256::digest(bytes));
        let blob = self.staging.blob(&sha256);
        if !blob.exists() {
            new_private_file(&blob)?
                .write_all(bytes)
                .map_err(|err| format!("Could not write to the backup folder: {err}"))?;
        }
        let entry = Entry {
            bytes: bytes.len() as u64,
            sha256,
        };
        self.entries.insert(path.into(), entry);
        Ok(())
    }

    fn gather(store: &Store, project: &Project, staging_dir: &Path) -> Result<Self, String> {
        let id = project.id.as_str();
        let installed = project
            .installed
            .as_ref()
            .ok_or("Build this Pocket before backing it up.")?;
        let mut all = Self {
            staging: Staging::create(staging_dir)?,
            entries: BTreeMap::new(),
        };
        // First: settings that cannot be read must refuse the whole backup.
        for (environment, path) in SETTINGS {
            if let Some(bytes) = runtime_settings::export_record(store, id, environment)? {
                all.add(path, &bytes)?;
            }
        }
        all.add(RECORD, &to_json(project)?)?;
        if !installed.image_sources.is_empty() {
            all.add(IMAGE_SOURCES, &to_json(&installed.image_sources)?)?;
        }
        let working = source::capture_record_files(&store.source_path(id)?, &project.files)?;
        source::verify_against_record("the managed source", &working, project)?;
        for (path, bytes) in working {
            all.add(format!("{SOURCE_PREFIX}{path}"), &bytes)?;
        }
        // Recovery rebuilds from the installed source, so a backup without it
        // would be a promise that cannot be kept.
        let check = all.staging.0.join("installed-source");
        create_private_dir(&check)?;
        crate::podman_volumes::stage_installed_source(store, project, &check)?;
        let _ = std::fs::remove_dir_all(&check);
        if let Some(revision) = &installed.revision_id {
            let (record, files) = revisions::export_revision(store, id, revision)?;
            all.add(REVISION, &record)?;
            for (path, bytes) in files {
                all.add(format!("{REVISION_PREFIX}{path}"), &bytes)?;
            }
        }
        if let Some(bytes) = upstream::export_watch(store, id) {
            all.add(UPSTREAM, &bytes)?;
        }
        Ok(all)
    }

    fn pack(
        mut self,
        project: &Project,
        data: Option<&Path>,
        destination: &Path,
        cancel: &CancelToken,
    ) -> Result<(), String> {
        if let Some(data) = data {
            let (bytes, sha256) = file_size_and_sha256_cancellable(data, Some(cancel))?;
            std::fs::rename(data, self.staging.blob(&sha256))
                .map_err(|err| format!("Could not prepare the saved data: {err}"))?;
            self.entries.insert(DATA.into(), Entry { bytes, sha256 });
        }
        let manifest = Manifest {
            schema_version: SCHEMA_VERSION,
            pocket_id: project.id.clone(),
            pocket_name: project.installed_manifest().metadata.name.clone(),
            created_at_seconds: now_secs(),
            entries: self.entries,
        };
        let blobs: BTreeMap<&str, u64> = manifest
            .entries
            .values()
            .map(|entry| (entry.sha256.as_str(), entry.bytes))
            .collect();
        let json = to_json(&manifest)?;
        if bundle_size(json.len() as u64, blobs.values().copied()) > MAX_BACKUP_ARCHIVE_BYTES {
            return Err(format!(
                "This Pocket is larger than the {} GiB limit for one backup file.",
                MAX_BACKUP_ARCHIVE_BYTES >> 30
            ));
        }
        let files: Vec<_> = blobs
            .keys()
            .map(|sha256| (blob_name(sha256), self.staging.blob(sha256)))
            .collect();
        pack_v2_bundle_cancellable(destination, &json, &files, Some(cancel))
    }
}

fn to_json(value: &impl Serialize) -> Result<Vec<u8>, String> {
    serde_json::to_vec(value).map_err(|err| format!("Could not prepare the backup: {err}"))
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| "The backup was interrupted.".to_owned())?
}

/// Writes a whole-Pocket backup to `destination`. A running Pocket is stopped
/// while its data is copied, then started again. The caller holds the
/// lifecycle lock.
pub(crate) async fn create_with_runtime(
    store: &Store,
    rt: &ContainerRuntime,
    project: &Project,
    destination: &Path,
    staging_dir: &Path,
    lan: &LanShares,
    cancel: &CancelToken,
) -> Result<BackupExport, BackupExportError> {
    let failed = BackupExportError::Failed;
    let collected = {
        let (store, project) = (store.clone(), project.clone());
        let staging_dir = staging_dir.to_owned();
        blocking(move || Collected::gather(&store, &project, &staging_dir))
            .await
            .map_err(failed)?
    };
    if cancel.is_cancelled() {
        return Err(BackupExportError::Cancelled);
    }
    let volumes = crate::recovery::volume_counts(store, rt, project, true)
        .await
        .map_err(failed)?;
    volumes.require_intact().map_err(failed)?;
    let mut warning = None;
    let mut data = None;
    if volumes.present > 0 {
        let path = collected.staging.0.join(DATA);
        let export = export_data_with_runtime(
            store,
            rt,
            project,
            BackupContents::WholePocket,
            &path,
            staging_dir,
            lan,
            cancel,
        )
        .await?;
        warning = export.restart_warning;
        if volumes.present == volumes.expected && export.note.is_some() {
            return Err(export_failure(
                "A volume disappeared during backup.".to_owned(),
                warning.as_deref(),
            ));
        }
        data = Some(path);
    }
    let note = (volumes.present < volumes.expected).then(|| {
        if volumes.present == 0 {
            "This Pocket has no saved data here yet, so the backup holds only its source and settings."
        } else {
            "Some of this Pocket's data volumes don't exist yet, so they are not in the backup."
        }
        .to_owned()
    });
    let packed = {
        let (project, cancel) = (project.clone(), cancel.clone());
        let destination = destination.to_owned();
        blocking(move || collected.pack(&project, data.as_deref(), &destination, &cancel)).await
    };
    if let Err(err) = packed {
        let _ = std::fs::remove_file(destination);
        if cancel.is_cancelled() || err == BACKUP_EXPORT_CANCELLED {
            return Err(BackupExportError::Cancelled);
        }
        return Err(export_failure(err, warning.as_deref()));
    }
    Ok(BackupExport {
        file_name: crate::project_lifecycle::backup_file_name(
            &project.manifest.metadata.name,
            "whole-pocket",
        ),
        restart_warning: warning,
        note,
    })
}

/// A whole-Pocket backup whose every byte matched its manifest, unpacked into
/// a private folder that is removed when this is dropped.
pub(crate) struct Unpacked {
    staging: Staging,
    manifest: Manifest,
}

/// Reads the manifest if `file` is a whole-Pocket backup, and `None` if it is
/// any other kind of file.
fn read_manifest(file: &Path) -> Result<Option<Manifest>, String> {
    let mut reader =
        std::fs::File::open(file).map_err(|err| format!("Could not open the backup: {err}"))?;
    let mut json = None;
    let mut first = true;
    // Stops after the first entry; whatever follows is checked by `unpack`.
    let _ = read_tar_entries(&mut reader, |name, size, body| {
        if std::mem::take(&mut first) && name == BACKUP_MANIFEST_ENTRY && size <= MAX_MANIFEST_BYTES
        {
            let mut bytes = Vec::new();
            if body.read_to_end(&mut bytes).is_ok() && bytes.len() as u64 == size {
                json = Some(bytes);
            }
        }
        Err(String::new())
    });
    let Some(json) = json else { return Ok(None) };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&json) else {
        return Ok(None);
    };
    match value["schemaVersion"].as_u64() {
        Some(SCHEMA_VERSION) => {}
        Some(newer) if newer > SCHEMA_VERSION => return Err(
            "This backup was made by a newer version of Pockets. Update Pockets, then try again."
                .to_owned(),
        ),
        _ => return Ok(None),
    }
    let manifest: Manifest = serde_json::from_value(value).map_err(|_| DAMAGED.to_owned())?;
    check_manifest(&manifest)?;
    Ok(Some(manifest))
}

/// Refuses a manifest naming anything a whole-Pocket backup never holds.
fn check_manifest(manifest: &Manifest) -> Result<(), String> {
    validate_project_id(&manifest.pocket_id).map_err(|_| DAMAGED.to_owned())?;
    let mut details = 0u64;
    for (path, entry) in &manifest.entries {
        let known = [RECORD, IMAGE_SOURCES, REVISION, UPSTREAM, DATA].contains(&path.as_str())
            || SETTINGS.iter().any(|(_, name)| name == path)
            || [SOURCE_PREFIX, REVISION_PREFIX].iter().any(|prefix| {
                path.strip_prefix(prefix)
                    .is_some_and(|rel| source::validate_relative("backup file", rel).is_ok())
            });
        let digest = entry.sha256.len() == 64
            && entry
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if !known || !digest || entry.bytes > MAX_BACKUP_ARCHIVE_BYTES {
            return Err(DAMAGED.to_owned());
        }
        if path != DATA {
            details = details.saturating_add(entry.bytes);
        }
    }
    if !manifest.entries.contains_key(RECORD)
        || manifest.entries.len() > MAX_ENTRIES
        || details > MAX_DETAIL_BYTES
    {
        return Err(DAMAGED.to_owned());
    }
    Ok(())
}

/// Unpacks a whole-Pocket backup and checks all of it.
pub(crate) fn unpack(file: &Path, staging_dir: &Path) -> Result<Unpacked, String> {
    let manifest = read_manifest(file)?.ok_or(
        "This is not a whole-Pocket backup. To use a data backup, choose Restore backup on the Pocket it belongs to.",
    )?;
    let staging = Staging::create(staging_dir)?;
    let mut wanted = BTreeMap::new();
    for entry in manifest.entries.values() {
        let previous = wanted.insert(entry.sha256.as_str(), entry.bytes);
        if previous.is_some_and(|bytes| bytes != entry.bytes) {
            return Err(DAMAGED.to_owned());
        }
    }
    let mut seen = BTreeSet::new();
    let mut first = true;
    let mut reader =
        std::fs::File::open(file).map_err(|err| format!("Could not open the backup: {err}"))?;
    let mut write_error = None;
    read_tar_entries(&mut reader, |name, size, body| {
        if std::mem::take(&mut first) {
            return Ok(()); // The manifest, read above.
        }
        let sha256 = name.strip_prefix("blobs/").unwrap_or_default();
        if wanted.get(sha256) != Some(&size) || !seen.insert(sha256.to_owned()) {
            return Err(DAMAGED.to_owned());
        }
        let copied = write_blob(&staging.blob(sha256), body);
        match copied {
            Ok(actual) if actual == sha256 => Ok(()),
            Ok(_) => Err(DAMAGED.to_owned()),
            Err(err) => {
                write_error = Some(err);
                Err(DAMAGED.to_owned())
            }
        }
    })
    // Running out of disk space is not damage to the file.
    .map_err(|_| write_error.unwrap_or_else(|| DAMAGED.to_owned()))?;
    if seen.len() != wanted.len() {
        return Err(DAMAGED.to_owned());
    }
    Ok(Unpacked { staging, manifest })
}

/// Copies `body` to a new file and returns its SHA-256.
fn write_blob(path: &Path, body: &mut impl Read) -> Result<String, String> {
    use std::io::Write;
    let mut out = new_private_file(path)?;
    let mut hasher = Sha256::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let read = body
            .read(&mut chunk)
            .map_err(|err| format!("Could not read the backup: {err}"))?;
        if read == 0 {
            return Ok(hex_lower(&hasher.finalize()));
        }
        hasher.update(&chunk[..read]);
        out.write_all(&chunk[..read])
            .map_err(|err| format!("Could not unpack the backup: {err}"))?;
    }
}

/// Unpacks `file` for its data alone, to restore into Pocket `id`. Returns
/// `None` for an ordinary data backup.
pub(crate) fn data_for(
    file: &Path,
    id: &str,
    staging_dir: &Path,
) -> Result<Option<Unpacked>, String> {
    let Some(manifest) = read_manifest(file)? else {
        return Ok(None);
    };
    if manifest.pocket_id != id {
        return Err(format!(
            "This backup belongs to another Pocket, {:?}. Nothing was changed.",
            manifest.pocket_name
        ));
    }
    if !manifest.entries.contains_key(DATA) {
        return Err("This backup has no saved data in it. Nothing was changed.".to_owned());
    }
    unpack(file, staging_dir).map(Some)
}

impl Unpacked {
    pub(crate) fn data(&self) -> Option<PathBuf> {
        let entry = self.manifest.entries.get(DATA)?;
        Some(self.staging.blob(&entry.sha256))
    }

    fn read(&self, path: &str) -> Result<Option<Vec<u8>>, String> {
        let Some(entry) = self.manifest.entries.get(path) else {
            return Ok(None);
        };
        std::fs::read(self.staging.blob(&entry.sha256))
            .map(Some)
            .map_err(|err| format!("Could not read the unpacked backup: {err}"))
    }

    fn files(&self, prefix: &str) -> Result<Vec<(String, Vec<u8>)>, String> {
        let mut files = Vec::new();
        for path in self.manifest.entries.keys() {
            if let Some(rel) = path.strip_prefix(prefix) {
                files.push((rel.to_owned(), self.read(path)?.unwrap_or_default()));
            }
        }
        Ok(files)
    }

    /// The Pocket as it will be recorded here: stopped, and locked until its
    /// data is back.
    pub(crate) fn project(&self) -> Result<Project, String> {
        let unreadable = |err: String| {
            format!("This backup's Pocket could not be read by this version of Pockets: {err}")
        };
        let json = self.read(RECORD)?.unwrap_or_default();
        let mut project: Project =
            serde_json::from_slice(&json).map_err(|err| unreadable(err.to_string()))?;
        if let Some(json) = self.read(IMAGE_SOURCES)? {
            let installed = project.installed.as_mut().ok_or(DAMAGED)?;
            installed.image_sources =
                serde_json::from_slice(&json).map_err(|err| unreadable(err.to_string()))?;
        }
        project.validate().map_err(unreadable)?;
        if project.id != self.manifest.pocket_id || project.installed.is_none() {
            return Err(DAMAGED.to_owned());
        }
        project.desired_running = false;
        project.runtime_binding = Some(PocketRuntimeBinding::awaiting_recovery(
            project.effective_runtime_binding().engine,
        ));
        Ok(project)
    }
}

/// Refuses a Pocket that is already here: recovery never overwrites one.
pub(crate) fn refuse_existing(store: &Store, id: &str) -> Result<(), String> {
    match std::fs::symlink_metadata(store.root().join(id)) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("Could not check your Pockets: {err}")),
        Ok(_) => Err(
            "This Pocket is already here, so nothing was changed. To bring back its data, choose Restore backup on its card."
                .to_owned(),
        ),
    }
}

/// Adds the unpacked Pocket to `store`, locked. It is assembled and checked in
/// staging, so it appears complete or not at all. The caller holds the
/// lifecycle lock.
pub(crate) fn place(
    store: &Store,
    unpacked: &Unpacked,
    staging_dir: &Path,
) -> Result<Project, String> {
    let project = unpacked.project()?;
    let id = project.id.as_str();
    refuse_existing(store, id)?;

    let staging = Staging::create(staging_dir)?;
    let assembled = Store::new(staging.0.join("projects"));
    let source_dir = assembled.source_path(id)?;
    std::fs::create_dir_all(&source_dir)
        .map_err(|err| format!("Could not prepare the Pocket: {err}"))?;
    assembled.save(&project)?;
    source::write_snapshot(&source_dir, &unpacked.files(SOURCE_PREFIX)?)?;
    if let Some(revision) = project
        .installed
        .as_ref()
        .and_then(|i| i.revision_id.as_deref())
    {
        let record = unpacked.read(REVISION)?.ok_or(DAMAGED)?;
        let files = unpacked.files(REVISION_PREFIX)?;
        revisions::import_revision(&assembled, id, revision, &record, &files)?;
    }
    if let Some(watch) = unpacked.read(UPSTREAM)? {
        upstream::import_watch(&assembled, id, &watch)?;
    }

    // Read back exactly as Pockets will, before anything is added.
    let placed = assembled.load(id)?;
    let working = source::capture_record_files(&source_dir, &placed.files)?;
    source::verify_against_record("the backed-up source", &working, &placed)?;
    let check = staging.0.join("installed-source");
    create_private_dir(&check)?;
    crate::podman_volumes::stage_installed_source(&assembled, &placed, &check)?;

    let mut settings = Vec::new();
    for (environment, path) in SETTINGS {
        let record = unpacked.read(path)?;
        if let Some(bytes) = &record {
            runtime_settings::check_record(bytes)?;
        }
        settings.push((environment, record));
    }
    std::fs::create_dir_all(store.root())
        .map_err(|err| format!("Could not add the Pocket: {err}"))?;
    let undo_settings = || {
        for (environment, _) in SETTINGS {
            let _ = runtime_settings::import_record(store, id, environment, None);
        }
    };
    let added = settings
        .iter()
        .try_for_each(|(environment, record)| {
            runtime_settings::import_record(store, id, *environment, record.as_deref())
        })
        .and_then(|()| {
            std::fs::rename(assembled.root().join(id), store.root().join(id))
                .map_err(|err| format!("Could not add the Pocket: {err}"))
        });
    if let Err(err) = added {
        undo_settings();
        return Err(err);
    }
    store.load(id)
}
