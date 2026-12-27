use pockets_core::{
    app_plan::AppPlan,
    backup_v2::*,
    compose::{compile_app_plan, CompileMode},
    engine::ContainerRuntime,
    manifest,
    orchestrator::service_volume_name,
    pocket::{restore_volume, Target},
    projects::Store,
};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};
const ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn build_plan() -> AppPlan {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("compose.yaml"),
        "services:
  web:
    image: docker.io/library/alpine:3.20
    volumes: [one:/one, two:/two]
volumes:
  one: {}
  two: {}
",
    )
    .unwrap();
    let m = manifest::parse_manifest(
        "apiVersion: pockets.dev/v1alpha2
kind: Pocket
metadata: {id: test-app, name: Test, version: 1.0.0, description: Backup test.}
compatibility: {architectures: [arm64, amd64]}
compose:
  file: compose.yaml
  entrypoint: {service: web, port: 8080, healthcheck: /health}
",
    )
    .unwrap();
    compile_app_plan(
        &m,
        dir.path(),
        &Default::default(),
        CompileMode::StaticValidation,
    )
    .unwrap()
}

fn fixture_store(d: &Path) -> Store {
    use pockets_core::projects::{Project, SourceSummary};
    let store = Store::new(d.join("projects"));
    fs::create_dir_all(store.source_path(ID).unwrap()).unwrap();
    let mut project = Project::new(
        manifest::parse_manifest(include_str!("../../../examples/hello-pocket/pocket.yaml"))
            .unwrap(),
        SourceSummary {
            files: vec!["Containerfile".into(), "pocket.yaml".into()],
            total_bytes: 12,
            containerfile: "FROM scratch".into(),
            source_digest: "a".repeat(64),
        },
    )
    .unwrap();
    project.id = ID.into();
    project.desired_running = true;
    store.save(&project).unwrap();
    store
}

fn fake_engine(d: &Path) -> ContainerRuntime {
    let bin = d.join("engine");
    fs::write(&bin, include_str!("fixtures/podman-backup.sh")).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
    ContainerRuntime::podman(bin)
}
async fn sample_bundle(d: &Path) -> PathBuf {
    export_fixture(d, &build_plan()).await
}

async fn export_fixture(d: &Path, plan: &AppPlan) -> PathBuf {
    let src = tempfile::tempdir().unwrap();
    let rt = fake_engine(src.path());
    for key in plan.volumes.keys() {
        // Empty POSIX tar for each initialized volume.
        fs::write(src.path().join(service_volume_name(ID, key)), [0u8; 1024]).unwrap();
    }
    let archive = d.join("fixture.tar");
    let result = export_plan_backup(&rt, ID, plan, &archive, d, BackupScope::ManualFull, None)
        .await
        .unwrap();
    assert!(result.volumes.len() >= 2);
    archive
}
#[tokio::test]
async fn v1_refuses_v2_before_replacing_existing_data() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let rt = fake_engine(d);
    let path = d.join(service_volume_name(ID, "data"));
    fs::write(&path, [0u8; 1024]).unwrap();
    let bundle = sample_bundle(d).await;
    let target = Target::managed(
        &manifest::parse_manifest(include_str!("../../../examples/hello-pocket/pocket.yaml"))
            .unwrap(),
        ID,
        &format!("sha256:{}", "b".repeat(64)),
    )
    .unwrap();
    let result = restore_volume(rt.binary(), &target, &bundle, d).await;
    let events = fs::read_to_string(d.join("events")).unwrap_or_default();
    assert!(
        result.is_err() && !events.contains("volume rm") && !events.contains("volume import"),
        "restore {result:?}\n{events}"
    );
}
#[tokio::test]
async fn failed_restore_preserves_initial_absence_of_volumes() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let rt = fake_engine(d);
    let store = fixture_store(d);
    let plan = build_plan();
    let bundle = sample_bundle(d).await;
    let manifest = inspect_v2_bundle(&bundle).unwrap().unwrap();
    fs::write(
        d.join("fail-import"),
        service_volume_name(ID, &manifest.volumes[1].name),
    )
    .unwrap();
    // First exercise a mixed destination with a previously initialized volume.
    let original = d.join(service_volume_name(ID, &manifest.volumes[0].name));
    fs::write(&original, [0u8; 2048]).unwrap();
    let err = restore_plan_backup(&store, &rt, ID, &plan, &bundle, d)
        .await
        .unwrap_err();
    assert!(err.contains("simulated failure"), "{err}");
    assert_eq!(fs::read(&original).unwrap(), vec![0u8; 2048]);
    fs::remove_file(original).unwrap();
    let err = restore_plan_backup(&store, &rt, ID, &plan, &bundle, d)
        .await
        .unwrap_err();
    assert!(err.contains("simulated failure"), "{err}");
    let journal = read_tx_journal(&store, ID).unwrap();
    let remaining = rt.volume_list(None).await.unwrap();
    assert!(
        remaining.is_empty() && journal.is_none(),
        "{err} Remaining {remaining:?}, journal {journal:?}"
    );
}
#[tokio::test]
async fn failed_volume_inventory_blocks_machine_recreation() {
    let dir = tempfile::tempdir().unwrap();
    let rt = fake_engine(dir.path());
    fs::write(dir.path().join("offline"), "").unwrap();
    let inv = rt.inventory_pockets_resources().await;
    assert!(
        !inv.engine_reachable || inv.has_other_workloads(),
        "Incomplete inventory passed the current VM migration guard"
    );
}
#[tokio::test]
async fn valid_restore_control() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let rt = fake_engine(d);
    let store = fixture_store(d);
    let plan = build_plan();
    let bundle = sample_bundle(d).await;
    let restored = restore_plan_backup(&store, &rt, ID, &plan, &bundle, d)
        .await
        .unwrap();
    assert_eq!(
        rt.volume_list(None).await.unwrap().len(),
        restored.volumes.len()
    );
    assert!(read_tx_journal(&store, ID).unwrap().is_none());
}

