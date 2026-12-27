//! Automatic backups. The tests that need restic run like those in
//! `encrypted_backup_tests.rs`.

use std::path::Path;

use super::super::tests::{files_under, id, noise, Setup};
use super::super::{back_up, disconnect, list, set_up, status, BACKUP_FILE};
use super::*;

const NOW: u64 = 1_800_000_000;

fn record(changes: impl FnOnce(&mut Record)) -> Record {
    let mut record = Record {
        automatic_since: Some(NOW - 90 * DAY),
        last_success: Some(NOW - HOUR),
        ..Record::default()
    };
    changes(&mut record);
    record
}

/// A Pocket whose record cannot be read, so that backing it up fails before
/// any container engine is asked.
fn broken_pocket(s: &Setup, digit: &str) -> String {
    let id = id(digit);
    std::fs::create_dir_all(s.ctx.store().root().join(&id)).unwrap();
    id
}

fn saved(s: &Setup) -> Saved {
    read(&s.ctx).unwrap()
}

#[test]
fn backups_are_due_daily_and_only_for_chosen_pockets() {
    let due = |changes: fn(&mut Record)| record(changes).is_due(NOW);
    assert!(!due(|_| ()), "backed up an hour ago");
    assert!(due(|r| r.last_success = Some(NOW - DAY)));
    assert!(due(|r| r.last_success = None), "never backed up");
    assert!(!due(|r| (r.automatic_since, r.last_success) = (None, None)));
    // A clock that was wrong must not postpone backups until it is right.
    assert!(due(|r| r.last_success = Some(NOW + 300 * DAY)));
}

#[test]
fn failures_are_retried_after_growing_waits() {
    for (failures, wait) in [
        (1, HOUR),
        (2, 2 * HOUR),
        (5, 16 * HOUR),
        (HOPELESS, DAY),
        (400, DAY),
    ] {
        let after = |elapsed| {
            record(|r| {
                (r.failures, r.last_success) = (failures, None);
                r.last_failure = Some(NOW - elapsed);
            })
            .is_due(NOW)
        };
        assert!(!after(wait - 1), "{failures}");
        assert!(after(wait), "{failures}");
    }
}

#[test]
fn a_pocket_over_the_limit_is_tried_only_daily() {
    let retried_after = |err: String| {
        let mut record = record(|r| (r.failures, r.last_failure) = (1, Some(NOW)));
        record.failed(err);
        (1..=24).find(|hours| record.is_due(NOW + hours * HOUR))
    };
    let large = crate::data_snapshots::backup_limit(Some(u64::MAX), None, 1).unwrap_err();
    assert_eq!(retried_after(large), Some(24));
    assert_eq!(retried_after("The drive is full.".to_owned()), Some(1));
}

#[test]
fn three_days_without_a_backup_need_attention() {
    assert!(!record(|r| r.last_success = Some(NOW - 2 * DAY)).is_overdue(NOW));
    assert!(record(|r| r.last_success = Some(NOW - 3 * DAY)).is_overdue(NOW));
    // Only just chosen, though its last manual backup is old.
    let fresh = record(|r| {
        (r.automatic_since, r.last_success) = (Some(NOW), Some(NOW - 9 * DAY));
    });
    assert!(!fresh.is_overdue(NOW));
    let manual = record(|r| (r.automatic_since, r.last_success) = (None, Some(1)));
    assert!(!manual.is_overdue(NOW));
}

#[test]
fn full_checks_are_monthly_and_follow_a_first_backup() {
    let mut saved = Saved::default();
    assert!(!saved.check_is_due(NOW), "there is nothing to check yet");
    saved.pockets.insert(id("a"), record(|_| ()));
    assert!(saved.check_is_due(NOW));
    let mut checked = |ago: u64, problem: Option<&str>| {
        saved.check = Some(Check {
            at_seconds: NOW - ago,
            problem: problem.map(str::to_owned),
        });
        saved.check_is_due(NOW)
    };
    assert!(!checked(29 * DAY, None));
    assert!(checked(30 * DAY, None));
    assert!(!checked(DAY - 1, Some("damaged")));
    assert!(checked(DAY, Some("damaged")));
}

