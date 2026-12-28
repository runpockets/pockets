//! Automatic encrypted backups: which Pockets are backed up daily, thinning
//! out their old automatic backups, and reading everything back once a month.
//!
//! Every outcome is saved, so that a backup cannot fail unnoticed, and a
//! failed one waits longer each time, because an attempt can stop the Pocket.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::{
    back_up_now, is_repository, read_location, settings_dir, status, unix_now, write_private,
    Repository, Restic, Status, NOT_SET_UP,
};
use crate::runtime::BACKUP_EXPORT_CANCELLED;
use crate::{AppContext, CancelToken};

const SCHEDULE_FILE: &str = "schedule.json";
/// Marks the backups that clean-up may remove.
pub(super) const AUTOMATIC: &str = "automatic";
/// How many days, weeks and months keep their newest automatic backup.
const KEEP: [&str; 6] = [
    "--keep-daily",
    "7",
    "--keep-weekly",
    "4",
    "--keep-monthly",
    "6",
];

const HOUR: u64 = 60 * 60;
const DAY: u64 = 24 * HOUR;
const CHECK_EVERY: u64 = 30 * DAY;
const CLEAN_UP_EVERY: u64 = 7 * DAY;
/// A drive may be away for a few days before its owner is warned.
const OVERDUE: u64 = 3 * DAY;

/// This many failures wait a whole day.
const HOPELESS: u32 = 6;

/// Leaves Pockets time to start after the computer does.
const FIRST_TICK: Duration = Duration::from_secs(120);
const TICK: Duration = Duration::from_secs(60);

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Saved {
    version: u8,
    pockets: BTreeMap<String, Record>,
    check: Option<Check>,
    clean_up_problem: Option<String>,
    /// When old backups were last cleaned up, or that last failed.
    cleaned_up: Option<u64>,
}

impl Default for Saved {
    fn default() -> Self {
        Self {
            version: 1,
            pockets: BTreeMap::new(),
            check: None,
            clean_up_problem: None,
            cleaned_up: None,
        }
    }
}

/// What is known about one Pocket's backups. Times are Unix seconds.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Record {
    /// When its owner chose automatic backups, if they are on.
    automatic_since: Option<u64>,
    /// Automatic or not.
    last_success: Option<u64>,
    last_failure: Option<u64>,
    /// Automatic attempts that failed since the last success.
    failures: u32,
    problem: Option<String>,
}

/// The last time every stored backup was read back in full.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Check {
    pub at_seconds: u64,
    pub problem: Option<String>,
}

