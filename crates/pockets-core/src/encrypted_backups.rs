//! Encrypted whole-Pocket backups in a second location, such as an external
//! drive, made with the separate restic program.
//!
//! Each backup is one whole-Pocket file (see [`crate::whole_pocket`]) stored in
//! a restic repository, which encrypts it and stores unchanged parts only once.
//! The repository's password is the owner's recovery key. Pockets keeps a copy
//! so that backups can run unattended, but that copy is lost with the computer,
//! so the key stays on screen until the owner says it is written down.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::project_lifecycle::{
    self, AddedPocket, BackupContents, BackupExportError, RecoverFrom, RestoreDataResult,
};
use crate::runtime::BACKUP_EXPORT_CANCELLED;
use crate::{AppContext, CancelToken};

#[path = "encrypted_backup_schedule.rs"]
pub mod schedule;
use schedule::{Running, Schedule};

/// The folder Pockets makes inside the one its owner chose.
const FOLDER_NAME: &str = "Pockets Backups";
const SETTINGS_DIR: &str = "encrypted-backups";
const LOCATION_FILE: &str = "location.json";
const KEY_FILE: &str = "key";
/// The name every backup has inside the repository.
const BACKUP_FILE: &str = "pocket.tar";
/// The copy of restic that Pockets releases put beside the program.
pub(crate) const BUNDLED_RESTIC: &str = "pockets-restic";
const MIN_RESTIC: (u32, u32) = (0, 17);
/// Long enough for a sleeping drive to wake, short enough to notice a hang.
const QUICK: Duration = Duration::from_secs(90);

const KEY_ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
const KEY_CHARS: usize = 32;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SavedLocation {
    version: u8,
    path: PathBuf,
    /// The owner said the recovery key is stored somewhere else.
    key_confirmed: bool,
}

/// Where encrypted backups go.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Location {
    pub path: PathBuf,
    /// False while its drive is not connected.
    pub available: bool,
    /// One failed disk would take both the Pockets and their backups.
    pub same_disk: bool,
    /// Present until the owner confirms having stored it.
    pub recovery_key: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub can_repair_restic: bool,
    pub location: Option<Location>,
    /// Why backups cannot run on this computer, if they cannot.
    pub problem: Option<String>,
    pub schedule: Schedule,
}

/// The outcome of choosing a location.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase", tag = "result", content = "status")]
#[allow(clippy::large_enum_variant)]
pub enum SetUp {
    Ready(Status),
    /// It already holds backups, which only their recovery key opens.
    KeyNeeded,
}

/// One stored backup.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EncryptedBackup {
    pub id: String,
    pub pocket_id: String,
    pub pocket_name: String,
    pub created_at_seconds: u64,
    pub bytes: u64,
    /// Made by the schedule, which also removes it one day.
    pub automatic: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackedUp {
    /// How much this backup added to the location.
    pub added_bytes: u64,
    /// Something went wrong even so, such as the Pocket not starting again.
    pub warning: Option<String>,
    /// What the backup leaves out because it does not exist yet.
    pub note: Option<String>,
}

/// What restoring an encrypted backup did.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase", tag = "result", content = "value")]
#[allow(clippy::large_enum_variant)]
pub enum Restored {
    /// The Pocket was not here and has been added.
    Added(AddedPocket),
    /// The Pocket was here, and its data was put back.
    Data(RestoreDataResult),
}

// ---- Recovery key

fn group(key: &str) -> String {
    let chunks: Vec<_> = key
        .as_bytes()
        .chunks(4)
        .map(String::from_utf8_lossy)
        .collect();
    chunks.join("-")
}

/// 160 random bits, in letters and digits that are hard to confuse.
fn new_recovery_key() -> String {
    let mut hasher = Sha256::new();
    for _ in 0..4 {
        hasher.update(uuid::Uuid::new_v4().as_bytes());
    }
    let key: String = hasher
        .finalize()
        .iter()
        .take(KEY_CHARS)
        .map(|byte| char::from(KEY_ALPHABET[usize::from(byte % 32)]))
        .collect();
    group(&key)
}