#[tokio::test]
async fn pocketwatch_1_0_4_backup_restores_settings_and_leaves_prometheus_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let rt = fake_engine(d);
    let store = fixture_store(d);
    // PocketWatch 1.0.4 declared its policy at the top level, which Compose
    // ignored. Reproduce the old export and the corrected binding.
    fs::write(
        d.join("compose.yaml"),
        r#"services:
  web:
    image: docker.io/library/alpine:3.20
    volumes: [pocketwatch-data:/app, grafana-data:/grafana, prometheus-data:/prometheus]
volumes:
  pocketwatch-data: {}
  grafana-data: {}
  prometheus-data: {}
"#,
    )
    .unwrap();
    let compile = |bindings: &str| {
        let m = manifest::parse_manifest(&format!(
            r#"apiVersion: pockets.dev/v1alpha2
kind: Pocket
metadata: {{id: pocketwatch, name: PocketWatch, version: 1.0.4, description: Backup test.}}
compatibility: {{architectures: [arm64, amd64]}}
compose:
  file: compose.yaml
  entrypoint: {{service: web, port: 8080, healthcheck: /health}}
{bindings}:
    prometheus-data: {{type: managed, backupPolicy: exclude, workload: database}}
"#
        ))
        .unwrap();
        compile_app_plan(&m, d, &Default::default(), CompileMode::StaticValidation).unwrap()
    };
    let bundle = export_fixture(d, &compile("volumes")).await;
    assert_eq!(
        inspect_v2_bundle(&bundle).unwrap().unwrap().volumes.len(),
        3
    );
    let plan = compile("  volumeBindings");
    let key = service_volume_name(ID, "prometheus-data");
    let path = d.join(&key);
    fs::write(&path, [0u8; 2048]).unwrap();
    // Both rollback and a successful retry must leave the excluded volume alone.
    let fail = d.join("fail-import");
    fs::write(&fail, service_volume_name(ID, "pocketwatch-data")).unwrap();
    let error = restore_plan_backup(&store, &rt, ID, &plan, &bundle, d)
        .await
        .unwrap_err();
    assert!(error.contains("automatically rolled back"), "{error}");
    assert_eq!(rt.volume_list(None).await.unwrap(), vec![key.clone()]);
    fs::remove_file(fail).unwrap();
    let result = restore_plan_backup(&store, &rt, ID, &plan, &bundle, d)
        .await
        .unwrap();
    assert_eq!(result.volumes.len(), 2);
    assert_eq!(result.skipped_volumes.len(), 1);
    assert_eq!(result.skipped_volumes[0].name, "prometheus-data");
    for name in ["grafana-data", "pocketwatch-data"] {
        assert_eq!(
            fs::read(d.join(service_volume_name(ID, name))).unwrap(),
            vec![0; 1024]
        );
    }
    assert_eq!(fs::read(path).unwrap(), vec![0; 2048]);
    assert!(!fs::read_to_string(d.join("events")).unwrap().contains(&key));
    assert!(read_tx_journal(&store, ID).unwrap().is_none());
}

#[tokio::test]
async fn ineligible_or_unknown_targets_refuse_restore_before_engine_access() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let rt = fake_engine(d);
    let store = Store::new(d.join("projects"));
    let bundle = sample_bundle(d).await;
    let mut plan = build_plan();
    for vol in plan.volumes.values_mut() {
        vol.backup_policy = manifest::BackupPolicy::Exclude;
    }
    let err = restore_plan_backup(&store, &rt, ID, &plan, &bundle, d)
        .await
        .unwrap_err();
    assert!(err.contains("All volumes"), "{err}");
    plan.volumes.get_mut("one").unwrap().backup_policy = manifest::BackupPolicy::Auto;
    plan.volumes.get_mut("two").unwrap().volume_type = manifest::VolumeType::UserSelected;
    let mut missing = plan.clone();
    missing.volumes.remove("two");
    for target in [&plan, &missing] {
        let err = restore_plan_backup(&store, &rt, ID, target, &bundle, d)
            .await
            .unwrap_err();
        assert!(err.contains("not a managed volume"), "{err}");
    }
    assert!(!d.join("events").exists());
}

#[tokio::test]
async fn bundle_limit_includes_headers_and_padding() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let rt = fake_engine(d);
    let plan = build_plan();
    for key in plan.volumes.keys() {
        fs::write(d.join(service_volume_name(ID, key)), [0u8; 1024]).unwrap();
    }
    let archive = d.join("export.tar");
    export_plan_backup(&rt, ID, &plan, &archive, d, BackupScope::ManualFull, None)
        .await
        .unwrap();
    let size = fs::metadata(&archive).unwrap().len();
    let output = d.join("oversize.tar");
    let err = export_plan_backup_with_limit(
        &rt,
        ID,
        &plan,
        &output,
        d,
        BackupScope::ManualFull,
        None,
        Some(size - 1),
    )
    .await
    .unwrap_err();
    assert!(err.contains("overhead"), "{err}");
    assert!(!output.exists());
    export_plan_backup_with_limit(
        &rt,
        ID,
        &plan,
        &output,
        d,
        BackupScope::ManualFull,
        None,
        Some(size),
    )
    .await
    .unwrap();
}