/// Work under way in the backup location.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    tag = "kind"
)]
pub enum Running {
    BackUp { pocket_id: String },
    Restore,
    CleanUp,
    Check,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PocketSchedule {
    pub automatic: bool,
    pub last_success_seconds: Option<u64>,
    pub problem: Option<String>,
    /// A backup is due, but its location is not available.
    pub waiting: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Schedule {
    pub pockets: BTreeMap<String, PocketSchedule>,
    pub check: Option<Check>,
    pub clean_up_problem: Option<String>,
    pub running: Option<Running>,
    /// Something failed, or a Pocket has gone days without a backup.
    pub needs_attention: bool,
    /// Why the choices could not be read.
    pub problem: Option<String>,
}

/// A time in the future means that the clock was wrong, so it counts as long ago.
fn at_least(age: u64, then: u64, now: u64) -> bool {
    now.checked_sub(then).is_none_or(|elapsed| elapsed >= age)
}

impl Record {
    fn is_due(&self, now: u64) -> bool {
        if self.automatic_since.is_none() {
            return false;
        }
        match (self.failures, self.last_failure, self.last_success) {
            (1.., Some(failed), _) => {
                let wait = (HOUR << (self.failures - 1).min(5)).min(DAY);
                at_least(wait, failed, now)
            }
            (_, _, Some(succeeded)) => at_least(DAY, succeeded, now),
            _ => true,
        }
    }

    /// Explains an attempt that was already counted as failed.
    fn failed(&mut self, err: String) {
        if crate::data_snapshots::is_over_backup_limit(&err) {
            // Trying again within hours cannot help, and may stop the Pocket.
            self.failures = self.failures.max(HOPELESS);
        }
        self.problem = Some(if err == BACKUP_EXPORT_CANCELLED {
            "The last automatic backup was cancelled.".to_owned()
        } else {
            err
        });
    }

    fn is_overdue(&self, now: u64) -> bool {
        self.automatic_since.is_some_and(|since| {
            let last = since.max(self.last_success.unwrap_or(0));
            now.saturating_sub(last) >= OVERDUE
        })
    }
}

impl Saved {
    fn check_is_due(&self, now: u64) -> bool {
        match &self.check {
            Some(check) if check.problem.is_some() => at_least(DAY, check.at_seconds, now),
            Some(check) => at_least(CHECK_EVERY, check.at_seconds, now),
            None => self.pockets.values().any(|r| r.last_success.is_some()),
        }
    }

    /// Each clean-up reads every backup first, which is too much for daily.
    fn clean_up_is_due(&self, now: u64) -> bool {
        let wait = match self.clean_up_problem {
            Some(_) => DAY,
            None => CLEAN_UP_EVERY,
        };
        self.may_clean_up()
            && self.cleaned_up.is_none_or(|then| at_least(wait, then, now))
            && self.thinned().next().is_some()
    }

    /// The Pockets whose old automatic backups may go.
    fn thinned(&self) -> impl Iterator<Item = &String> {
        let chosen = |record: &Record| record.automatic_since.is_some();
        self.pockets
            .iter()
            .filter(move |(_, record)| chosen(record) && record.last_success.is_some())
            .map(|(id, _)| id)
    }

    /// An unreadable record should surface a backup error, but cannot
    /// authorize removal. Deleted Pockets can still have schedule entries.
    fn cleanup_ids(&self, ctx: &AppContext) -> Vec<String> {
        let store = ctx.store();
        self.thinned()
            .filter(|id| store.load(id).is_ok_and(|p| p.built_image_id.is_some()))
            .cloned()
            .collect()
    }

    /// While backups may be damaged, an old one could be the only good one.
    fn may_clean_up(&self) -> bool {
        self.check
            .as_ref()
            .is_none_or(|check| check.problem.is_none())
    }
}

// ---- Saved choices and results

fn read(ctx: &AppContext) -> Result<Saved, String> {
    let unreadable =
        "The automatic backup choices could not be read. Choose the Pockets to back up again.";
    let bytes = match std::fs::read(settings_dir(ctx).join(SCHEDULE_FILE)) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Saved::default()),
        Err(_) => return Err(unreadable.to_owned()),
    };
    match serde_json::from_slice::<Saved>(&bytes) {
        Ok(saved) if saved.version == 1 => Ok(saved),
        _ => Err(unreadable.to_owned()),
    }
}

fn write(ctx: &AppContext, saved: &Saved) -> Result<(), String> {
    let json = serde_json::to_vec_pretty(saved).map_err(|err| err.to_string())?;
    write_private(&settings_dir(ctx).join(SCHEDULE_FILE), &json)
}

fn update<T>(ctx: &AppContext, change: impl FnOnce(&mut Saved) -> T) -> Result<T, String> {
    let _one_at_a_time = ctx.encrypted_backups.schedule_file();
    let mut saved = read(ctx)?;
    let result = change(&mut saved);
    write(ctx, &saved)?;
    Ok(result)
}

/// Whether there is something here to back up. A Pocket whose record cannot be
/// read counts, so that its backups fail visibly.
fn is_installed(ctx: &AppContext, id: &str) -> bool {
    let store = ctx.store();
    store.root().join(id).exists()
        && store
            .load(id)
            .map_or(true, |project| project.built_image_id.is_some())
}

pub(super) fn describe(ctx: &AppContext, available: bool) -> Schedule {
    let now = unix_now();
    let running = ctx.encrypted_backups.running();
    let (saved, problem) = match read(ctx) {
        Ok(saved) => (saved, None),
        Err(problem) => (Saved::default(), Some(problem)),
    };
    let mut needs_attention =
        problem.is_some() || saved.clean_up_problem.is_some() || !saved.may_clean_up();
    let mut pockets = BTreeMap::new();
    for (id, record) in saved.pockets {
        let automatic = record.automatic_since.is_some();
        let here = automatic && is_installed(ctx, &id);
        let in_progress =
            matches!(&running, Some(Running::BackUp { pocket_id }) if *pocket_id == id);
        needs_attention |=
            here && !in_progress && (record.problem.is_some() || record.is_overdue(now));
        pockets.insert(
            id,
            PocketSchedule {
                automatic,
                last_success_seconds: record.last_success,
                waiting: here && !available && record.is_due(now),
                problem: record.problem,
            },
        );
    }
    Schedule {
        pockets,
        check: saved.check,
        clean_up_problem: saved.clean_up_problem,
        running,
        needs_attention,
        problem,
    }
}