#[tokio::test]
async fn choosing_needs_a_location_and_an_unreadable_choice_is_reported() {
    let s = Setup::new();
    let err = set_automatic(&s.ctx, &id("a"), true).await.unwrap_err();
    assert!(err.contains("Choose where"), "{err}");
    assert!(set_automatic(&s.ctx, "../x", true).await.is_err());

    let dir = s.ctx.data_dir().join("encrypted-backups");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(SCHEDULE_FILE), b"not json").unwrap();
    let schedule = status(&s.ctx).await.unwrap().schedule;
    assert!(schedule.needs_attention);
    assert!(schedule.problem.unwrap().contains("could not be read"));
    tick(&s.ctx, &CancelToken::new()).await;
    assert_eq!(std::fs::read(dir.join(SCHEDULE_FILE)).unwrap(), b"not json");
}

#[tokio::test]
#[ignore = "requires restic"]
async fn a_failed_backup_is_shown_and_not_repeated_at_once() {
    let s = Setup::new();
    set_up(&s.ctx, &s.drive(), None).await.unwrap();
    let id = broken_pocket(&s, "a");
    let chosen = set_automatic(&s.ctx, &id, true).await.unwrap().schedule;
    assert!(chosen.pockets[&id].automatic && !chosen.needs_attention);

    tick(&s.ctx, &CancelToken::new()).await;
    let after = status(&s.ctx).await.unwrap().schedule;
    assert!(after.needs_attention);
    assert!(after.pockets[&id].problem.is_some());
    assert_eq!(after.pockets[&id].last_success_seconds, None);
    tick(&s.ctx, &CancelToken::new()).await;
    assert_eq!(saved(&s).pockets[&id].failures, 1);

    // Asking again starts afresh, and turning it off ends the warning.
    set_automatic(&s.ctx, &id, true).await.unwrap();
    assert_eq!(saved(&s).pockets[&id].failures, 0);
    tick(&s.ctx, &CancelToken::new()).await;
    let off = set_automatic(&s.ctx, &id, false).await.unwrap().schedule;
    assert!(!off.needs_attention && !off.pockets[&id].automatic);
}

#[tokio::test]
#[ignore = "requires restic"]
async fn an_unplugged_drive_is_waited_for_without_counting_as_a_failure() {
    let s = Setup::new();
    set_up(&s.ctx, &s.drive(), None).await.unwrap();
    let id = broken_pocket(&s, "a");
    set_automatic(&s.ctx, &id, true).await.unwrap();
    let away = s.temp.path().join("unplugged");
    std::fs::rename(s.drive(), &away).unwrap();
    tick(&s.ctx, &CancelToken::new()).await;
    let waiting = status(&s.ctx).await.unwrap().schedule;
    assert!(waiting.pockets[&id].waiting && !waiting.needs_attention);
    assert_eq!(saved(&s).pockets[&id].failures, 0);
    update(&s.ctx, |saved| {
        saved.pockets.get_mut(&id).unwrap().automatic_since = Some(unix_now() - 3 * DAY);
    })
    .unwrap();
    assert!(status(&s.ctx).await.unwrap().schedule.needs_attention);

    std::fs::rename(&away, s.drive()).unwrap();
    tick(&s.ctx, &CancelToken::new()).await;
    assert_eq!(saved(&s).pockets[&id].failures, 1, "it ran at last");
}

#[tokio::test]
#[ignore = "requires restic"]
async fn nothing_runs_while_other_work_does_or_for_a_deleted_pocket() {
    let s = Setup::new();
    set_up(&s.ctx, &s.drive(), None).await.unwrap();
    let (here, gone) = (broken_pocket(&s, "a"), id("b"));
    set_automatic(&s.ctx, &here, true).await.unwrap();
    set_automatic(&s.ctx, &gone, true).await.unwrap();
    let busy = s.ctx.encrypted_backups.only_one.lock().await;
    tick(&s.ctx, &CancelToken::new()).await;
    assert_eq!(saved(&s).pockets[&here].failures, 0);
    drop(busy);
    let stop = CancelToken::new();
    stop.cancel();
    tick(&s.ctx, &stop).await;
    assert_eq!(saved(&s).pockets[&here].failures, 0);
    tick(&s.ctx, &CancelToken::new()).await;
    assert_eq!(saved(&s).pockets[&here].failures, 1);
    assert_eq!(saved(&s).pockets[&gone].failures, 0);

    // A new location keeps the choices but none of the old results.
    super::super::confirm_key(&s.ctx).await.unwrap();
    disconnect(&s.ctx).await.unwrap();
    assert!(saved(&s).pockets[&here].automatic_since.is_some());
    assert_eq!(saved(&s).pockets[&here].problem, None);
}