/// Accepts a key typed in any case, with or without separators.
fn normalize_key(typed: &str) -> Result<String, String> {
    let key: String = typed
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if key.len() != KEY_CHARS || !key.bytes().all(|byte| KEY_ALPHABET.contains(&byte)) {
        return Err(
            "That is not a complete recovery key. It has 8 groups of 4 letters and digits."
                .to_owned(),
        );
    }
    Ok(group(&key))
}

// ---- Saved settings

/// Coordinates everything that uses the backup location.
#[derive(Default)]
pub struct Work {
    /// Held while a backup, restore, clean-up, check or change of location runs.
    only_one: tokio::sync::Mutex<()>,
    schedule_file: Mutex<()>,
    running: Mutex<Option<(Running, CancelToken)>>,
}

/// Shows work as running until dropped.
struct RunningGuard<'a>(&'a Work);

impl Drop for RunningGuard<'_> {
    fn drop(&mut self) {
        *lock(&self.0.running) = None;
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

impl Work {
    fn begin(&self, what: Running, give_way: CancelToken) -> RunningGuard<'_> {
        *lock(&self.running) = Some((what, give_way));
        RunningGuard(self)
    }

    fn running(&self) -> Option<Running> {
        lock(&self.running).as_ref().map(|(what, _)| what.clone())
    }

    fn schedule_file(&self) -> MutexGuard<'_, ()> {
        lock(&self.schedule_file)
    }
}

/// Allows one thing at a time. Reading every backup, for a check or before a
/// clean-up, can take hours, so it is stopped to let its owner go first.
async fn claim(ctx: &AppContext) -> Result<tokio::sync::MutexGuard<'_, ()>, String> {
    let work = &ctx.encrypted_backups;
    let checking = match &*lock(&work.running) {
        Some((Running::Check | Running::CleanUp, give_way)) => {
            give_way.cancel();
            true
        }
        _ => false,
    };
    let claimed = if checking {
        tokio::time::timeout(Duration::from_secs(10), work.only_one.lock())
            .await
            .ok()
    } else {
        work.only_one.try_lock().ok()
    };
    claimed.ok_or_else(|| {
        "Another encrypted backup or restore is running. Try again when it has finished.".to_owned()
    })
}

fn settings_dir(ctx: &AppContext) -> PathBuf {
    ctx.data_dir().join(SETTINGS_DIR)
}

fn read_location(ctx: &AppContext) -> Result<Option<SavedLocation>, String> {
    let bytes = match std::fs::read(settings_dir(ctx).join(LOCATION_FILE)) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("Could not read the backup location: {err}")),
    };
    match serde_json::from_slice::<SavedLocation>(&bytes) {
        Ok(saved) if saved.version == 1 => Ok(Some(saved)),
        _ => Err("The saved backup location could not be read by this version of Pockets.".into()),
    }
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let staged = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staged)
        .and_then(|mut file| file.write_all(bytes).and_then(|()| file.sync_all()))
        .and_then(|()| std::fs::rename(&staged, path));
    written.map_err(|err| {
        let _ = std::fs::remove_file(&staged);
        format!("Could not save the backup settings: {err}")
    })
}

fn write_location(ctx: &AppContext, saved: &SavedLocation) -> Result<(), String> {
    let json = serde_json::to_vec_pretty(saved).map_err(|err| err.to_string())?;
    write_private(&settings_dir(ctx).join(LOCATION_FILE), &json)
}

fn is_repository(path: &Path) -> bool {
    path.join("config").is_file() && path.join("keys").is_dir() && path.join("data").is_dir()
}

fn same_disk(ctx: &AppContext, path: &Path) -> bool {
    use crate::storage_grants::unix_device_id;
    let here = ctx.data_dir().ancestors().find_map(unix_device_id);
    here.is_some() && here == path.ancestors().find_map(unix_device_id)
}

pub async fn status(ctx: &AppContext) -> Result<Status, String> {
    let problem = Restic::find().await.err();
    let can_repair_restic = problem.is_some() && crate::app_update::can_repair_restic();
    let Some(saved) = read_location(ctx)? else {
        return Ok(Status {
            can_repair_restic,
            location: None,
            problem,
            schedule: schedule::describe(ctx, false),
        });
    };
    let available = is_repository(&saved.path);
    let recovery_key = if saved.key_confirmed {
        None
    } else {
        std::fs::read_to_string(settings_dir(ctx).join(KEY_FILE)).ok()
    };
    Ok(Status {
        can_repair_restic,
        location: Some(Location {
            available,
            same_disk: available && same_disk(ctx, &saved.path),
            path: saved.path,
            recovery_key,
        }),
        problem,
        schedule: schedule::describe(ctx, available),
    })
}

