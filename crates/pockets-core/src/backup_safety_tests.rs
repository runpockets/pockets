//! Backup and restore must never strand, blank or silently replace an
//! installed Pocket. These drive the real export, restore and recovery code
//! against a stateful stand-in for `podman`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::backup_v2::{self, TxPhase};
use crate::data_snapshots::{self, DataSnapshot};
use crate::engine::{ContainerRuntime, EngineKind, PocketRuntimeBinding, RuntimeIdentity};
use crate::lan::LanShares;
use crate::local_sites::Site;
use crate::pocket::{self, Target};
use crate::project_lifecycle::{
    export_data_with_runtime, preview_snapshot, restore_data_with_runtime, BackupContents,
    BackupExport, BackupExportError,
};
use crate::projects::{Project, Store};
use crate::recovery::{self, DataState, Recovered, RecoverySource};
use crate::CancelToken;

const CID: &str = "6e1f2c3d4b5a69788796a5b4c3d2e1f0a9b8c7d6e5f4a3b2c1d0e9f8a7b6c5d4";

struct Fixture {
    temp: tempfile::TempDir,
    store: Store,
    project: Project,
    rt: ContainerRuntime,
    port: u16,
}

impl Fixture {
    async fn v1() -> Self {
        let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/hello-pocket");
        Self::install(tempfile::tempdir().unwrap(), &example, "").await
    }

    async fn v2() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(
            source.join("pocket.yaml"),
            r#"apiVersion: pockets.dev/v1alpha2
kind: Pocket
metadata:
  id: demo-compose
  name: Demo Compose
  version: "0.1.0"
  description: Multi-service test pocket.
compatibility:
  architectures: [arm64, amd64]
compose:
  file: compose.yaml
  entrypoint:
    service: web
    port: 8080
    healthcheck: /health
  volumeBindings:
    data:
      type: managed
      backupPolicy: auto
"#,
        )
        .unwrap();
        std::fs::write(
            source.join("compose.yaml"),
            "services:\n  web:\n    build: .\n    ports:\n      - \"8080\"\n    volumes:\n      - data:/data\nvolumes:\n  data:\n",
        )
        .unwrap();
        std::fs::write(source.join("Containerfile"), "FROM scratch\n").unwrap();
        Self::install(temp, &source, "-web").await
    }

    /// Installs `source` with a running container and a volume holding `old`.
    async fn install(temp: tempfile::TempDir, source: &Path, service: &str) -> Self {
        let store = Store::new(temp.path().join("projects"));
        let project = crate::source::import_project(&store, source).unwrap();
        let image_id = format!("sha256:{}", "a".repeat(64));
        let service_images = if service.is_empty() {
            Default::default()
        } else {
            [("web".to_owned(), image_id.clone())].into()
        };
        let project = crate::project_updates::apply_candidate(
            &store,
            Path::new("/missing-podman"),
            crate::creation::BuiltCandidate {
                project,
                image_id,
                service_images,
                image_sources: Default::default(),
                runtime_binding: None,
            },
        )
        .await
        .unwrap();
        // Stores assign ports independently, so parallel fixtures would share
        // the first default. Pin an ephemeral one instead.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .unwrap()
            .port();
        Site::Managed(&project).address(&store, Some(port)).unwrap();
        let bin = write_engine(temp.path(), &project, service, port);
        for flag in ["container", "running"] {
            std::fs::write(temp.path().join(flag), "").unwrap();
        }
        std::fs::write(temp.path().join("volume"), tar_with(b"old")).unwrap();
        Self {
            temp,
            store,
            project,
            rt: ContainerRuntime::podman(bin),
            port,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.temp.path().join(name)
    }

    fn flag(&self, name: &str) {
        std::fs::write(self.path(name), "").unwrap();
    }

    fn running(&self) -> bool {
        self.path("running").exists()
    }

    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.path("calls"))
            .unwrap_or_default()
            .lines()
            .map(|line| line.trim_end().to_owned())
            .collect()
    }

    fn call_index(&self, prefix: &str) -> usize {
        let calls = self.calls();
        calls
            .iter()
            .position(|line| line.starts_with(prefix))
            .unwrap_or_else(|| panic!("no `{prefix}` call in {calls:#?}"))
    }

    fn assert_untouched(&self) {
        assert!(self.running(), "the Pocket must keep running");
        assert!(
            !self
                .calls()
                .iter()
                .any(|line| line.starts_with("stop ") || line.starts_with("rm ")),
            "nothing may be stopped: {:#?}",
            self.calls()
        );
    }

    fn corrupt_settings(&self) {
        let dir = self.path("runtime-secrets");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("{}__installed.json", self.project.id)),
            "{",
        )
        .unwrap();
    }

    async fn export(&self, cancel: &CancelToken) -> Result<BackupExport, BackupExportError> {
        let server = self.serve_health_once_started();
        let staging = self.path("tmp");
        std::fs::create_dir_all(&staging).unwrap();
        let result = export_data_with_runtime(
            &self.store,
            &self.rt,
            &self.project,
            BackupContents::Data,
            &self.path("backup.tar"),
            &staging,
            &LanShares::default(),
            cancel,
        )
        .await;
        server.abort();
        result
    }

    fn serve_health_once_started(&self) -> tokio::task::JoinHandle<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (marker, port) = (self.path("started"), self.port);
        tokio::spawn(async move {
            wait_for(&marker).await;
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                .await
                .unwrap();
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = socket.read(&mut buf).await;
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
            }
        })
    }

    fn target(&self) -> Target {
        Target::managed(
            self.project.installed_manifest(),
            &self.project.id,
            self.project.built_image_id.as_deref().unwrap(),
        )
        .unwrap()
    }

    async fn restore(&self) -> Result<(), String> {
        let source = self.path("incoming.tar");
        std::fs::write(&source, tar_with(b"new")).unwrap();
        pocket::restore_project_volume_with_runtime(
            &self.store,
            &self.project.id,
            &self.rt,
            &self.target(),
            &source,
            &self.path("tmp"),
            None,
        )
        .await
        .map(|_| ())
    }

    fn volume(&self) -> Option<Vec<u8>> {
        std::fs::read(self.path("volume")).ok()
    }

    fn snapshots(&self) -> Vec<DataSnapshot> {
        data_snapshots::list(&self.store, &self.project.id).unwrap()
    }

    /// The undo copies on offer.
    fn undo_copies(&self) -> Vec<DataSnapshot> {
        let mut all = self.snapshots();
        all.retain(|entry| entry.undo);
        all
    }

    /// Every archive kept for this Pocket, listed or not.
    fn stored_archives(&self) -> usize {
        std::fs::read_dir(self.path("backups").join(&self.project.id))
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "tar"))
                    .count()
            })
            .unwrap_or(0)
    }

    /// Saves the current volume as an ordinary pre-update snapshot.
    async fn snapshot(&self) -> DataSnapshot {
        self.stop();
        data_snapshots::capture_pre_update_with_runtime(
            &self.store,
            &self.rt,
            &self.project,
            &self.target(),
        )
        .await
        .unwrap()
        .unwrap()
    }

    fn stop(&self) {
        for flag in ["running", "container"] {
            let _ = std::fs::remove_file(self.path(flag));
        }
    }

    async fn restore_snapshot(&self, snapshot: &DataSnapshot) -> Result<bool, String> {
        let archive = data_snapshots::archive_path(&self.store, &self.project.id, &snapshot.id)?;
        std::fs::create_dir_all(self.path("tmp")).unwrap();
        restore_data_with_runtime(
            &self.store,
            &self.rt,
            &self.project,
            &archive,
            &snapshot.absent_volumes,
            &self.path("tmp"),
        )
        .await?
        .commit(&self.store, &self.project.id)
        .map(|(_, undo_saved)| undo_saved)
    }

    /// Runs a restore and drops it mid-import, as a killed daemon would.
    async fn interrupt_restore(&self) {
        self.flag("hang-import");
        let importing = self.path("importing");
        tokio::select! {
            result = self.restore() => panic!("restore should hang, got {result:?}"),
            () = wait_for(&importing) => {}
        }
        std::fs::remove_file(self.path("hang-import")).unwrap();
        assert_ne!(
            std::fs::read(self.path("volume")).unwrap(),
            tar_with(b"old"),
            "the interruption must leave a partial volume"
        );
    }

    async fn recover(&self) -> Result<(), String> {
        let Some(tx) = backup_v2::read_tx_journal(&self.store, &self.project.id)? else {
            return Ok(());
        };
        backup_v2::recover_transaction(
            &self.store,
            &self.project,
            tx,
            &self.path("tmp"),
            Some(self.rt.clone()),
        )
        .await
    }

    fn rollback_archives(&self) -> usize {
        std::fs::read_dir(self.path("tmp"))
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| {
                        entry
                            .file_name()
                            .to_string_lossy()
                            .starts_with("pockets-restore-rollback-")
                    })
                    .count()
            })
            .unwrap_or(0)
    }
}

