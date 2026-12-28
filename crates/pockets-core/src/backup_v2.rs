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
use crate::data_snapshots::UndoCopy;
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
    /// Replacing an installed version. The project record still names the old
    /// one until the new one is healthy, so recovery only removes containers.
    Update,
    /// A `v1alpha1` restore. No rollback path means no volume existed before.
    SingleVolumeRestore,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<crate::engine::PocketRuntimeBinding>,
    /// If this binding was committed, only archiving the old journal remains.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<crate::engine::PocketRuntimeBinding>,
    pub tx_id: String,
    pub project_id: String,
    pub kind: TxKind,
    pub phase: TxPhase,
    pub started_at_seconds: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback_bundle_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback_digest: Option<(u64, String)>,
    #[serde(default)]
    pub target_volumes: Vec<String>,
}

/// A journal for an update about to stop the installed version.
pub(crate) fn update_in_progress(project_id: &str) -> LifecycleTransaction {
    LifecycleTransaction {
        binding: None,
        superseded_by: None,
        tx_id: uuid::Uuid::new_v4().simple().to_string(),
        project_id: project_id.to_owned(),
        kind: TxKind::Update,
        phase: TxPhase::Applying,
        started_at_seconds: now_secs(),
        rollback_digest: None,
        rollback_bundle_path: None,
        target_volumes: Vec::new(),
    }
}

pub(crate) fn verify_rollback(path: &Path, tx: &LifecycleTransaction) -> Result<(), String> {
    if let Some(expected) = &tx.rollback_digest {
        if &file_size_and_sha256_cancellable(path, None)? != expected {
            return Err("The rollback archive is damaged. The Pocket will stay stopped.".into());
        }
    }
    crate::pocket::validate_tar_backup(path)
}

/// A journal for a `v1alpha1` restore that has not replaced anything yet.
pub(crate) fn single_volume_restore(
    project_id: &str,
    volume: String,
    rollback_path: Option<PathBuf>,
) -> LifecycleTransaction {
    LifecycleTransaction {
        binding: None,
        superseded_by: None,
        tx_id: uuid::Uuid::new_v4().simple().to_string(),
        project_id: project_id.to_owned(),
        kind: TxKind::SingleVolumeRestore,
        phase: TxPhase::BackingUpRollback,
        started_at_seconds: now_secs(),
        rollback_digest: None,
        rollback_bundle_path: rollback_path,
        target_volumes: vec![volume],
    }
}

pub fn tx_journal_path(store: &Store, project_id: &str) -> Result<PathBuf, String> {
    let source = store.source_path(project_id)?;
    let proj_dir = source
        .parent()
        .ok_or_else(|| format!("Could not resolve project directory for {project_id}"))?;
    Ok(proj_dir.join(&store.journal_name))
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

pub(crate) fn require_recovered(store: &Store, project_id: &str) -> Result<(), String> {
    let Some(tx) = read_tx_journal(store, project_id)? else {
        return Ok(());
    };
    if tx.kind == TxKind::Update {
        return Err("This Pocket has an unfinished update. Stop it if it is running, then start it to bring back the installed version, and try again.".into());
    }
    Err(format!("Pocket {project_id} has an unfinished data restore. Bring its container runtime online and retry recovery before using the Pocket."))
}

pub fn clear_tx_journal(store: &Store, project_id: &str) -> Result<(), String> {
    let path = tx_journal_path(store, project_id)?;
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind()==std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("Cannot clear restore journal for {project_id}: {e}. The safety archive has been retained.")),
    }
}

// ---------------------------------------------------------------------------
// Coordinated Quiesced Multi-Volume Export
// ---------------------------------------------------------------------------