/// Turns daily backups of one Pocket on or off. Turning them on again also
/// retries a failed one without waiting.
pub async fn set_automatic(ctx: &AppContext, id: &str, automatic: bool) -> Result<Status, String> {
    crate::projects::validate_project_id(id)?;
    if automatic {
        read_location(ctx)?.ok_or(NOT_SET_UP)?;
    }
    {
        // Serialize changes with the final eligibility check and forget.
        let _guard = ctx.controller.lifecycle_guard().await?;
        let _one_at_a_time = ctx.encrypted_backups.schedule_file();
        // Choosing again is how an unreadable file is replaced.
        let mut saved = read(ctx).unwrap_or_default();
        let record = saved.pockets.entry(id.to_owned()).or_default();
        *record = Record {
            automatic_since: automatic.then(unix_now),
            last_success: record.last_success,
            ..Record::default()
        };
        write(ctx, &saved)?;
        if let Some((Running::CleanUp, give_way)) = &*super::lock(&ctx.encrypted_backups.running) {
            give_way.cancel();
        }
    }
    status(ctx).await
}

/// Records a finished backup, automatic or not. `problem` is something that
/// went wrong even so, such as the Pocket not starting again.
pub(super) fn succeeded(
    ctx: &AppContext,
    id: &str,
    at: u64,
    problem: Option<String>,
) -> Result<(), String> {
    update(ctx, |saved| {
        let record = saved.pockets.entry(id.to_owned()).or_default();
        *record = Record {
            automatic_since: record.automatic_since,
            last_success: Some(at),
            problem,
            ..Record::default()
        };
    })
}

/// Keeps the chosen Pockets when the location changes, but none of the results,
/// which were about the old one.
pub(super) fn forget_results(ctx: &AppContext) -> Result<(), String> {
    if !settings_dir(ctx).join(SCHEDULE_FILE).exists() {
        return Ok(());
    }
    let now = unix_now();
    update(ctx, |saved| {
        let chosen = std::mem::take(saved).pockets.into_iter();
        saved.pockets = chosen
            .filter(|(_, record)| record.automatic_since.is_some())
            .map(|(id, _)| {
                let automatic_since = Some(now);
                let record = Record {
                    automatic_since,
                    ..Record::default()
                };
                (id, record)
            })
            .collect();
    })
}

// ---- Doing what is due

/// Runs automatic backups until `stop`, and then returns only once a Pocket
/// stopped for its backup has been started again.
pub async fn run(ctx: AppContext, stop: CancelToken) {
    let mut wait = FIRST_TICK;
    loop {
        tokio::select! {
            _ = stop.cancelled() => return,
            _ = tokio::time::sleep(wait) => {}
        }
        tick(&ctx, &stop).await;
        wait = TICK;
    }
}

fn is_connected(ctx: &AppContext) -> bool {
    matches!(read_location(ctx), Ok(Some(saved)) if is_repository(&saved.path))
}

pub(crate) async fn tick(ctx: &AppContext, stop: &CancelToken) {
    // An unreadable file is reported by `describe`.
    let Ok(saved) = read(ctx) else { return };
    let now = unix_now();
    let due: Vec<_> = saved
        .pockets
        .iter()
        .filter(|(id, record)| record.is_due(now) && is_installed(ctx, id))
        .map(|(id, _)| id.clone())
        .collect();
    if due.is_empty() && !saved.check_is_due(now) && !saved.clean_up_is_due(now) {
        return;
    }
    // A drive that is not connected is waited for, not a failure.
    if !is_connected(ctx) {
        return;
    }
    for id in due {
        if !stop.is_cancelled() {
            back_up_automatically(ctx, &id, stop).await;
        }
    }
    // Asked again, because a first backup makes a first check due.
    let check_is_due = read(ctx).is_ok_and(|saved| saved.check_is_due(unix_now()));
    if check_is_due && !stop.is_cancelled() {
        check_everything(ctx, stop).await;
    }
    let clean_up_is_due = read(ctx).is_ok_and(|saved| saved.clean_up_is_due(unix_now()));
    if clean_up_is_due && !stop.is_cancelled() {
        clean_up(ctx, stop).await;
    }
}

/// Counts an attempt as failed until it succeeds, so that a crash or a full
/// disk cannot make it repeat every minute. Returns the record as it was, or
/// `None` if the backup is no longer wanted.
fn start_attempt(ctx: &AppContext, id: &str) -> Option<Record> {
    let now = unix_now();
    let started = update(ctx, |saved| {
        let record = saved.pockets.get_mut(id).filter(|r| r.is_due(now))?;
        let before = record.clone();
        record.failures = record.failures.saturating_add(1);
        record.last_failure = Some(now);
        record.problem = Some("The last automatic backup did not finish.".to_owned());
        Some(before)
    });
    started.ok().flatten()
}