/// Starts keeping backups inside `folder`. Backups already there are joined
/// with their recovery key instead of being replaced.
pub async fn set_up(ctx: &AppContext, folder: &Path, key: Option<&str>) -> Result<SetUp, String> {
    let _only_one = claim(ctx).await?;
    if read_location(ctx)?.is_some() {
        return Err(
            "Encrypted backups are already set up. Disconnect the current location first."
                .to_owned(),
        );
    }
    if !folder.is_absolute() || !folder.is_dir() {
        return Err("Choose a folder that exists on this computer.".to_owned());
    }
    let folder = folder
        .canonicalize()
        .map_err(|err| format!("Could not open that folder: {err}"))?;
    let data_dir = ctx.data_dir();
    let data_dir = data_dir.canonicalize().unwrap_or(data_dir.to_path_buf());
    if folder.starts_with(&data_dir) {
        return Err(
            "Choose a folder outside Pockets' own data, so that both can't be lost together."
                .to_owned(),
        );
    }
    let path = if is_repository(&folder) {
        folder
    } else {
        folder.join(FOLDER_NAME)
    };
    let joining = is_repository(&path);
    let key = match (joining, key) {
        (true, None) => return Ok(SetUp::KeyNeeded),
        (true, Some(typed)) => normalize_key(typed)?,
        (false, _) => new_recovery_key(),
    };
    if !joining && std::fs::read_dir(&path).is_ok_and(|mut dir| dir.next().is_some()) {
        return Err(format!(
            "{} already holds other files. Choose another folder.",
            path.display()
        ));
    }
    let restic = Restic::find().await?;

    let settings = settings_dir(ctx);
    std::fs::create_dir_all(ctx.data_dir())
        .map_err(|err| format!("Could not save the backup settings: {err}"))?;
    if !settings.is_dir() {
        crate::recovery::create_private_dir(&settings)?;
    }
    let key_file = settings.join(KEY_FILE);
    write_private(&key_file, key.as_bytes())?;
    let repo = Repository {
        restic,
        path: path.clone(),
        key_file: key_file.clone(),
    };
    let opened = if joining {
        repo.run_quick(&["cat", "config"]).await
    } else {
        repo.run_quick(&["init"]).await
    };
    let saved = opened.and_then(|_| {
        write_location(
            ctx,
            &SavedLocation {
                version: 1,
                path,
                key_confirmed: joining,
            },
        )
    });
    if let Err(err) = saved {
        let _ = std::fs::remove_file(&key_file);
        return Err(err);
    }
    status(ctx).await.map(SetUp::Ready)
}

/// Records that the recovery key is stored elsewhere, and stops showing it.
pub async fn confirm_key(ctx: &AppContext) -> Result<Status, String> {
    {
        let _only_one = claim(ctx).await?;
        let mut saved = read_location(ctx)?.ok_or(NOT_SET_UP)?;
        saved.key_confirmed = true;
        write_location(ctx, &saved)?;
    }
    status(ctx).await
}

/// Forgets the location and this computer's copy of the key. Backups stay
/// where they are, and open again with the recovery key, so this is refused
/// until the owner has stored that.
pub async fn disconnect(ctx: &AppContext) -> Result<Status, String> {
    {
        let _only_one = claim(ctx).await?;
        if read_location(ctx)?.is_some_and(|saved| !saved.key_confirmed) {
            return Err(
                "Store the recovery key first. Without it, these backups can't be opened again."
                    .to_owned(),
            );
        }
        schedule::forget_results(ctx)?;
        for name in [LOCATION_FILE, KEY_FILE] {
            match std::fs::remove_file(settings_dir(ctx).join(name)) {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                    return Err(format!("Could not remove the backup settings: {err}"));
                }
                _ => {}
            }
        }
    }
    status(ctx).await
}

// ---- restic