/// Stores one backup as if it had been made at `time`.
async fn backup_at(repo: &Repository, dir: &Path, tags: &[&str], time: &str) {
    let mut command = repo.command(&["backup", "--host", "pockets", "--time", time]);
    for tag in tags {
        command.args(["--tag", tag]);
    }
    let made = command.arg(BACKUP_FILE).current_dir(dir).output().await;
    assert!(made.unwrap().status.success());
}

async fn times(repo: &Repository, tag: &str) -> Vec<String> {
    let json = repo.run_quick(&["snapshots", "--tag", tag]).await.unwrap();
    let all: Vec<serde_json::Value> = serde_json::from_slice(&json).unwrap();
    let time = |one: &serde_json::Value| one["time"].as_str().unwrap()[..13].to_owned();
    all.iter().map(time).collect()
}

#[tokio::test]
#[ignore = "requires restic"]
async fn clean_up_thins_only_old_automatic_backups_of_one_pocket() {
    let s = Setup::new();
    set_up(&s.ctx, &s.drive(), None).await.unwrap();
    let repo = Repository::open(&s.ctx).unwrap();
    let file = s.file("pocket.tar", b"small");
    let dir = file.parent().unwrap();
    let (mine, other) = (format!("pocket:{}", id("a")), format!("pocket:{}", id("b")));
    let auto = [mine.as_str(), AUTOMATIC];
    for month in 1..=8 {
        backup_at(&repo, dir, &auto, &format!("2025-{month:02}-15 10:00:00")).await;
    }
    for day in 1..=20 {
        backup_at(&repo, dir, &auto, &format!("2025-09-{day:02} 10:00:00")).await;
    }
    backup_at(&repo, dir, &auto, "2025-09-20 18:00:00").await;
    backup_at(&repo, dir, &[&mine], "2024-01-01 10:00:00").await;
    backup_at(&repo, dir, &[&mine], "2025-09-20 09:00:00").await;
    for hour in [10, 11] {
        let time = format!("2025-01-01 {hour}:00:00");
        backup_at(&repo, dir, &[&other, AUTOMATIC], &time).await;
    }

    repo.clean_up(&id("a"), &CancelToken::new()).await.unwrap();
    let kept = times(&repo, &format!("{mine},{AUTOMATIC}")).await;
    let expected = [
        // Six months, the newest of which is a daily one too.
        "2025-04-15T10",
        "2025-05-15T10",
        "2025-06-15T10",
        "2025-07-15T10",
        "2025-08-15T10",
        // Four weeks, ending on Sundays, two of them within the daily ones.
        "2025-09-07T10",
        // Seven days, with the later of the two on the last day.
        "2025-09-14T10",
        "2025-09-15T10",
        "2025-09-16T10",
        "2025-09-17T10",
        "2025-09-18T10",
        "2025-09-19T10",
        "2025-09-20T18",
    ];
    for time in expected {
        assert!(kept.iter().any(|kept| kept == time), "{time}: {kept:?}");
    }
    assert!(kept.len() <= 7 + 4 + 6, "{kept:?}");
    assert_eq!(times(&repo, &mine).await.len(), kept.len() + 2, "manual");
    assert_eq!(times(&repo, &other).await.len(), 2, "another Pocket");

    // Again changes nothing, however long the Pocket goes without backups.
    repo.clean_up(&id("a"), &CancelToken::new()).await.unwrap();
    assert_eq!(times(&repo, &format!("{mine},{AUTOMATIC}")).await, kept);
}

#[tokio::test]
#[ignore = "requires restic"]
async fn clean_up_frees_space_and_the_rest_still_reads_back() {
    let s = Setup::new();
    set_up(&s.ctx, &s.drive(), None).await.unwrap();
    let repo = Repository::open(&s.ctx).unwrap();
    let mine = format!("pocket:{}", id("a"));
    // restic also keeps the oldest one until there are enough others.
    let file = s.file("pocket.tar", b"oldest");
    let dir = file.parent().unwrap();
    backup_at(&repo, dir, &[&mine, AUTOMATIC], "2025-08-01 10:00:00").await;
    s.file("pocket.tar", &noise(8 << 20));
    backup_at(&repo, dir, &[&mine, AUTOMATIC], "2025-09-01 10:00:00").await;
    let bytes = [b"other".to_vec(), noise(1 << 20).split_off(99)].concat();
    s.file("pocket.tar", &bytes);
    let stored = |_: ()| -> u64 {
        let packs = files_under(&s.drive().join("Pockets Backups/data"));
        let sizes = packs.iter().map(|file| file.metadata().unwrap().len());
        sizes.sum()
    };
    assert!(stored(()) > 8 << 20);
    s.save_automatic(&id("a"), "Notes", &bytes).await;
    // The same day as another one, so the first of the two goes.
    backup_at(&repo, dir, &[&mine, AUTOMATIC], "2025-09-01 11:00:00").await;
    repo.clean_up(&id("a"), &CancelToken::new()).await.unwrap();
    assert!(stored(()) < 3 << 20, "{}", stored(()));
    let backup = list(&s.ctx).await.unwrap().remove(0);
    assert!(backup.automatic);
    let out = s.temp.path().join("out.tar");
    repo.read_back(&backup, &out).await.unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), bytes);
}

