//! Opt-in live coverage of backup export, restore and crash recovery on real
//! Podman and Docker, for a v1 Pocket with a busy SQLite database and a v2 Pocket with
//! PostgreSQL. Each uses a fresh project UUID and a temporary data directory.
//!
//! Cleanup is scoped to those UUIDs and deliberately avoids `delete_project`:
//! deleting from an isolated store also withdraws the host's Tailscale
//! launcher route, which belongs to the user's real installation.
//!
//! Run with:
//! `cargo test -p pockets-core --lib backup_recovery_live -- --ignored --nocapture --test-threads=1`

use super::*;

use crate::backup_v2;
use crate::engine::{ContainerRuntime, EngineKind};
use crate::orchestrator;
use crate::AppContext;

/// Commits batches to a WAL database until its container stops.
const WRITER: &str = r#"
const { DatabaseSync } = require('node:sqlite');
const { randomBytes } = require('node:crypto');
const db = new DatabaseSync('/data/app.db');
db.exec('PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000; CREATE TABLE IF NOT EXISTS rows(batch INT, body BLOB); CREATE TABLE IF NOT EXISTS ledger(batch INTEGER PRIMARY KEY)');
let n = db.prepare('SELECT coalesce(max(batch),0) n FROM ledger').get().n;
const row = db.prepare('INSERT INTO rows VALUES (?,?)'), batch = db.prepare('INSERT INTO ledger VALUES (?)');
setInterval(() => {
  n++;
  db.exec('BEGIN');
  for (let i = 0; i < 20; i++) row.run(n, randomBytes(4096));
  batch.run(n);
  db.exec('COMMIT');
}, 5);
"#;

/// Prints the committed batch count, or fails if the database is damaged.
const CHECK: &str = r#"
const { DatabaseSync } = require('node:sqlite');
const db = new DatabaseSync('/data/app.db');
db.exec('PRAGMA busy_timeout=5000; BEGIN');
const ok = db.prepare('PRAGMA integrity_check').get().integrity_check;
const n = db.prepare('SELECT count(*) n FROM ledger').get().n;
const rows = db.prepare('SELECT count(*) n FROM rows').get().n;
if (ok !== 'ok' || rows !== n * 20) { console.error(ok, n, rows); process.exit(1); }
console.log(n);
"#;

struct Live {
    ctx: AppContext,
    rt: ContainerRuntime,
    bin: PathBuf,
    id: String,
    temp: tempfile::TempDir,
}

impl Live {
    async fn import(engine: EngineKind, fixture: &Path) -> Result<Self, String> {
        let (rt, _) = crate::engine::resolve_runtime(engine).await?;
        let temp = tempfile::Builder::new()
            .prefix("pockets-backup-live-")
            .tempdir_in("/private/tmp")
            .map_err(|err| format!("temporary data directory: {err}"))?;
        let ctx = AppContext::new(temp.path().to_path_buf());
        crate::engine::set_default_engine(ctx.data_dir(), engine).await?;
        let id = source::import_project(&ctx.store(), fixture)?.id;
        eprintln!("[backup_recovery_live] {engine:?} fixture {id}");
        Ok(Self {
            ctx,
            bin: rt.binary().to_path_buf(),
            rt,
            id,
            temp,
        })
    }