fn is_supported(version: &str) -> bool {
    let mut parts = version.split('.').map(|part| part.parse::<u32>().ok());
    matches!((parts.next(), parts.next()), (Some(Some(major)), Some(Some(minor))) if (major, minor) >= MIN_RESTIC)
}

#[derive(Clone)]
struct Restic(PathBuf);

impl Restic {
    /// The copy released with Pockets comes first, then Homebrew's.
    fn candidates() -> Vec<PathBuf> {
        if let Some(chosen) = std::env::var_os("POCKETS_RESTIC") {
            return vec![chosen.into()];
        }
        let mut found = Vec::new();
        let exe = std::env::current_exe().ok();
        let exe = exe.map(|exe| exe.canonicalize().unwrap_or(exe));
        if let Some(dir) = exe.as_deref().and_then(Path::parent) {
            found.push(dir.join(BUNDLED_RESTIC));
        }
        let path = std::env::var_os("PATH").unwrap_or_default();
        found.extend(std::env::split_paths(&path).map(|dir| dir.join("restic")));
        for prefix in ["/opt/homebrew", "/usr/local", "/home/linuxbrew/.linuxbrew"] {
            found.push(Path::new(prefix).join("bin/restic"));
        }
        found
    }

    async fn find() -> Result<Self, String> {
        let bin = Self::candidates()
            .into_iter()
            .find(|path| path.is_absolute() && path.is_file())
            .ok_or(
                "Encrypted backups need restic, which is missing. Run the Pockets installer again, or install it with: brew install restic",
            )?;
        let restic = Self(bin);
        let mut command = restic.command();
        command.args(["version", "--json"]);
        let out = tokio::time::timeout(QUICK, command.output()).await;
        let out = out.ok().and_then(Result::ok).unwrap_or_else(empty_output);
        let version = serde_json::from_slice::<serde_json::Value>(&out.stdout)
            .ok()
            .and_then(|value| value["version"].as_str().map(str::to_owned))
            .unwrap_or_default();
        if !is_supported(&version) {
            return Err(format!(
                "Encrypted backups need restic {}.{} or newer. Update the copy at {}.",
                MIN_RESTIC.0,
                MIN_RESTIC.1,
                restic.0.display()
            ));
        }
        Ok(restic)
    }

    fn command(&self) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(&self.0);
        // The owner's own restic settings must not redirect Pockets' backups.
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("RESTIC_") {
                command.env_remove(name);
            }
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }
}

fn empty_output() -> std::process::Output {
    std::process::Output {
        status: std::process::ExitStatus::default(),
        stdout: Vec::new(),
        stderr: Vec::new(),
    }
}

const NOT_SET_UP: &str = "Choose where encrypted backups should go first.";

fn unavailable(path: &Path) -> String {
    format!(
        "The backup location {} is not available. Connect the drive it is on, then try again.",
        path.display()
    )
}

fn unix_now() -> u64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    now.map_or(0, |elapsed| elapsed.as_secs())
}

struct Repository {
    restic: Restic,
    path: PathBuf,
    key_file: PathBuf,
}

impl Repository {
    /// The location in use. Never creates one: a missing folder means that its
    /// drive is not connected.
    fn saved(ctx: &AppContext, restic: Restic) -> Result<Self, String> {
        let saved = read_location(ctx)?.ok_or(NOT_SET_UP)?;
        if !is_repository(&saved.path) {
            return Err(unavailable(&saved.path));
        }
        Ok(Self {
            restic,
            path: saved.path,
            key_file: std::path::absolute(settings_dir(ctx).join(KEY_FILE))
                .map_err(|err| format!("Could not resolve the recovery key file: {err}"))?,
        })
    }

    #[cfg(test)]
    fn open(ctx: &AppContext) -> Result<Self, String> {
        let bin = Restic::candidates().into_iter().find(|path| path.is_file());
        Self::saved(ctx, Restic(bin.unwrap_or_default()))
    }

    fn command(&self, args: &[&str]) -> tokio::process::Command {
        let mut command = self.restic.command();
        command
            .arg("--repo")
            .arg(&self.path)
            .arg("--password-file")
            .arg(&self.key_file)
            // Everything is on a local disk, so a cache would only take space.
            .args(["--no-cache", "--json"])
            .args(args);
        command
    }