async fn back_up_automatically(ctx: &AppContext, id: &str, stop: &CancelToken) {
    let Ok(_only_one) = ctx.encrypted_backups.only_one.try_lock() else {
        return;
    };
    let started = unix_now();
    let Some(before) = start_attempt(ctx, id) else {
        return;
    };
    let made = {
        let (cancel, _active) = ctx.backup_exports.register(id);
        let work = back_up_now(ctx, id, &cancel, true);
        tokio::pin!(work);
        tokio::select! {
            made = &mut work => made,
            _ = stop.cancelled() => {
                cancel.cancel();
                work.await
            }
        }
    };
    let recorded = match made {
        Ok(made) => succeeded(ctx, id, started, made.warning),
        // Pockets is closing, which says nothing about the backup.
        Err(err) if err == BACKUP_EXPORT_CANCELLED && stop.is_cancelled() => {
            set_record(ctx, id, |record| {
                record.failures = before.failures;
                record.last_failure = before.last_failure;
                record.problem = before.problem;
            })
        }
        Err(err) => set_record(ctx, id, |record| record.failed(err)),
    };
    if let Err(err) = recorded {
        eprintln!("automatic backup: {err}");
    }
}

/// Changes a record unless its owner turned automatic backups off meanwhile.
fn set_record(ctx: &AppContext, id: &str, change: impl FnOnce(&mut Record)) -> Result<(), String> {
    update(ctx, |saved| {
        let record = saved.pockets.get_mut(id);
        if let Some(record) = record.filter(|record| record.automatic_since.is_some()) {
            change(record);
        }
    })
}

async fn clean_up(ctx: &AppContext, stop: &CancelToken) {
    let Ok(_only_one) = ctx.encrypted_backups.only_one.try_lock() else {
        return;
    };
    let Ok(saved) = read(ctx) else { return };
    let ids = saved.cleanup_ids(ctx);
    if ids.is_empty() || !saved.may_clean_up() {
        return;
    }
    // Without a way to save the result, this would repeat every minute.
    if update(ctx, |_| ()).is_err() {
        return;
    }
    let give_way = CancelToken::new();
    let _running = ctx
        .encrypted_backups
        .begin(Running::CleanUp, give_way.clone());
    let cleaned = async {
        let repo = Repository::saved(ctx, Restic::find().await?)?;
        repo.clean_up(ctx, &ids, &give_way, stop).await
    }
    .await;
    // Unplugging the drive says nothing about the backups on it.
    if matches!(cleaned, Ok(CleanedUp::Interrupted))
        || stop.is_cancelled()
        || (cleaned.is_err() && !is_connected(ctx))
    {
        return;
    }
    let recorded = update(ctx, |saved| {
        saved.cleaned_up = Some(unix_now());
        saved.clean_up_problem = cleaned
            .err()
            .map(|err| format!("Old backups could not be cleaned up. {err}"));
    });
    if let Err(err) = recorded {
        eprintln!("automatic backup clean-up: {err}");
    }
}

#[derive(Debug, PartialEq)]
enum CleanedUp {
    Done,
    /// Its owner or closing Pockets came first. Nothing is lost by that.
    Interrupted,
}

/// Reads back every stored backup. It gives way when the owner wants to back
/// up or restore, and runs again later.
async fn check_everything(ctx: &AppContext, stop: &CancelToken) {
    let Ok(_only_one) = ctx.encrypted_backups.only_one.try_lock() else {
        return;
    };
    // Without a way to save the result, this would repeat every minute.
    if update(ctx, |_| ()).is_err() {
        return;
    }
    let give_way = CancelToken::new();
    let _running = ctx
        .encrypted_backups
        .begin(Running::Check, give_way.clone());
    let checking = async {
        let repo = Repository::saved(ctx, Restic::find().await?)?;
        repo.check_everything().await
    };
    let checked = tokio::select! {
        biased;
        _ = give_way.cancelled() => return,
        _ = stop.cancelled() => return,
        checked = checking => checked,
    };
    // Unplugging the drive says nothing about the backups on it.
    if checked.is_err() && !is_connected(ctx) {
        return;
    }
    let recorded = update(ctx, |saved| {
        saved.check = Some(Check {
            at_seconds: unix_now(),
            problem: checked.err(),
        });
    });
    if let Err(err) = recorded {
        eprintln!("backup check: {err}");
    }
}

