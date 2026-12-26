//! Updates that lose their snapshot, their engine or their process partway.

use super::tests::{candidate, fixture, spawn_health_server_on_marker, v2_candidate, v2_fixture};
use super::*;
use crate::backup_v2::{read_tx_journal, recover_transaction, require_recovered};
use crate::data_snapshots::{last_attempt, list};
use crate::engine::ContainerRuntime;
use std::path::PathBuf;

const CID: &str = "6e1f2c3d4b5a69788796a5b4c3d2e1f0a9b8c7d6e5f4a3b2c1d0e9f8a7b6c5d4";

fn digest(digit: char) -> String {
    format!("sha256:{}", digit.to_string().repeat(64))
}

/// An installed Pocket with one volume on a fake engine that remembers which
/// image its single container runs.
struct Scene {
    temp: tempfile::TempDir,
    store: Store,
    project: Project,
    v2: bool,
    port: u16,
    rt: ContainerRuntime,
}

impl Scene {
    async fn new(v2: bool, running: bool) -> Self {
        let (temp, store, mut project) = if v2 { v2_fixture() } else { fixture() };
        if v2 {
            let source = temp.path().join("source");
            let compose = std::fs::read_to_string(source.join("compose.yaml")).unwrap();
            std::fs::write(
                source.join("compose.yaml"),
                format!("{compose}    volumes:\n      - data:/data\nvolumes:\n  data:\n"),
            )
            .unwrap();
            project =
                crate::revisions::publish_working(&store, &project.id, &source, "Data").unwrap();
        }
        let first = if v2 {
            v2_candidate(project, 'a')
        } else {
            candidate(project, 'a')
        };
        let project = apply_candidate(&store, Path::new("/missing-podman"), first)
            .await
            .unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .unwrap()
            .port();
        let bin = write_engine(temp.path(), &project.id, v2, port);
        let scene = Self {
            rt: ContainerRuntime::podman(&bin),
            temp,
            store,
            project,
            v2,
            port,
        };
        if running {
            scene.set("image", &digest('a'));
        }
        scene
    }

    fn path(&self, name: &str) -> PathBuf {
        self.temp.path().join(name)
    }

    fn set(&self, name: &str, value: &str) {
        std::fs::write(self.path(name), value).unwrap();
    }

    fn unset(&self, name: &str) {
        std::fs::remove_file(self.path(name)).unwrap();
    }

    fn running_image(&self) -> Option<String> {
        std::fs::read_to_string(self.path("image")).ok()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.path("log")).unwrap_or_default()
    }

    fn edit(&self, digit: char) -> BuiltCandidate {
        let source = self.path("source");
        std::fs::write(source.join("index.html"), format!("<h1>{digit}</h1>")).unwrap();
        let working =
            crate::revisions::publish_working(&self.store, &self.project.id, &source, "Edit")
                .unwrap();
        if self.v2 {
            v2_candidate(working, digit)
        } else {
            candidate(working, digit)
        }
    }

    async fn update(&self, digit: char, policy: SnapshotPolicy) -> Result<Project, String> {
        apply_candidate_with_progress(
            &self.store,
            &self.rt,
            self.edit(digit),
            &Default::default(),
            self.temp.path(),
            None,
            policy,
        )
        .await
    }

    fn assert_still_on_first_version(&self) {
        let stored = self.store.load(&self.project.id).unwrap();
        assert_eq!(stored.installed, self.project.installed);
        assert!(stored.has_pending_changes());
    }

    fn journal(&self) -> Option<crate::backup_v2::LifecycleTransaction> {
        read_tx_journal(&self.store, &self.project.id).unwrap()
    }
}

fn write_engine(dir: &Path, id: &str, v2: bool, port: u16) -> PathBuf {
    let (name, volume) = if v2 {
        (
            crate::orchestrator::service_container_name(id, "web"),
            crate::orchestrator::service_volume_name(id, "data"),
        )
    } else {
        let name = format!("{}{id}", pocket::MANAGED_NAME_PREFIX);
        (name.clone(), format!("{name}-data"))
    };
    let labels = format!(
        r#"{{"{}":"{}"}}"#,
        pocket::OWNERSHIP_LABEL,
        crate::orchestrator::project_ownership_value(id)
    );
    let network = crate::orchestrator::primary_network_name(id);
    let script = format!(
        r#"#!/bin/sh
cd '{dir}'
printf '%s ' "$@" >> log; printf '\n' >> log
if [ -f down ]; then echo 'cannot connect to the engine' >&2; exit 125; fi
case "$1 $2" in
  "volume ls") printf '[{{"Name":"{volume}"}}]'; exit 0 ;;
  "volume inspect") printf '[{{"Name":"{volume}","Labels":{labels}}}]'; exit 0 ;;
  "volume export")
    if [ -f fail-export ]; then echo 'no space left on device' >&2; exit 1; fi
    head -c 2048 /dev/zero; exit 0 ;;
  "network ls") exit 0 ;;
  "network inspect") printf '[{{"Id":"n","Name":"{network}","Driver":"bridge","Internal":false,"Labels":{labels}}}]'; exit 0 ;;