async fn wait_for(path: &Path) {
    while !path.exists() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// A one-file ustar archive whose payload is `body`.
pub(crate) fn export_script(dir: &Path, payload: &[u8]) -> String {
    let path = dir.join("fixture-volume.tar");
    std::fs::write(&path, tar_with(payload)).unwrap();
    format!(
        r#"if [ "$1" = "volume" ] && [ "$2" = "export" ]; then cat '{}'; exit $?; fi"#,
        path.display()
    )
}

pub(crate) fn tar_with(body: &[u8]) -> Vec<u8> {
    let mut tar = vec![0u8; 2048];
    tar[..8].copy_from_slice(b"note.txt");
    tar[100..108].copy_from_slice(b"0000644\0");
    tar[108..116].copy_from_slice(b"0000000\0");
    tar[116..124].copy_from_slice(b"0000000\0");
    tar[124..136].copy_from_slice(format!("{:011o}\0", body.len()).as_bytes());
    tar[136..148].copy_from_slice(b"00000000000\0");
    tar[148..156].copy_from_slice(b"        ");
    tar[156] = b'0';
    tar[257..263].copy_from_slice(b"ustar\0");
    tar[263..265].copy_from_slice(b"00");
    let sum: u32 = tar[..512].iter().map(|b| u32::from(*b)).sum();
    tar[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    tar[512..512 + body.len()].copy_from_slice(body);
    tar
}

/// A `podman` whose container and volume live as files in `dir`. Flag files
/// inject failures: `fail-ps-once`, `fail-run`, `fail-import`, `hang-import`
/// and `hang-export`.
fn write_engine(dir: &Path, project: &Project, service: &str, port: u16) -> PathBuf {
    let id = &project.id;
    let name = format!("pockets-project-{id}{service}");
    let container_port = if service.is_empty() {
        project.installed_manifest().web.port
    } else {
        8080
    };
    let labels = format!(
        r#""Labels":{{"{}":"project-{id}","dev.pockets.volume":"data"}}"#,
        pocket::OWNERSHIP_LABEL
    );
    let script = format!(
        r#"#!/bin/sh
cd '{dir}' || exit 9
{{ printf '%s ' "$@"; printf '\n'; }} >> calls
case "$1 $2" in
  "system df")
    if [ -f data-size ]; then
      printf 'Local Volumes space usage:\n\nVOLUME NAME  LINKS  SIZE\npockets-project-{id}-data  1  %s\n' "$(cat data-size)"
    fi
    exit 0 ;;
  "volume ls")
    case "$*" in *-extra*)
      if [ -f extra ]; then printf '[{{"Name":"pockets-project-{id}-extra"}}]'; else printf '[]'; fi
      exit 0 ;;
    esac
    if [ -f volume ]; then printf '[{{"Name":"pockets-project-{id}-data"}}]'; else printf '[]'; fi
    exit 0 ;;
  "volume inspect") printf '[{{{labels}}}]'; exit 0 ;;
  "volume rm") rm -f volume; exit 0 ;;
  "volume create")
    case "$*" in *-extra*) touch extra ;; *) touch volume ;; esac
    exit 0 ;;
  "volume export")
    if [ -f hang-export ]; then touch exporting; exec sleep 30; fi
    if [ -f fail-export ]; then echo 'no space left on device' >&2; exit 1; fi
    if [ -f running ]; then printf 'copied while running'; else cat volume; fi
    exit 0 ;;
  "volume import")
    if [ -f hang-import ]; then printf 'partial' > volume; touch importing; exec sleep 30; fi
    if [ -f fail-import-once ]; then rm fail-import-once; echo 'disk full' >&2; exit 1; fi
    if [ -f fail-import ]; then echo 'disk full' >&2; exit 1; fi
    cat > volume
    exit 0 ;;
  "network inspect")
    printf '[{{"Id":"net1","Name":"n","Driver":"bridge","Internal":false,{labels}}}]'; exit 0 ;;
  "network ls"|"secret ls") printf '[]'; exit 0 ;;
  "image exists") if [ -f images-gone ]; then exit 1; fi; exit 0 ;;
esac
case "$1" in
  build)
    if [ -f fail-build ]; then echo 'no network' >&2; exit 1; fi
    while [ $# -gt 0 ]; do
      if [ "$1" = --iidfile ]; then printf 'sha256:{rebuilt}' > "$2"; fi
      shift
    done
    rm -f images-gone ;;
  ps)
    if [ -f fail-ps-once ]; then rm fail-ps-once; echo 'engine busy' >&2; exit 1; fi
    if [ -f container ]; then printf '[{{"Id":"{CID}","Names":["{name}"]}}]'; else printf '[]'; fi ;;
  inspect)
    if [ -f running ]; then
      printf '[{{"Id":"{CID}","Name":"{name}","State":{{"Status":"running","Running":true,"Restarting":false,"ExitCode":0}},"Config":{{{labels}}},"NetworkSettings":{{"Ports":{{"{container_port}/tcp":[{{"HostIp":"127.0.0.1","HostPort":"{port}"}}]}}}}}}]'
    else
      printf '[{{"Id":"{CID}","Name":"{name}","State":{{"Status":"exited","Running":false,"Restarting":false,"ExitCode":0}},"Config":{{{labels}}},"NetworkSettings":{{"Ports":null}}}}]'
    fi ;;
  stop) rm -f running ;;
  rm) rm -f running container ;;
  run)
    if [ -f fail-run ]; then echo 'port already in use; Recent logs: SECRET-FROM-APP' >&2; exit 1; fi
    touch container running started
    printf '{CID}' ;;
esac
exit 0
"#,
        dir = dir.display(),
        rebuilt = "b".repeat(64),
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