    fn failure(&self, out: &std::process::Output) -> String {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let message = stderr
            .lines()
            .rev()
            .find_map(|line| {
                let value: serde_json::Value = serde_json::from_str(line).ok()?;
                value["message"]
                    .as_str()
                    .or(value["error"]["message"].as_str())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| stderr.trim().to_owned());
        let message = message.trim_start_matches("Fatal: ").trim();
        match out.status.code() {
            Some(10) => unavailable(&self.path),
            Some(12) => "That recovery key does not open the backups in this folder.".to_owned(),
            Some(11) => {
                "Another computer is using this backup location. Try again when it has finished."
                    .to_owned()
            }
            _ if message.contains("no space left") => {
                "The backup location is full. Free up some space there, then try again.".to_owned()
            }
            _ => format!(
                "restic could not finish: {}",
                message.chars().take(400).collect::<String>()
            ),
        }
    }

    async fn run_quick(&self, args: &[&str]) -> Result<Vec<u8>, String> {
        let output = self.command(args).output();
        let out = tokio::time::timeout(QUICK, output)
            .await
            .map_err(|_| "The backup location did not respond in time.".to_owned())?
            .map_err(|err| format!("restic could not be started: {err}"))?;
        if !out.status.success() {
            return Err(self.failure(&out));
        }
        Ok(out.stdout)
    }

    /// Stores `file`, which must be called [`BACKUP_FILE`], and returns how
    /// many bytes that added.
    async fn save(
        &self,
        file: &Path,
        pocket_id: &str,
        pocket_name: &str,
        automatic: bool,
        cancel: &CancelToken,
    ) -> Result<u64, String> {
        use base64::Engine as _;
        // Tags cannot hold commas, and names can hold anything.
        let name = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(pocket_name);
        let tags = [
            format!("pending:{pocket_id}"),
            format!("name:{name}"),
            format!("at:{}", unix_now()),
        ];
        let mut command = self.command(&["backup", "--host", "pockets"]);
        for tag in &tags {
            command.args(["--tag", tag]);
        }
        command
            .arg(BACKUP_FILE)
            .current_dir(file.parent().ok_or("The backup has no folder.")?);
        let out = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(BACKUP_EXPORT_CANCELLED.to_owned()),
            out = command.output() => {
                out.map_err(|err| format!("restic could not be started: {err}"))?
            }
        };
        if !out.status.success() {
            return Err(self.failure(&out));
        }
        let summary = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|value| value["message_type"] == "summary")
            .ok_or("restic did not confirm that the backup was saved.")?;
        let id = summary["snapshot_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or("restic did not return a snapshot ID.")?;
        let added = summary["data_added_packed"]
            .as_u64()
            .ok_or("Missing backup size.")?;
        tokio::select! {
            _ = cancel.cancelled() => return Err(BACKUP_EXPORT_CANCELLED.to_owned()),
            result = self.verify_saved(file, id) => result?,
        }
        // Only publish verified snapshots. A crash or failed read-back leaves
        // no pocket: tag for either listing or retention to pick up.
        let mut published = format!("pocket:{pocket_id}");
        if automatic {
            published.push(',');
            published.push_str(schedule::AUTOMATIC);
        }
        self.run_quick(&["tag", "--remove", &tags[0], "--add", &published, id])
            .await?;
        Ok(added)
    }