    async fn exec(&self, container: &str, args: &[&str]) -> Result<String, String> {
        let mut command = vec!["exec", container];
        command.extend(args);
        let output = runtime::run(&self.bin, &command).await?;
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    /// Changes whenever the container is stopped, restarted or recreated.
    async fn incarnation(&self, container: &str) -> Result<String, String> {
        let format = "{{.Id}} {{.State.StartedAt}} {{.State.Running}}";
        let output = runtime::run(&self.bin, &["inspect", "--format", format, container]).await?;
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    async fn start(&self) -> Result<String, String> {
        let view = project_lifecycle::start_project(&self.ctx, self.id.clone()).await?;
        // A full start reports the friendly `<slug>.localhost` address.
        let port = view
            .status
            .url
            .as_deref()
            .and_then(|url| url.rsplit(':').next());
        match port {
            Some(port) if view.ready => Ok(format!("http://127.0.0.1:{port}")),
            _ => Err(format!("the Pocket is not ready: {}", view.status.message)),
        }
    }

    async fn export(&self, name: &str) -> Result<PathBuf, String> {
        let path = self.temp.path().join(name);
        // Without a size, a backup that is too large is found out too late.
        let store = self.ctx.store();
        let project = store.load(&self.id)?;
        let engine = project.effective_runtime_binding().engine;
        let (rt, _) = crate::engine::resolve_runtime(engine).await?;
        match crate::recovery::data_bytes(&store, &rt, &project).await {
            Some(bytes) if bytes > 0 => {
                eprintln!("[backup_recovery_live] {engine:?} measured {bytes} bytes")
            }
            other => return Err(format!("{engine:?} could not measure the data: {other:?}")),
        }
        let started = std::time::Instant::now();
        let export =
            project_lifecycle::export_project_data_to_path(&self.ctx, self.id.clone(), &path)
                .await?;
        if let Some(warning) = export.restart_warning {
            return Err(format!("export did not resume the Pocket: {warning}"));
        }
        eprintln!(
            "[backup_recovery_live] exported {} ({} bytes) in {:?}, Pocket resumed",
            export.file_name,
            std::fs::metadata(&path)
                .map_err(|err| err.to_string())?
                .len(),
            started.elapsed()
        );
        Ok(path)
    }

    async fn restore(&self, archive: &Path) -> Result<(), String> {
        let restored = project_lifecycle::restore_project_data_from_path(
            &self.ctx,
            self.id.clone(),
            archive,
            None,
        )
        .await?;
        if restored.status.status.state != PocketState::Stopped {
            return Err("a restored Pocket must stay stopped".to_owned());
        }
        Ok(())
    }

    /// Undoes the last restore through its preview, as the dashboard does.
    async fn undo(&self) -> Result<(), String> {
        let snapshots =
            project_lifecycle::list_project_data_snapshots(&self.ctx, self.id.clone()).await?;
        let copies: Vec<_> = snapshots.iter().filter(|entry| entry.undo).collect();
        let [copy] = copies[..] else {
            return Err(format!("expected one undo copy, got {snapshots:?}"));
        };
        let preview = project_lifecycle::preview_project_data_snapshot(
            &self.ctx,
            self.id.clone(),
            copy.id.clone(),
        )
        .await?;
        eprintln!("[backup_recovery_live] undoing with {preview:?}");
        let undone = project_lifecycle::restore_project_data_snapshot(
            &self.ctx,
            self.id.clone(),
            copy.id.clone(),
        )
        .await?;
        if !undone.undo_saved {
            return Err("an undo must be undoable too".to_owned());
        }
        Ok(())
    }

    /// Unreadable settings must refuse the export without interrupting anything.
    async fn refuses_without_settings(&self, container: &str) -> Result<(), String> {
        let dir = self.temp.path().join("runtime-secrets");
        let path = dir.join(format!("{}__installed.json", self.id));
        let saved = std::fs::read(&path).ok();
        std::fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
        std::fs::write(&path, "{").map_err(|err| err.to_string())?;
        let before = self.incarnation(container).await?;
        let result = self.export("refused.tar").await;
        let after = self.incarnation(container).await?;
        match saved {
            Some(bytes) => std::fs::write(&path, bytes),
            None => std::fs::remove_file(&path),
        }
        .map_err(|err| err.to_string())?;
        if !matches!(&result, Err(err) if err.contains("left running")) {
            return Err(format!("export should be refused, got {result:?}"));
        }
        if before != after || !after.ends_with("true") {
            return Err(format!("the container was disturbed: {before} -> {after}"));
        }
        eprintln!("[backup_recovery_live] unreadable settings refused, container undisturbed");
        Ok(())
    }

    /// Kills a restore `delay` after it starts replacing data, then recovers
    /// the way a freshly started daemon does.
    async fn interrupt_and_recover(&self, archive: &Path, delay: Duration) -> Result<(), String> {
        let store = self.ctx.store();
        let applying = async {
            loop {
                if let Ok(Some(tx)) = backup_v2::read_tx_journal(&store, &self.id) {
                    if tx.phase == backup_v2::TxPhase::Applying {
                        tokio::time::sleep(delay).await;
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        tokio::select! {
            result = self.restore(archive) => {
                return Err(format!("the restore ended before it was killed: {result:?}"));
            }
            () = applying => {}
        }
        if self.export("blocked.tar").await.is_ok() {
            return Err("an unrecovered Pocket must refuse a backup".to_owned());
        }
        let restarted = AppContext::new(self.temp.path().to_path_buf());
        let notes = backup_v2::recover_interrupted_transactions(&restarted).await;
        if !notes.is_empty() {
            return Err(format!("startup recovery failed: {notes:?}"));
        }
        backup_v2::require_recovered(&store, &self.id)?;
        eprintln!("[backup_recovery_live] restore killed {delay:?} into replacement, recovered");
        Ok(())
    }
}

/// Makes the test Pocket look like one copied over from another computer: its
/// records name another engine, and this one has neither its data nor the
/// images it was built from.
async fn move_to_new_machine(live: &Live, v2: bool) -> Result<(), String> {
    let problems = if v2 {
        cleanup_v2(live).await
    } else {
        cleanup_v1(live).await
    };
    if !problems.is_empty() {
        return Err(format!("could not clear the old machine: {problems:?}"));
    }
    let store = live.ctx.store();
    let mut project = store.load(&live.id)?;
    let binding = project
        .runtime_binding
        .as_mut()
        .ok_or("an installed Pocket must record its engine")?;
    binding.instance_id = Some("another-computer".to_owned());
    // Public images are shared with real Pockets, so name ones that are absent.
    let gone = format!("sha256:{}", "e".repeat(64));
    project.built_image_id = Some(gone.clone());
    let installed = project.installed.as_mut().ok_or("not installed")?;
    installed.image_id.clone_from(&gone);
    for image in installed.service_images.values_mut() {
        image.clone_from(&gone);
    }
    store.save(&project)?;
    if live.start().await.is_ok() {
        return Err("a Pocket from another computer must not start by itself".to_owned());
    }
    Ok(())
}

/// Recovers the way the dashboard does: a refused empty start, then a backup.
async fn recover(live: &Live, archive: &Path) -> Result<(), String> {
    let check = project_lifecycle::check_project_recovery(&live.ctx, live.id.clone()).await?;
    if !check.needed || check.data != crate::recovery::DataState::Missing {
        return Err(format!("recovery should be needed: {check:?}"));
    }
    let from = |from| project_lifecycle::recover_project(&live.ctx, live.id.clone(), from);
    let empty = project_lifecycle::RecoverFrom::Current { allow_empty: false };
    if from(empty).await.is_ok() {
        return Err("recovery must not start empty unless told to".to_owned());
    }
    let started = std::time::Instant::now();
    let backup = project_lifecycle::RecoverFrom::Backup {
        path: archive.to_path_buf(),
        display_name: None,
    };
    let recovered = from(backup).await?;
    if recovered.status.status.state != PocketState::Stopped
        || !recovered.missing_volumes.is_empty()
    {
        return Err(format!("unexpected recovery result: {recovered:?}"));
    }
    let check = project_lifecycle::check_project_recovery(&live.ctx, live.id.clone()).await?;
    if check.needed {
        return Err("a recovered Pocket must not need recovering again".to_owned());
    }
    eprintln!(
        "[backup_recovery_live] recovered in {:?}",
        started.elapsed()
    );
    Ok(())
}

async fn drive_new_machine_v1(live: &Live) -> Result<(), String> {
    creation::build_project(&live.ctx, live.id.clone()).await?;
    live.start().await?;
    let container = format!("pockets-project-{}", live.id);
    live.exec(&container, &["sh", "-c", "echo kept > /data/note"])
        .await?;
    let archive = live.export("moved-v1.tar").await?;
    move_to_new_machine(live, false).await?;
    recover(live, &archive).await?;
    live.start().await?;
    match live
        .exec(&container, &["cat", "/data/note"])
        .await?
        .as_str()
    {
        "kept" => Ok(()),
        other => Err(format!("the recovered data is wrong: {other:?}")),
    }
}

async fn drive_new_machine_v2(live: &Live) -> Result<(), String> {
    set_password(live).await?;
    creation::build_project(&live.ctx, live.id.clone()).await?;
    live.start().await?;
    let database = orchestrator::service_container_name(&live.id, "database");
    let sql = |query: &'static str| {
        let database = &database;
        async move {
            let args = ["psql", "-U", "pockets", "-d", "finance", "-tAc", query];
            live.exec(database, &args).await
        }
    };
    let count = "SELECT count(*) FROM ledger";
    sql("CREATE TABLE ledger AS SELECT g AS id FROM generate_series(1, 5000) g").await?;
    let archive = live.export("moved-v2.tar").await?;
    move_to_new_machine(live, true).await?;
    recover(live, &archive).await?;
    live.start().await?;
    if sql(count).await? != "5000" {
        return Err("the recovered PostgreSQL data is wrong".to_owned());
    }
    // An engine that only lost its images rebuilds them on the next start.
    project_lifecycle::stop_project(&live.ctx, live.id.clone()).await?;
    let store = live.ctx.store();
    let mut project = store.load(&live.id)?;
    let gone = format!("sha256:{}", "e".repeat(64));
    let installed = project.installed.as_mut().ok_or("not installed")?;
    for image in installed.service_images.values_mut() {
        image.clone_from(&gone);
    }
    store.save(&project)?;
    live.start().await?;
    if sql(count).await? != "5000" {
        return Err("rebuilding missing images lost PostgreSQL data".to_owned());
    }
    eprintln!("[backup_recovery_live] missing service images were rebuilt on start");
    Ok(())
}

/// Backs the whole Pocket up, clears it off the engine and brings it back in an
/// empty Pockets data folder. The returned setup owns whatever is left.
async fn relocate_whole(live: &Live, v2: bool) -> Result<Live, String> {
    let path = live.temp.path().join("whole.tar");
    let export = project_lifecycle::export_backup_to_path_cancellable(
        &live.ctx,
        live.id.clone(),
        project_lifecycle::BackupContents::WholePocket,
        &path,
        crate::CancelToken::new(),
    )
    .await
    .map_err(|err| format!("{err:?}"))?;
    if let Some(warning) = export.restart_warning.or(export.note) {
        return Err(format!("unexpected backup warning: {warning}"));
    }
    let again = project_lifecycle::add_pocket_from_backup(&live.ctx, &path, None).await;
    if !matches!(&again, Err(err) if err.contains("already here")) {
        return Err(format!("an existing Pocket was not protected: {again:?}"));
    }
    let problems = if v2 {
        cleanup_v2(live).await
    } else {
        cleanup_v1(live).await
    };
    if !problems.is_empty() {
        return Err(format!("could not clear the old setup: {problems:?}"));
    }
    let temp = tempfile::Builder::new()
        .prefix("pockets-backup-live-")
        .tempdir_in("/private/tmp")
        .map_err(|err| err.to_string())?;
    let moved = Live {
        ctx: AppContext::new(temp.path().to_path_buf()),
        rt: live.rt.clone(),
        bin: live.bin.clone(),
        id: live.id.clone(),
        temp,
    };
    crate::engine::set_default_engine(moved.ctx.data_dir(), live.rt.kind()).await?;
    let started = std::time::Instant::now();
    let added = project_lifecycle::add_pocket_from_backup(&moved.ctx, &path, None).await?;
    eprintln!(
        "[backup_recovery_live] whole Pocket back in {:?} from {} bytes: {:?}",
        started.elapsed(),
        std::fs::metadata(&path).map_or(0, |meta| meta.len()),
        added.problem
    );
    // The ordinary restore also accepts the whole-Pocket file.
    if added.problem.is_none() {
        moved.restore(&path).await?;
    }
    Ok(moved)
}

/// Lets the schedule back a running Pocket up: first with Pockets closing
/// halfway, which must leave the Pocket running and the backup still due.
/// A Pocket that has no data yet is backed up daily without a complaint.
async fn back_up_without_data(live: &Live) -> Result<(), String> {
    use crate::encrypted_backups::{self as encrypted, schedule};
    project_lifecycle::reset_project_data(&live.ctx, live.id.clone()).await?;
    let settings = live.ctx.data_dir().join("encrypted-backups/schedule.json");
    std::fs::remove_file(settings).map_err(|err| err.to_string())?;
    schedule::set_automatic(&live.ctx, &live.id, true).await?;
    let before = encrypted::list(&live.ctx).await?.len();
    schedule::tick(&live.ctx, &crate::CancelToken::new()).await;
    let done = encrypted::status(&live.ctx).await?.schedule;
    let count = encrypted::list(&live.ctx).await?.len();
    if done.needs_attention || count != before + 1 {
        return Err(format!(
            "no data was taken for a failure: {done:?}, {count}"
        ));
    }
    live.start().await.map(|_| ())
}

async fn back_up_on_schedule(live: &Live) -> Result<(), String> {
    use crate::encrypted_backups::{self as encrypted, schedule};
    // Forgets the manual backups, so that one is due.
    encrypted::confirm_key(&live.ctx).await?;
    let settings = live.ctx.data_dir().join("encrypted-backups/schedule.json");
    std::fs::remove_file(settings).map_err(|err| err.to_string())?;
    schedule::set_automatic(&live.ctx, &live.id, true).await?;
    let before = encrypted::list(&live.ctx).await?.len();

    let stop = crate::CancelToken::new();
    let closing = async {
        tokio::time::sleep(Duration::from_millis(700)).await;
        stop.cancel();
    };
    tokio::join!(schedule::tick(&live.ctx, &stop), closing);
    let closed = encrypted::status(&live.ctx).await?.schedule;
    let status = project_lifecycle::project_status(&live.ctx, live.id.clone()).await?;
    let count = encrypted::list(&live.ctx).await?.len();
    if closed.needs_attention || !status.ready || count != before {
        return Err(format!("closing left a mess: {closed:?}, {count} backups"));
    }

    schedule::tick(&live.ctx, &crate::CancelToken::new()).await;
    let done = encrypted::status(&live.ctx).await?.schedule;
    let status = project_lifecycle::project_status(&live.ctx, live.id.clone()).await?;
    let all = encrypted::list(&live.ctx).await?;
    let checked = done.check.as_ref().is_some_and(|c| c.problem.is_none());
    if done.needs_attention || !checked || !status.ready {
        return Err(format!("the schedule did not finish cleanly: {done:?}"));
    }
    if all.len() != before + 1 || !all[0].automatic {
        return Err(format!("no automatic backup was added: {all:?}"));
    }
    Ok(())
}

/// Backs a Pocket up to an encrypted folder, puts its data back, then brings
/// the Pocket back on a "new computer" that has only the recovery key.
async fn relocate_encrypted(live: &Live, v2: bool) -> Result<Live, String> {
    use crate::encrypted_backups::{self as encrypted, Restored, SetUp};
    let drive = tempfile::Builder::new()
        .prefix("pockets-drive-live-")
        .tempdir_in("/private/tmp")
        .map_err(|err| err.to_string())?;
    let SetUp::Ready(ready) = encrypted::set_up(&live.ctx, drive.path(), None).await? else {
        return Err("a new location asked for a key".to_owned());
    };
    let key = ready.location.and_then(|location| location.recovery_key);
    let key = key.ok_or("no recovery key was shown")?;

    for round in ["first", "second"] {
        let started = std::time::Instant::now();
        let token = crate::CancelToken::new();
        let made = encrypted::back_up(&live.ctx, live.id.clone(), token).await?;
        eprintln!(
            "[backup_recovery_live] {round} encrypted backup in {:?}, added {} bytes",
            started.elapsed(),
            made.added_bytes
        );
        let status = project_lifecycle::project_status(&live.ctx, live.id.clone()).await?;
        if made.warning.is_some() || !status.ready {
            return Err(format!("the Pocket is not running again: {made:?}"));
        }
    }
    back_up_on_schedule(live).await?;
    let newest = encrypted::list(&live.ctx).await?.remove(0);
    back_up_without_data(live).await?;
    match encrypted::restore(
        &live.ctx,
        &newest.id,
        &newest.pocket_id,
        encrypted::RestoreMode::Replace,
    )
    .await?
    {
        Restored::Data(result) if result.undo_saved => {}
        other => return Err(format!("the data was not put back: {other:?}")),
    }

    let problems = if v2 {
        cleanup_v2(live).await
    } else {
        cleanup_v1(live).await
    };
    if !problems.is_empty() {
        return Err(format!("could not clear the old setup: {problems:?}"));
    }
    let temp = tempfile::Builder::new()
        .prefix("pockets-backup-live-")
        .tempdir_in("/private/tmp")
        .map_err(|err| err.to_string())?;
    let moved = Live {
        ctx: AppContext::new(temp.path().to_path_buf()),
        rt: live.rt.clone(),
        bin: live.bin.clone(),
        id: live.id.clone(),
        temp,
    };
    crate::engine::set_default_engine(moved.ctx.data_dir(), live.rt.kind()).await?;
    encrypted::set_up(&moved.ctx, drive.path(), Some(&key)).await?;
    match encrypted::restore(
        &moved.ctx,
        &newest.id,
        &newest.pocket_id,
        encrypted::RestoreMode::Add,
    )
    .await?
    {
        Restored::Added(added) if added.problem.is_none() => Ok(moved),
        other => Err(format!("the Pocket did not come back: {other:?}")),
    }
}

async fn secrets(live: &Live) -> Result<crate::runtime_env::Values, String> {
    let installed = crate::runtime_settings::Environment::Installed;
    crate::runtime_settings::launch_values(&live.ctx.store(), &live.id, installed).await
}

async fn verify_whole(engine: EngineKind, encrypted: bool) {
    let _ports = local_sites::lock_live_test_ports().unwrap();
    let live = Live::import(engine, &example_dir()).await.unwrap();
    let container = format!("pockets-project-{}", live.id);
    let mut moved = None;
    let outcome = async {
        creation::build_project(&live.ctx, live.id.clone()).await?;
        live.start().await?;
        let note = ["sh", "-c", "echo kept > /data/note"];
        live.exec(&container, &note).await?;
        let moved = moved.insert(if encrypted {
            relocate_encrypted(&live, false).await?
        } else {
            relocate_whole(&live, false).await?
        });
        moved.start().await?;
        match moved.exec(&container, &["cat", "/data/note"]).await? {
            note if note == "kept" => Ok(()),
            other => Err(format!("the recovered data is wrong: {other:?}")),
        }
    }
    .await;
    finish(outcome, cleanup_v1(moved.as_ref().unwrap_or(&live)).await);

    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/postgres-backup-demo");
    let live = Live::import(engine, &fixture).await.unwrap();
    let database = orchestrator::service_container_name(&live.id, "database");
    let mut moved = None;
    let outcome = async {
        set_password(&live).await?;
        creation::build_project(&live.ctx, live.id.clone()).await?;
        live.start().await?;
        let sql = ["psql", "-U", "pockets", "-d", "finance", "-tAc"];
        let create = "CREATE TABLE ledger AS SELECT g AS id FROM generate_series(1, 5000) g";
        live.exec(&database, &[&sql[..], &[create]].concat())
            .await?;
        let before = secrets(&live).await?;
        let moved = moved.insert(if encrypted {
            relocate_encrypted(&live, true).await?
        } else {
            relocate_whole(&live, true).await?
        });
        if before.is_empty() || secrets(moved).await? != before {
            return Err("the secrets did not come back".to_owned());
        }
        moved.start().await?;
        let count = "SELECT count(*) FROM ledger";
        match moved
            .exec(&database, &[&sql[..], &[count]].concat())
            .await?
        {
            rows if rows == "5000" => Ok(()),
            rows => Err(format!("the recovered PostgreSQL data is wrong: {rows}")),
        }
    }
    .await;
    finish(outcome, cleanup_v2(moved.as_ref().unwrap_or(&live)).await);
}

#[tokio::test]
#[ignore = "requires Podman; builds isolated fixtures"]
async fn podman_whole_pocket_recovery() {
    verify_whole(EngineKind::Podman, false).await;
}

#[tokio::test]
#[ignore = "requires Podman and restic; builds isolated fixtures"]
async fn podman_encrypted_backup_recovery() {
    verify_whole(EngineKind::Podman, true).await;
}

#[tokio::test]
#[ignore = "requires Docker; builds isolated fixtures"]
async fn docker_whole_pocket_recovery() {
    verify_whole(EngineKind::Docker, false).await;
}

#[tokio::test]
#[ignore = "requires Docker and restic; builds isolated fixtures"]
async fn docker_encrypted_backup_recovery() {
    verify_whole(EngineKind::Docker, true).await;
}

fn finish(outcome: Result<(), String>, problems: Vec<String>) {
    assert!(
        outcome.is_ok() && problems.is_empty(),
        "outcome: {outcome:?}; cleanup: {problems:?}"
    );
}

async fn drive_v1(live: &Live) -> Result<(), String> {
    creation::build_project(&live.ctx, live.id.clone()).await?;
    let url = live.start().await?;
    let container = format!("pockets-project-{}", live.id);
    let check = ["node", "-e", CHECK];
    // Enough bulk that replacing the volume takes measurable time.
    live.exec(
        &container,
        &[
            "dd",
            "if=/dev/urandom",
            "of=/data/bulk",
            "bs=1M",
            "count=150",
        ],
    )
    .await?;
    runtime::run(
        &live.bin,
        &["exec", "--detach", &container, "node", "-e", WRITER],
    )
    .await?;
    tokio::time::sleep(Duration::from_secs(2)).await;
    live.refuses_without_settings(&container).await?;

    let before = live.exec(&container, &check).await?;
    let archive = live.export("v1.tar").await?;
    get(&live_client()?, &format!("{url}/health")).await?;
    // The writer died with the old container, so this is what was exported.
    let exported = live.exec(&container, &check).await?;
    let number = |text: &str| text.parse::<u64>().map_err(|err| err.to_string());
    if number(&exported)? < number(&before)? || number(&before)? == 0 {
        return Err(format!("lost batches: {before} -> {exported}"));
    }
    eprintln!("[backup_recovery_live] v1 database intact at batch {exported} (was {before})");

    // Diverge from the archive, so the two states are distinguishable.
    live.exec(&container, &["sh", "-c", "echo later > /data/later"])
        .await?;
    for delay in [0, 100, 300] {
        live.interrupt_and_recover(&archive, Duration::from_millis(delay))
            .await?;
        live.start().await?;
        let later = live.exec(&container, &["cat", "/data/later"]).await?;
        let batches = live.exec(&container, &check).await?;
        if later != "later" || batches != exported {
            return Err(format!("recovery lost data: {later:?}, batch {batches}"));
        }
    }

    live.restore(&archive).await?;
    live.start().await?;
    let restored = live.exec(&container, &check).await?;
    let files = live.exec(&container, &["ls", "/data"]).await?;
    if restored != exported || files.contains("later") {
        return Err(format!("restored batch {restored}, files {files}"));
    }
    eprintln!("[backup_recovery_live] v1 archive restored exactly at batch {restored}");

    live.undo().await?;
    live.start().await?;
    let later = live.exec(&container, &["cat", "/data/later"]).await?;
    if later != "later" || live.exec(&container, &check).await? != exported {
        return Err("undoing the v1 restore did not bring the data back".to_owned());
    }
    live.undo().await?;
    live.start().await?;
    let files = live.exec(&container, &["ls", "/data"]).await?;
    if files.contains("later") || live.exec(&container, &check).await? != exported {
        return Err(format!("undoing the undo left {files}"));
    }
    eprintln!("[backup_recovery_live] v1 restore undone and redone");

    // A stopped Pocket is backed up without being started.
    project_lifecycle::stop_project(&live.ctx, live.id.clone()).await?;
    let stopped = live.incarnation(&container).await?;
    live.export("v1-stopped.tar").await?;
    if live.incarnation(&container).await? != stopped {
        return Err("a stopped Pocket must stay stopped through an export".to_owned());
    }
    Ok(())
}

async fn set_password(live: &Live) -> Result<(), String> {
    crate::runtime_settings::change_project_runtime_settings(
        &live.ctx,
        live.id.clone(),
        crate::runtime_settings::Environment::Installed,
        crate::runtime_settings::Change::Set {
            name: "POSTGRES_PASSWORD".to_owned(),
            kind: crate::runtime_settings::VariableKind::Secret,
            value: uuid::Uuid::new_v4().simple().to_string(),
            replace: false,
        },
    )
    .await
    .map(|_| ())
}

async fn drive_v2(live: &Live) -> Result<(), String> {
    set_password(live).await?;
    creation::build_project(&live.ctx, live.id.clone()).await?;
    live.start().await?;
    let database = orchestrator::service_container_name(&live.id, "database");
    let sql = |query: &'static str| {
        let database = &database;
        async move {
            let args = ["psql", "-U", "pockets", "-d", "finance", "-tAc", query];
            live.exec(database, &args).await
        }
    };
    let count = "SELECT count(*) FROM ledger";
    sql("CREATE TABLE ledger AS SELECT g AS id, repeat('x', 500) AS memo FROM generate_series(1, 20000) g")
        .await?;
    live.refuses_without_settings(&database).await?;
    let archive = live.export("v2.tar").await?;
    if sql(count).await? != "20000" {
        return Err("PostgreSQL did not come back with its rows".to_owned());
    }
    sql("INSERT INTO ledger VALUES (20001, 'later')").await?;
    for delay in [0, 200] {
        live.interrupt_and_recover(&archive, Duration::from_millis(delay))
            .await?;
        live.start().await?;
        if sql(count).await? != "20001" {
            return Err("recovery lost the newest PostgreSQL row".to_owned());
        }
    }
    live.restore(&archive).await?;
    live.start().await?;
    if sql(count).await? != "20000" {
        return Err("the PostgreSQL archive was not restored exactly".to_owned());
    }
    eprintln!("[backup_recovery_live] v2 PostgreSQL recovered and restored exactly");
    for expected in ["20001", "20000"] {
        live.undo().await?;
        live.start().await?;
        if sql(count).await? != expected {
            return Err(format!(
                "the undone PostgreSQL restore is not at {expected}"
            ));
        }
    }
    eprintln!("[backup_recovery_live] v2 PostgreSQL restore undone and redone");
    Ok(())
}

async fn cleanup_v1(live: &Live) -> Vec<String> {
    if live.rt.kind() == EngineKind::Podman {
        return cleanup_engine(&live.bin, &live.id).await;
    }
    let result = async {
        let project = live.ctx.store().load(&live.id)?;
        let Some(image) = project.built_image_id.as_deref() else {
            return Ok(());
        };
        let target = crate::pocket::Target::managed(project.installed_manifest(), &live.id, image)?;
        crate::pocket::reset_volume_with_runtime(&live.rt, &target).await?;
        let tag = format!("localhost/pockets-managed-{}:build", live.id);
        runtime::run(&live.bin, &["rmi", &tag]).await.map(|_| ())
    }
    .await;
    result.err().into_iter().collect()
}

async fn cleanup_v2(live: &Live) -> Vec<String> {
    let result = async {
        let store = live.ctx.store();
        let project = store.load(&live.id)?;
        let plan = crate::compose::compile_app_plan(
            &project.manifest,
            &store.source_path(&live.id)?,
            &Default::default(),
            crate::compose::CompileMode::StaticValidation,
        )?;
        orchestrator::delete_plan_resources(&live.rt, &live.id, &plan).await?;
        if live.rt.kind() == EngineKind::Docker {
            return Ok(());
        }
        let scope = crate::runtime_env::Scope::new(
            &live.id,
            crate::runtime_settings::Environment::Installed,
        )?;
        crate::runtime_env::clear(&live.bin, &scope).await
    }
    .await;
    result.err().into_iter().collect()
}

async fn verify_v1(engine: EngineKind) {
    let _ports = local_sites::lock_live_test_ports().unwrap();
    let live = Live::import(engine, &example_dir()).await.unwrap();
    let outcome = drive_v1(&live).await;
    finish(outcome, cleanup_v1(&live).await);
}

async fn verify_v2(engine: EngineKind) {
    let _ports = local_sites::lock_live_test_ports().unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/postgres-backup-demo");
    let live = Live::import(engine, &fixture).await.unwrap();
    let outcome = drive_v2(&live).await;
    finish(outcome, cleanup_v2(&live).await);
}

#[tokio::test]
#[ignore = "requires Podman; builds an isolated fixture"]
async fn podman_v1_sqlite_export_restore_and_crash_recovery() {
    verify_v1(EngineKind::Podman).await;
}

#[tokio::test]
#[ignore = "requires Podman; runs an isolated PostgreSQL fixture"]
async fn podman_v2_postgres_export_restore_and_crash_recovery() {
    verify_v2(EngineKind::Podman).await;
}

#[tokio::test]
#[ignore = "requires Docker; builds an isolated fixture"]
async fn docker_v1_sqlite_export_restore_and_crash_recovery() {
    verify_v1(EngineKind::Docker).await;
}

#[tokio::test]
#[ignore = "requires Docker; runs an isolated PostgreSQL fixture"]
async fn docker_v2_postgres_export_restore_and_crash_recovery() {
    verify_v2(EngineKind::Docker).await;
}

async fn verify_new_machine(engine: EngineKind) {
    let _ports = local_sites::lock_live_test_ports().unwrap();
    let live = Live::import(engine, &example_dir()).await.unwrap();
    let outcome = drive_new_machine_v1(&live).await;
    finish(outcome, cleanup_v1(&live).await);
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/postgres-backup-demo");
    let live = Live::import(engine, &fixture).await.unwrap();
    let outcome = drive_new_machine_v2(&live).await;
    finish(outcome, cleanup_v2(&live).await);
}

#[tokio::test]
#[ignore = "requires Podman; builds isolated fixtures"]
async fn podman_new_machine_recovery() {
    verify_new_machine(EngineKind::Podman).await;
}

#[tokio::test]
#[ignore = "requires Docker; builds isolated fixtures"]
async fn docker_new_machine_recovery() {
    verify_new_machine(EngineKind::Docker).await;
}