fn failure(result: Result<BackupExport, BackupExportError>) -> String {
    match result {
        Err(BackupExportError::Failed(message)) => message,
        Err(BackupExportError::Cancelled) => panic!("export was cancelled"),
        Ok(export) => panic!("export should fail, got {export:?}"),
    }
}

fn success(result: Result<BackupExport, BackupExportError>) -> BackupExport {
    match result {
        Ok(export) => export,
        Err(BackupExportError::Failed(message)) => panic!("export failed: {message}"),
        Err(BackupExportError::Cancelled) => panic!("export was cancelled"),
    }
}

// --- v1 manual export ------------------------------------------------------

#[tokio::test]
async fn v1_export_stops_writes_before_copying_and_resumes() {
    let f = Fixture::v1().await;
    let export = success(f.export(&CancelToken::new()).await);
    assert_eq!(
        std::fs::read(f.path("backup.tar")).unwrap(),
        tar_with(b"old"),
        "the volume must be copied while the Pocket is stopped"
    );
    assert!(f.call_index("stop ") < f.call_index("volume export"));
    assert!(f.call_index("volume export") < f.call_index("run "));
    assert!(f.running());
    assert_eq!(export.restart_warning, None);
}

#[tokio::test]
async fn v1_export_leaves_a_stopped_pocket_stopped() {
    let f = Fixture::v1().await;
    std::fs::remove_file(f.path("running")).unwrap();
    // Settings are only needed to resume, so they must not block this backup.
    f.corrupt_settings();
    let export = success(f.export(&CancelToken::new()).await);
    assert_eq!(export.restart_warning, None);
    assert!(!f.running());
    assert!(!f.calls().iter().any(|line| line.starts_with("run ")));
}

#[tokio::test]
async fn v1_export_refuses_before_stopping_when_settings_are_unreadable() {
    let f = Fixture::v1().await;
    f.corrupt_settings();
    let message = failure(f.export(&CancelToken::new()).await);
    assert!(message.contains("runtime settings"), "got {message}");
    f.assert_untouched();
}

#[tokio::test]
async fn v1_cancelled_export_resumes_the_pocket() {
    let f = Fixture::v1().await;
    f.flag("hang-export");
    let cancel = CancelToken::new();
    let (result, ()) = tokio::join!(f.export(&cancel), async {
        wait_for(&f.path("exporting")).await;
        cancel.cancel();
    });
    assert!(matches!(result, Err(BackupExportError::Cancelled)));
    assert!(f.call_index("stop ") < f.call_index("run "));
    assert!(f.running());
    assert!(!f.path("backup.tar").exists());
}

#[tokio::test]
async fn v1_export_keeps_the_archive_and_reports_a_failed_restart() {
    let f = Fixture::v1().await;
    f.flag("fail-run");
    let export = success(f.export(&CancelToken::new()).await);
    assert!(f.path("backup.tar").exists());
    let warning = export.restart_warning.expect("restart failure is reported");
    assert!(warning.contains("port already in use"), "got {warning}");
    assert!(!warning.contains("SECRET-FROM-APP"));
}

// --- v2 manual export ------------------------------------------------------

#[tokio::test]
async fn v2_export_resumes_a_running_pocket() {
    let f = Fixture::v2().await;
    let export = success(f.export(&CancelToken::new()).await);
    assert_eq!(export.restart_warning, None);
    assert!(f.call_index("stop ") < f.call_index("volume export"));
    assert!(f.running());
}

#[tokio::test]
async fn v2_export_aborts_before_stopping_when_inspection_fails() {
    let f = Fixture::v2().await;
    f.flag("fail-ps-once");
    let message = failure(f.export(&CancelToken::new()).await);
    assert!(message.contains("engine busy"), "got {message}");
    f.assert_untouched();
}

#[tokio::test]
async fn v2_export_refuses_before_stopping_when_settings_are_unreadable() {
    let f = Fixture::v2().await;
    f.corrupt_settings();
    let message = failure(f.export(&CancelToken::new()).await);
    assert!(message.contains("runtime settings"), "got {message}");
    f.assert_untouched();
}

#[tokio::test]
async fn v2_export_keeps_the_archive_and_reports_a_failed_restart() {
    let f = Fixture::v2().await;
    f.flag("fail-run");
    let export = success(f.export(&CancelToken::new()).await);
    assert!(f.path("backup.tar").exists());
    let warning = export.restart_warning.expect("restart failure is reported");
    assert!(warning.contains("port already in use"), "got {warning}");
    assert!(!warning.contains("SECRET-FROM-APP"));
}

// --- v1 restore ------------------------------------------------------------

#[tokio::test]
async fn a_backup_that_cannot_fit_is_refused_before_stopping() {
    for f in [Fixture::v1().await, Fixture::v2().await] {
        std::fs::write(f.path("data-size"), "5GB").unwrap();
        let message = failure(f.export(&CancelToken::new()).await);
        assert!(message.contains("4 GiB limit"), "got {message}");
        f.assert_untouched();
        assert!(!f.path("backup.tar").exists());

        std::fs::write(f.path("data-size"), "2kB").unwrap();
        success(f.export(&CancelToken::new()).await);
    }
}

#[tokio::test]
async fn v1_restore_commits_and_leaves_nothing_behind() {
    let f = Fixture::v1().await;
    f.restore().await.unwrap();
    assert_eq!(std::fs::read(f.path("volume")).unwrap(), tar_with(b"new"));
    assert!(backup_v2::require_recovered(&f.store, &f.project.id).is_ok());
    assert_eq!(f.rollback_archives(), 0);
}

#[tokio::test]
async fn interrupted_v1_restore_blocks_start_then_recovers_the_original_data() {
    let f = Fixture::v1().await;
    f.interrupt_restore().await;
    assert!(
        backup_v2::require_recovered(&f.store, &f.project.id).is_err(),
        "a half-restored Pocket must not start"
    );
    // Recovery that itself fails must stay retryable.
    f.flag("fail-import");
    let err = f.recover().await.unwrap_err();
    assert!(err.contains("disk full"), "got {err}");
    assert!(backup_v2::require_recovered(&f.store, &f.project.id).is_err());
    std::fs::remove_file(f.path("fail-import")).unwrap();

    f.recover().await.unwrap();
    assert_eq!(std::fs::read(f.path("volume")).unwrap(), tar_with(b"old"));
    assert!(backup_v2::require_recovered(&f.store, &f.project.id).is_ok());
    assert_eq!(f.rollback_archives(), 0);
}

#[tokio::test]
async fn interrupted_v1_restore_recovers_an_originally_absent_volume() {
    let f = Fixture::v1().await;
    std::fs::remove_file(f.path("volume")).unwrap();
    f.interrupt_restore().await;
    f.recover().await.unwrap();
    assert!(!f.path("volume").exists(), "no volume existed beforehand");
    assert!(backup_v2::require_recovered(&f.store, &f.project.id).is_ok());
}

#[tokio::test]
async fn v1_recovery_refuses_when_its_rollback_archive_is_missing() {
    let f = Fixture::v1().await;
    f.interrupt_restore().await;
    let tx = backup_v2::read_tx_journal(&f.store, &f.project.id)
        .unwrap()
        .expect("interrupted restore is journaled");
    assert_eq!(tx.phase, TxPhase::Applying);
    std::fs::remove_file(tx.rollback_bundle_path.unwrap()).unwrap();
    let before = std::fs::read(f.path("volume")).unwrap();
    assert!(f.recover().await.unwrap_err().contains("missing"));
    assert_eq!(std::fs::read(f.path("volume")).unwrap(), before);
    assert!(backup_v2::require_recovered(&f.store, &f.project.id).is_err());
}

