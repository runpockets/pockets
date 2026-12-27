//! A whole-Pocket backup must bring back everything the owner cannot get from
//! elsewhere, and a file that is not exactly what was saved must add nothing.

use super::*;
use crate::whole_pocket::{self, Unpacked};

const SECRET: &str = "hunter2-secret";

impl Fixture {
    fn save_settings(&self, environment: &str) -> PathBuf {
        let dir = self.path("runtime-secrets");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{}__{environment}.json", self.project.id));
        let json = format!(
            r#"{{"version":1,"variables":{{"API_KEY":{{"kind":"secret","value":"{SECRET}"}}}}}}"#
        );
        std::fs::write(&path, json).unwrap();
        path
    }

    /// Changes the working source without installing it.
    fn edit_source(&mut self) {
        let source = self.store.source_path(&self.project.id).unwrap();
        let edited = self.path("edited");
        let copied = std::process::Command::new("cp")
            .arg("-R")
            .args([&source, &edited])
            .status();
        assert!(copied.unwrap().success());
        std::fs::write(edited.join("notes-é.txt"), "not installed yet").unwrap();
        self.project =
            crate::revisions::publish_working(&self.store, &self.project.id, &edited, "Edit")
                .unwrap();
        assert!(self.project.has_pending_changes());
    }

    async fn whole(&self, cancel: &CancelToken) -> Result<BackupExport, BackupExportError> {
        let server = self.serve_health_once_started();
        let staging = self.path("tmp");
        std::fs::create_dir_all(&staging).unwrap();
        let result = whole_pocket::create_with_runtime(
            &self.store,
            &self.rt,
            &self.project,
            &self.path("whole.tar"),
            &staging,
            &LanShares::default(),
            cancel,
        )
        .await;
        server.abort();
        result
    }

    fn unpack(&self) -> Result<Unpacked, String> {
        whole_pocket::unpack(&self.path("whole.tar"), &self.path("tmp"))
    }

    /// An empty Pockets setup whose engine holds nothing of this Pocket.
    fn empty_setup(&self) -> Store {
        self.stop();
        let _ = std::fs::remove_file(self.path("volume"));
        self.flag("images-gone");
        Store::new(self.path("new-computer").join("projects"))
    }
}

fn is_locked(project: &Project) -> bool {
    project
        .effective_runtime_binding()
        .verify_against(&new_engine())
        .is_err()
}

