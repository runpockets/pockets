//! Opt-in live cross-engine PostgreSQL 17 multi-volume backup/restore and
//! crash-recovery integration test across BOTH Docker and Podman.
//!
//! Run with:
//! `cargo test -p pockets-core --lib backup_live -- --ignored --nocapture --test-threads=1`

use std::path::{Path, PathBuf};

use crate::backup_v2::{
    self, inspect_v2_bundle, read_tx_journal, write_tx_journal, BackupScope, LifecycleTransaction,
    TxKind, TxPhase,
};
use crate::engine::{self, ContainerRuntime, EngineKind};
use crate::orchestrator;
use crate::pocket::PocketState;
use crate::runtime_settings::{change_project_runtime_settings, Change, Environment, VariableKind};
use crate::{creation, project_lifecycle, runtime, source, AppContext};

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/postgres-backup-demo")
}

// Keep the fixture on the normal import path even on CI without either engine.
#[test]
fn postgres_fixture_imports_and_requires_a_runtime_secret() {
    use crate::compose::{compile_app_plan, CompileMode};
    use std::collections::BTreeMap;

    let temp = tempfile::tempdir().unwrap();
    let store = crate::projects::Store::new(temp.path().join("projects"));
    let project = source::import_project(&store, &fixture_dir()).unwrap();
    let source = store.source_path(&project.id).unwrap();
    let compile = |values: &BTreeMap<String, String>| {
        compile_app_plan(
            &project.manifest,
            &source,
            values,
            CompileMode::RuntimeExecution,
        )
    };
    let key = "POSTGRES_PASSWORD";
    let missing = compile(&BTreeMap::new()).unwrap_err();
    assert!(missing.contains(key), "{missing}");

    let values = BTreeMap::from([(key.to_owned(), "fixture-only".to_owned())]);
    let plan = compile(&values).unwrap();
    let database = &plan.services["database"];
    assert!(database.secret_env_keys.contains(key));
    assert_eq!(database.environment[key], values[key]);
}