esac
case "$1" in
  ps) if [ -f image ]; then printf '[{{"Id":"{CID}","Names":["{name}"]}}]'; else printf '[]'; fi ;;
  inspect) printf '[{{"Id":"{CID}","Name":"{name}","RestartCount":0,"State":{{"Status":"running","Running":true,"Restarting":false,"ExitCode":0}},"Config":{{"Labels":{labels}}},"NetworkSettings":{{"Ports":{{"8080/tcp":[{{"HostIp":"127.0.0.1","HostPort":"{port}"}}]}}}}}}]' ;;
  stop|rm) rm -f image ;;
  run)
    if [ -f fail-run ]; then echo 'exec format error' >&2; exit 1; fi
    for arg in "$@"; do case "$arg" in sha256:*) printf '%s' "$arg" > image ;; esac; done
    touch started
    if [ -f die-after-run ]; then touch down; fi
    echo '{CID}' ;;
  secret) printf '[]' ;;
esac
exit 0
"#,
        dir = dir.display(),
    );
    let bin = dir.join("engine");
    std::fs::write(&bin, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

#[tokio::test]
async fn a_failed_snapshot_stops_the_update_and_brings_the_old_version_back() {
    for v2 in [false, true] {
        let scene = Scene::new(v2, true).await;
        let server = spawn_health_server_on_marker(scene.port, scene.path("started"));
        scene.set("fail-export", "");

        let error = scene
            .update('b', SnapshotPolicy::Required)
            .await
            .expect_err("a failed snapshot must stop the update");
        assert!(
            error.contains("no space left on device"),
            "v2={v2}: {error}"
        );
        assert!(error.contains("restored"), "v2={v2}: {error}");
        assert_eq!(scene.running_image(), Some(digest('a')), "v2={v2}");
        let started_new = scene
            .log()
            .lines()
            .any(|line| line.starts_with("run ") && line.contains(&digest('b')));
        assert!(!started_new, "v2={v2}: the new version must never start");
        scene.assert_still_on_first_version();
        let attempt = last_attempt(&scene.store, &scene.project.id).unwrap();
        assert_eq!(attempt.outcome, SnapshotOutcome::Failed);
        assert!(attempt.update_stopped);
        assert!(scene.journal().is_none());

        // The app's port is only answered while its container runs.
        server.abort();
        let _ = server.await;
        scene.unset("started");
        let server = spawn_health_server_on_marker(scene.port, scene.path("started"));

        // The owner can choose to go ahead, for this update only.
        let exports = scene.log().matches("volume export").count();
        let updated = scene
            .update('c', SnapshotPolicy::Skip)
            .await
            .unwrap_or_else(|error| panic!("v2={v2}: {error}"));
        assert!(!updated.has_pending_changes());
        assert_eq!(scene.running_image(), Some(digest('c')));
        assert_eq!(scene.log().matches("volume export").count(), exports);
        let attempt = last_attempt(&scene.store, &scene.project.id).unwrap();
        assert_eq!(attempt.outcome, SnapshotOutcome::Skipped);
        assert!(!attempt.update_stopped);
        assert!(scene.journal().is_none());
        assert!(!scene.log().contains("volume rm"), "data is never removed");
        server.abort();
    }
}

#[tokio::test]
async fn a_stopped_pocket_stays_stopped_when_its_snapshot_fails() {
    for v2 in [false, true] {
        let scene = Scene::new(v2, false).await;
        scene.set("fail-export", "");
        scene
            .update('b', SnapshotPolicy::Required)
            .await
            .expect_err("a failed snapshot must stop the update");
        scene.assert_still_on_first_version();
        assert_eq!(scene.running_image(), None, "v2={v2}");

        // Rebuilding a missing image is the only way to start, so it goes on.
        scene
            .update('c', SnapshotPolicy::BestEffort)
            .await
            .unwrap_or_else(|error| panic!("v2={v2}: {error}"));
        let attempt = last_attempt(&scene.store, &scene.project.id).unwrap();
        assert_eq!(attempt.outcome, SnapshotOutcome::Failed);
        assert!(!attempt.update_stopped);

        scene.unset("fail-export");
        scene.update('d', SnapshotPolicy::Required).await.unwrap();
        let attempt = last_attempt(&scene.store, &scene.project.id).unwrap();
        assert_eq!(attempt.outcome, SnapshotOutcome::Saved);
        assert_eq!(list(&scene.store, &scene.project.id).unwrap().len(), 1);
        assert_eq!(scene.running_image(), None, "v2={v2}");
    }
}

#[tokio::test]
async fn an_interrupted_update_is_undone_before_the_pocket_is_used_again() {
    for v2 in [false, true] {
        let scene = Scene::new(v2, true).await;
        // Nothing answers the health check, so the update waits here until it
        // is dropped, as when Pockets is killed.
        let new_version_started = async {
            while scene.running_image() != Some(digest('b')) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };
        tokio::select! {
            result = scene.update('b', SnapshotPolicy::Required) => {
                panic!("v2={v2}: the update ended early: {result:?}")
            }
            () = new_version_started => {}
        }
        let tx = scene
            .journal()
            .expect("an unfinished update leaves a journal");
        let error = require_recovered(&scene.store, &scene.project.id).unwrap_err();
        assert!(error.contains("unfinished update"), "{error}");

        let recover = |tx| {
            recover_transaction(
                &scene.store,
                &scene.project,
                tx,
                scene.temp.path(),
                Some(scene.rt.clone()),
            )
        };
        // Recovery waits for the engine rather than giving up.
        scene.set("down", "");
        recover(tx.clone()).await.unwrap_err();
        assert!(scene.journal().is_some());

        scene.unset("down");
        recover(tx).await.unwrap();
        assert_eq!(scene.running_image(), None, "v2={v2}: new version removed");
        assert!(scene.journal().is_none());
        scene.assert_still_on_first_version();
        assert_eq!(list(&scene.store, &scene.project.id).unwrap().len(), 1);
        assert!(!scene.log().contains("volume rm"), "data is never removed");
    }
}

#[tokio::test]
async fn an_engine_lost_during_an_update_leaves_it_to_be_recovered() {
    for v2 in [false, true] {
        let scene = Scene::new(v2, true).await;
        scene.set("die-after-run", "");
        scene
            .update('b', SnapshotPolicy::Required)
            .await
            .expect_err("the engine went away");
        assert_eq!(scene.running_image(), Some(digest('b')));
        assert!(
            scene.journal().is_some(),
            "v2={v2}: the new version may still be there"
        );
        scene.assert_still_on_first_version();
    }
}

#[tokio::test]
async fn retrying_a_broken_update_keeps_the_snapshot_from_before_the_first_try() {
    for v2 in [false, true] {
        let scene = Scene::new(v2, false).await;
        let ids = || -> Vec<String> {
            list(&scene.store, &scene.project.id)
                .unwrap()
                .into_iter()
                .map(|snapshot| snapshot.id)
                .collect()
        };
        // Updates that finish keep the newest two, as before.
        let mut finished = Vec::new();
        for digit in ['b', 'c', 'd'] {
            scene
                .update(digit, SnapshotPolicy::Required)
                .await
                .unwrap_or_else(|error| panic!("v2={v2}: {error}"));
            finished.insert(0, ids()[0].clone());
        }
        assert_eq!(ids(), finished[..2], "v2={v2}");

        // The new version never answers its health check.
        scene.set("image", &digest('d'));
        scene.set("fail-run", "");
        let mut failed = Vec::new();
        for digit in ['e', 'f', '1', '2'] {
            scene.set("image", &digest('d'));
            scene
                .update(digit, SnapshotPolicy::Required)
                .await
                .expect_err("the new version cannot start");
            let newest = list(&scene.store, &scene.project.id).unwrap();
            assert!(newest[0].update_pending);
            failed.push(newest[0].id.clone());
        }
        assert_eq!(
            ids(),
            [failed[3].clone(), failed[0].clone()],
            "v2={v2}: the newest, and the one from before anything went wrong"
        );

        // Once an update finishes, the usual newest two are kept again.
        std::fs::remove_file(scene.path("fail-run")).unwrap();
        let _ = std::fs::remove_file(scene.path("image"));
        scene.update('3', SnapshotPolicy::Required).await.unwrap();
        assert!(list(&scene.store, &scene.project.id)
            .unwrap()
            .iter()
            .all(|snapshot| !snapshot.update_pending));
        let good = ids()[0].clone();
        scene.update('4', SnapshotPolicy::Required).await.unwrap();
        assert_eq!(ids()[1], good, "v2={v2}");
        assert!(!ids().contains(&failed[0]));
    }
}