#[tokio::test]
async fn a_whole_pocket_comes_back_on_an_empty_setup() {
    for v2 in [false, true] {
        let mut f = if v2 {
            Fixture::v2().await
        } else {
            Fixture::v1().await
        };
        f.edit_source();
        let saved = [f.save_settings("installed"), f.save_settings("preview")];
        let export = success(f.whole(&CancelToken::new()).await);
        assert_eq!(export.restart_warning, None);
        assert!(export.file_name.ends_with("-whole-pocket.tar"));
        assert!(f.running(), "the Pocket must be running again");

        let store = f.empty_setup();
        let pack = f.unpack().unwrap();
        let placed = whole_pocket::place(&store, &pack, &f.path("tmp")).unwrap();
        assert!(
            is_locked(&placed),
            "it must not start before its data is back"
        );
        assert!(!placed.desired_running);
        assert_eq!(placed.installed, f.project.installed);
        assert_eq!(placed.source_digest, f.project.source_digest);
        assert!(placed.has_pending_changes());
        let source = store.source_path(&placed.id).unwrap();
        let edit = std::fs::read_to_string(source.join("notes-é.txt")).unwrap();
        assert_eq!(edit, "not installed yet");
        for path in saved {
            let restored = f
                .path("new-computer/runtime-secrets")
                .join(path.file_name().unwrap());
            assert!(std::fs::read_to_string(restored).unwrap().contains(SECRET));
        }

        let source = RecoverySource::Archive {
            path: pack.data().unwrap(),
            absent: Vec::new(),
        };
        recovery::recover_with_runtime(
            &store,
            &f.rt,
            &new_engine(),
            &placed,
            &source,
            &f.path("tmp"),
            &Default::default(),
            async { Ok(()) },
        )
        .await
        .unwrap();
        assert_eq!(f.volume(), Some(tar_with(b"old")));
        assert!(!is_locked(&store.load(&placed.id).unwrap()));
        assert_eq!(store.list().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn the_backup_file_is_private_and_leaves_out_builds_and_old_revisions() {
    use std::os::unix::fs::PermissionsExt;
    let mut f = Fixture::v1().await;
    let project_dir = f.store.root().join(&f.project.id);
    std::fs::create_dir_all(project_dir.join("builds/x")).unwrap();
    std::fs::write(project_dir.join("builds/x/marker"), "BUILD-LEFTOVER").unwrap();
    f.edit_source();
    let first = std::fs::read_dir(project_dir.join("revisions"))
        .unwrap()
        .count();
    assert!(first >= 2);
    success(f.whole(&CancelToken::new()).await);
    let mode = std::fs::metadata(f.path("whole.tar"))
        .unwrap()
        .permissions();
    assert_eq!(mode.mode() & 0o777, 0o600);
    let bytes = std::fs::read(f.path("whole.tar")).unwrap();
    assert!(!String::from_utf8_lossy(&bytes).contains("BUILD-LEFTOVER"));
    let store = f.empty_setup();
    let placed = whole_pocket::place(&store, &f.unpack().unwrap(), &f.path("tmp")).unwrap();
    let kept = std::fs::read_dir(store.root().join(&placed.id).join("revisions"));
    assert_eq!(kept.unwrap().count(), 1, "only the installed revision");
    let left: Vec<_> = std::fs::read_dir(f.path("tmp")).unwrap().collect();
    assert!(
        left.is_empty(),
        "secrets must not stay in staging: {left:?}"
    );
}

#[tokio::test]
async fn a_pocket_without_data_can_still_be_backed_up_and_says_so() {
    let f = Fixture::v1().await;
    f.stop();
    std::fs::remove_file(f.path("volume")).unwrap();
    let export = success(f.whole(&CancelToken::new()).await);
    assert!(export.note.unwrap().contains("no saved data"));
    assert_eq!(export.restart_warning, None, "nothing went wrong");
    assert_eq!(f.unpack().unwrap().data(), None);
}

#[tokio::test]
async fn a_pocket_too_large_to_back_up_keeps_running() {
    let f = Fixture::v1().await;
    std::fs::write(f.path("data-size"), "5GB").unwrap();
    let message = failure(f.whole(&CancelToken::new()).await);
    assert!(message.contains("4 GiB limit"), "got {message}");
    f.assert_untouched();
}

#[tokio::test]
async fn unreadable_settings_refuse_the_backup_before_stopping() {
    let f = Fixture::v1().await;
    f.corrupt_settings();
    let message = failure(f.whole(&CancelToken::new()).await);
    assert!(message.contains("runtime settings"), "got {message}");
    f.assert_untouched();
    assert!(!f.path("whole.tar").exists());
}

#[tokio::test]
async fn a_cancelled_whole_backup_leaves_no_file_and_resumes() {
    let f = Fixture::v1().await;
    f.flag("hang-export");
    let cancel = CancelToken::new();
    let (result, ()) = tokio::join!(f.whole(&cancel), async {
        wait_for(&f.path("exporting")).await;
        cancel.cancel();
    });
    assert!(matches!(result, Err(BackupExportError::Cancelled)));
    assert!(f.running());
    assert!(!f.path("whole.tar").exists());
    assert_eq!(std::fs::read_dir(f.path("tmp")).unwrap().count(), 0);
}

#[tokio::test]
async fn a_changed_or_cut_off_file_adds_nothing() {
    let f = Fixture::v1().await;
    f.save_settings("installed");
    success(f.whole(&CancelToken::new()).await);
    let good = std::fs::read(f.path("whole.tar")).unwrap();
    let find = |needle: &[u8]| {
        good.windows(needle.len())
            .position(|window| window == needle)
            .unwrap()
    };
    // The saved data, and a source file, each with one byte changed.
    for at in [find(b"old\0"), find(b"FROM ")] {
        let mut bad = good.clone();
        bad[at] ^= 1;
        std::fs::write(f.path("whole.tar"), bad).unwrap();
        let refused = f.unpack().err().expect("a changed file must be refused");
        assert!(refused.contains("damaged"), "got {refused}");
    }
    for keep in [good.len() / 2, good.len() - 4096] {
        std::fs::write(f.path("whole.tar"), &good[..keep]).unwrap();
        assert!(f.unpack().is_err());
    }
    assert_eq!(std::fs::read_dir(f.path("tmp")).unwrap().count(), 0);
}

#[tokio::test]
async fn a_pocket_that_is_already_here_is_never_replaced() {
    let f = Fixture::v1().await;
    let settings = f.save_settings("installed");
    success(f.whole(&CancelToken::new()).await);
    std::fs::write(&settings, r#"{"version":1,"variables":{}}"#).unwrap();
    let before = std::fs::read(f.store.root().join(&f.project.id).join("project.json"));
    let refused = whole_pocket::place(&f.store, &f.unpack().unwrap(), &f.path("tmp"));
    assert!(refused.unwrap_err().contains("already"));
    let after = std::fs::read(f.store.root().join(&f.project.id).join("project.json"));
    assert_eq!(before.unwrap(), after.unwrap());
    assert!(!std::fs::read_to_string(settings).unwrap().contains(SECRET));
}

#[tokio::test]
async fn an_ordinary_restore_takes_only_the_data_from_its_own_whole_backup() {
    let f = Fixture::v1().await;
    success(f.whole(&CancelToken::new()).await);
    let (whole, tmp) = (f.path("whole.tar"), f.path("tmp"));
    let found = whole_pocket::data_for(&whole, &f.project.id, &tmp).unwrap();
    let data = found.unwrap().data().unwrap();
    assert!(data.starts_with(&tmp));
    let other = "0".repeat(32);
    let refused = whole_pocket::data_for(&whole, &other, &tmp).err().unwrap();
    assert!(refused.contains("another Pocket"));
    std::fs::write(f.path("plain.tar"), tar_with(b"x")).unwrap();
    let plain = whole_pocket::data_for(&f.path("plain.tar"), &f.project.id, &tmp);
    assert!(plain.unwrap().is_none());
    // Versions that predate these files must refuse them, not import them.
    assert!(pocket::validate_tar_backup(&whole).is_err());
    assert!(backup_v2::inspect_v2_bundle(&whole).is_err());
}

/// Rewrites the backup with its manifest changed by `edit`.
fn rewrite_manifest(path: &Path, edit: impl Fn(&mut serde_json::Value)) {
    let bytes = std::fs::read(path).unwrap();
    let size = std::str::from_utf8(&bytes[124..135]).unwrap();
    let size = usize::from_str_radix(size, 8).unwrap();
    let mut manifest = serde_json::from_slice(&bytes[512..512 + size]).unwrap();
    edit(&mut manifest);
    let json = serde_json::to_vec(&manifest).unwrap();
    let mut header = bytes[..512].to_vec();
    header[124..136].copy_from_slice(format!("{:011o}\0", json.len()).as_bytes());
    header[148..156].copy_from_slice(b"        ");
    let sum: u32 = header.iter().map(|&byte| u32::from(byte)).sum();
    header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    let mut out = header;
    out.extend(&json);
    out.resize(out.len().next_multiple_of(512), 0);
    out.extend(&bytes[512 + size.next_multiple_of(512)..]);
    std::fs::write(path, out).unwrap();
}

#[tokio::test]
async fn a_manifest_naming_other_paths_or_a_newer_version_is_refused() {
    let f = Fixture::v1().await;
    success(f.whole(&CancelToken::new()).await);
    let good = std::fs::read(f.path("whole.tar")).unwrap();
    for path in [
        "source/../../evil",
        "source//etc/passwd",
        "../evil",
        "development.json",
        "settings/other.json",
    ] {
        std::fs::write(f.path("whole.tar"), &good).unwrap();
        rewrite_manifest(&f.path("whole.tar"), |manifest| {
            let entry = manifest["entries"]["project.json"].clone();
            manifest["entries"][path] = entry;
        });
        assert!(f.unpack().err().unwrap().contains("damaged"), "{path}");
    }
    std::fs::write(f.path("whole.tar"), &good).unwrap();
    rewrite_manifest(&f.path("whole.tar"), |manifest| {
        manifest["schemaVersion"] = 4.into();
        manifest["somethingNew"] = true.into();
    });
    assert!(f.unpack().err().unwrap().contains("newer version"));

    // An unrecorded source file passes its own checksum, but not the record's.
    std::fs::write(f.path("whole.tar"), &good).unwrap();
    rewrite_manifest(&f.path("whole.tar"), |manifest| {
        let entry = manifest["entries"]["project.json"].clone();
        manifest["entries"]["source/pocket.yaml"] = entry;
    });
    let store = f.empty_setup();
    let refused = f
        .unpack()
        .and_then(|pack| whole_pocket::place(&store, &pack, &f.path("tmp")));
    assert!(refused.is_err());
    assert!(store.list().unwrap().is_empty());
}

#[tokio::test]
async fn a_failed_recovery_keeps_the_new_pocket_locked_and_can_be_repeated() {
    let f = Fixture::v1().await;
    success(f.whole(&CancelToken::new()).await);
    let store = f.empty_setup();
    let pack = f.unpack().unwrap();
    let placed = whole_pocket::place(&store, &pack, &f.path("tmp")).unwrap();
    let source = RecoverySource::Archive {
        path: pack.data().unwrap(),
        absent: Vec::new(),
    };
    for flag in ["fail-build", "fail-import", ""] {
        if !flag.is_empty() {
            f.flag(flag);
        }
        let outcome = recovery::recover_with_runtime(
            &store,
            &f.rt,
            &new_engine(),
            &store.load(&placed.id).unwrap(),
            &source,
            &f.path("tmp"),
            &Default::default(),
            async { Ok(()) },
        )
        .await;
        assert_eq!(outcome.is_ok(), flag.is_empty(), "{flag}: {outcome:?}");
        assert_eq!(
            is_locked(&store.load(&placed.id).unwrap()),
            outcome.is_err()
        );
        let _ = std::fs::remove_file(f.path(flag));
    }
    assert_eq!(f.volume(), Some(tar_with(b"old")));
}

#[tokio::test]
async fn a_pocket_whose_recovery_failed_can_be_deleted_and_added_again() {
    for v2 in [false, true] {
        let f = if v2 {
            Fixture::v2().await
        } else {
            Fixture::v1().await
        };
        success(f.whole(&CancelToken::new()).await);
        let store = f.empty_setup();
        let pack = f.unpack().unwrap();
        let placed = whole_pocket::place(&store, &pack, &f.path("tmp")).unwrap();
        // What a recovery killed while importing leaves behind.
        std::fs::write(f.path("volume"), "partial").unwrap();
        crate::project_lifecycle::delete_with_runtime(&store, Some(&f.rt), &placed.id, async {
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(f.volume(), None);
        assert!(store.list().unwrap().is_empty());
        whole_pocket::place(&store, &pack, &f.path("tmp")).unwrap();
    }
}

#[tokio::test]
async fn a_disappeared_volume_cannot_become_a_successful_empty_backup() {
    for f in [Fixture::v1().await, Fixture::v2().await] {
        f.stop();
        success(f.whole(&CancelToken::new()).await);
        std::fs::remove_file(f.path("whole.tar")).unwrap();
        std::fs::remove_file(f.path("volume")).unwrap();
        let err = failure(f.whole(&CancelToken::new()).await);
        assert!(err.contains("missing for data"), "{err}");
        assert!(!f.path("whole.tar").exists());
        assert!(recovery::volume_counts(&f.store, &f.rt, &f.record(), false)
            .await
            .unwrap()
            .require_intact()
            .is_err());
        recovery::save_inventory(&f.store, &f.record(), &[]).unwrap();
        assert!(success(f.whole(&CancelToken::new()).await).note.is_some());
    }
}