#[tokio::test]
async fn v1_restore_whose_rollback_fails_blocks_start_until_recovered() {
    let f = Fixture::v1().await;
    f.flag("fail-import");
    let err = f.restore().await.unwrap_err();
    assert!(err.contains("rollback also failed"), "got {err}");
    assert!(backup_v2::require_recovered(&f.store, &f.project.id).is_err());
    std::fs::remove_file(f.path("fail-import")).unwrap();
    f.recover().await.unwrap();
    assert_eq!(std::fs::read(f.path("volume")).unwrap(), tar_with(b"old"));
}

// --- restore preview and undo ------------------------------------------------

#[tokio::test]
async fn a_restore_can_be_undone_and_the_undo_undone() {
    for v2 in [false, true] {
        let f = if v2 {
            Fixture::v2().await
        } else {
            Fixture::v1().await
        };
        let saved = f.snapshot().await;
        std::fs::write(f.path("volume"), tar_with(b"later")).unwrap();

        assert!(f.restore_snapshot(&saved).await.unwrap(), "v2={v2}");
        assert_eq!(f.volume(), Some(tar_with(b"old")));
        let first = f.undo_copies();
        assert_eq!(first.len(), 1, "v2={v2}");
        assert_eq!(first[0].reason, "Before restore");
        assert_eq!(f.rollback_archives(), 0);

        assert!(f.restore_snapshot(&first[0]).await.unwrap());
        assert_eq!(f.volume(), Some(tar_with(b"later")), "v2={v2}: undone");
        let second = f.undo_copies();
        assert_eq!(second.len(), 1, "only the latest copy is kept");
        assert_ne!(second[0].id, first[0].id);
        assert_eq!(f.stored_archives(), 2, "the older copy is deleted");

        assert!(f.restore_snapshot(&second[0]).await.unwrap());
        assert_eq!(f.volume(), Some(tar_with(b"old")), "v2={v2}: redone");
        // The undo copy never takes a pre-update snapshot's place.
        assert!(f.snapshots().iter().any(|entry| entry.id == saved.id));
        for _ in 0..3 {
            f.snapshot().await;
        }
        assert_eq!(f.undo_copies().len(), 1);
    }
}

#[tokio::test]
async fn a_restore_without_a_saved_copy_changes_nothing() {
    for v2 in [false, true] {
        let f = if v2 {
            Fixture::v2().await
        } else {
            Fixture::v1().await
        };
        let saved = f.snapshot().await;
        std::fs::write(f.path("volume"), tar_with(b"later")).unwrap();
        assert!(f.restore_snapshot(&saved).await.unwrap());
        let undo = f.undo_copies();

        f.flag("fail-export");
        let error = f.restore_snapshot(&undo[0]).await.unwrap_err();
        assert!(error.contains("Nothing was restored"), "v2={v2}: {error}");
        assert!(error.contains("no space left"), "v2={v2}: {error}");
        assert_eq!(f.volume(), Some(tar_with(b"old")));
        assert_eq!(f.undo_copies(), undo, "the earlier copy is still there");
        assert_eq!(f.stored_archives(), 2);
        assert!(backup_v2::read_tx_journal(&f.store, &f.project.id)
            .unwrap()
            .is_none());

        // A failed import puts the data back and leaves the earlier copy too.
        std::fs::remove_file(f.path("fail-export")).unwrap();
        f.flag("fail-import-once");
        f.restore_snapshot(&undo[0]).await.unwrap_err();
        assert_eq!(f.volume(), Some(tar_with(b"old")), "v2={v2}");
        assert_eq!(f.undo_copies(), undo);
        assert_eq!(f.stored_archives(), 2);
    }
}

#[tokio::test]
async fn an_interrupted_restore_recovers_and_keeps_the_earlier_undo_copy() {
    for v2 in [false, true] {
        let f = if v2 {
            Fixture::v2().await
        } else {
            Fixture::v1().await
        };
        let saved = f.snapshot().await;
        std::fs::write(f.path("volume"), tar_with(b"later")).unwrap();
        assert!(f.restore_snapshot(&saved).await.unwrap());
        let undo = f.undo_copies();

        f.flag("hang-import");
        let importing = f.path("importing");
        tokio::select! {
            result = f.restore_snapshot(&undo[0]) => panic!("should hang, got {result:?}"),
            () = wait_for(&importing) => {}
        }
        std::fs::remove_file(f.path("hang-import")).unwrap();
        f.recover().await.unwrap();
        assert_eq!(f.volume(), Some(tar_with(b"old")), "v2={v2}");
        assert_eq!(f.undo_copies(), undo);
        assert_eq!(f.stored_archives(), 2);
        assert!(f.restore_snapshot(&undo[0]).await.unwrap());
        assert_eq!(f.volume(), Some(tar_with(b"later")));
        assert_eq!(f.undo_copies().len(), 1);
    }
}

#[tokio::test]
async fn restoring_into_an_empty_pocket_leaves_nothing_to_undo() {
    for v2 in [false, true] {
        let f = if v2 {
            Fixture::v2().await
        } else {
            Fixture::v1().await
        };
        let saved = f.snapshot().await;
        std::fs::remove_file(f.path("volume")).unwrap();
        assert!(!f.restore_snapshot(&saved).await.unwrap(), "v2={v2}");
        assert_eq!(f.volume(), Some(tar_with(b"old")));
        assert!(f.undo_copies().is_empty());
        assert_eq!(f.stored_archives(), 1);
    }
}

#[tokio::test]
async fn a_preview_describes_the_restore_without_touching_anything() {
    for v2 in [false, true] {
        let f = if v2 {
            Fixture::v2().await
        } else {
            Fixture::v1().await
        };
        let saved = f.snapshot().await;
        let calls = f.calls().len();
        let preview = preview_snapshot(&f.store, &f.project, &saved.id, &f.path("tmp")).unwrap();
        assert_eq!(preview.snapshot, saved);
        assert_eq!(
            preview.installed_version,
            f.project.installed_manifest().metadata.version
        );
        assert_eq!(preview.replaced, if v2 { vec!["data"] } else { vec![] });
        assert!(preview.removed.is_empty() && preview.unchanged.is_empty());
        assert_eq!(f.calls().len(), calls, "the engine is not used");

        // Damage shows up here, before the owner confirms anything.
        let archive = data_snapshots::archive_path(&f.store, &f.project.id, &saved.id).unwrap();
        let mut bytes = std::fs::read(&archive).unwrap();
        let position = if v2 {
            bytes.windows(3).rposition(|part| part == b"old").unwrap()
        } else {
            0
        };
        bytes[position] ^= 1;
        std::fs::write(&archive, bytes).unwrap();
        preview_snapshot(&f.store, &f.project, &saved.id, &f.path("tmp")).unwrap_err();
        std::fs::remove_file(&archive).unwrap();
        let error = preview_snapshot(&f.store, &f.project, &saved.id, &f.path("tmp")).unwrap_err();
        assert!(error.contains("could not be found"), "{error}");
    }
}

