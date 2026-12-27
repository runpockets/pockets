//! Encrypted backups, tested against the real restic program. Those tests are
//! opt-in because they need it; CI runs them with the release's own copy:
//! `POCKETS_RESTIC=/path/to/restic cargo test -p pockets-core --lib encrypted_backups:: -- --include-ignored`

use super::*;

pub(super) struct Setup {
    pub(super) temp: tempfile::TempDir,
    pub(super) ctx: AppContext,
}

impl Setup {
    pub(super) fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("drive")).unwrap();
        let ctx = AppContext::new(temp.path().join("pockets"));
        Self { temp, ctx }
    }

    pub(super) fn drive(&self) -> PathBuf {
        self.temp.path().join("drive")
    }

    /// A second computer with its own empty Pockets data folder.
    fn another_computer(&self) -> AppContext {
        AppContext::new(self.temp.path().join("another"))
    }

    pub(super) fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let dir = self.temp.path().join("work");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(name), bytes).unwrap();
        dir.join(name)
    }

    pub(super) async fn save(&self, id: &str, name: &str, bytes: &[u8]) -> u64 {
        self.save_as(id, name, bytes, false).await
    }

    pub(super) async fn save_automatic(&self, id: &str, name: &str, bytes: &[u8]) -> u64 {
        self.save_as(id, name, bytes, true).await
    }

    async fn save_as(&self, id: &str, name: &str, bytes: &[u8], automatic: bool) -> u64 {
        let file = self.file("pocket.tar", bytes);
        let repo = Repository::open(&self.ctx).unwrap();
        repo.save(&file, id, name, automatic, &CancelToken::new())
            .await
            .unwrap()
    }
}

pub(super) fn id(digit: &str) -> String {
    digit.repeat(32)
}

/// Bytes that do not compress and hold a marker to search for.
pub(super) fn noise(len: usize) -> Vec<u8> {
    let mut out = b"FIND-THIS-SECRET".to_vec();
    let mut block = Sha256::digest(b"seed").to_vec();
    while out.len() < len {
        out.extend(&block);
        block = Sha256::digest(&block).to_vec();
    }
    out
}

pub(super) fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        if entry.path().is_dir() {
            found.extend(files_under(&entry.path()));
        } else {
            found.push(entry.path());
        }
    }
    found
}

