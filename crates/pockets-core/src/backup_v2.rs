//! Portable v2 multi-volume backup bundles (`.pockets-backup.tar`), backup
//! coverage reporting, coordinated quiesced snapshots, staged transactional
//! restores, and crash-recovery journaling (`tx.json`).
//!
//! Bundle layout (standard POSIX USTAR `.tar`, engine-portable across Podman
//! and Docker):
//! - `backup-manifest.json` — schemaVersion 2 metadata + per-volume SHA-256 & byte counts
//! - `volumes/<vol-name>.tar` — POSIX tar stream preserving numeric UID/GID & modes
//!
//! Legacy v1 single-volume `.tar` archives (without `backup-manifest.json`)
//! remain detected and supported seamlessly.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::app_plan::AppPlan;
use crate::engine::{ContainerRuntime, EngineKind};
use crate::manifest::{BackupPolicy, VolumeType, WorkloadKind};
use crate::orchestrator;
use crate::pocket::{PocketState, OWNERSHIP_LABEL};
use crate::projects::{validate_project_id, Project, Store};

pub const BACKUP_SCHEMA_VERSION: u32 = 2;
pub const BACKUP_MANIFEST_ENTRY: &str = "backup-manifest.json";
const MAX_MANIFEST_JSON_BYTES: u64 = 256 * 1024;
const MAX_VOLUME_TAR_BYTES: u64 = 4 * 1024 * 1024 * 1024; // 4 GiB per volume safety cap
const VOLUME_TRANSFER_TIMEOUT: Duration = Duration::from_secs(600);