/// One volume had data and the other did not exist yet, so undoing the restore
/// must put one back and remove the other.
#[cfg(unix)]
#[tokio::test]
async fn undoing_a_restore_removes_volumes_it_created() {
    use std::os::unix::fs::PermissionsExt;
    let mut f = Fixture::v2().await;
    let source = f.path("source");
    let compose = std::fs::read_to_string(source.join("compose.yaml")).unwrap();
    std::fs::write(
        source.join("compose.yaml"),
        compose.replace(
            "      - data:/data\n",
            "      - data:/data\n      - extra:/extra\n",
        ) + "  extra:\n",
    )
    .unwrap();
    let project =
        crate::revisions::publish_working(&f.store, &f.project.id, &source, "Two").unwrap();
    let image_id = f.project.built_image_id.clone().unwrap();
    f.stop();
    f.project = crate::project_updates::apply_candidate(
        &f.store,
        f.rt.binary(),
        crate::creation::BuiltCandidate {
            project,
            service_images: [("web".to_owned(), image_id.clone())].into(),
            image_id,
            image_sources: Default::default(),
            runtime_binding: None,
        },
    )
    .await
    .unwrap();

    // An engine that keeps each volume in a file of its own.
    let bin = f.path("engine");
    let script = include_str!("../tests/fixtures/podman-backup.sh").replace(
        "project-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        &format!("project-{}", f.project.id),
    );
    std::fs::write(&bin, script).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
    f.rt = ContainerRuntime::podman(bin);
    let volume = |name| {
        f.path(&crate::orchestrator::service_volume_name(
            &f.project.id,
            name,
        ))
    };
    std::fs::write(volume("data"), tar_with(b"saved")).unwrap();
    std::fs::write(volume("extra"), tar_with(b"extra")).unwrap();
    let saved = f.snapshot().await;

    std::fs::write(volume("data"), tar_with(b"current")).unwrap();
    std::fs::remove_file(volume("extra")).unwrap();
    assert!(f.restore_snapshot(&saved).await.unwrap());
    assert_eq!(std::fs::read(volume("data")).unwrap(), tar_with(b"saved"));
    assert_eq!(std::fs::read(volume("extra")).unwrap(), tar_with(b"extra"));

    let undo = f.undo_copies().remove(0);
    assert_eq!(undo.absent_volumes, ["extra"]);
    let preview = preview_snapshot(&f.store, &f.project, &undo.id, &f.path("tmp")).unwrap();
    assert_eq!(preview.replaced, ["data"]);
    assert_eq!(preview.removed, ["extra"]);
    assert!(f.restore_snapshot(&undo).await.unwrap());
    assert_eq!(std::fs::read(volume("data")).unwrap(), tar_with(b"current"));
    assert!(!volume("extra").exists(), "it did not exist before");

    // The undo's own copy holds both volumes again.
    let redo = f.undo_copies().remove(0);
    assert!(redo.absent_volumes.is_empty());
    assert!(f.restore_snapshot(&redo).await.unwrap());
    assert_eq!(std::fs::read(volume("extra")).unwrap(), tar_with(b"extra"));
}

// --- recovery on a new machine ----------------------------------------------

/// The engine every fixture is recovered onto.
fn new_engine() -> RuntimeIdentity {
    RuntimeIdentity {
        engine: EngineKind::Podman,
        provider: Some("podman-machine-applehv".to_owned()),
        context: None,
        instance_id: Some("podman-machine-default:new".to_owned()),
        endpoint: None,
        binary_path: "/missing-podman".into(),
    }
}

impl Fixture {
    /// Leaves the records as they are, on a machine with an empty engine.
    fn move_to_new_machine(&mut self) {
        for name in ["container", "running", "volume"] {
            std::fs::remove_file(self.path(name)).unwrap();
        }
        self.flag("images-gone");
        let mut old = new_engine();
        old.instance_id = Some("podman-machine-default:old".to_owned());
        self.project.runtime_binding = Some(PocketRuntimeBinding::from_identity(&old));
        self.project.desired_running = true;
        self.store.save(&self.project).unwrap();
        std::fs::create_dir_all(self.path("tmp")).unwrap();
    }

    fn record(&self) -> Project {
        self.store.load(&self.project.id).unwrap()
    }

    fn locked(&self) -> bool {
        self.record()
            .effective_runtime_binding()
            .verify_against(&new_engine())
            .is_err()
    }

    async fn relocate(&self, source: RecoverySource) -> Result<Recovered, String> {
        recovery::recover_with_runtime(
            &self.store,
            &self.rt,
            &new_engine(),
            &self.record(),
            &source,
            &self.path("tmp"),
            &Default::default(),
            async { Ok(()) },
        )
        .await
    }

    fn incoming(&self) -> RecoverySource {
        let archive = self.path("incoming.tar");
        std::fs::write(&archive, tar_with(b"new")).unwrap();
        RecoverySource::Archive {
            path: archive,
            absent: Vec::new(),
        }
    }
}

#[tokio::test]
async fn recovery_rebuilds_restores_and_only_then_unlocks() {
    let mut f = Fixture::v1().await;
    f.move_to_new_machine();
    assert!(f.locked());
    let recovered = f.relocate(f.incoming()).await.unwrap();
    assert!(recovered.missing_volumes.is_empty());
    assert_eq!(f.volume(), Some(tar_with(b"new")));
    assert!(!f.locked());
    let record = f.record();
    let rebuilt = format!("sha256:{}", "b".repeat(64));
    assert_eq!(record.built_image_id.as_deref(), Some(rebuilt.as_str()));
    assert_eq!(record.installed.unwrap().image_id, rebuilt);
    assert!(
        !record.desired_running,
        "it must wait for the owner to start it"
    );
    assert!(f.call_index("build ") < f.call_index("volume import"));
}

#[tokio::test]
async fn recovery_refuses_a_bad_backup_before_changing_anything() {
    let mut f = Fixture::v1().await;
    f.move_to_new_machine();
    let path = f.path("bad.tar");
    std::fs::write(&path, b"not an archive").unwrap();
    let source = RecoverySource::Archive {
        path,
        absent: Vec::new(),
    };
    assert!(f.relocate(source).await.is_err());
    assert!(f.locked());
    assert_eq!(f.volume(), None);
    assert!(!f.calls().iter().any(|line| line.starts_with("build ")));
}

#[tokio::test]
async fn a_failed_recovery_stays_locked_and_can_be_retried() {
    for flag in ["fail-build", "fail-import"] {
        let mut f = Fixture::v1().await;
        f.move_to_new_machine();
        f.flag(flag);
        assert!(f.relocate(f.incoming()).await.is_err(), "{flag}");
        assert!(f.locked(), "{flag}");
        assert_eq!(f.volume(), None, "{flag} must not leave partial data");
        std::fs::remove_file(f.path(flag)).unwrap();
        f.relocate(f.incoming()).await.unwrap();
        assert_eq!(f.volume(), Some(tar_with(b"new")), "{flag}");
        assert!(!f.locked(), "{flag}");
    }
}

#[tokio::test]
async fn a_recovery_killed_midway_never_passes_partial_data_off_as_found() {
    let mut f = Fixture::v1().await;
    f.move_to_new_machine();
    f.flag("hang-import");
    let importing = f.path("importing");
    tokio::select! {
        _ = f.relocate(f.incoming()) => panic!("recovery should hang"),
        () = wait_for(&importing) => {}
    }
    std::fs::remove_file(f.path("hang-import")).unwrap();
    assert!(f.locked());
    assert!(f.volume().is_some(), "partial data is left behind");
    let state = recovery::data_state(&new_engine(), &f.store, &f.rt, &f.record()).await;
    assert_eq!(state.unwrap(), DataState::Missing);
    let refused = f
        .relocate(RecoverySource::Current { allow_empty: false })
        .await;
    assert!(refused.is_err());
    assert!(f.locked());
    f.relocate(f.incoming()).await.unwrap();
    assert_eq!(f.volume(), Some(tar_with(b"new")));
    assert!(!f.locked());
}