/// Exports all managed volumes selected by `scope` into a portable v2
/// `.pockets-backup.tar` bundle at `destination`.
///
/// Stops services before exporting. The caller handles any subsequent restart.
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
    export_plan_backup_cancellable(
        rt,
        project_id,
        plan,
        destination,
        staging_dir,
        scope,
        exact_volumes,
        None,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn export_plan_backup_cancellable(
    rt: &ContainerRuntime,
    project_id: &str,
    plan: &AppPlan,
    destination: &Path,
    staging_dir: &Path,
    scope: BackupScope,
    exact_volumes: Option<&[String]>,
    cancel: Option<&crate::CancelToken>,
    stopped_services: Option<&mut bool>,
) -> Result<BackupManifestV2, String> {
    export_plan_backup_with_limit_cancellable(
        rt,
        project_id,
        plan,
        destination,
        staging_dir,
        scope,
        exact_volumes,
        Some(match scope {
            BackupScope::RollbackExact => MAX_VOLUME_TAR_BYTES * 4,
            _ => crate::pocket::MAX_BACKUP_ARCHIVE_BYTES,
        }),
        cancel,
        stopped_services,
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
    export_plan_backup_with_limit_cancellable(
        rt,
        project_id,
        plan,
        destination,
        staging_dir,
        scope,
        exact_volumes,
        max_total_bytes,
        None,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn export_plan_backup_with_limit_cancellable(
    rt: &ContainerRuntime,
    project_id: &str,
    plan: &AppPlan,
    destination: &Path,
    staging_dir: &Path,
    scope: BackupScope,
    exact_volumes: Option<&[String]>,
    max_total_bytes: Option<u64>,
    cancel: Option<&crate::CancelToken>,
    stopped_services: Option<&mut bool>,
) -> Result<BackupManifestV2, String> {
    validate_project_id(project_id)?;

    if cancel.is_some_and(crate::CancelToken::is_cancelled) {
        return Err(crate::runtime::BACKUP_EXPORT_CANCELLED.to_owned());
    }

    // Ensure Pocket services are stopped so databases are quiesced cleanly!
    let status = orchestrator::inspect_plan(rt, project_id, plan).await?;
    if cancel.is_some_and(crate::CancelToken::is_cancelled) {
        return Err(crate::runtime::BACKUP_EXPORT_CANCELLED.to_owned());
    }
    if status.status.state != PocketState::Stopped {
        if let Some(stopped) = stopped_services {
            *stopped = true;
        }
        orchestrator::stop_plan(rt, project_id, plan).await?;
    }
    if cancel.is_some_and(crate::CancelToken::is_cancelled) {
        return Err(crate::runtime::BACKUP_EXPORT_CANCELLED.to_owned());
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
        if cancel.is_some_and(crate::CancelToken::is_cancelled) {
            return Err(crate::runtime::BACKUP_EXPORT_CANCELLED.to_owned());
        }
        let vol_plan = &plan.volumes[vol_name];
        let engine_vol = orchestrator::service_volume_name(project_id, vol_name);

        // Verify volume exists and is owned by this Pocket.
        let filter = format!("^{engine_vol}$");
        let existing = rt.volume_list(Some(&filter)).await?;
        if cancel.is_some_and(crate::CancelToken::is_cancelled) {
            return Err(crate::runtime::BACKUP_EXPORT_CANCELLED.to_owned());
        }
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
        if cancel.is_some_and(crate::CancelToken::is_cancelled) {
            return Err(crate::runtime::BACKUP_EXPORT_CANCELLED.to_owned());
        }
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
        rt.volume_export_cancellable(
            &engine_vol,
            &vol_tar,
            VOLUME_TRANSFER_TIMEOUT,
            Some(vol_limit),
            cancel,
        )
        .await
        .map_err(|e| {
            if cancel.is_some_and(crate::CancelToken::is_cancelled)
                || e == crate::runtime::BACKUP_EXPORT_CANCELLED
            {
                crate::runtime::BACKUP_EXPORT_CANCELLED.to_owned()
            } else {
                format!("Failed exporting volume {vol_name:?}: {e}")
            }
        })?;

        let hash_path = vol_tar.clone();
        let hash_cancel = cancel.cloned();
        let (bytes, sha256) = tokio::task::spawn_blocking(move || {
            validate_inner_volume_tar(&hash_path, MAX_VOLUME_TAR_BYTES)
                .map_err(|e| format!("This volume cannot be restored safely: {e}"))?;
            file_size_and_sha256_cancellable(&hash_path, hash_cancel.as_ref())
        })
        .await
        .map_err(|_| "Checksumming backup volume was interrupted.".to_owned())??;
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
    // Account for headers, padding, the manifest and both end blocks as well as payloads.
    if let Some(limit) = max_total_bytes {
        let size = bundle_size(
            manifest_bytes.len() as u64,
            manifest.volumes.iter().map(|v| v.bytes),
        );
        if size > limit {
            return Err(format!(
                "Backup bundle exceeds the {} MiB limit including archive overhead.",
                limit / (1024 * 1024)
            ));
        }
    }
    if cancel.is_some_and(crate::CancelToken::is_cancelled) {
        return Err(crate::runtime::BACKUP_EXPORT_CANCELLED.to_owned());
    }
    let pack_dest = tmp_dest.clone();
    let pack_manifest = manifest_bytes;
    let pack_tars = staged_tars;
    let pack_cancel = cancel.cloned();
    let pack_res = tokio::task::spawn_blocking(move || {
        pack_v2_bundle_cancellable(&pack_dest, &pack_manifest, &pack_tars, pack_cancel.as_ref())
    })
    .await
    .map_err(|_| "Packing backup bundle was interrupted.".to_owned())?;
    if let Err(err) = pack_res {
        let _ = std::fs::remove_file(&tmp_dest);
        return Err(err);
    }
    if cancel.is_some_and(crate::CancelToken::is_cancelled) {
        let _ = std::fs::remove_file(&tmp_dest);
        return Err(crate::runtime::BACKUP_EXPORT_CANCELLED.to_owned());
    }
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

/// Only the reserved bundle marker matters here. Ordinary volume archives
/// need not follow the v2 naming rules for their other files.
pub(crate) fn reject_bundle_for_single_volume(path: &Path) -> Result<(), String> {
    let mut file = std::fs::File::open(path).map_err(|e| format!("Cannot read backup: {e}"))?;
    read_tar_entries(&mut file, |name, _, _| {
        if name == BACKUP_MANIFEST_ENTRY {
            return Err(
                "A multi-volume Pockets backup cannot be restored into a single-volume Pocket."
                    .into(),
            );
        }
        Ok(())
    })
}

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
            if manifest_bytes.is_some() {
                return Err("Duplicate backup manifest.".into());
            }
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
                if found_volumes
                    .insert(vol_name.to_owned(), (total, hex_lower(&hasher.finalize())))
                    .is_some()
                {
                    return Err(format!("Duplicate archive for volume {vol_name:?}."));
                }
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
        let Some((actual_bytes, actual_sha)) = found_volumes.remove(&vol.name) else {
            return Err(format!(
                "Backup archive is incomplete: missing volume tar for {:?}.",
                vol.name
            ));
        };
        if actual_bytes != vol.bytes || actual_sha != vol.sha256 {
            return Err(format!(
                "Backup archive integrity check failed for volume {:?} (checksum or size mismatch).",
                vol.name
            ));
        }
    }
    if !found_volumes.is_empty() {
        return Err("Backup contains undeclared volume archives.".into());
    }
    Ok(Some(manifest))
}

/// Keep the extracted volume files alive until the transaction completes.
/// VM migration performs the same preflight before removing the old VM.
pub(crate) struct StagedRestore {
    pub(crate) manifest: BackupManifestV2,
    unpacked: BTreeMap<String, PathBuf>,
    _guard: RemoveDirGuard,
}

pub(crate) fn stage_restore(
    plan: &AppPlan,
    source_bundle: &Path,
    staging_dir: &Path,
) -> Result<StagedRestore, String> {
    let mut manifest = inspect_v2_bundle(source_bundle)?
        .ok_or("Expected a v2 multi-volume backup bundle containing backup-manifest.json.")?;
    apply_current_policy(plan, &mut manifest)?;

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

    Ok(StagedRestore {
        manifest,
        unpacked,
        _guard,
    })
}

/// Checks a bundle belongs to `plan` and leaves in `manifest` only the volumes
/// a restore would replace, listing the rest as skipped.
pub(crate) fn apply_current_policy(
    plan: &AppPlan,
    manifest: &mut BackupManifestV2,
) -> Result<(), String> {
    if manifest.pocket_id != plan.pocket_id {
        return Err(format!(
            "Backup belongs to Pocket {:?}, not {:?}; refusing cross-Pocket restore.",
            manifest.pocket_id, plan.pocket_id
        ));
    }

    if manifest.volumes.is_empty() {
        return Err("Backup contains no data volumes to restore.".into());
    }
    // Report skips from this restore only. The original export's skipped list
    // is untrusted metadata and says nothing about the volumes in the bundle.
    manifest.skipped_volumes.clear();
    for vol in std::mem::take(&mut manifest.volumes) {
        let Some(target) = plan
            .volumes
            .get(&vol.name)
            .filter(|v| v.volume_type == VolumeType::Managed)
        else {
            return Err(format!(
                "Backup contains volume {:?}, which is not a managed volume of this Pocket.",
                vol.name
            ));
        };
        if matches!(
            target.backup_policy,
            BackupPolicy::Auto | BackupPolicy::Manual
        ) {
            manifest.volumes.push(vol);
        } else {
            // Older backups may contain caches now excluded by the installed
            // Pocket. Keep these out of the journal, rollback and import.
            manifest.skipped_volumes.push(SkippedVolumeEntry {
                name: vol.name,
                backup_policy: target.backup_policy,
                reason: "Excluded by the installed Pocket's current backup policy.".into(),
            });
        }
    }
    if manifest.volumes.is_empty() {
        return Err("All volumes in this backup are excluded by the current backup policy. No data was changed.".into());
    }
    Ok(())
}

/// The volumes in `names` that a restore may remove from this Pocket.
pub(crate) fn removable_volumes(plan: &AppPlan, names: &[String]) -> Vec<String> {
    names
        .iter()
        .filter(|name| {
            plan.volumes.get(*name).is_some_and(|volume| {
                volume.volume_type == VolumeType::Managed
                    && matches!(
                        volume.backup_policy,
                        BackupPolicy::Auto | BackupPolicy::Manual
                    )
            })
        })
        .cloned()
        .collect()
}

/// Restores a v2 `.pockets-backup.tar` bundle transactionally with persisted
/// `tx.json` journaling and automatic pre-restore rollback on failure.
/// The returned manifest lists restored volumes and skips under current policy.
pub async fn restore_plan_backup(
    store: &Store,
    rt: &ContainerRuntime,
    project_id: &str,
    plan: &AppPlan,
    source_bundle: &Path,
    staging_dir: &Path,
) -> Result<BackupManifestV2, String> {
    restore_plan_with_undo(
        store,
        rt,
        project_id,
        plan,
        source_bundle,
        staging_dir,
        &[],
        None,
    )
    .await
    .map(|(manifest, _)| manifest)
}

/// Same as [`restore_plan_backup`], also removing the `absent` volumes and
/// keeping the replaced data in `undo`. The second value is whether there was
/// any to keep.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn restore_plan_with_undo(
    store: &Store,
    rt: &ContainerRuntime,
    project_id: &str,
    plan: &AppPlan,
    source_bundle: &Path,
    staging_dir: &Path,
    absent: &[String],
    undo: Option<&UndoCopy>,
) -> Result<(BackupManifestV2, bool), String> {
    validate_project_id(project_id)?;

    require_recovered(store, project_id)?;
    // 1. Check identity, policy, checksums and inner archives before stopping.
    let staged = stage_restore(plan, source_bundle, staging_dir)?;
    let manifest = staged.manifest;
    let unpacked = staged.unpacked;

    let restored: Vec<String> = manifest.volumes.iter().map(|v| v.name.clone()).collect();
    let mut removed = removable_volumes(plan, absent);
    removed.retain(|name| !restored.contains(name));
    let target_volumes = [restored.as_slice(), removed.as_slice()].concat();
    let tx_id = uuid::Uuid::new_v4().simple().to_string();
    let rollback_path = undo.map_or_else(
        || staging_dir.join(format!("pockets-restore-rollback-{project_id}-{tx_id}.tar")),
        UndoCopy::path,
    );
    let discard = || match undo {
        Some(undo) => undo.discard(),
        None => {
            let _ = std::fs::remove_file(&rollback_path);
        }
    };

    // 2. Stop all services cleanly.
    orchestrator::stop_plan(rt, project_id, plan).await?;

    crate::project_lifecycle::set_desired_running(store, project_id, false)?;
    // 3. Persist tx.json (`BackingUpRollback`) and capture complete pre-restore rollback bundle!
    let mut tx = LifecycleTransaction {
        binding: Some(match undo {
            Some(copy) => copy.binding.clone(),
            None => store.load(project_id)?.effective_runtime_binding(),
        }),
        superseded_by: None,
        tx_id: tx_id.clone(),
        project_id: project_id.to_owned(),
        kind: TxKind::MultiVolumeRestore,
        phase: TxPhase::BackingUpRollback,
        started_at_seconds: now_secs(),
        rollback_digest: None,
        rollback_bundle_path: Some(rollback_path.clone()),
        target_volumes: target_volumes.clone(),
    };
    write_tx_journal(store, &tx)?;

    // Volumes are staged beside the finished bundle until it is packed.
    let max = MAX_VOLUME_TAR_BYTES * 4;
    let limit = undo.map_or(max, |undo| undo.limit(2, max));
    let saved = export_plan_backup_with_limit(
        rt,
        project_id,
        plan,
        &rollback_path,
        staging_dir,
        BackupScope::RollbackExact,
        Some(&target_volumes),
        Some(limit),
    )
    .await
    .and_then(|current| {
        // Without any earlier data there is nothing to go back to.
        let undo = undo.filter(|_| !current.volumes.is_empty());
        if let Some(undo) = undo {
            let absent = target_volumes
                .iter()
                .filter(|name| !current.volumes.iter().any(|v| &v.name == *name));
            undo.record(absent.cloned().collect(), None)?;
        }
        Ok(undo)
    });
    let kept = match saved {
        Ok(kept) => kept,
        Err(err) => {
            clear_tx_journal(store, project_id)?;
            discard();
            return Err(match undo {
                Some(_) => UndoCopy::explain(&err, limit),
                None => {
                    format!("Could not capture pre-restore safety snapshot before restoring: {err}")
                }
            });
        }
    };

    // 4. Persist tx.json (`Applying`) and import each volume cleanly!
    tx.phase = TxPhase::Applying;
    write_tx_journal(store, &tx)?;

    let applied = async {
        import_volumes_for_plan(rt, project_id, &restored, &unpacked).await?;
        for name in &removed {
            remove_owned_volume_if_present(rt, project_id, name).await?;
        }
        Ok::<(), String>(())
    }
    .await;
    if let Err(apply_err) = applied {
        // Automatic rollback!
        tx.phase = TxPhase::RollingBack;
        let _ = write_tx_journal(store, &tx);
        match rollback_from_bundle(rt, plan, &tx, &rollback_path, staging_dir).await {
            Ok(()) => {
                clear_tx_journal(store, project_id)?;
                discard();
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

    // Even an empty rollback bundle is needed until the caller commits
    // the new inventory and binding. Standalone restores finish here.
    if undo.is_none() {
        clear_tx_journal(store, project_id)?;
        discard();
    }
    Ok((manifest, kept.is_some()))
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
    let _guard = match ctx.controller.lifecycle_guard().await {
        Ok(lock) => lock,
        Err(error) => return vec![error],
    };
    let store = ctx.store();
    let Ok(projects) = store.list() else {
        return Vec::new();
    };
    let Ok(staging_dir) = ctx.staging_dir() else {
        return Vec::new();
    };
    let mut notes = Vec::new();
    for project in projects {
        if let Err(err) = recover_if_needed(&store, &project, &staging_dir).await {
            notes.push(err);
        }
    }
    notes
}

/// Called under the lifecycle lock, including on a later manual start if
/// the runtime was unavailable when the daemon started.
pub(crate) async fn recover_if_needed(
    store: &Store,
    project: &Project,
    staging_dir: &Path,
) -> Result<(), String> {
    let Some(tx) = read_tx_journal(store, &project.id)? else {
        return Ok(());
    };
    recover_transaction(store, project, tx, staging_dir, None).await
}

/// `runtime` overrides the engine resolved from the project's binding.
pub(crate) async fn recover_transaction(
    store: &Store,
    project: &Project,
    tx: LifecycleTransaction,
    staging_dir: &Path,
    runtime: Option<ContainerRuntime>,
) -> Result<(), String> {
    if tx.project_id != project.id {
        return Err("Restore journal belongs to a different project.".into());
    }
    if tx
        .binding
        .as_ref()
        .is_some_and(|binding| binding != &project.effective_runtime_binding())
    {
        if tx.superseded_by.as_ref() == Some(&project.effective_runtime_binding()) {
            return crate::recovery::archive_previous(store, &project.id);
        }
        return Err("The interrupted operation belongs to a different engine. Recover it on its original engine.".into());
    }
    let resolve = async || match &runtime {
        Some(rt) => Ok(rt.clone()),
        None => crate::engine::resolve_runtime_for_binding(&project.effective_runtime_binding())
            .await
            .map(|(rt, _)| rt)
            .map_err(|e| {
                format!(
                    "Cannot recover Pocket {} until its runtime is ready: {e}",
                    project.id
                )
            }),
    };
    if tx.kind == TxKind::Update {
        orchestrator::remove_project_containers(&resolve().await?, &project.id)
            .await
            .map_err(|e| {
                format!(
                    "Cannot start Pocket {} until its interrupted update is undone: {e}",
                    project.id
                )
            })?;
        eprintln!(
            "pockets recovery: undid an interrupted update of {}; the installed version and its data are kept",
            project.id
        );
        return clear_tx_journal(store, &project.id);
    }
    match tx.phase {
        TxPhase::Preparing | TxPhase::BackingUpRollback => {
            // The import could not have begun yet.
        }
        TxPhase::Applying | TxPhase::RollingBack => {
            let single = tx.kind == TxKind::SingleVolumeRestore;
            let path = tx.rollback_bundle_path.as_deref();
            // Only a v1 restore may have had nothing to save.
            if !path.map_or(single, Path::is_file) {
                return Err(format!("Pocket {} is missing its rollback archive. Resolve the interrupted restore before starting.", project.id));
            }
            let rt = resolve().await?;
            let retained = |e: String| {
                let safety = path.map_or(String::new(), |p| {
                    format!(" Safety backup retained at {}.", p.display())
                });
                format!(
                    "Cannot start Pocket {} until recovery succeeds: {e}.{safety}",
                    project.id
                )
            };
            if single {
                let image_id = project
                    .built_image_id
                    .as_deref()
                    .ok_or("The interrupted restore belongs to a Pocket that is not installed.")?;
                let target = crate::project_lifecycle::managed_target(project, image_id)?;
                if project.installed_manifest().is_v2() || tx.target_volumes != [target.volume()] {
                    return Err("The rollback target does not match this installed Pocket.".into());
                }
                if let Some(path) = path {
                    verify_rollback(path, &tx)?;
                }
                crate::pocket::roll_back_interrupted_restore(&rt, &target, path)
                    .await
                    .map_err(retained)?;
                clear_tx_journal(store, &project.id)?;
                if let Some(path) = path {
                    let _ = std::fs::remove_file(path);
                }
                return Ok(());
            }
            let path = path.ok_or("The interrupted restore has no rollback archive.")?;
            let snapshot_dir = crate::project_lifecycle::installed_snapshot_dir(store, project)?;
            let plan = crate::compose::compile_app_plan(
                project.installed_manifest(),
                &snapshot_dir,
                &Default::default(),
                crate::compose::CompileMode::StaticValidation,
            )?;
            orchestrator::stop_plan(&rt, &project.id, &plan).await?;
            rollback_from_bundle(&rt, &plan, &tx, path, staging_dir)
                .await
                .map_err(retained)?;
        }
    }
    clear_tx_journal(store, &project.id)?;
    if let Some(rb) = tx.rollback_bundle_path {
        let _ = std::fs::remove_file(rb);
    }
    Ok(())
}

async fn rollback_from_bundle(
    rt: &ContainerRuntime,
    plan: &AppPlan,
    tx: &LifecycleTransaction,
    rollback_bundle: &Path,
    staging_dir: &Path,
) -> Result<(), String> {
    let manifest = inspect_v2_bundle(rollback_bundle)?
        .ok_or("Rollback archive is missing backup-manifest.json.")?;
    let project_id = &tx.project_id;
    let targets: BTreeSet<_> = tx.target_volumes.iter().cloned().collect();
    if manifest.pocket_id != plan.pocket_id
        || targets.is_empty()
        || targets.iter().any(|name| {
            !plan
                .volumes
                .get(name)
                .is_some_and(|v| v.volume_type == VolumeType::Managed)
        })
    {
        return Err("The rollback targets do not match this installed Pocket.".into());
    }
    if manifest.volumes.iter().any(|v| !targets.contains(&v.name)) {
        return Err("Rollback archive does not match the journal's target volumes.".into());
    }
    let work_dir = staging_dir.join(format!(
        "pockets-v2-rollback-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&work_dir)
        .map_err(|e| format!("Could not create rollback staging dir: {e}"))?;
    let _guard = RemoveDirGuard(work_dir.clone());
    let unpacked = unpack_v2_volume_tars(rollback_bundle, &work_dir)?;
    let vols: Vec<String> = manifest.volumes.iter().map(|v| v.name.clone()).collect();
    import_volumes_for_plan(rt, project_id, &vols, &unpacked).await?;
    // RollbackExact omits uninitialized targets. Restore absence as well
    // as bytes, even if a previous rollback attempt was interrupted.
    for name in targets.iter().filter(|name| !unpacked.contains_key(*name)) {
        remove_owned_volume_if_present(rt, project_id, name).await?;
    }
    Ok(())
}

async fn remove_owned_volume_if_present(
    rt: &ContainerRuntime,
    project_id: &str,
    name: &str,
) -> Result<(), String> {
    let engine_vol = orchestrator::service_volume_name(project_id, name);
    let filter = format!("^{engine_vol}$");
    if rt.volume_list(Some(&filter)).await?.contains(&engine_vol) {
        let meta = rt.volume_inspect(&engine_vol).await?;
        if meta.labels.get(OWNERSHIP_LABEL)
            != Some(&orchestrator::project_ownership_value(project_id))
        {
            return Err(format!("Volume {engine_vol:?} is not labelled as managed by this Pocket; refusing to overwrite."));
        }
        rt.volume_remove(&engine_vol).await?;
    }
    Ok(())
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

        remove_owned_volume_if_present(rt, project_id, vol_name).await?;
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

pub(crate) fn bundle_size(manifest_bytes: u64, sizes: impl Iterator<Item = u64>) -> u64 {
    1024 + std::iter::once(manifest_bytes)
        .chain(sizes)
        .map(|size| 512 + size.next_multiple_of(512))
        .sum::<u64>()
}

#[cfg(test)]
fn pack_v2_bundle(
    dest_path: &Path,
    manifest_bytes: &[u8],
    volume_files: &[(String, PathBuf)],
) -> Result<(), String> {
    pack_v2_bundle_cancellable(dest_path, manifest_bytes, volume_files, None)
}

pub(crate) fn pack_v2_bundle_cancellable(
    dest_path: &Path,
    manifest_bytes: &[u8],
    volume_files: &[(String, PathBuf)],
    cancel: Option<&crate::CancelToken>,
) -> Result<(), String> {
    if cancel.is_some_and(crate::CancelToken::is_cancelled) {
        return Err(crate::runtime::BACKUP_EXPORT_CANCELLED.to_owned());
    }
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

    let mut copy_buf = vec![0u8; 64 * 1024];
    for (entry_name, src_path) in volume_files {
        if cancel.is_some_and(crate::CancelToken::is_cancelled) {
            return Err(crate::runtime::BACKUP_EXPORT_CANCELLED.to_owned());
        }
        let size = std::fs::metadata(src_path)
            .map_err(|e| format!("Stat {} failed: {e}", src_path.display()))?
            .len();
        write_ustar_entry(&mut out, entry_name, size)?;
        let mut src = std::fs::File::open(src_path)
            .map_err(|e| format!("Open {} failed: {e}", src_path.display()))?;
        loop {
            if cancel.is_some_and(crate::CancelToken::is_cancelled) {
                return Err(crate::runtime::BACKUP_EXPORT_CANCELLED.to_owned());
            }
            let n = src
                .read(&mut copy_buf)
                .map_err(|e| format!("Read {entry_name} into bundle failed: {e}"))?;
            if n == 0 {
                break;
            }
            out.write_all(&copy_buf[..n])
                .map_err(|e| format!("Copy {entry_name} into bundle failed: {e}"))?;
        }
        write_tar_padding(&mut out, size)?;
    }

    if cancel.is_some_and(crate::CancelToken::is_cancelled) {
        return Err(crate::runtime::BACKUP_EXPORT_CANCELLED.to_owned());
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

pub(crate) fn read_tar_entries<R, F>(reader: &mut R, mut on_entry: F) -> Result<(), String>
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
        if limited.limit() != 0 {
            return Err("Truncated tar entry body.".into());
        }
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

const MAX_EXTENDED_HEADER_BYTES: u64 = 1024 * 1024;

/// What the headers before a tar entry say in place of its own header, which
/// has no room for long names.
#[derive(Default)]
struct ExtendedHeader {
    path: Option<String>,
    link: Option<String>,
    size: Option<u64>,
}

impl ExtendedHeader {
    fn read(&mut self, typeflag: u8, content: &[u8]) -> Result<(), String> {
        const INVALID: &str = "invalid extended tar header";
        match typeflag {
            b'L' => self.path = Some(cstr_slice(content)),
            b'K' => self.link = Some(cstr_slice(content)),
            _ => {
                // Records are "<length> <key>=<value>\n", with any bytes as value.
                let mut rest = content;
                while !rest.is_empty() {
                    let space = rest.iter().position(|b| *b == b' ').ok_or(INVALID)?;
                    let length: usize = std::str::from_utf8(&rest[..space])
                        .ok()
                        .and_then(|digits| digits.parse().ok())
                        .filter(|length| (space + 2..=rest.len()).contains(length))
                        .ok_or(INVALID)?;
                    let record = &rest[space + 1..length - 1];
                    let equals = record.iter().position(|b| *b == b'=').ok_or(INVALID)?;
                    let value = String::from_utf8_lossy(&record[equals + 1..]).into_owned();
                    match &record[..equals] {
                        // One name for every entry makes no sense in a backup.
                        b"path" | b"linkpath" | b"size" if typeflag == b'g' => {
                            return Err(INVALID.to_owned())
                        }
                        b"path" => self.path = (!value.is_empty()).then_some(value),
                        b"linkpath" => self.link = (!value.is_empty()).then_some(value),
                        b"size" => self.size = Some(value.parse().map_err(|_| INVALID)?),
                        key if key.starts_with(b"GNU.sparse.") => {
                            return Err("disallowed tar entry type (sparse file)".to_owned())
                        }
                        _ => {}
                    }
                    rest = &rest[length..];
                }
            }
        }
        Ok(())
    }
}

/// Splits a path inside a volume, or refuses one that leaves it.
fn inner_path(path: &str) -> Option<Vec<&str>> {
    let parts: Vec<_> = path
        .split('/')
        .filter(|part| !matches!(*part, "" | "."))
        .collect();
    (!path.starts_with('/') && !parts.contains(&"..")).then_some(parts)
}

/// A link is only a name until something is written through it, and apps
/// often use them. So links may point anywhere in the volume, or at a full
/// path as the app sees it, but no entry may go through one or replace it.
fn check_entry_path(
    links: &mut std::collections::HashSet<String>,
    typeflag: u8,
    name: &str,
    link: &str,
) -> Result<(), String> {
    let through_link = |parts: &[&str]| {
        !links.is_empty() && (1..=parts.len()).any(|end| links.contains(&parts[..end].join("/")))
    };
    let parts = inner_path(name).ok_or_else(|| format!("unsafe entry path {name:?}"))?;
    if through_link(&parts) {
        return Err(format!("unsafe entry path {name:?} through a link"));
    }
    let unsafe_link = || format!("unsafe link target {link:?}");
    match typeflag {
        // Hard links are read when they are created, so theirs must be inside.
        b'1' => {
            let target = inner_path(link).ok_or_else(unsafe_link)?;
            if through_link(&target[..target.len().saturating_sub(1)]) {
                return Err(unsafe_link());
            }
            // One made to a symbolic link is another way through it.
            if links.contains(&target.join("/")) {
                links.insert(parts.join("/"));
            }
        }
        b'2' => {
            let mut depth = parts.len().checked_sub(1).ok_or_else(unsafe_link)?;
            if !link.starts_with('/') {
                for part in link.split('/') {
                    match part {
                        "" | "." => {}
                        ".." => depth = depth.checked_sub(1).ok_or_else(unsafe_link)?,
                        _ => depth += 1,
                    }
                }
            }
            links.insert(parts.join("/"));
        }
        _ => {}
    }
    Ok(())
}

/// Validates an inner `volumes/<name>.tar` archive before passing it to
/// `podman volume import` / Docker `tar -xf`: rejects compressed streams (which
/// could bypass size caps via auto-decompression bombs), verifies tar headers
/// and total unpacked bytes, blocks device/FIFO/sparse entries, and rejects
/// paths that leave the volume, directly or through a link.
fn validate_inner_volume_tar(tar_path: &Path, max_bytes: u64) -> Result<(), String> {
    let mut file =
        std::fs::File::open(tar_path).map_err(|e| format!("could not open volume tar: {e}"))?;
    let mut header = [0u8; 512];
    if file.metadata().map_err(|e| e.to_string())?.len() < 512 {
        return Err("truncated volume archive".into());
    }
    let mut total_bytes = 0u64;
    let mut first_block = true;
    let mut links = std::collections::HashSet::new();
    let mut extended = ExtendedHeader::default();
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
        let size = match extended.size {
            Some(size) if !matches!(typeflag, b'x' | b'g' | b'L' | b'K') => size,
            _ => parse_octal(&header[124..136]).ok_or("invalid tar entry size field")?,
        };
        total_bytes = total_bytes.saturating_add(size);
        if total_bytes > max_bytes {
            return Err("volume archive contents exceed maximum allowed byte limit".to_owned());
        }
        let padded = size.div_ceil(512) * 512;
        if matches!(typeflag, b'x' | b'g' | b'L' | b'K') {
            if size > MAX_EXTENDED_HEADER_BYTES {
                return Err("extended tar header is too large".to_owned());
            }
            let mut content = vec![0u8; padded as usize];
            if padded > 0 && !read_exact_or_eof(&mut file, &mut content)? {
                return Err("truncated volume tar data".to_owned());
            }
            content.truncate(size as usize);
            extended.read(typeflag, &content)?;
            continue;
        }
        let ExtendedHeader { path, link, .. } = std::mem::take(&mut extended);
        let short = extract_ustar_name(&header);
        // Not every tar reads the long name, so the short one has to stay
        // inside too. Without some letters it may start with a slash.
        if path.is_some() && inner_path(short.trim_start_matches('/')).is_none() {
            return Err(format!("unsafe entry path {short:?}"));
        }
        let name = path.unwrap_or(short);
        let link = link.unwrap_or_else(|| cstr_slice(&header[157..257]));
        check_entry_path(&mut links, typeflag, &name, &link)?;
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

#[allow(dead_code)]
fn file_size_and_sha256(path: &Path) -> Result<(u64, String), String> {
    file_size_and_sha256_cancellable(path, None)
}

pub(crate) fn file_size_and_sha256_cancellable(
    path: &Path,
    cancel: Option<&crate::CancelToken>,
) -> Result<(u64, String), String> {
    let mut f = std::fs::File::open(path)
        .map_err(|e| format!("Open {} for checksum failed: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buf = [0u8; 64 * 1024];
    loop {
        if cancel.is_some_and(crate::CancelToken::is_cancelled) {
            return Err(crate::runtime::BACKUP_EXPORT_CANCELLED.to_owned());
        }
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

pub(crate) fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub(crate) fn now_secs() -> i64 {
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

    /// A tar whose entries are (type, name, link target, contents).
    fn check_tar(entries: &[(u8, &str, &str, &[u8])]) -> Result<(), String> {
        let mut tar = Vec::new();
        for (kind, name, link, body) in entries {
            let mut header = [0u8; 512];
            header[..name.len()].copy_from_slice(name.as_bytes());
            header[124..135].copy_from_slice(format!("{:011o}", body.len()).as_bytes());
            header[156] = *kind;
            header[157..157 + link.len()].copy_from_slice(link.as_bytes());
            header[148..156].fill(b' ');
            let sum: u32 = header.iter().map(|b| u32::from(*b)).sum();
            header[148..154].copy_from_slice(format!("{sum:06o}").as_bytes());
            header[154] = 0;
            tar.extend(header);
            tar.extend(*body);
            tar.resize(tar.len().next_multiple_of(512), 0);
        }
        tar.resize(tar.len() + 1024, 0);
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), tar).unwrap();
        validate_inner_volume_tar(file.path(), 1 << 20)
    }

    #[test]
    fn links_are_allowed_but_nothing_may_be_written_through_them() {
        check_tar(&[
            (b'2', "a/b/up", "../../c", b""),
            (b'2', "absolute", "/data/releases/1", b""),
            (b'0', "absolute-not", "", b"x"),
            (b'1', "copy", "absolute-not", b""),
        ])
        .unwrap();
        for (why, entries) in [
            ("escapes", &[(b'2', "a/up", "../../c", &b""[..])][..]),
            ("hard link outside", &[(b'1', "copy", "/etc/passwd", b"")]),
            ("hard link up", &[(b'1', "a/copy", "../x", b"")]),
            (
                "file through a link",
                &[(b'2', "etc", "/etc", b""), (b'0', "etc/passwd", "", b"x")],
            ),
            (
                "deeper, spelled differently",
                &[
                    (b'2', "./a/etc", "/etc", b""),
                    (b'5', "a//./etc/ssh/", "", b""),
                ],
            ),
            (
                "in place of a link",
                &[(b'2', "etc", "/etc", b""), (b'5', "etc/", "", b"")],
            ),
            (
                "file through a copy of a link",
                &[
                    (b'2', "etc", "/etc", b""),
                    (b'1', "copy", "etc", b""),
                    (b'0', "copy/passwd", "", b"x"),
                ],
            ),
            (
                "hard link through a link",
                &[
                    (b'2', "etc", "/etc", b""),
                    (b'1', "copy", "etc/passwd", b""),
                ],
            ),
        ] {
            assert!(check_tar(entries).is_err(), "{why}");
        }
    }

    #[test]
    fn long_names_cannot_hide_unsafe_entries() {
        // Extended headers replace the name or target in the entry after them.
        let pax = |key: &str, value: &str| {
            let rest = format!(" {key}={value}\n");
            let digits = (rest.len() + 2).to_string().len();
            format!("{}{rest}", rest.len() + digits).into_bytes()
        };
        let link = (b'2', "etc", "/etc", &b""[..]);
        let file = (b'0', "short", "", &b"x"[..]);
        check_tar(&[(b'x', "pax", "", &pax("path", "long/name")), file]).unwrap();
        check_tar(&[(b'L', "././@LongLink", "", b"long/name\0"), file]).unwrap();
        for path in ["etc/passwd", "../outside", "/etc/passwd"] {
            let hidden = pax("path", path);
            assert!(check_tar(&[link, (b'x', "pax", "", &hidden), file]).is_err());
            let hidden = format!("{path}\0").into_bytes();
            assert!(check_tar(&[link, (b'L', "././@LongLink", "", &hidden), file]).is_err());
        }
        // An empty value brings back the name in the entry itself, and some
        // versions of tar never look at the long one.
        let outside = (b'0', "../outside", "", &b"x"[..]);
        for path in ["", "harmless"] {
            assert!(check_tar(&[(b'x', "pax", "", &pax("path", path)), outside]).is_err());
        }
        // Go leaves other letters out of the short name: "\u{e9}/x" is "/x".
        let accented = (b'0', "/x", "", &b"x"[..]);
        check_tar(&[(b'x', "pax", "", &pax("path", "\u{e9}/x")), accented]).unwrap();
        let short = (b'2', "a", "b", &b""[..]);
        assert!(check_tar(&[(b'x', "pax", "", &pax("linkpath", "../b")), short]).is_err());
        assert!(check_tar(&[(b'K', "././@LongLink", "", b"../b\0"), short]).is_err());
        assert!(check_tar(&[(b'g', "pax", "", &pax("path", "../b")), file]).is_err());
        assert!(check_tar(&[(b'x', "pax", "", b"nonsense"), file]).is_err());
    }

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
            binding: None,
            superseded_by: None,
            tx_id: "tx123".into(),
            project_id: proj.id.clone(),
            kind: TxKind::MultiVolumeRestore,
            phase: TxPhase::Applying,
            started_at_seconds: 1_700_000_000,
            rollback_digest: None,
            rollback_bundle_path: Some(PathBuf::from("/tmp/rb.tar")),
            target_volumes: vec!["pgdata".into()],
        };
        write_tx_journal(&store, &tx).unwrap();
        assert_eq!(read_tx_journal(&store, &proj.id).unwrap(), Some(tx));
        clear_tx_journal(&store, &proj.id).unwrap();
        assert!(read_tx_journal(&store, &proj.id).unwrap().is_none());
    }
    #[tokio::test]
    async fn unresolved_and_unreadable_journals_block_start() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().join("projects"));
        let project = crate::source::import_project(
            &store,
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../examples/hello-pocket")
                .as_path(),
        )
        .unwrap();
        let tx = LifecycleTransaction {
            binding: None,
            superseded_by: None,
            tx_id: "pending".into(),
            project_id: project.id.clone(),
            kind: TxKind::MultiVolumeRestore,
            phase: TxPhase::Applying,
            started_at_seconds: 1,
            rollback_digest: None,
            rollback_bundle_path: Some(temp.path().join("missing.tar")),
            target_volumes: vec!["data".into()],
        };
        write_tx_journal(&store, &tx).unwrap();
        let err = recover_if_needed(&store, &project, temp.path())
            .await
            .unwrap_err();
        assert!(err.contains("missing"));
        assert!(require_recovered(&store, &project.id).is_err());
        std::fs::write(tx_journal_path(&store, &project.id).unwrap(), "{").unwrap();
        assert!(recover_if_needed(&store, &project, temp.path())
            .await
            .is_err());
        assert!(require_recovered(&store, &project.id).is_err());
    }

    #[test]
    fn pack_and_hash_abort_when_cancel_token_is_set() {
        let temp = tempfile::tempdir().unwrap();
        let vol = temp.path().join("data.tar");
        std::fs::write(&vol, vec![b'a'; 1024]).unwrap();

        let cancel = crate::CancelToken::new();
        cancel.cancel();

        let hash_err = file_size_and_sha256_cancellable(&vol, Some(&cancel)).unwrap_err();
        assert_eq!(hash_err, crate::runtime::BACKUP_EXPORT_CANCELLED);

        let dest = temp.path().join("bundle.tar");
        let pack_err = pack_v2_bundle_cancellable(
            &dest,
            b"{}",
            &[("volumes/data.tar".to_owned(), vol)],
            Some(&cancel),
        )
        .unwrap_err();
        assert_eq!(pack_err, crate::runtime::BACKUP_EXPORT_CANCELLED);
    }
}