impl Repository {
    /// Removes the automatic backups of these Pockets that are no longer worth
    /// keeping, and frees their space. restic counts only days that have a
    /// backup, so the newest one always stays, however old it is.
    async fn clean_up(
        &self,
        ctx: &AppContext,
        pocket_ids: &[String],
        give_way: &CancelToken,
        stop: &CancelToken,
    ) -> Result<CleanedUp, String> {
        // Made while the clock was wrong, these would count as the newest and
        // push out every real one.
        let tomorrow = unix_now() + DAY;
        let from_the_future = |backup: &super::EncryptedBackup| {
            pocket_ids.contains(&backup.pocket_id) && backup.created_at_seconds > tomorrow
        };
        if self.list().await?.iter().any(from_the_future) {
            return Err("Some of them have a date in the future, so none were removed.".to_owned());
        }
        // Only delete IDs selected before verification. A concurrent writer
        // cannot change this decision by adding a newer snapshot.
        let mut remove = Vec::new();
        for id in pocket_ids {
            remove.extend(self.not_worth_keeping(id).await?);
        }
        if remove.is_empty() {
            return Ok(CleanedUp::Done);
        }
        // Never trust a previous monthly check for a destructive operation.
        tokio::select! {
            biased;
            _ = stop.cancelled() => return Ok(CleanedUp::Interrupted),
            _ = give_way.cancelled() => return Ok(CleanedUp::Interrupted),
            checked = self.check_everything() => checked?,
        }
        // Checking a repository can take hours. Only hold the lifecycle
        // lock for the final decision and removal, excluding Pocket deletion
        // and schedule changes until restic has forgotten these exact IDs.
        let guard = tokio::select! {
            biased;
            _ = stop.cancelled() => return Ok(CleanedUp::Interrupted),
            _ = give_way.cancelled() => return Ok(CleanedUp::Interrupted),
            guard = ctx.controller.lifecycle_guard() => guard?,
        };
        let latest = read(ctx)?;
        if !latest.may_clean_up() || latest.cleanup_ids(ctx) != pocket_ids {
            return Ok(CleanedUp::Interrupted);
        }
        let mut forget = vec!["forget"];
        forget.extend(remove.iter().map(String::as_str));
        let result = self.cleanup_command(&forget, stop).await?;
        drop(guard);
        if result == CleanedUp::Interrupted {
            return Ok(result);
        }
        // Pruning also removes what an interrupted backup left behind.
        self.cleanup_command(&["prune"], stop).await
    }

    async fn cleanup_command(
        &self,
        args: &[&str],
        stop: &CancelToken,
    ) -> Result<CleanedUp, String> {
        let mut command = self.command(args);
        let out = tokio::select! {
            _ = stop.cancelled() => return Ok(CleanedUp::Interrupted),
            out = command.output() => out,
        };
        let out = out.map_err(|err| format!("restic could not be started: {err}"))?;
        if !out.status.success() {
            return Err(self.failure(&out));
        }
        Ok(CleanedUp::Done)
    }

    /// The automatic backups of one Pocket that clean-up would remove.
    async fn not_worth_keeping(&self, pocket_id: &str) -> Result<Vec<String>, String> {
        let tags = format!("pocket:{pocket_id},{AUTOMATIC}");
        let mut forget = vec!["forget", "--host", "pockets", "--tag", &tags];
        forget.extend(["--group-by", ""]);
        forget.extend(KEEP);
        forget.push("--dry-run");
        let preview = self.run_quick(&forget).await?;
        // Without any such backup, there is no list at all.
        let groups: Option<Vec<serde_json::Value>> = serde_json::from_slice(&preview)
            .map_err(|_| "Could not verify the proposed backup cleanup.")?;
        Ok(groups
            .iter()
            .flatten()
            .filter_map(|group| group["remove"].as_array())
            .flatten()
            .filter_map(|snapshot| snapshot["id"].as_str().map(str::to_owned))
            .collect())
    }

    async fn check_everything(&self) -> Result<(), String> {
        // Nothing here changes the backups meanwhile, and without a lock an
        // interrupted check leaves nothing that would block the next backup.
        let mut command = self.command(&["check", "--read-data", "--no-lock"]);
        let out = command.output().await;
        let out = out.map_err(|err| format!("restic could not be started: {err}"))?;
        if out.status.success() {
            return Ok(());
        }
        let found_damage = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .any(|value| {
                value["num_errors"]
                    .as_u64()
                    .is_some_and(|errors| errors > 0)
            });
        Err(if found_damage {
            "Some of the stored backups are damaged and may not restore. New backups here can be affected too, so use a different location.".to_owned()
        } else {
            format!("The backups could not be checked. {}", self.failure(&out))
        })
    }
}

#[cfg(test)]
#[path = "encrypted_backup_schedule_tests.rs"]
mod tests;