#[tokio::test]
async fn recovery_starts_empty_only_when_told_to() {
    let mut f = Fixture::v1().await;
    f.move_to_new_machine();
    let refused = f
        .relocate(RecoverySource::Current { allow_empty: false })
        .await;
    assert!(refused.unwrap_err().contains("no saved data"));
    assert!(f.locked());
    let recovered = f
        .relocate(RecoverySource::Current { allow_empty: true })
        .await
        .unwrap();
    assert_eq!(recovered.missing_volumes, ["data"]);
    assert!(!f.locked());
}

#[tokio::test]
async fn recovery_keeps_data_already_on_this_engine() {
    let mut f = Fixture::v1().await;
    f.move_to_new_machine();
    std::fs::write(f.path("volume"), tar_with(b"here")).unwrap();
    let state = recovery::data_state(&new_engine(), &f.store, &f.rt, &f.record()).await;
    assert_eq!(state.unwrap(), DataState::Found);
    f.relocate(RecoverySource::Current { allow_empty: false })
        .await
        .unwrap();
    assert_eq!(f.volume(), Some(tar_with(b"here")));
    assert!(!f.locked());
}

#[tokio::test]
async fn recovery_over_existing_data_can_be_undone() {
    let mut f = Fixture::v1().await;
    f.move_to_new_machine();
    std::fs::write(f.path("volume"), tar_with(b"here")).unwrap();
    let recovered = f.relocate(f.incoming()).await.unwrap();
    assert!(recovered.undo_saved);
    let copies = f.snapshots();
    let copy = copies.iter().find(|entry| entry.undo).unwrap();
    let archive = data_snapshots::archive_path(&f.store, &f.project.id, &copy.id).unwrap();
    assert_eq!(std::fs::read(archive).unwrap(), tar_with(b"here"));
}

#[tokio::test]
async fn a_failed_recovery_keeps_the_old_engines_unfinished_restore_on_record() {
    let mut f = Fixture::v1().await;
    let target = f.target().volume();
    f.move_to_new_machine();
    let mut tx = backup_v2::single_volume_restore(&f.project.id, target, Some(f.path("gone.tar")));
    tx.phase = TxPhase::Applying;
    backup_v2::write_tx_journal(&f.store, &tx).unwrap();
    f.flag("fail-import");
    assert!(f.relocate(f.incoming()).await.is_err());
    let kept = backup_v2::read_tx_journal(&f.store, &f.project.id).unwrap();
    assert_eq!(kept.unwrap().tx_id, tx.tx_id);
    std::fs::remove_file(f.path("fail-import")).unwrap();
    f.relocate(f.incoming()).await.unwrap();
    assert!(backup_v2::require_recovered(&f.store, &f.project.id).is_ok());
    assert!(!f.locked());
}

#[tokio::test]
async fn v2_recovery_rebuilds_every_service_image() {
    let mut f = Fixture::v2().await;
    f.move_to_new_machine();
    let refused = f
        .relocate(RecoverySource::Current { allow_empty: false })
        .await;
    assert!(refused.unwrap_err().contains("no saved data"));
    let recovered = f
        .relocate(RecoverySource::Current { allow_empty: true })
        .await
        .unwrap();
    assert_eq!(recovered.missing_volumes, ["data"]);
    let installed = f.record().installed.unwrap();
    let rebuilt = format!("sha256:{}", "b".repeat(64));
    assert_eq!(installed.image_id, rebuilt);
    assert_eq!(installed.service_images["web"], rebuilt);
    assert!(!f.locked());
}

#[tokio::test]
async fn missing_images_are_noticed_for_every_kind_of_pocket() {
    for f in [Fixture::v1().await, Fixture::v2().await] {
        assert!(!recovery::images_missing(&f.rt, &f.record()).await);
        f.flag("images-gone");
        assert!(recovery::images_missing(&f.rt, &f.record()).await);
    }
}

#[path = "whole_pocket_tests.rs"]
mod whole_pocket_tests;

#[tokio::test]
async fn same_engine_recovery_cannot_hide_a_partial_volume_from_startup() {
    let mut f = Fixture::v1().await;
    f.move_to_new_machine();
    f.project.runtime_binding = Some(PocketRuntimeBinding::from_identity(&new_engine()));
    f.store.save(&f.project).unwrap();
    f.flag("hang-import");
    let importing = f.path("importing");
    tokio::select! {
        _ = f.relocate(f.incoming()) => panic!("expected an interrupted import"),
        () = wait_for(&importing) => {}
    }
    assert!(backup_v2::require_recovered(&f.store, &f.project.id).is_err());
    std::fs::remove_file(f.path("hang-import")).unwrap();
    f.recover().await.unwrap();
    assert!(f.volume().is_none());
    assert!(!f.record().desired_running);
}

#[tokio::test]
async fn startup_after_committing_a_move_only_archives_the_source_journal() {
    let mut f = Fixture::v1().await;
    f.move_to_new_machine();
    let mut tx = backup_v2::single_volume_restore(&f.project.id, f.target().volume(), None);
    tx.phase = TxPhase::Applying;
    tx.binding = Some(f.project.effective_runtime_binding());
    tx.superseded_by = Some(PocketRuntimeBinding::from_identity(&new_engine()));
    backup_v2::write_tx_journal(&f.store, &tx).unwrap();
    assert!(f.recover().await.is_ok()); // the original engine can still settle it
    backup_v2::write_tx_journal(&f.store, &tx).unwrap();
    f.project.runtime_binding = tx.superseded_by.clone();
    f.store.save(&f.project).unwrap();
    std::fs::write(f.path("volume"), tar_with(b"destination")).unwrap();
    let calls = f.calls();
    f.recover().await.unwrap();
    assert_eq!(f.calls(), calls);
    assert_eq!(f.volume(), Some(tar_with(b"destination")));
    backup_v2::require_recovered(&f.store, &f.project.id).unwrap();
}

#[tokio::test]
async fn truncated_export_cannot_replace_an_existing_backup_or_become_a_snapshot() {
    let f = Fixture::v1().await;
    f.stop();
    let existing = f.path("manual.tar");
    std::fs::write(&existing, tar_with(b"last good")).unwrap();
    let mut cut_short = tar_with(b"partial");
    cut_short.truncate(1024);
    std::fs::write(f.path("volume"), cut_short).unwrap();
    let err = pocket::export_volume_with_runtime(&f.rt, &f.target(), &existing)
        .await
        .unwrap_err();
    assert!(err.contains("incomplete"), "{err}");
    assert_eq!(std::fs::read(existing).unwrap(), tar_with(b"last good"));
    assert!(data_snapshots::capture_pre_update_with_runtime(
        &f.store,
        &f.rt,
        &f.project,
        &f.target()
    )
    .await
    .is_err());
    assert!(f.snapshots().is_empty());
}