#[tokio::test]
#[ignore = "requires restic"]
async fn backups_from_a_wrong_clock_never_push_out_new_ones() {
    let s = Setup::new();
    set_up(&s.ctx, &s.drive(), None).await.unwrap();
    let repo = Repository::open(&s.ctx).unwrap();
    let file = s.file("pocket.tar", b"small");
    let (dir, mine) = (file.parent().unwrap(), format!("pocket:{}", id("a")));
    let at = format!("at:{}", unix_now() + 5000 * DAY);
    let tags = [mine.as_str(), "name:Tm90ZXM", &at, AUTOMATIC];
    backup_at(&repo, dir, &tags, "2045-01-01 10:00:00").await;
    s.save_automatic(&id("a"), "Notes", b"today").await;
    let err = repo.clean_up(&id("a"), &CancelToken::new()).await;
    assert!(err.unwrap_err().contains("future"));
    assert_eq!(times(&repo, &mine).await.len(), 2);
}

/// Damages only Pocket data, which restic's quicker check does not read.
fn damage(s: &Setup) {
    use std::os::unix::fs::PermissionsExt;
    let packs = files_under(&s.drive().join("Pockets Backups/data"));
    let largest = packs
        .iter()
        .max_by_key(|pack| pack.metadata().unwrap().len());
    let pack = largest.unwrap();
    std::fs::set_permissions(pack, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut bytes = std::fs::read(pack).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 1;
    std::fs::write(pack, bytes).unwrap();
}

#[tokio::test]
#[ignore = "requires restic"]
async fn the_full_check_finds_damage_and_stops_clean_up() {
    let s = Setup::new();
    set_up(&s.ctx, &s.drive(), None).await.unwrap();
    s.save(&id("a"), "Notes", &noise(1 << 20)).await;
    let stop = CancelToken::new();
    tick(&s.ctx, &stop).await;
    assert!(saved(&s).check.is_none(), "nothing backed up from here");
    succeeded(&s.ctx, &id("a"), unix_now(), None).unwrap();
    tick(&s.ctx, &stop).await;
    let check = status(&s.ctx).await.unwrap().schedule.check.unwrap();
    assert_eq!(check.problem, None);
    assert!(saved(&s).may_clean_up());

    damage(&s);
    let month_ago = unix_now() - 30 * DAY;
    let age = |saved: &mut Saved| saved.check.as_mut().unwrap().at_seconds = month_ago;
    update(&s.ctx, age).unwrap();
    tick(&s.ctx, &stop).await;
    let schedule = status(&s.ctx).await.unwrap().schedule;
    assert!(schedule.needs_attention);
    let problem = schedule.check.unwrap().problem.unwrap();
    assert!(problem.contains("damaged"), "{problem}");
    assert!(!saved(&s).may_clean_up());
}

#[tokio::test]
#[ignore = "requires restic"]
async fn a_full_check_gives_way_to_the_owner() {
    let s = Setup::new();
    set_up(&s.ctx, &s.drive(), None).await.unwrap();
    s.save(&id("a"), "Notes", &noise(64 << 20)).await;
    succeeded(&s.ctx, &id("a"), unix_now(), None).unwrap();
    let stop = CancelToken::new();
    let owner = async {
        while s.ctx.encrypted_backups.running().is_none() {
            tokio::task::yield_now().await;
        }
        assert_eq!(s.ctx.encrypted_backups.running(), Some(Running::Check));
        back_up(&s.ctx, id("c"), CancelToken::new()).await
    };
    let ((), asked) = tokio::join!(tick(&s.ctx, &stop), owner);
    let err = asked.unwrap_err();
    assert!(!err.contains("Try again when"), "it had its turn: {err}");
    assert!(saved(&s).check.is_none(), "the check is still to be done");
    assert_eq!(s.ctx.encrypted_backups.running(), None);
    tick(&s.ctx, &stop).await;
    assert_eq!(saved(&s).check.unwrap().problem, None);
}