/// Which volumes to include based on each volume's `backupPolicy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupScope {
    /// Automatic pre-update snapshots: includes only `backupPolicy: auto` managed volumes.
    AutoPreUpdate,
    /// User-initiated manual backup: includes `auto` + `manual` managed volumes.
    ManualFull,
    /// Internal pre-restore rollback snapshot: captures the exact volumes being overwritten.
    RollbackExact,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupManifestV2 {
    pub schema_version: u32,
    pub pocket_id: String,
    pub pocket_version: String,
    pub runtime_engine: EngineKind,
    pub created_at_seconds: i64,
    pub services: Vec<String>,
    pub volumes: Vec<BackedUpVolumeEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_volumes: Vec<SkippedVolumeEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackedUpVolumeEntry {
    pub name: String,
    #[serde(rename = "type")]
    pub volume_type: VolumeType,
    pub backup_policy: BackupPolicy,
    pub workload: WorkloadKind,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkippedVolumeEntry {
    pub name: String,
    pub backup_policy: BackupPolicy,
    pub reason: String,
}

/// Honest backup coverage summary surfaced in pre-update and Storage UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupCoverageReport {
    pub auto_volumes: Vec<String>,
    pub manual_volumes: Vec<String>,
    pub excluded_volumes: Vec<String>,
    pub external_folders: Vec<String>,
    pub has_database_workload: bool,
    pub notes: Vec<String>,
}

/// Computes a clear backup coverage report for any [`AppPlan`].
pub fn backup_coverage(plan: &AppPlan) -> BackupCoverageReport {
    let mut auto_volumes = Vec::new();
    let mut manual_volumes = Vec::new();
    let mut excluded_volumes = Vec::new();
    let mut has_database_workload = false;

    for (name, vol) in &plan.volumes {
        if vol.workload == WorkloadKind::Database {
            has_database_workload = true;
        }
        if vol.volume_type == VolumeType::UserSelected {
            excluded_volumes.push(format!("{name} (user-selected host folder)"));
            continue;
        }
        match vol.backup_policy {
            BackupPolicy::Auto => auto_volumes.push(name.clone()),
            BackupPolicy::Manual => manual_volumes.push(name.clone()),
            BackupPolicy::Exclude | BackupPolicy::External => excluded_volumes.push(name.clone()),
        }
    }

    let external_folders: Vec<String> = plan.external_folders.keys().cloned().collect();
    let mut notes = Vec::new();
    if !manual_volumes.is_empty() {
        notes.push(format!(
            "Volume(s) {} are included in manual backups but skipped during automatic pre-update snapshots.",
            manual_volumes.join(", ")
        ));
    }
    if !excluded_volumes.is_empty() || !external_folders.is_empty() {
        notes.push(
            "Excluded volumes, user-selected host storage, and external folders are never modified or deleted by Pockets backups."
                .to_owned(),
        );
    }
    if has_database_workload {
        notes.push(
            "Rolling back container images does not automatically reverse database schema migrations; restore a pre-update data snapshot if needed."
                .to_owned(),
        );
    }

    BackupCoverageReport {
        auto_volumes,
        manual_volumes,
        excluded_volumes,
        external_folders,
        has_database_workload,
        notes,
    }
}

// ---------------------------------------------------------------------------
// Transaction Journal (`<data_dir>/projects/<id>/tx.json`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TxKind {
    MultiVolumeRestore,
    MultiServiceUpdate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TxPhase {
    Preparing,
    BackingUpRollback,
    Applying,
    RollingBack,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LifecycleTransaction {
    pub tx_id: String,
    pub project_id: String,
    pub kind: TxKind,
    pub phase: TxPhase,
    pub started_at_seconds: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback_bundle_path: Option<PathBuf>,
    #[serde(default)]
    pub target_volumes: Vec<String>,
}

pub fn tx_journal_path(store: &Store, project_id: &str) -> Result<PathBuf, String> {
    let source = store.source_path(project_id)?;
    let proj_dir = source
        .parent()
        .ok_or_else(|| format!("Could not resolve project directory for {project_id}"))?;
    Ok(proj_dir.join("tx.json"))
}

pub fn write_tx_journal(store: &Store, tx: &LifecycleTransaction) -> Result<(), String> {
    let path = tx_journal_path(store, &tx.project_id)?;
    let tmp = path.with_extension("json.tmp");
    let json =
        serde_json::to_vec_pretty(tx).map_err(|e| format!("Serialize tx.json failed: {e}"))?;
    {
        #[cfg(unix)]
        use std::os::unix::fs::OpenOptionsExt;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut f = opts
            .open(&tmp)
            .map_err(|e| format!("Write tx.json failed: {e}"))?;
        f.write_all(&json)
            .map_err(|e| format!("Write tx.json failed: {e}"))?;
        f.sync_all()
            .map_err(|e| format!("Sync tx.json failed: {e}"))?;
    }
    std::fs::rename(&tmp, &path).map_err(|e| format!("Commit tx.json failed: {e}"))?;
    Ok(())
}

pub fn read_tx_journal(
    store: &Store,
    project_id: &str,
) -> Result<Option<LifecycleTransaction>, String> {
    let path = tx_journal_path(store, project_id)?;
    match std::fs::read(&path) {
        Ok(bytes) => {
            let tx: LifecycleTransaction = serde_json::from_slice(&bytes)
                .map_err(|e| format!("Invalid tx.json for {project_id}: {e}"))?;
            Ok(Some(tx))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("Could not read tx.json for {project_id}: {err}")),
    }
}

pub fn clear_tx_journal(store: &Store, project_id: &str) {
    if let Ok(path) = tx_journal_path(store, project_id) {
        let _ = std::fs::remove_file(path);
    }
}

// ---------------------------------------------------------------------------
// Coordinated Quiesced Multi-Volume Export
// ---------------------------------------------------------------------------

/// Exports all managed volumes selected by `scope` into a portable v2
/// `.pockets-backup.tar` bundle at `destination`.
///
/// Stops running services cleanly (reverse DAG order, flushing databases)
/// before exporting, and restarts them if `restart_if_was_running` is true
/// and they were running beforehand.
#[allow(clippy::too_many_arguments)]
pub async fn export_plan_backup(
    rt: &ContainerRuntime,
    project_id: &str,
    plan: &AppPlan,
    destination: &Path,
    staging_dir: &Path,
    scope: BackupScope,
    exact_volumes: Option<&[String]>,
) -> Result<BackupManifestV2, String> {
    export_plan_backup_with_limit(
        rt,
        project_id,
        plan,
        destination,
        staging_dir,
        scope,
        exact_volumes,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn export_plan_backup_with_limit(
    rt: &ContainerRuntime,
    project_id: &str,
    plan: &AppPlan,
    destination: &Path,
    staging_dir: &Path,
    scope: BackupScope,
    exact_volumes: Option<&[String]>,
    max_total_bytes: Option<u64>,
) -> Result<BackupManifestV2, String> {
    validate_project_id(project_id)?;

    // Ensure Pocket services are stopped so databases are quiesced cleanly!
    let status = orchestrator::inspect_plan(rt, project_id, plan).await?;
    if status.status.state != PocketState::Stopped {
        orchestrator::stop_plan(rt, project_id, plan).await?;
    }

    let ownership = orchestrator::project_ownership_value(project_id);
    let mut selected: Vec<String> = Vec::new();
    let mut skipped: Vec<SkippedVolumeEntry> = Vec::new();

    for (vol_name, vol_plan) in &plan.volumes {
        if let Some(exact) = exact_volumes {
            if exact.iter().any(|v| v == vol_name) {
                selected.push(vol_name.clone());
            }
            continue;
        }
        if vol_plan.volume_type != VolumeType::Managed {
            skipped.push(SkippedVolumeEntry {
                name: vol_name.clone(),
                backup_policy: vol_plan.backup_policy,
                reason: "User-selected host storage is managed directly on the host filesystem."
                    .to_owned(),
            });
            continue;
        }
        let include = match scope {
            BackupScope::AutoPreUpdate => vol_plan.backup_policy == BackupPolicy::Auto,
            BackupScope::ManualFull => matches!(
                vol_plan.backup_policy,
                BackupPolicy::Auto | BackupPolicy::Manual
            ),
            BackupScope::RollbackExact => true,
        };
        if include {
            selected.push(vol_name.clone());
        } else {
            skipped.push(SkippedVolumeEntry {
                name: vol_name.clone(),
                backup_policy: vol_plan.backup_policy,
                reason: format!("Skipped due to backupPolicy={:?}.", vol_plan.backup_policy),
            });
        }
    }

    if selected.is_empty() && exact_volumes.is_none() {
        return Err(
            "This Pocket has no managed volumes eligible for backup under the selected backup policy."
                .to_owned(),
        );
    }

    // Export each selected volume to a staged `.tar` file & compute its SHA-256.
    let work_dir = staging_dir.join(format!(
        "pockets-v2-export-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&work_dir)
        .map_err(|e| format!("Could not create export staging dir: {e}"))?;
    let _guard = RemoveDirGuard(work_dir.clone());

    let mut entries = Vec::new();
    let mut staged_tars: Vec<(String, PathBuf)> = Vec::new();

    for vol_name in &selected {
        let vol_plan = &plan.volumes[vol_name];
        let engine_vol = orchestrator::service_volume_name(project_id, vol_name);

        // Verify volume exists and is owned by this Pocket.
        let filter = format!("^{engine_vol}$");
        let existing = rt.volume_list(Some(&filter)).await?;
        if !existing.iter().any(|v| v == &engine_vol) {
            // Volume hasn't been created yet (never started); skip cleanly for rollback, error if nothing exported.
            if scope == BackupScope::RollbackExact {
                continue;
            }
            skipped.push(SkippedVolumeEntry {
                name: vol_name.clone(),
                backup_policy: vol_plan.backup_policy,
                reason: "Volume has not been initialized yet.".to_owned(),
            });
            continue;
        }
        let meta = rt.volume_inspect(&engine_vol).await?;
        if meta.labels.get(OWNERSHIP_LABEL).map(String::as_str) != Some(ownership.as_str()) {
            return Err(format!(
                "Volume {engine_vol:?} is not labelled as managed by this Pocket; refusing to export."
            ));
        }

        let vol_limit = match max_total_bytes {
            Some(total_cap) => {
                let used: u64 = entries.iter().map(|e: &BackedUpVolumeEntry| e.bytes).sum();
                let remaining = total_cap.saturating_sub(used);
                if remaining == 0 {
                    return Err(format!(
                        "Backup exceeded the {} MiB total size limit.",
                        total_cap / (1024 * 1024)
                    ));
                }
                remaining.min(MAX_VOLUME_TAR_BYTES)
            }
            None => MAX_VOLUME_TAR_BYTES,
        };
        let vol_tar = work_dir.join(format!("{vol_name}.tar"));
        rt.volume_export(
            &engine_vol,
            &vol_tar,
            VOLUME_TRANSFER_TIMEOUT,
            Some(vol_limit),
        )
        .await
        .map_err(|e| format!("Failed exporting volume {vol_name:?}: {e}"))?;

        let (bytes, sha256) = file_size_and_sha256(&vol_tar)?;
        if let Some(total_cap) = max_total_bytes {
            let new_total = entries
                .iter()
                .map(|e| e.bytes)
                .sum::<u64>()
                .saturating_add(bytes);
            if new_total > total_cap {
                return Err(format!(
                    "Backup exceeded the {} MiB total size limit.",
                    total_cap / (1024 * 1024)
                ));
            }
        }
        entries.push(BackedUpVolumeEntry {
            name: vol_name.clone(),
            volume_type: vol_plan.volume_type,
            backup_policy: vol_plan.backup_policy,
            workload: vol_plan.workload,
            bytes,
            sha256,
        });
        staged_tars.push((format!("volumes/{vol_name}.tar"), vol_tar));
    }

    if entries.is_empty() && scope != BackupScope::RollbackExact {
        return Err(
            "This Pocket has no initialized managed data volumes yet. Start it at least once before exporting."
                .to_owned(),
        );
    }

    let manifest = BackupManifestV2 {
        schema_version: BACKUP_SCHEMA_VERSION,
        pocket_id: plan.pocket_id.clone(),
        pocket_version: plan.version.clone(),
        runtime_engine: rt.kind(),
        created_at_seconds: now_secs(),
        services: plan.startup_order.clone(),
        volumes: entries,
        skipped_volumes: skipped,
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| format!("Serialize backup-manifest.json failed: {e}"))?;

    // Write outer `.pockets-backup.tar` atomically via unique temp file + rename.
    let tmp_name = format!(
        ".{}.{}.tmp",
        destination
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("backup.tar"),
        uuid::Uuid::new_v4().simple()
    );
    let tmp_dest = destination.with_file_name(tmp_name);
    pack_v2_bundle(&tmp_dest, &manifest_bytes, &staged_tars)?;
    std::fs::rename(&tmp_dest, destination).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_dest);
        format!(
            "Could not write backup bundle to {}: {e}",
            destination.display()
        )
    })?;
    Ok(manifest)
}

// ---------------------------------------------------------------------------
// Staged Transactional Multi-Volume Restore + Automatic Rollback
// ---------------------------------------------------------------------------

/// Inspects a backup archive and validates it if it is a v2 bundle (`Some(manifest)`),
/// or returns `Ok(None)` if it is a legacy v1 single-volume tar archive.
pub fn inspect_v2_bundle(archive_path: &Path) -> Result<Option<BackupManifestV2>, String> {
    let mut file = std::fs::File::open(archive_path).map_err(|e| {
        format!(
            "Could not open backup archive {}: {e}",
            archive_path.display()
        )
    })?;
    let mut manifest_bytes: Option<Vec<u8>> = None;
    let mut found_volumes: BTreeMap<String, (u64, String)> = BTreeMap::new();

    read_tar_entries(&mut file, |name, size, reader| {
        validate_bundle_entry_name(name)?;
        if name == BACKUP_MANIFEST_ENTRY {
            if size > MAX_MANIFEST_JSON_BYTES {
                return Err("backup-manifest.json exceeds maximum allowed size.".to_owned());
            }
            let mut buf = Vec::with_capacity(size as usize);
            reader
                .read_to_end(&mut buf)
                .map_err(|e| format!("Read backup-manifest.json failed: {e}"))?;
            manifest_bytes = Some(buf);
        } else if let Some(rest) = name.strip_prefix("volumes/") {
            if let Some(vol_name) = rest.strip_suffix(".tar") {
                crate::manifest::validate_resource_name("backup volume name", vol_name)?;
                if size > MAX_VOLUME_TAR_BYTES {
                    return Err(format!(
                        "Backup volume {vol_name:?} exceeds the maximum allowed volume archive size."
                    ));
                }
                let mut hasher = Sha256::new();
                let mut total = 0u64;
                let mut chunk = [0u8; 64 * 1024];
                loop {
                    let n = reader
                        .read(&mut chunk)
                        .map_err(|e| format!("Read {name} failed: {e}"))?;
                    if n == 0 {
                        break;
                    }
                    total = total.saturating_add(n as u64);
                    if total > MAX_VOLUME_TAR_BYTES {
                        return Err(format!(
                            "Backup volume {vol_name:?} exceeds the maximum allowed volume archive size."
                        ));
                    }
                    hasher.update(&chunk[..n]);
                }
                found_volumes.insert(vol_name.to_owned(), (total, hex_lower(&hasher.finalize())));
            }
        }
        Ok(())
    })?;

    let Some(raw_manifest) = manifest_bytes else {
        return Ok(None); // Legacy v1 single-volume archive
    };

    let manifest: BackupManifestV2 = serde_json::from_slice(&raw_manifest)
        .map_err(|e| format!("Invalid backup-manifest.json in archive: {e}"))?;
    if manifest.schema_version != BACKUP_SCHEMA_VERSION {
        return Err(format!(
            "Unsupported backup schemaVersion {} (expected {BACKUP_SCHEMA_VERSION}).",
            manifest.schema_version
        ));
    }

    // Verify every declared volume is present and matches exact byte count & SHA-256!
    for vol in &manifest.volumes {
        let Some((actual_bytes, actual_sha)) = found_volumes.get(&vol.name) else {
            return Err(format!(
                "Backup archive is incomplete: missing volume tar for {:?}.",
                vol.name
            ));
        };
        if *actual_bytes != vol.bytes || actual_sha != &vol.sha256 {
            return Err(format!(
                "Backup archive integrity check failed for volume {:?} (checksum or size mismatch).",
                vol.name
            ));
        }
    }
    Ok(Some(manifest))
}

/// Restores a v2 `.pockets-backup.tar` bundle transactionally with persisted
/// `tx.json` journaling and automatic pre-restore rollback on failure.
pub async fn restore_plan_backup(
    store: &Store,
    rt: &ContainerRuntime,
    project_id: &str,
    plan: &AppPlan,
    source_bundle: &Path,
    staging_dir: &Path,
) -> Result<BackupManifestV2, String> {
    validate_project_id(project_id)?;

    // 1. Validate bundle manifest + SHA-256 integrity BEFORE touching any live container or volume!
    let manifest = inspect_v2_bundle(source_bundle)?
        .ok_or("Expected a v2 multi-volume backup bundle containing backup-manifest.json.")?;

    if manifest.pocket_id != plan.pocket_id {
        return Err(format!(
            "Backup belongs to Pocket {:?}, not {:?}; refusing cross-Pocket restore.",
            manifest.pocket_id, plan.pocket_id
        ));
    }

    let managed_plan_vols: BTreeSet<&str> = plan
        .volumes
        .iter()
        .filter(|(_, vp)| vp.volume_type == VolumeType::Managed)
        .map(|(k, _)| k.as_str())
        .collect();
    for vol in &manifest.volumes {
        if !managed_plan_vols.contains(vol.name.as_str()) {
            return Err(format!(
                "Backup contains volume {:?}, which is not a managed volume of this Pocket.",
                vol.name
            ));
        }
    }

    // Unpack verified volume `.tar` files into staging dir and validate every inner
    // volume archive before mutating any live container or volume.
    let work_dir = staging_dir.join(format!(
        "pockets-v2-restore-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&work_dir)
        .map_err(|e| format!("Could not create restore staging dir: {e}"))?;
    let _guard = RemoveDirGuard(work_dir.clone());
    let unpacked = unpack_v2_volume_tars(source_bundle, &work_dir)?;
    for (vol_name, tar_path) in &unpacked {
        validate_inner_volume_tar(tar_path, MAX_VOLUME_TAR_BYTES)
            .map_err(|e| format!("Unsafe backup archive for volume {vol_name:?}: {e}"))?;
    }

    let target_volumes: Vec<String> = manifest.volumes.iter().map(|v| v.name.clone()).collect();
    let tx_id = uuid::Uuid::new_v4().simple().to_string();
    let rollback_path =
        staging_dir.join(format!("pockets-restore-rollback-{project_id}-{tx_id}.tar"));

    // 2. Stop all services cleanly.
    orchestrator::stop_plan(rt, project_id, plan).await?;

    // 3. Persist tx.json (`BackingUpRollback`) and capture complete pre-restore rollback bundle!
    let mut tx = LifecycleTransaction {
        tx_id: tx_id.clone(),
        project_id: project_id.to_owned(),
        kind: TxKind::MultiVolumeRestore,
        phase: TxPhase::BackingUpRollback,
        started_at_seconds: now_secs(),
        rollback_bundle_path: Some(rollback_path.clone()),
        target_volumes: target_volumes.clone(),
    };
    write_tx_journal(store, &tx)?;

    if let Err(err) = export_plan_backup(
        rt,
        project_id,
        plan,
        &rollback_path,
        staging_dir,
        BackupScope::RollbackExact,
        Some(&target_volumes),
    )
    .await
    {
        clear_tx_journal(store, project_id);
        let _ = std::fs::remove_file(&rollback_path);
        return Err(format!(
            "Could not capture pre-restore safety snapshot before restoring: {err}"
        ));
    }

    // 4. Persist tx.json (`Applying`) and import each volume cleanly!
    tx.phase = TxPhase::Applying;
    write_tx_journal(store, &tx)?;

    if let Err(apply_err) =
        import_volumes_for_plan(rt, project_id, &target_volumes, &unpacked).await
    {
        // Automatic rollback!
        tx.phase = TxPhase::RollingBack;
        let _ = write_tx_journal(store, &tx);
        match rollback_from_bundle(rt, project_id, &rollback_path, staging_dir).await {
            Ok(()) => {
                clear_tx_journal(store, project_id);
                let _ = std::fs::remove_file(&rollback_path);
                return Err(format!(
                    "Restore failed ({apply_err}). Pockets automatically rolled back all volumes to their previous state."
                ));
            }
            Err(rb_err) => {
                return Err(format!(
                    "Restore failed ({apply_err}) and automatic rollback also encountered an error ({rb_err}). \
                     Your pre-restore safety backup is preserved at {}.",
                    rollback_path.display()
                ));
            }
        }
    }

    // 5. Commit: remove tx.json and temporary rollback bundle.
    clear_tx_journal(store, project_id);
    let _ = std::fs::remove_file(&rollback_path);
    Ok(manifest)
}

/// Resets (deletes) all managed volumes for a `v1alpha2` Pocket after stopping
/// its services. Never touches user-selected host storage or external folders.
pub async fn reset_plan_managed_volumes(
    rt: &ContainerRuntime,
    project_id: &str,
    plan: &AppPlan,
) -> Result<(), String> {
    validate_project_id(project_id)?;
    orchestrator::stop_plan(rt, project_id, plan).await?;
    let ownership = orchestrator::project_ownership_value(project_id);

    for (vol_name, vol_plan) in &plan.volumes {
        if vol_plan.volume_type != VolumeType::Managed {
            continue;
        }
        let engine_vol = orchestrator::service_volume_name(project_id, vol_name);
        let filter = format!("^{engine_vol}$");
        let existing = rt.volume_list(Some(&filter)).await?;
        if existing.iter().any(|v| v == &engine_vol) {
            let meta = rt.volume_inspect(&engine_vol).await?;
            if meta.labels.get(OWNERSHIP_LABEL).map(String::as_str) != Some(ownership.as_str()) {
                return Err(format!(
                    "Volume {engine_vol:?} is not labelled as managed by this Pocket; refusing to reset."
                ));
            }
            rt.volume_remove(&engine_vol).await?;
        }
    }
    Ok(())
}

/// Startup crash recovery: scans all projects for interrupted `tx.json`
/// journals and cleanly rolls back any half-applied multi-volume restore
/// before Pockets auto-starts installed applications.
pub async fn recover_interrupted_transactions(ctx: &crate::AppContext) -> Vec<String> {
    let store = ctx.store();
    let Ok(projects) = store.list() else {
        return Vec::new();
    };
    let Ok(staging_dir) = ctx.staging_dir() else {
        return Vec::new();
    };
    let mut notes = Vec::new();
    for project in projects {
        let Ok(Some(tx)) = read_tx_journal(&store, &project.id) else {
            continue;
        };
        notes.extend(recover_one_transaction(&store, &project, tx, &staging_dir).await);
    }
    notes
}

async fn recover_one_transaction(
    store: &Store,
    project: &Project,
    tx: LifecycleTransaction,
    staging_dir: &Path,
) -> Vec<String> {
    let mut notes = Vec::new();
    match tx.phase {
        TxPhase::Preparing | TxPhase::BackingUpRollback => {
            // Crash occurred before any live volume was modified; discard partial rollback archive and clear journal.
            if let Some(rb) = &tx.rollback_bundle_path {
                let _ = std::fs::remove_file(rb);
            }
            clear_tx_journal(store, &project.id);
            notes.push(format!(
                "Cleaned up interrupted pre-apply transaction {} for Pocket {}.",
                tx.tx_id, project.id
            ));
        }
        TxPhase::Applying | TxPhase::RollingBack => {
            let Some(rb_path) = &tx.rollback_bundle_path else {
                notes.push(format!(
                    "Pocket {} has an interrupted transaction {} without a rollback archive; manual review required.",
                    project.id, tx.tx_id
                ));
                return notes;
            };
            if !rb_path.is_file() {
                notes.push(format!(
                    "Pocket {} rollback archive {} is missing; leaving tx.json in place.",
                    project.id,
                    rb_path.display()
                ));
                return notes;
            }
            let Ok((rt, _)) =
                crate::engine::resolve_runtime_for_binding(&project.effective_runtime_binding())
                    .await
            else {
                notes.push(format!(
                    "Pocket {} has a pending rollback transaction {} waiting for its container runtime to come online.",
                    project.id, tx.tx_id
                ));
                return notes;
            };
            // Ensure services are stopped before rolling back volumes.
            if let Ok(snapshot_dir) =
                crate::project_lifecycle::installed_snapshot_dir(store, project)
            {
                if let Ok(plan) = crate::compose::compile_app_plan(
                    project.installed_manifest(),
                    &snapshot_dir,
                    &Default::default(),
                    crate::compose::CompileMode::StaticValidation,
                ) {
                    let _ = orchestrator::stop_plan(&rt, &project.id, &plan).await;
                }
            }
            match rollback_from_bundle(&rt, &project.id, rb_path, staging_dir).await {
                Ok(()) => {
                    clear_tx_journal(store, &project.id);
                    let _ = std::fs::remove_file(rb_path);
                    notes.push(format!(
                        "Automatically recovered Pocket {} by rolling back interrupted transaction {}.",
                        project.id, tx.tx_id
                    ));
                }
                Err(err) => {
                    notes.push(format!(
                        "Failed recovering interrupted transaction {} for Pocket {}: {err} (safety backup retained at {}).",
                        tx.tx_id,
                        project.id,
                        rb_path.display()
                    ));
                }
            }
        }
    }
    notes
}

async fn rollback_from_bundle(
    rt: &ContainerRuntime,
    project_id: &str,
    rollback_bundle: &Path,
    staging_dir: &Path,
) -> Result<(), String> {
    let manifest = inspect_v2_bundle(rollback_bundle)?
        .ok_or("Rollback archive is missing backup-manifest.json.")?;
    let work_dir = staging_dir.join(format!(
        "pockets-v2-rollback-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&work_dir)
        .map_err(|e| format!("Could not create rollback staging dir: {e}"))?;
    let _guard = RemoveDirGuard(work_dir.clone());
    let unpacked = unpack_v2_volume_tars(rollback_bundle, &work_dir)?;
    let vols: Vec<String> = manifest.volumes.iter().map(|v| v.name.clone()).collect();
    import_volumes_for_plan(rt, project_id, &vols, &unpacked).await
}

async fn import_volumes_for_plan(
    rt: &ContainerRuntime,
    project_id: &str,
    volumes: &[String],
    unpacked: &BTreeMap<String, PathBuf>,
) -> Result<(), String> {
    let ownership = orchestrator::project_ownership_value(project_id);
    for vol_name in volumes {
        let tar_path = unpacked
            .get(vol_name)
            .ok_or_else(|| format!("Unpacked tar missing for volume {vol_name:?}"))?;
        let engine_vol = orchestrator::service_volume_name(project_id, vol_name);

        // Recreate managed volume cleanly so stale files from before restore never linger.
        let filter = format!("^{engine_vol}$");
        let existing = rt.volume_list(Some(&filter)).await?;
        if existing.iter().any(|v| v == &engine_vol) {
            let meta = rt.volume_inspect(&engine_vol).await?;
            if meta.labels.get(OWNERSHIP_LABEL).map(String::as_str) != Some(ownership.as_str()) {
                return Err(format!(
                    "Volume {engine_vol:?} is not labelled as managed by this Pocket; refusing to overwrite."
                ));
            }
            rt.volume_remove(&engine_vol).await?;
        }
        let mut labels = BTreeMap::new();
        labels.insert(OWNERSHIP_LABEL.to_owned(), ownership.clone());
        labels.insert(orchestrator::VOLUME_LABEL.to_owned(), vol_name.clone());
        rt.volume_create(&engine_vol, &labels).await?;
        rt.volume_import(&engine_vol, tar_path, VOLUME_TRANSFER_TIMEOUT)
            .await
            .map_err(|e| format!("Failed importing volume {vol_name:?}: {e}"))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Minimal, Zero-Dependency POSIX USTAR Tar Packer & Unpacker
// ---------------------------------------------------------------------------

fn pack_v2_bundle(
    dest_path: &Path,
    manifest_bytes: &[u8],
    volume_files: &[(String, PathBuf)],
) -> Result<(), String> {
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut out = opts
        .open(dest_path)
        .map_err(|e| format!("Could not create bundle {}: {e}", dest_path.display()))?;

    write_ustar_entry(&mut out, BACKUP_MANIFEST_ENTRY, manifest_bytes.len() as u64)?;
    out.write_all(manifest_bytes)
        .map_err(|e| format!("Write manifest to bundle failed: {e}"))?;
    write_tar_padding(&mut out, manifest_bytes.len() as u64)?;

    for (entry_name, src_path) in volume_files {
        let size = std::fs::metadata(src_path)
            .map_err(|e| format!("Stat {} failed: {e}", src_path.display()))?
            .len();
        write_ustar_entry(&mut out, entry_name, size)?;
        let mut src = std::fs::File::open(src_path)
            .map_err(|e| format!("Open {} failed: {e}", src_path.display()))?;
        std::io::copy(&mut src, &mut out)
            .map_err(|e| format!("Copy {entry_name} into bundle failed: {e}"))?;
        write_tar_padding(&mut out, size)?;
    }

    // Two 512-byte zero blocks terminate a POSIX tar archive.
    out.write_all(&[0u8; 1024])
        .map_err(|e| format!("Write tar trailer failed: {e}"))?;
    out.sync_all()
        .map_err(|e| format!("Sync bundle failed: {e}"))?;
    Ok(())
}

fn write_ustar_entry<W: Write>(out: &mut W, name: &str, size: u64) -> Result<(), String> {
    if name.len() > 100 || !name.is_ascii() {
        return Err(format!(
            "Backup entry name {name:?} exceeds USTAR 100-byte ASCII limit."
        ));
    }
    let mut header = [0u8; 512];
    header[..name.len()].copy_from_slice(name.as_bytes());
    // Mode: 0000600
    header[100..108].copy_from_slice(b"0000600\0");
    // UID / GID: 0
    header[108..116].copy_from_slice(b"0000000\0");
    header[116..124].copy_from_slice(b"0000000\0");
    // Size (11 octal digits + NUL, or POSIX base-256 for >= 8 GiB)
    if size < 0o77777777777 {
        let size_oct = format!("{size:011o}\0");
        header[124..136].copy_from_slice(size_oct.as_bytes());
    } else {
        header[124] = 0x80;
        header[128..136].copy_from_slice(&size.to_be_bytes());
    }
    // Mtime
    let mtime = now_secs().max(0) as u64;
    let mtime_oct = format!("{mtime:011o}\0");
    header[136..148].copy_from_slice(mtime_oct.as_bytes());
    // Checksum field filled with spaces during computation
    header[148..156].copy_from_slice(b"        ");
    // Typeflag: '0' (regular file)
    header[156] = b'0';
    // USTAR magic + version
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");

    let checksum: u32 = header.iter().map(|&b| b as u32).sum();
    let chk_str = format!("{checksum:06o}\0 ");
    header[148..156].copy_from_slice(chk_str.as_bytes());

    out.write_all(&header)
        .map_err(|e| format!("Write tar header failed: {e}"))?;
    Ok(())
}

fn write_tar_padding<W: Write>(out: &mut W, size: u64) -> Result<(), String> {
    let rem = (size % 512) as usize;
    if rem != 0 {
        let pad = 512 - rem;
        let zeros = [0u8; 512];
        out.write_all(&zeros[..pad])
            .map_err(|e| format!("Write tar padding failed: {e}"))?;
    }
    Ok(())
}

fn read_tar_entries<R, F>(reader: &mut R, mut on_entry: F) -> Result<(), String>
where
    R: Read,
    F: FnMut(&str, u64, &mut std::io::Take<&mut R>) -> Result<(), String>,
{
    let mut header = [0u8; 512];
    loop {
        if !read_exact_or_eof(reader, &mut header)? {
            break;
        }
        if header.iter().all(|&b| b == 0) {
            break; // End-of-archive zero block
        }
        // Verify tar header checksum so corrupted or non-tar files fail cleanly!
        let stored_chk =
            parse_octal(&header[148..156]).ok_or("Invalid tar archive header checksum.")?;
        let computed_chk: u64 = header
            .iter()
            .enumerate()
            .map(|(i, &b)| {
                if (148..156).contains(&i) {
                    b' ' as u64
                } else {
                    b as u64
                }
            })
            .sum();
        if stored_chk != computed_chk {
            return Err("Corrupted tar archive (header checksum mismatch).".to_owned());
        }

        let name = extract_ustar_name(&header);
        let size = parse_tar_size(&header[124..136]).ok_or("Invalid tar entry size.")?;
        let typeflag = header[156];

        // Only regular files ('0' or '\0') are read for v2 entries; skip others cleanly.
        let mut limited = reader.take(size);
        if typeflag == b'0' || typeflag == 0 {
            on_entry(&name, size, &mut limited)?;
        }
        // Drain any unread bytes of this entry + 512-byte alignment padding.
        std::io::copy(&mut limited, &mut std::io::sink())
            .map_err(|e| format!("Skip tar entry body failed: {e}"))?;
        let rem = (size % 512) as usize;
        if rem != 0 {
            let mut pad = [0u8; 512];
            reader
                .read_exact(&mut pad[..512 - rem])
                .map_err(|e| format!("Truncated tar padding: {e}"))?;
        }
    }
    Ok(())
}

fn unpack_v2_volume_tars(
    source_bundle: &Path,
    dest_dir: &Path,
) -> Result<BTreeMap<String, PathBuf>, String> {
    let mut file =
        std::fs::File::open(source_bundle).map_err(|e| format!("Open bundle failed: {e}"))?;
    let mut extracted = BTreeMap::new();
    let mut cumulative_bytes = 0u64;
    read_tar_entries(&mut file, |name, size, reader| {
        validate_bundle_entry_name(name)?;
        if let Some(rest) = name.strip_prefix("volumes/") {
            if let Some(vol_name) = rest.strip_suffix(".tar") {
                crate::manifest::validate_resource_name("backup volume name", vol_name)?;
                if size > MAX_VOLUME_TAR_BYTES {
                    return Err(format!(
                        "Volume {vol_name:?} archive exceeds maximum size limit."
                    ));
                }
                cumulative_bytes = cumulative_bytes.saturating_add(size);
                if cumulative_bytes > MAX_VOLUME_TAR_BYTES.saturating_mul(4) {
                    return Err("Total unpacked backup volume size exceeds limit.".to_owned());
                }
                let out_path = dest_dir.join(format!("{vol_name}.tar"));
                let mut out = std::fs::File::create(&out_path)
                    .map_err(|e| format!("Create unpacked volume tar failed: {e}"))?;
                let mut limited = reader.take(MAX_VOLUME_TAR_BYTES + 1);
                let copied = std::io::copy(&mut limited, &mut out)
                    .map_err(|e| format!("Extract volume {vol_name:?} failed: {e}"))?;
                if copied > MAX_VOLUME_TAR_BYTES {
                    let _ = std::fs::remove_file(&out_path);
                    return Err(format!(
                        "Volume {vol_name:?} archive exceeded maximum size limit."
                    ));
                }
                extracted.insert(vol_name.to_owned(), out_path);
            }
        }
        Ok(())
    })?;
    Ok(extracted)
}

/// Validates an inner `volumes/<name>.tar` archive before passing it to
/// `podman volume import` / Docker `tar -xf`: rejects compressed streams (which
/// could bypass size caps via auto-decompression bombs), verifies tar headers
/// and total unpacked bytes, blocks device/FIFO/sparse entries, and rejects
/// absolute or `..`-escaping paths and link targets.
fn validate_inner_volume_tar(tar_path: &Path, max_bytes: u64) -> Result<(), String> {
    let mut file =
        std::fs::File::open(tar_path).map_err(|e| format!("could not open volume tar: {e}"))?;
    let mut header = [0u8; 512];
    let mut total_bytes = 0u64;
    let mut first_block = true;
    loop {
        if !read_exact_or_eof(&mut file, &mut header)? {
            break;
        }
        if header.iter().all(|&b| b == 0) {
            break;
        }
        if first_block {
            first_block = false;
            // Reject gzip, bzip2, xz, and zstd magic headers so compressed tar bombs
            // cannot bypass archive byte limits via auto-decompression.
            if header.starts_with(&[0x1f, 0x8b])
                || header.starts_with(b"BZh")
                || header.starts_with(&[0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00])
                || header.starts_with(&[0x28, 0xb5, 0x2f, 0xfd])
            {
                return Err("compressed inner volume tar archives are not permitted".to_owned());
            }
        }
        let expected_chk =
            parse_octal(&header[148..156]).ok_or("invalid tar header checksum field")?;
        let computed_chk: u64 = header
            .iter()
            .enumerate()
            .map(|(i, &b)| {
                if (148..156).contains(&i) {
                    32u64
                } else {
                    b as u64
                }
            })
            .sum();
        if computed_chk != expected_chk {
            return Err("invalid tar header checksum".to_owned());
        }
        let typeflag = header[156];
        if matches!(typeflag, b'3' | b'4' | b'6' | b'S') {
            return Err(format!(
                "disallowed tar entry type {:?} (device, FIFO, or sparse file)",
                typeflag as char
            ));
        }
        let name = extract_ustar_name(&header);
        if name.starts_with('/') || name.split('/').any(|s| s == "..") {
            return Err(format!("unsafe entry path {name:?}"));
        }
        if matches!(typeflag, b'1' | b'2') {
            let link_end = header[157..257].iter().position(|&b| b == 0).unwrap_or(100);
            let link_target = String::from_utf8_lossy(&header[157..157 + link_end]);
            if link_target.starts_with('/') || link_target.split('/').any(|s| s == "..") {
                return Err(format!("unsafe link target {link_target:?}"));
            }
        }
        let size = parse_octal(&header[124..136]).ok_or("invalid tar entry size field")?;
        total_bytes = total_bytes.saturating_add(size);
        if total_bytes > max_bytes {
            return Err("volume archive contents exceed maximum allowed byte limit".to_owned());
        }
        let padded = size.div_ceil(512) * 512;
        if padded > 0 {
            let mut skipped = 0u64;
            let mut discard = [0u8; 8192];
            while skipped < padded {
                let want = ((padded - skipped) as usize).min(discard.len());
                let n = file
                    .read(&mut discard[..want])
                    .map_err(|e| format!("truncated volume tar data: {e}"))?;
                if n == 0 {
                    return Err("truncated volume tar data".to_owned());
                }
                skipped += n as u64;
            }
        }
    }
    Ok(())
}

fn validate_bundle_entry_name(name: &str) -> Result<(), String> {
    if name.starts_with('/') || name.contains("..") || name.contains('\\') || name.contains('\0') {
        return Err(format!("Unsafe archive entry path {name:?} rejected."));
    }
    Ok(())
}

fn read_exact_or_eof<R: Read>(r: &mut R, buf: &mut [u8]) -> Result<bool, String> {
    let mut offset = 0;
    while offset < buf.len() {
        let n = r
            .read(&mut buf[offset..])
            .map_err(|e| format!("Read tar archive failed: {e}"))?;
        if n == 0 {
            if offset == 0 {
                return Ok(false);
            }
            return Err("Unexpected EOF in tar archive.".to_owned());
        }
        offset += n;
    }
    Ok(true)
}

fn extract_ustar_name(header: &[u8; 512]) -> String {
    let raw_name = cstr_slice(&header[0..100]);
    let prefix = cstr_slice(&header[345..500]);
    let combined = if prefix.is_empty() {
        raw_name
    } else {
        format!("{prefix}/{raw_name}")
    };
    combined.trim_start_matches("./").to_owned()
}

fn cstr_slice(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn parse_octal(bytes: &[u8]) -> Option<u64> {
    let s = cstr_slice(bytes);
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Some(0);
    }
    u64::from_str_radix(trimmed, 8).ok()
}

fn parse_tar_size(bytes: &[u8]) -> Option<u64> {
    if bytes.first().copied() == Some(0x80) && bytes.len() == 12 {
        let mut arr = [0u8; 8];
        arr.copy_from_slice(&bytes[4..12]);
        Some(u64::from_be_bytes(arr))
    } else {
        parse_octal(bytes)
    }
}

fn file_size_and_sha256(path: &Path) -> Result<(u64, String), String> {
    let mut f = std::fs::File::open(path)
        .map_err(|e| format!("Open {} for checksum failed: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("Read {} failed: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        hasher.update(&buf[..n]);
    }
    Ok((total, hex_lower(&hasher.finalize())))
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

struct RemoveDirGuard(PathBuf);
impl Drop for RemoveDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v2_bundle_packs_verifies_checksums_and_detects_tampering() {
        let tmp = tempfile::tempdir().unwrap();
        let vol_a = tmp.path().join("pgdata.tar");
        let vol_b = tmp.path().join("media.tar");
        std::fs::write(&vol_a, b"postgres-tar-stream-bytes").unwrap();
        std::fs::write(&vol_b, b"media-tar-stream-bytes-12345").unwrap();

        let (bytes_a, sha_a) = file_size_and_sha256(&vol_a).unwrap();
        let (bytes_b, sha_b) = file_size_and_sha256(&vol_b).unwrap();

        let manifest = BackupManifestV2 {
            schema_version: BACKUP_SCHEMA_VERSION,
            pocket_id: "paperless-ngx".into(),
            pocket_version: "2.14.7".into(),
            runtime_engine: EngineKind::Docker,
            created_at_seconds: 1_700_000_000,
            services: vec!["db".into(), "webserver".into()],
            volumes: vec![
                BackedUpVolumeEntry {
                    name: "pgdata".into(),
                    volume_type: VolumeType::Managed,
                    backup_policy: BackupPolicy::Auto,
                    workload: WorkloadKind::Database,
                    bytes: bytes_a,
                    sha256: sha_a,
                },
                BackedUpVolumeEntry {
                    name: "media".into(),
                    volume_type: VolumeType::Managed,
                    backup_policy: BackupPolicy::Manual,
                    workload: WorkloadKind::Media,
                    bytes: bytes_b,
                    sha256: sha_b,
                },
            ],
            skipped_volumes: vec![],
        };
        let manifest_bytes = serde_json::to_vec_pretty(&manifest).unwrap();
        let bundle = tmp.path().join("paperless.pockets-backup.tar");
        pack_v2_bundle(
            &bundle,
            &manifest_bytes,
            &[
                ("volumes/pgdata.tar".into(), vol_a),
                ("volumes/media.tar".into(), vol_b),
            ],
        )
        .unwrap();

        let verified = inspect_v2_bundle(&bundle)
            .expect("valid v2 bundle must verify")
            .expect("must detect v2 manifest");
        assert_eq!(verified, manifest);

        // Corrupt a single byte in the volume payload -> SHA-256 verification MUST fail!
        let mut raw = std::fs::read(&bundle).unwrap();
        let needle = b"postgres-tar-stream-bytes";
        let pos = raw
            .windows(needle.len())
            .position(|w| w == needle)
            .expect("find payload");
        raw[pos] ^= 0xff;
        let tampered = tmp.path().join("tampered.tar");
        std::fs::write(&tampered, &raw).unwrap();
        let err = inspect_v2_bundle(&tampered).expect_err("tampered bundle must fail checksum");
        assert!(err.contains("integrity check failed"), "got: {err}");
    }

    #[test]
    fn legacy_v1_tar_returns_none_from_v2_inspector() {
        let tmp = tempfile::tempdir().unwrap();
        let legacy = tmp.path().join("legacy.tar");
        let mut f = std::fs::File::create(&legacy).unwrap();
        write_ustar_entry(&mut f, "note.txt", 5).unwrap();
        f.write_all(b"hello").unwrap();
        write_tar_padding(&mut f, 5).unwrap();
        f.write_all(&[0u8; 1024]).unwrap();

        let detected = inspect_v2_bundle(&legacy).expect("legacy tar is valid tar");
        assert!(detected.is_none(), "legacy v1 tar must return None");
    }

    #[test]
    fn tx_journal_round_trips_and_clears() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::new(tmp.path().join("projects"));
        let proj = store
            .create(
                crate::manifest::bundled_manifest().unwrap(),
                crate::projects::SourceSummary {
                    files: vec!["pocket.yaml".into()],
                    total_bytes: 10,
                    containerfile: "FROM scratch\n".into(),
                    source_digest: "a".repeat(64),
                },
            )
            .unwrap();

        assert!(read_tx_journal(&store, &proj.id).unwrap().is_none());
        let tx = LifecycleTransaction {
            tx_id: "tx123".into(),
            project_id: proj.id.clone(),
            kind: TxKind::MultiVolumeRestore,
            phase: TxPhase::Applying,
            started_at_seconds: 1_700_000_000,
            rollback_bundle_path: Some(PathBuf::from("/tmp/rb.tar")),
            target_volumes: vec!["pgdata".into()],
        };
        write_tx_journal(&store, &tx).unwrap();
        assert_eq!(read_tx_journal(&store, &proj.id).unwrap(), Some(tx));
        clear_tx_journal(&store, &proj.id);
        assert!(read_tx_journal(&store, &proj.id).unwrap().is_none());
    }
}