#[tokio::test]
async fn recovery_never_replays_source_journal_over_destination_data() {
    let mut f = Fixture::v1().await;
    f.move_to_new_machine();
    let mut journal = backup_v2::single_volume_restore(&f.project.id, f.target().volume(), None);
    journal.phase = TxPhase::Applying;
    backup_v2::write_tx_journal(&f.store, &journal).unwrap();
    std::fs::write(f.path("volume"), tar_with(b"unique-on-destination")).unwrap();
    let recovered = f.relocate(f.incoming()).await.unwrap();
    assert_eq!(f.volume(), Some(tar_with(b"new")));
    assert!(recovered.undo_saved);
    let undo = f.undo_copies().remove(0);
    f.restore_snapshot(&undo).await.unwrap();
    assert_eq!(f.volume(), Some(tar_with(b"unique-on-destination")));
}

#[tokio::test]
async fn clock_corrections_never_evict_the_new_snapshot() {
    let f = Fixture::v1().await;
    for _ in 0..2 {
        f.snapshot().await;
        data_snapshots::update_finished(&f.store, &f.project.id);
    }
    let path = f.path("backups").join(&f.project.id).join("snapshots.json");
    let mut json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for x in json["snapshots"].as_array_mut().unwrap() {
        x["createdAtSeconds"] = serde_json::json!(4_000_000_000_i64);
    }
    std::fs::write(&path, serde_json::to_vec(&json).unwrap()).unwrap();
    let new = f.snapshot().await;
    assert_eq!(f.snapshots()[0].id, new.id);
    assert!(data_snapshots::archive_path(&f.store, &f.project.id, &new.id).is_ok());
}

#[tokio::test]
async fn damaged_rollback_blocks_recovery_without_replacing_partial_data() {
    let f = Fixture::v1().await;
    f.interrupt_restore().await;
    let before = f.volume();
    let tx = backup_v2::read_tx_journal(&f.store, &f.project.id)
        .unwrap()
        .unwrap();
    let path = tx.rollback_bundle_path.unwrap();
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[512] ^= 1;
    std::fs::write(&path, bytes).unwrap();
    assert!(f.recover().await.unwrap_err().contains("damaged"));
    assert_eq!(f.volume(), before);
    assert!(path.exists());
    assert!(backup_v2::require_recovered(&f.store, &f.project.id).is_err());
}

#[tokio::test]
async fn zeroed_snapshot_cannot_replace_a_live_volume() {
    let f = Fixture::v1().await;
    let s = f.snapshot().await;
    let archive = data_snapshots::archive_path(&f.store, &f.project.id, &s.id).unwrap();
    std::fs::write(&archive, vec![0u8; s.bytes as usize]).unwrap();
    assert!(preview_snapshot(&f.store, &f.project, &s.id, &f.path("tmp")).is_err());
    assert!(f.restore_snapshot(&s).await.is_err());
    assert_eq!(f.volume(), Some(tar_with(b"old")));
}