#[test]
fn recovery_keys_are_long_random_and_forgiving_to_type() {
    let key = new_recovery_key();
    assert_ne!(key, new_recovery_key());
    assert_eq!(key.len(), 39, "{key}");
    assert_eq!(key.split('-').count(), 8);
    assert!(!key.contains(['0', '1', 'I', 'O']), "{key}");
    let typed = format!("  {} ", key.to_lowercase().replace('-', " "));
    assert_eq!(normalize_key(&typed).unwrap(), key);
    for bad in ["", "ABCD", &key[..38], &format!("{key}A"), &"0".repeat(32)] {
        assert!(normalize_key(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn versions_below_the_minimum_are_refused() {
    for (version, usable) in [
        ("0.16.5", false),
        ("0.17.0", true),
        ("0.20.0", true),
        ("0.20.0-dev", true),
        ("1.0.0", true),
        ("nonsense", false),
    ] {
        assert_eq!(is_supported(version), usable, "{version}");
    }
}

#[test]
fn the_dashboard_can_read_every_answer() {
    let json = |value: &SetUp| serde_json::to_value(value).unwrap();
    let ready = SetUp::Ready(Status {
        can_repair_restic: false,
        location: Some(Location {
            path: "/drive".into(),
            available: true,
            same_disk: false,
            recovery_key: None,
        }),
        problem: None,
        schedule: schedule::Schedule {
            pockets: [(
                id("a"),
                schedule::PocketSchedule {
                    automatic: true,
                    last_success_seconds: Some(5),
                    problem: None,
                    waiting: true,
                },
            )]
            .into(),
            check: Some(schedule::Check {
                at_seconds: 7,
                problem: None,
            }),
            clean_up_problem: None,
            running: Some(schedule::Running::BackUp { pocket_id: id("a") }),
            needs_attention: false,
            problem: None,
        },
    });
    let location = serde_json::json!({
        "path": "/drive", "available": true, "sameDisk": false, "recoveryKey": null
    });
    let schedule = serde_json::json!({
        "pockets": { id("a"): {
            "automatic": true, "lastSuccessSeconds": 5, "problem": null, "waiting": true
        } },
        "check": { "atSeconds": 7, "problem": null },
        "cleanUpProblem": null,
        "running": { "kind": "backUp", "pocketId": id("a") },
        "needsAttention": false,
        "problem": null
    });
    let status = serde_json::json!({
        "location": location, "problem": null, "schedule": schedule, "canRepairRestic":false
    });
    let ready_json = serde_json::json!({ "result": "ready", "status": status });
    assert_eq!(json(&ready), ready_json);
    let key_needed = serde_json::json!({ "result": "keyNeeded" });
    assert_eq!(json(&SetUp::KeyNeeded), key_needed);
}

#[tokio::test]
async fn unsuitable_locations_are_refused_and_nothing_is_saved() {
    let s = Setup::new();
    std::fs::create_dir_all(s.ctx.data_dir().join("inner")).unwrap();
    let file = s.file("plain.txt", b"x");
    for bad in [
        s.temp.path().join("missing"),
        PathBuf::from("relative"),
        s.ctx.data_dir().join("inner"),
        file,
    ] {
        assert!(set_up(&s.ctx, &bad, None).await.is_err(), "{bad:?}");
    }
    assert!(!s.temp.path().join("missing").exists());
    assert!(status(&s.ctx).await.unwrap().location.is_none());
    let err = Repository::open(&s.ctx).err().unwrap();
    assert!(err.contains("Choose where"), "{err}");
}

#[tokio::test]
#[ignore = "requires restic"]
async fn setting_up_shows_the_key_until_it_is_confirmed() {
    use std::os::unix::fs::PermissionsExt;
    let s = Setup::new();
    let SetUp::Ready(first) = set_up(&s.ctx, &s.drive(), None).await.unwrap() else {
        panic!("a new location needs no key");
    };
    let location = first.location.unwrap();
    let key = location.recovery_key.unwrap();
    assert!(location.available);
    assert!(location.same_disk, "the test folders share a disk");
    let drive = s.drive().canonicalize().unwrap();
    assert_eq!(location.path, drive.join(FOLDER_NAME));
    // Closing the page too early must not lose the key.
    let again = status(&s.ctx).await.unwrap().location.unwrap();
    assert_eq!(again.recovery_key, Some(key.clone()));
    let err = disconnect(&s.ctx).await.unwrap_err();
    assert!(err.contains("recovery key"), "{err}");
    confirm_key(&s.ctx).await.unwrap();
    let after = status(&s.ctx).await.unwrap().location.unwrap();
    assert_eq!(after.recovery_key, None);
    for file in files_under(&s.ctx.data_dir().join(SETTINGS_DIR)) {
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{file:?}");
    }
    for file in files_under(&s.drive()) {
        let bytes = std::fs::read(&file).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains(&key));
    }
    // A second location would silently leave the first one behind.
    let err = set_up(&s.ctx, &s.drive(), None).await.unwrap_err();
    assert!(err.contains("already"), "{err}");
}

#[tokio::test]
#[ignore = "requires restic"]
async fn a_backup_is_encrypted_listed_and_read_back_exactly() {
    let s = Setup::new();
    set_up(&s.ctx, &s.drive(), None).await.unwrap();
    // restic's parts vary by repository but never exceed 8 MiB, so a larger
    // file always has one that did not change.
    let bytes = noise(12 << 20);
    let first = s.save(&id("a"), "Café, notes: v2", &bytes).await;
    assert!(first >= bytes.len() as u64);
    let mut changed = bytes.clone();
    changed.extend(b"one more line");
    let second = s.save(&id("a"), "Café, notes: v2", &changed).await;
    assert!(second < first, "only what changed is stored: {second}");
    s.save(&id("b"), "Other", b"small").await;

    for file in files_under(&s.drive()) {
        let bytes = std::fs::read(&file).unwrap();
        assert!(!bytes.windows(16).any(|w| w == b"FIND-THIS-SECRET"));
    }
    let all = list(&s.ctx).await.unwrap();
    assert_eq!(all.len(), 3);
    assert_eq!(all[0].pocket_id, id("b"), "newest first");
    let mine = &all[1..];
    assert_eq!(mine.len(), 2);
    assert_eq!(mine[0].pocket_name, "Café, notes: v2");
    assert_eq!(mine[0].bytes, changed.len() as u64);
    assert!(mine[0].created_at_seconds >= mine[1].created_at_seconds);

    let out = s.temp.path().join("out.tar");
    let repo = Repository::open(&s.ctx).unwrap();
    repo.read_back(&mine[1], &out).await.unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), bytes);
}

#[tokio::test]
#[ignore = "requires restic"]
async fn another_computer_needs_the_recovery_key() {
    let s = Setup::new();
    let SetUp::Ready(ready) = set_up(&s.ctx, &s.drive(), None).await.unwrap() else {
        panic!("a new location needs no key");
    };
    let key = ready.location.unwrap().recovery_key.unwrap();
    s.save(&id("a"), "Notes", b"hello").await;

    let other = s.another_computer();
    // Either the folder chosen before or the one Pockets made in it works.
    for folder in [s.drive(), s.drive().join(FOLDER_NAME)] {
        let asked = set_up(&other, &folder, None).await.unwrap();
        assert!(matches!(asked, SetUp::KeyNeeded));
    }
    let wrong = set_up(&other, &s.drive(), Some(&new_recovery_key())).await;
    assert!(wrong.unwrap_err().contains("recovery key"));
    assert!(status(&other).await.unwrap().location.is_none());

    let typed = key.to_lowercase();
    let SetUp::Ready(joined) = set_up(&other, &s.drive(), Some(&typed)).await.unwrap() else {
        panic!("the right key must work");
    };
    // Its owner evidently has the key already.
    assert_eq!(joined.location.unwrap().recovery_key, None);
    assert_eq!(list(&other).await.unwrap().len(), 1);

    disconnect(&other).await.unwrap();
    assert!(status(&other).await.unwrap().location.is_none());
    assert_eq!(list(&s.ctx).await.unwrap().len(), 1, "backups stay");
}

#[tokio::test]
#[ignore = "requires restic"]
async fn an_unplugged_drive_is_reported_and_never_replaced() {
    let s = Setup::new();
    set_up(&s.ctx, &s.drive(), None).await.unwrap();
    s.save(&id("a"), "Notes", b"hello").await;
    let away = s.temp.path().join("unplugged");
    std::fs::rename(s.drive(), &away).unwrap();
    assert!(!status(&s.ctx).await.unwrap().location.unwrap().available);
    for err in [
        list(&s.ctx).await.unwrap_err(),
        back_up(&s.ctx, id("a"), CancelToken::new())
            .await
            .unwrap_err(),
    ] {
        assert!(err.contains("Connect the drive"), "{err}");
    }
    let busy = s.ctx.encrypted_backups.only_one.lock().await;
    let waiting = back_up(&s.ctx, id("a"), CancelToken::new()).await;
    assert!(waiting.unwrap_err().contains("running"));
    drop(busy);
    assert!(!s.drive().exists(), "no new backup folder may appear");
    std::fs::rename(&away, s.drive()).unwrap();
    assert_eq!(list(&s.ctx).await.unwrap().len(), 1);
}

#[tokio::test]
#[ignore = "requires restic"]
async fn damage_and_cancelling_never_pass_for_a_good_backup() {
    let s = Setup::new();
    set_up(&s.ctx, &s.drive(), None).await.unwrap();
    let file = s.file("pocket.tar", &noise(64 << 20));
    let repo = Repository::open(&s.ctx).unwrap();
    let cancel = CancelToken::new();
    let (id, saving) = (id("a"), cancel.clone());
    let (saved, ()) = tokio::join!(repo.save(&file, &id, "Notes", false, &saving), async {
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        cancel.cancel();
    });
    assert_eq!(saved.unwrap_err(), BACKUP_EXPORT_CANCELLED);
    assert!(list(&s.ctx).await.unwrap().is_empty());

    // The next one works despite whatever the killed one left behind.
    s.save(&id, "Notes", &noise(1 << 20)).await;
    let backup = list(&s.ctx).await.unwrap().remove(0);
    let out = s.temp.path().join("out.tar");
    repo.read_back(&backup, &out).await.unwrap();
    std::fs::remove_file(&out).unwrap();
    for pack in files_under(&s.drive().join(FOLDER_NAME).join("data")) {
        use std::os::unix::fs::PermissionsExt;
        let writable = std::fs::Permissions::from_mode(0o600);
        std::fs::set_permissions(&pack, writable).unwrap();
        let mut bytes = std::fs::read(&pack).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 1;
        std::fs::write(&pack, bytes).unwrap();
    }
    assert!(repo.read_back(&backup, &out).await.is_err());
    assert!(!out.exists(), "a partial file must not remain");
}
#[tokio::test]
#[ignore = "requires restic"]
async fn saves_with_a_relative_data_directory() {
    let s = Setup::new();
    let dir = tempfile::tempdir_in(".").unwrap();
    let ctx = AppContext::new(dir.path().file_name().unwrap().into());
    set_up(&ctx, &s.drive(), None).await.unwrap();
    let repo = Repository::open(&ctx).unwrap();
    repo.list().await.unwrap();
    let file = s.file("pocket.tar", b"data");
    repo.save(&file, &id("a"), "demo", false, &CancelToken::new())
        .await
        .unwrap();
    assert_eq!(repo.list().await.unwrap().len(), 1);
}

#[test]
fn stale_confirmation_cannot_change_an_add_into_a_replacement() {
    let s = Setup::new();
    let pocket = id("a");
    check_target(&s.ctx, &pocket, &pocket, RestoreMode::Add).unwrap();
    assert!(check_target(&s.ctx, &pocket, &pocket, RestoreMode::Replace).is_err());
    std::fs::create_dir_all(s.ctx.store().root().join(&pocket)).unwrap();
    assert!(check_target(&s.ctx, &pocket, &pocket, RestoreMode::Add).is_err());
    assert!(check_target(&s.ctx, &pocket, &id("b"), RestoreMode::Replace).is_err());
    check_target(&s.ctx, &pocket, &pocket, RestoreMode::Replace).unwrap();
}