    /// A successful save can reference a previously damaged chunk. Compare
    /// the actual decrypted bytes with the export before recording success.
    async fn verify_saved(&self, file: &Path, id: &str) -> Result<(), String> {
        use tokio::io::AsyncReadExt;
        const FAILED: &str = "The new backup could not be verified. Keep earlier backups and check the backup drive.";
        let mut original = tokio::fs::File::open(file).await.map_err(|_| FAILED)?;
        let mut child = self
            .command(&["dump", id, "/pocket.tar"])
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| FAILED)?;
        let mut restored = child.stdout.take().ok_or(FAILED)?;
        let mut actual = vec![0; 64 * 1024];
        let mut expected = vec![0; actual.len()];
        loop {
            let count = restored.read(&mut actual).await.map_err(|_| FAILED)?;
            if count == 0 {
                break;
            }
            original
                .read_exact(&mut expected[..count])
                .await
                .map_err(|_| FAILED)?;
            if actual[..count] != expected[..count] {
                return Err(FAILED.into());
            }
        }
        if !child.wait().await.map_err(|_| FAILED)?.success()
            || original
                .read(&mut expected[..1])
                .await
                .map_err(|_| FAILED)?
                != 0
        {
            return Err(FAILED.into());
        }
        Ok(())
    }

    /// Every backup Pockets made here, newest first. Reading needs no lock, so
    /// this also works during a clean-up.
    async fn list(&self) -> Result<Vec<EncryptedBackup>, String> {
        let json = self.run_quick(&["snapshots", "--no-lock"]).await?;
        let snapshots: Vec<Snapshot> = serde_json::from_slice(&json)
            .map_err(|err| format!("The list of backups could not be read: {err}"))?;
        // restic lists them oldest first.
        Ok(snapshots
            .into_iter()
            .rev()
            .filter_map(Snapshot::read)
            .collect())
    }

    /// Writes a stored backup to the new file `out`.
    async fn read_back(&self, backup: &EncryptedBackup, out: &Path) -> Result<(), String> {
        use std::os::unix::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(out)
            .map_err(|err| format!("Could not make room for the backup: {err}"))?;
        let path = format!("/{BACKUP_FILE}");
        let mut command = self.command(&["dump", "--no-lock", &backup.id, &path]);
        // Not `output()`, which would capture the backup instead.
        let finished = match command.stdout(file).spawn() {
            Ok(child) => child.wait_with_output().await,
            Err(err) => Err(err),
        };
        let failed = match finished {
            Err(err) => format!("restic could not be started: {err}"),
            Ok(done) if !done.status.success() => self.failure(&done),
            Ok(_) if std::fs::metadata(out).map(|meta| meta.len()).ok() == Some(backup.bytes) => {
                return Ok(());
            }
            Ok(_) => "The backup could not be read back completely.".to_owned(),
        };
        let _ = std::fs::remove_file(out);
        Err(failed)
    }
}

#[derive(Deserialize)]
struct Snapshot {
    id: String,
    #[serde(default)]
    tags: Vec<String>,
    summary: Option<Summary>,
}

#[derive(Deserialize)]
struct Summary {
    total_bytes_processed: u64,
}

impl Snapshot {
    /// `None` for anything Pockets did not make.
    fn read(self) -> Option<EncryptedBackup> {
        use base64::Engine as _;
        let tag = |prefix| self.tags.iter().find_map(|tag| tag.strip_prefix(prefix));
        let pocket_id = tag("pocket:")?.to_owned();
        crate::projects::validate_project_id(&pocket_id).ok()?;
        let name = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(tag("name:")?)
            .ok()?;
        let summary = self.summary?;
        Some(EncryptedBackup {
            pocket_name: String::from_utf8(name).ok()?,
            created_at_seconds: tag("at:")?.parse().ok()?,
            bytes: summary.total_bytes_processed,
            automatic: self.tags.iter().any(|tag| tag == schedule::AUTOMATIC),
            id: self.id,
            pocket_id,
        })
    }
}

// ---- Backing up and restoring Pockets

pub async fn list(ctx: &AppContext) -> Result<Vec<EncryptedBackup>, String> {
    Repository::saved(ctx, Restic::find().await?)?.list().await
}

/// Backs up a whole Pocket. It stops only while its data is copied, and is
/// running again before the slower encryption begins.
pub async fn back_up(
    ctx: &AppContext,
    id: String,
    cancel: CancelToken,
) -> Result<BackedUp, String> {
    let _only_one = claim(ctx).await?;
    let started = unix_now();
    let made = back_up_now(ctx, &id, &cancel, false).await?;
    // A partial manual export must not delay the next complete backup.
    if made.note.is_none() {
        if let Err(err) = schedule::succeeded(ctx, &id, started, made.warning.clone()) {
            eprintln!("encrypted backup: {err}");
        }
    }
    Ok(made)
}