#[tokio::test]
async fn unrestorable_links_are_rejected_at_capture() {
    let f = Fixture::v2().await;
    let mut bytes = tar_with(b"");
    bytes[156] = b'2';
    bytes[157..166].copy_from_slice(b"../shared");
    bytes[148..156].fill(b' ');
    let sum: u32 = bytes[..512].iter().map(|b| u32::from(*b)).sum();
    bytes[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    // Also model a legacy snapshot with matching checksums but an
    // unrestorable inner archive. Preview must catch this before confirm.
    let saved = f.snapshot().await;
    let archive = data_snapshots::archive_path(&f.store, &f.project.id, &saved.id).unwrap();
    let mut manifest = backup_v2::inspect_v2_bundle(&archive).unwrap().unwrap();
    std::fs::write(f.path("volume"), bytes).unwrap();
    let (size, digest) =
        backup_v2::file_size_and_sha256_cancellable(&f.path("volume"), None).unwrap();
    manifest.volumes[0].bytes = size;
    manifest.volumes[0].sha256 = digest;
    backup_v2::pack_v2_bundle_cancellable(
        &archive,
        &serde_json::to_vec(&manifest).unwrap(),
        &[("volumes/data.tar".into(), f.path("volume"))],
        None,
    )
    .unwrap();
    let err = preview_snapshot(&f.store, &f.project, &saved.id, &f.path("tmp")).unwrap_err();
    assert!(err.contains("link target"), "{err}");
    let err =
        data_snapshots::capture_pre_update_with_runtime(&f.store, &f.rt, &f.project, &f.target())
            .await
            .unwrap_err();
    assert!(err.contains("link target"), "{err}");
    assert_eq!(f.snapshots(), [saved]);
}

#[tokio::test]
async fn restore_commits_only_after_persisting_stopped_state() {
    for f in [Fixture::v1().await, Fixture::v2().await] {
        let mut p = f.record();
        p.desired_running = true;
        f.store.save(&p).unwrap();
        let s = f.snapshot().await;
        std::fs::write(f.path("volume"), tar_with(b"newer")).unwrap();
        f.restore_snapshot(&s).await.unwrap();
        assert!(
            !f.record().desired_running
                && backup_v2::read_tx_journal(&f.store, &p.id)
                    .unwrap()
                    .is_none()
        );
    }
}

const LINUX_ROOT: &str = "/home/user/.local/share/containers/storage";

/// A Pocket installed by a version that told Linux hosts apart only by the
/// path of their storage, and the identity that `host` has now.
fn installed_by_an_older_version(f: &mut Fixture, host: &str) -> RuntimeIdentity {
    let mut identity = new_engine();
    identity.provider = Some("podman-native".to_owned());
    identity.instance_id = Some(format!("native:{LINUX_ROOT}"));
    f.project.runtime_binding = Some(PocketRuntimeBinding::from_identity(&identity));
    f.store.save(&f.project).unwrap();
    let now = crate::engine::podman::native_identity(LINUX_ROOT, Some(host));
    identity.instance_id = Some(now);
    identity
}

#[tokio::test]
async fn an_update_on_linux_keeps_pockets_working() {
    for mut f in [Fixture::v1().await, Fixture::v2().await] {
        let live = installed_by_an_older_version(&mut f, "host-a");
        let keep = async |identity: &RuntimeIdentity, host| {
            recovery::keep_on_this_host(&f.store, &f.rt, identity, &f.project.id, Some(host))
                .await
                .unwrap()
        };
        assert!(f
            .record()
            .effective_runtime_binding()
            .verify_against(&live)
            .is_err());
        assert!(!keep(&live, "host-b").await, "not what this host is called");
        assert!(!keep(&new_engine(), "host-a").await, "another engine");
        assert!(keep(&live, "host-a").await);
        let kept = f.record();
        kept.effective_runtime_binding()
            .verify_against(&live)
            .unwrap();
        assert_eq!(kept.desired_running, f.project.desired_running);
        assert!(!keep(&live, "host-a").await, "nothing left to do");
    }
}

#[tokio::test]
async fn a_copied_data_folder_still_needs_recovering_on_linux() {
    for mut f in [Fixture::v1().await, Fixture::v2().await] {
        // The same user name on another computer gives the same path.
        let live = installed_by_an_older_version(&mut f, "host-b");
        let before = f.record();
        let data = std::fs::read(f.path("volume")).unwrap();
        std::fs::remove_file(f.path("volume")).unwrap();
        let keep = async || {
            recovery::keep_on_this_host(&f.store, &f.rt, &live, &f.project.id, Some("host-b"))
                .await
                .unwrap()
        };
        assert!(!keep().await, "its data is not here");

        // Data that an unfinished recovery left here may be partial.
        std::fs::write(f.path("volume"), data).unwrap();
        let folder = f.store.root().join(&f.project.id);
        for journal in ["tx.json", "recovery-0123.json"] {
            std::fs::write(folder.join(journal), "{}").unwrap();
            assert!(!keep().await, "{journal}");
            std::fs::remove_file(folder.join(journal)).unwrap();
        }
        assert_eq!(f.record(), before);
    }
}

/// A tar whose entries are (type, name, link target).
fn tar_of(entries: &[(u8, &str, &str)]) -> Vec<u8> {
    let mut tar = Vec::new();
    for (kind, name, link) in entries {
        let mut header = tar_with(b"")[..512].to_vec();
        header[..100].fill(0);
        header[..name.len()].copy_from_slice(name.as_bytes());
        header[156] = *kind;
        header[157..257].fill(0);
        header[157..157 + link.len()].copy_from_slice(link.as_bytes());
        header[148..156].fill(b' ');
        let sum: u32 = header.iter().map(|b| u32::from(*b)).sum();
        header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        tar.extend(header);
    }
    tar.resize(tar.len() + 1024, 0);
    tar
}

#[tokio::test]
async fn ordinary_links_can_be_backed_up_and_restored() {
    let f = Fixture::v2().await;
    let data = tar_of(&[
        (b'0', "archive/site/cert1.pem", ""),
        (b'2', "./live/site/cert.pem", "../../archive/site/cert1.pem"),
        (b'2', "current", "/data/releases/1"),
        (b'2', "cycle", "cycle"),
        (b'1', "archive/copy.pem", "archive/site/cert1.pem"),
    ]);
    std::fs::write(f.path("volume"), &data).unwrap();
    success(f.export(&CancelToken::new()).await);
    let snapshot = f.snapshot().await;
    std::fs::write(f.path("volume"), tar_with(b"newer")).unwrap();
    f.restore_snapshot(&snapshot).await.unwrap();
    assert_eq!(f.volume(), Some(data));
}

#[tokio::test]
async fn retry_after_failed_recovery_metadata_preserves_destination_undo() {
    for mut f in [Fixture::v1().await, Fixture::v2().await] {
        let snapshot = f.snapshot().await;
        let path = data_snapshots::archive_path(&f.store, &f.project.id, &snapshot.id).unwrap();
        let incoming = || RecoverySource::Archive {
            path: path.clone(),
            absent: vec![],
        };
        f.flag("container");
        f.flag("running");
        f.move_to_new_machine();
        let unique = tar_with(b"unique-on-destination");
        std::fs::write(f.path("volume"), &unique).unwrap();
        let inventory = f
            .store
            .root()
            .join(&f.project.id)
            .join("initialized-volumes.json");
        std::fs::create_dir(&inventory).unwrap();
        // Make the inventory write fail after the incoming data is imported.
        f.relocate(incoming()).await.unwrap_err();
        assert_eq!(f.volume(), Some(tar_with(b"old")));
        assert!(f.locked());
        std::fs::remove_dir(&inventory).unwrap();
        f.relocate(incoming()).await.unwrap();
        let undo = f.undo_copies().remove(0);
        f.restore_snapshot(&undo).await.unwrap();
        assert!(f.volume() == Some(unique), "retry erased pre-recovery data");
    }
}

#[tokio::test]
async fn changing_context_cannot_hide_a_partial_destination_import() {
    let mut f = Fixture::v1().await;
    f.move_to_new_machine();
    f.flag("hang-import");
    let importing = f.path("importing");
    tokio::select! {
        _ = f.relocate(f.incoming()) => panic!("expected interruption"),
        () = wait_for(&importing) => {}
    }
    std::fs::remove_file(f.path("hang-import")).unwrap();
    // Older versions hashed the entire binding, including the alias.
    let (destination, tx) = recovery::destination_journals(&f.store, &f.project.id)
        .unwrap()
        .remove(0);
    let original = backup_v2::tx_journal_path(&destination, &f.project.id).unwrap();
    use sha2::{Digest, Sha256};
    let old_key = Sha256::digest(serde_json::to_vec(tx.binding.as_ref().unwrap()).unwrap());
    std::fs::rename(
        &original,
        original.with_file_name(format!("recovery-{old_key:x}.json")),
    )
    .unwrap();
    let mut alias = new_engine();
    alias.context = Some("different-alias".into());
    PocketRuntimeBinding::from_identity(&new_engine())
        .verify_against(&alias)
        .unwrap();
    let before = f.volume();
    let state = recovery::data_state(&alias, &f.store, &f.rt, &f.record())
        .await
        .unwrap();
    let result = recovery::recover_with_runtime(
        &f.store,
        &f.rt,
        &alias,
        &f.record(),
        &RecoverySource::Current { allow_empty: false },
        &f.path("tmp"),
        &Default::default(),
        async { Ok(()) },
    )
    .await;
    assert_eq!(before, Some(b"partial".to_vec()));
    assert!(
        f.volume().is_none(),
        "rollback must remove the partial import"
    );
    assert!(f.locked());
    assert_eq!(state, DataState::Missing, "a partial volume is not ready");
    assert!(
        result.is_err(),
        "partial import accepted as complete after context alias change"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn running_update_records_newly_created_volumes_before_the_next_start() {
    for replace in [false, true] {
        let mut f = Fixture::v2().await;
        let source = f.path("source");
        let compose = std::fs::read_to_string(source.join("compose.yaml")).unwrap();
        let compose = if replace {
            let path = source.join("pocket.yaml");
            let manifest = std::fs::read_to_string(&path).unwrap();
            std::fs::write(path, manifest.replace("    data:", "    extra:")).unwrap();
            compose.replace("data", "extra")
        } else {
            compose.replace(
                "      - data:/data\n",
                "      - data:/data\n      - extra:/extra\n",
            ) + "  extra:\n"
        };
        std::fs::write(source.join("compose.yaml"), compose).unwrap();
        let previous = f.project.clone();
        let project =
            crate::revisions::publish_working(&f.store, &f.project.id, &source, "Two").unwrap();
        let image_id = f.project.built_image_id.clone().unwrap();
        recovery::record_volumes(&f.store, &f.project, &[]).unwrap();
        let health = f.serve_health_once_started();
        f.project = crate::project_updates::apply_candidate(
            &f.store,
            f.rt.binary(),
            crate::creation::BuiltCandidate {
                project,
                service_images: [("web".to_owned(), image_id.clone())].into(),
                image_id,
                image_sources: Default::default(),
                runtime_binding: None,
            },
        )
        .await
        .unwrap();

        health.abort();
        assert!(f.running());
        assert!(f.path("extra").exists(), "update must create extra");
        f.stop();
        std::fs::remove_file(f.path("extra")).unwrap();
        let counts = recovery::volume_counts(&f.store, &f.rt, &f.record(), true)
            .await
            .unwrap();
        assert_eq!(counts.expected, if replace { 1 } else { 2 });
        assert_eq!(
            counts.lost,
            ["extra"],
            "missing volume created by update went unnoticed"
        );
        if replace {
            // A crash between inventory write and installation save leaves
            // the previous project record authoritative.
            std::fs::remove_file(f.path("volume")).unwrap();
            let old = recovery::volume_counts(&f.store, &f.rt, &previous, false)
                .await
                .unwrap();
            assert_eq!(old.lost, ["data"]);
        }
    }
}