async fn psql(rt: &ContainerRuntime, project_id: &str, sql: &str) -> Result<String, String> {
    let cname = orchestrator::service_container_name(project_id, "database");
    let out = runtime::run(
        rt.binary(),
        &[
            "exec", &cname, "psql", "-U", "pockets", "-d", "finance", "-tAc", sql,
        ],
    )
    .await?;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

async fn run_cross_engine_postgres_suite() -> Result<(), String> {
    let _ports = crate::local_sites::lock_live_test_ports()?;
    let (docker_rt, _) = engine::resolve_runtime(EngineKind::Docker).await?;
    let (podman_rt, _) = engine::resolve_runtime(EngineKind::Podman).await?;

    let tmp = tempfile::Builder::new()
        .prefix("pockets-pg-backup-live-")
        .tempdir_in("/tmp")
        .map_err(|e| format!("tempdir: {e}"))?;

    let docker_ctx = AppContext::new(tmp.path().join("docker-data"));
    let podman_ctx = AppContext::new(tmp.path().join("podman-data"));
    engine::set_default_engine(docker_ctx.data_dir(), EngineKind::Docker).await?;
    engine::set_default_engine(podman_ctx.data_dir(), EngineKind::Podman).await?;

    let docker_proj = source::import_project(&docker_ctx.store(), &fixture_dir())?;
    let podman_proj = source::import_project(&podman_ctx.store(), &fixture_dir())?;
    let docker_id = docker_proj.id.clone();
    let podman_id = podman_proj.id.clone();

    let outcome = drive_cross_engine_steps(
        &docker_ctx,
        &docker_rt,
        &docker_id,
        &podman_ctx,
        &podman_rt,
        &podman_id,
        tmp.path(),
    )
    .await;

    let clean_d = project_lifecycle::delete_project(&docker_ctx, docker_id.clone()).await;
    let clean_p = project_lifecycle::delete_project(&podman_ctx, podman_id.clone()).await;

    match (outcome, clean_d, clean_p) {
        (Ok(()), Ok(()), Ok(())) => Ok(()),
        (Err(e), _, _) => Err(e),
        (Ok(()), Err(c), _) => Err(format!("suite passed but Docker cleanup failed: {c}")),
        (Ok(()), Ok(()), Err(c)) => Err(format!("suite passed but Podman cleanup failed: {c}")),
    }
}

async fn drive_cross_engine_steps(
    docker_ctx: &AppContext,
    docker_rt: &ContainerRuntime,
    docker_id: &str,
    podman_ctx: &AppContext,
    podman_rt: &ContainerRuntime,
    podman_id: &str,
    tmp_root: &Path,
) -> Result<(), String> {
    // Both temporary stores need the same credential when the database
    // moves between engines. Use the normal runtime settings path so the
    // automatic restart after backup also has access to the secret.
    let password = uuid::Uuid::new_v4().simple().to_string();
    for (ctx, id) in [(docker_ctx, docker_id), (podman_ctx, podman_id)] {
        change_project_runtime_settings(
            ctx,
            id.to_owned(),
            Environment::Installed,
            Change::Set {
                name: "POSTGRES_PASSWORD".to_owned(),
                kind: VariableKind::Secret,
                value: password.clone(),
                replace: false,
            },
        )
        .await?;
    }

    // 1. Build & start Postgres 17 multi-volume Pocket on Docker.
    let _ = creation::build_project(docker_ctx, docker_id.to_owned()).await?;
    let started_d = project_lifecycle::start_project(docker_ctx, docker_id.to_owned()).await?;
    if !started_d.ready || started_d.status.state != PocketState::Running {
        return Err(format!(
            "Docker Postgres Pocket did not start: {:?}",
            started_d.status
        ));
    }
    eprintln!("[backup_live] Started real PostgreSQL 17 Pocket on Docker");

    // 2. Verify backup coverage report.
    let cov = project_lifecycle::project_backup_coverage(docker_ctx, docker_id.to_owned()).await?;
    if cov.auto_volumes != vec!["pgdata"]
        || cov.manual_volumes != vec!["app_files"]
        || cov.excluded_volumes != vec!["temp_cache"]
        || !cov.has_database_workload
    {
        return Err(format!("unexpected backup coverage: {cov:?}"));
    }
    eprintln!(
        "[backup_live] Backup coverage accurate: auto={:?}, manual={:?}, excluded={:?}",
        cov.auto_volumes, cov.manual_volumes, cov.excluded_volumes
    );

    // 3. Create table + rows in PostgreSQL on Docker & write files to app_files + temp_cache.
    psql(
        docker_rt,
        docker_id,
        "CREATE TABLE ledger (id SERIAL PRIMARY KEY, memo TEXT NOT NULL); \
         INSERT INTO ledger (memo) VALUES ('docker-row-1'), ('docker-row-2');",
    )
    .await?;
    let app_d = orchestrator::service_container_name(docker_id, "app");
    runtime::run(
        docker_rt.binary(),
        &[
            "exec",
            &app_d,
            "sh",
            "-c",
            "echo saved-attachment > /app-files/doc.txt && echo ephemeral > /tmp-cache/scratch.txt",
        ],
    )
    .await?;
    eprintln!("[backup_live] Wrote 2 Postgres rows + app_files + temp_cache on Docker");

    // 4. Export v2 `.pockets-backup.tar` from Docker (quiescing Postgres cleanly!).
    let docker_bundle = tmp_root.join("from-docker.pockets-backup.tar");
    let suggested = project_lifecycle::export_project_data_to_path(
        docker_ctx,
        docker_id.to_owned(),
        &docker_bundle,
    )
    .await?
    .file_name;
    if !suggested.ends_with(".pockets-backup.tar") {
        return Err(format!(
            "expected .pockets-backup.tar filename, got {suggested}"
        ));
    }
    let manifest_d = inspect_v2_bundle(&docker_bundle)?
        .ok_or("Docker export did not produce a v2 backup bundle")?;
    if manifest_d.runtime_engine != EngineKind::Docker || manifest_d.volumes.len() != 2 {
        return Err(format!("unexpected Docker backup manifest: {manifest_d:?}"));
    }
    if !manifest_d
        .skipped_volumes
        .iter()
        .any(|s| s.name == "temp_cache")
    {
        return Err(format!(
            "temp_cache should be skipped: {:?}",
            manifest_d.skipped_volumes
        ));
    }
    eprintln!(
        "[backup_live] Exported verified v2 bundle from Docker ({} volumes, temp_cache excluded)",
        manifest_d.volumes.len()
    );

    // 5. Build fresh Pocket on Podman 6.2.1 & restore Docker's v2 bundle into Podman!
    let _ = creation::build_project(podman_ctx, podman_id.to_owned()).await?;
    let _ = project_lifecycle::restore_project_data_from_path(
        podman_ctx,
        podman_id.to_owned(),
        &docker_bundle,
        Some(suggested.clone()),
    )
    .await?;
    let started_p = project_lifecycle::start_project(podman_ctx, podman_id.to_owned()).await?;
    if !started_p.ready || started_p.status.state != PocketState::Running {
        return Err(format!(
            "Podman Postgres Pocket failed to boot after cross-engine restore from Docker: {:?}",
            started_p.status
        ));
    }
    let rows_on_podman = psql(podman_rt, podman_id, "SELECT memo FROM ledger ORDER BY id;").await?;
    if rows_on_podman != "docker-row-1\ndocker-row-2" {
        return Err(format!(
            "Cross-engine Docker -> Podman Postgres data mismatch: {rows_on_podman:?}"
        ));
    }
    let app_p = orchestrator::service_container_name(podman_id, "app");
    let doc_on_podman = runtime::run(
        podman_rt.binary(),
        &["exec", &app_p, "cat", "/app-files/doc.txt"],
    )
    .await?;
    if String::from_utf8_lossy(&doc_on_podman.stdout).trim() != "saved-attachment" {
        return Err("Cross-engine Docker -> Podman app_files volume mismatch".to_owned());
    }
    eprintln!(
        "[backup_live] Cross-engine Docker -> Podman Postgres 17 & app_files verified 100% intact!"
    );

    // 6. Insert a 3rd row on Podman -> export v2 bundle from Podman -> restore BACK into Docker!
    psql(
        podman_rt,
        podman_id,
        "INSERT INTO ledger (memo) VALUES ('podman-row-3');",
    )
    .await?;
    let podman_bundle = tmp_root.join("from-podman.pockets-backup.tar");
    let _ = project_lifecycle::export_project_data_to_path(
        podman_ctx,
        podman_id.to_owned(),
        &podman_bundle,
    )
    .await?;
    let _ = project_lifecycle::restore_project_data_from_path(
        docker_ctx,
        docker_id.to_owned(),
        &podman_bundle,
        None,
    )
    .await?;
    let started_d2 = project_lifecycle::start_project(docker_ctx, docker_id.to_owned()).await?;
    if !started_d2.ready {
        return Err(
            "Docker Postgres Pocket failed to boot after Podman -> Docker restore".to_owned(),
        );
    }
    let rows_back_on_docker =
        psql(docker_rt, docker_id, "SELECT memo FROM ledger ORDER BY id;").await?;
    if rows_back_on_docker != "docker-row-1\ndocker-row-2\npodman-row-3" {
        return Err(format!(
            "Cross-engine Podman -> Docker Postgres data mismatch: {rows_back_on_docker:?}"
        ));
    }
    eprintln!(
        "[backup_live] Cross-engine Podman -> Docker Postgres 17 verified (all 3 rows intact)!"
    );

    // 7. Simulate daemon crash mid-restore (`tx.json` left in Applying with corrupted volume)
    //    and verify `recover_interrupted_transactions` automatically rolls back cleanly!
    let store_d = docker_ctx.store();
    let proj_d = store_d.load(docker_id)?;
    let plan_d = crate::compose::compile_app_plan(
        proj_d.installed_manifest(),
        &store_d.source_path(docker_id)?,
        &Default::default(),
        crate::compose::CompileMode::StaticValidation,
    )?;
    let staging_d = docker_ctx.staging_dir()?;
    let simulated_rb = staging_d.join(format!("pockets-restore-rollback-{docker_id}-simcrash.tar"));
    backup_v2::export_plan_backup(
        docker_rt,
        docker_id,
        &plan_d,
        &simulated_rb,
        &staging_d,
        BackupScope::RollbackExact,
        Some(&["pgdata".to_owned(), "app_files".to_owned()]),
    )
    .await?;
    // Wipe volumes to simulate partial destructive restore before crash!
    backup_v2::reset_plan_managed_volumes(docker_rt, docker_id, &plan_d).await?;
    write_tx_journal(
        &store_d,
        &LifecycleTransaction {
            binding: None,
            superseded_by: None,
            tx_id: "simcrash".to_owned(),
            project_id: docker_id.to_owned(),
            kind: TxKind::MultiVolumeRestore,
            phase: TxPhase::Applying,
            started_at_seconds: 1_700_000_000,
            rollback_digest: None,
            rollback_bundle_path: Some(simulated_rb.clone()),
            target_volumes: vec!["pgdata".to_owned(), "app_files".to_owned()],
        },
    )?;

    let recovery_notes = backup_v2::recover_interrupted_transactions(docker_ctx).await;
    if read_tx_journal(&store_d, docker_id)?.is_some() {
        return Err(format!(
            "tx.json was not cleared after recovery: {recovery_notes:?}"
        ));
    }
    let recovered_d = project_lifecycle::start_project(docker_ctx, docker_id.to_owned()).await?;
    if !recovered_d.ready {
        return Err("Docker Postgres failed to start after crash-recovery rollback".to_owned());
    }
    let rows_after_crash =
        psql(docker_rt, docker_id, "SELECT memo FROM ledger ORDER BY id;").await?;
    if rows_after_crash != "docker-row-1\ndocker-row-2\npodman-row-3" {
        return Err(format!(
            "Crash recovery did not restore original 3 Postgres rows: {rows_after_crash:?}"
        ));
    }
    eprintln!("[backup_live] Crash-recovery journal (`tx.json`) automatically rolled back interrupted restore — all 3 Postgres rows recovered!");

    Ok(())
}

#[tokio::test]
#[ignore = "requires both running Docker Desktop and Podman; verifies cross-engine PostgreSQL 17 backup/restore & crash recovery"]
async fn backup_live_cross_engine_postgres_and_crash_recovery() {
    if let Err(err) = run_cross_engine_postgres_suite().await {
        panic!("Cross-engine Postgres backup & recovery suite failed: {err}");
    }
}