/// The caller has claimed the location.
async fn back_up_now(
    ctx: &AppContext,
    id: &str,
    cancel: &CancelToken,
    automatic: bool,
) -> Result<BackedUp, String> {
    let _running = ctx.encrypted_backups.begin(
        Running::BackUp {
            pocket_id: id.to_owned(),
        },
        cancel.clone(),
    );
    // Everything that could refuse comes before the Pocket is interrupted.
    let repo = Repository::saved(ctx, Restic::find().await?)?;
    // Clears only locks whose owner is gone, such as a cancelled backup.
    repo.run_quick(&["unlock"]).await?;
    let name = ctx.store().load(id)?.manifest.metadata.name;

    let staging = crate::whole_pocket::Staging::create(&ctx.staging_dir()?)?;
    let file = staging.0.join(BACKUP_FILE);
    let export = project_lifecycle::export_backup_to_path_cancellable(
        ctx,
        id.to_owned(),
        BackupContents::WholePocket,
        &file,
        cancel.clone(),
    )
    .await
    .map_err(|err| match err {
        BackupExportError::Cancelled => BACKUP_EXPORT_CANCELLED.to_owned(),
        BackupExportError::Failed(message) => message,
    })?;
    let added_bytes = repo
        .save(&file, id, &name, automatic, cancel)
        .await
        .map_err(|err| match &export.restart_warning {
            Some(warning) if err != BACKUP_EXPORT_CANCELLED => format!("{err} {warning}"),
            _ => err,
        })?;
    Ok(BackedUp {
        added_bytes,
        warning: export.restart_warning,
        note: export.note,
    })
}

/// The operation the user confirmed, independent of later changes on disk.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum RestoreMode {
    Add,
    Replace,
}

fn check_target(
    ctx: &AppContext,
    expected: &str,
    actual: &str,
    mode: RestoreMode,
) -> Result<(), String> {
    crate::projects::validate_project_id(expected)?;
    let exists = ctx
        .store()
        .root()
        .join(expected)
        .try_exists()
        .map_err(|e| format!("Cannot check the destination Pocket: {e}"))?;
    if expected != actual || exists != (mode == RestoreMode::Replace) {
        return Err(
            "The destination Pocket changed. Refresh and confirm the restore again.".into(),
        );
    }
    Ok(())
}

pub async fn restore(
    ctx: &AppContext,
    backup_id: &str,
    expected: &str,
    mode: RestoreMode,
) -> Result<Restored, String> {
    let _only_one = claim(ctx).await?;
    let _running = ctx
        .encrypted_backups
        .begin(Running::Restore, CancelToken::new());
    let repo = Repository::saved(ctx, Restic::find().await?)?;
    let backup = repo
        .list()
        .await?
        .into_iter()
        .find(|backup| backup.id == backup_id)
        .ok_or("That backup is no longer in the backup location.")?;
    let staging_dir = ctx.staging_dir()?;
    // The decrypted file and its unpacked contents exist side by side.
    let needed = backup.bytes.saturating_mul(2);
    if crate::data_snapshots::free_bytes(&staging_dir).is_some_and(|free| free < needed) {
        return Err(format!(
            "Restoring this backup needs {} MiB of free disk space here.",
            needed.div_ceil(1024 * 1024)
        ));
    }
    let staging = crate::whole_pocket::Staging::create(&staging_dir)?;
    let file = staging.0.join(BACKUP_FILE);
    repo.read_back(&backup, &file).await?;

    let name = Some("the encrypted backup".to_owned());
    let id = backup.pocket_id;
    check_target(ctx, expected, &id, mode)?;
    if mode == RestoreMode::Add {
        // Placement repeats the existence check under the lifecycle lock.
        let added =
            project_lifecycle::add_expected_pocket(ctx, &file, name, Some(expected)).await?;
        return Ok(Restored::Added(added));
    }
    let check = project_lifecycle::check_project_recovery(ctx, id.clone()).await?;
    let restored = if check.needed {
        let from = RecoverFrom::Backup {
            path: file.clone(),
            display_name: name,
        };
        project_lifecycle::recover_project(ctx, id, from).await?
    } else {
        project_lifecycle::restore_project_data_from_path(ctx, id, &file, name).await?
    };
    Ok(Restored::Data(restored))
}

#[cfg(test)]
#[path = "encrypted_backup_tests.rs"]
mod tests;
