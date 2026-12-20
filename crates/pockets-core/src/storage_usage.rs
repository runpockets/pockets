//! Read-only Pocket disk usage monitor: one native `storage_snapshot` command,
//! no frontend inputs, no mutations, and never holds the lifecycle lock.
//!
//! Measures only Pockets-owned storage for installed Pockets:
//! - **App data (`dataBytes`)**: Pockets-owned managed container volumes
//!   (verified by `dev.pockets.owner=project-<id>`), sized via `<engine> system df -v`.
//!   External mounted folders, external drives, and NAS shares are never scanned.
//! - **Container images (`imageBytes`)**: deduplicated pinned image IDs for each
//!   Pocket, sized via a single batched `<engine> image inspect`.
//! - **Pre-update backups (`backupsBytes`)**: automatic `.tar` snapshots stored
//!   under `<data_dir>/backups/<project_id>/`.
//!
//! Missing or unreachable engine measurements stay `None` (never silently zeroed).

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::engine::{ContainerRuntime, EngineKind, VolumeInspect};
use crate::pocket;
use crate::projects::{Phase, Project, Store};

/// Disk usage of one Pockets-owned managed container volume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VolumeStorageUsage {
    /// Full engine volume name (e.g. `pockets-project-<id>-data`).
    pub name: String,
    /// Short display label (e.g. `data`, `postgres-data`).
    pub label: String,
    /// Volume size in bytes, or `None` when the engine could not report it.
    pub bytes: Option<u64>,
}

/// Disk footprint of one installed Pocket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PocketStorageUsage {
    pub id: String,
    /// Total bytes across Pockets-owned managed volumes for this Pocket.
    pub data_bytes: Option<u64>,
    /// Total bytes across deduplicated pinned container images for this Pocket.
    pub image_bytes: Option<u64>,
    /// Number of unique container images pinned by this Pocket.
    pub image_count: usize,
    /// Total bytes across surviving pre-update backup archives on host disk.
    pub backups_bytes: u64,
    /// Count of surviving pre-update backup archives on host disk.
    pub backup_count: usize,
    /// Sum of `data_bytes + image_bytes + backups_bytes` when all components
    /// are honestly measured; `None` if either engine measurement is unavailable.
    pub total_bytes: Option<u64>,
    /// Per-volume breakdown for Pockets-owned managed volumes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<VolumeStorageUsage>,
}

/// Full read-only storage snapshot sent to the frontend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageSnapshot {
    pub sampled_at_ms: u64,
    pub pockets: Vec<PocketStorageUsage>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone)]
struct StorageTarget {
    id: String,
    ownership: String,
    volume_prefix: String,
    engine: EngineKind,
    image_ids: Vec<String>,
    backups_bytes: u64,
    backup_count: usize,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn collect_project_image_ids(project: &Project) -> Vec<String> {
    let mut ids = Vec::new();
    let mut push_unique = |raw: &str| {
        if let Some(norm) = ContainerRuntime::normalize_image_id(raw) {
            if !ids.contains(&norm) {
                ids.push(norm);
            }
        }
    };
    if let Some(installed) = &project.installed {
        if !installed.service_images.is_empty() {
            for img_id in installed.service_images.values() {
                push_unique(img_id);
            }
        } else {
            push_unique(&installed.image_id);
        }
    } else if let Some(built_id) = &project.built_image_id {
        push_unique(built_id);
    }
    ids
}

fn installed_storage_targets(store: &Store, projects: &[Project]) -> Vec<StorageTarget> {
    projects
        .iter()
        .filter(|project| project.phase == Phase::Installed)
        .map(|project| {
            let snapshots = crate::data_snapshots::list(store, &project.id).unwrap_or_default();
            let backup_count = snapshots.len();
            let backups_bytes = snapshots
                .iter()
                .fold(0u64, |acc, snap| acc.saturating_add(snap.bytes));
            StorageTarget {
                id: project.id.clone(),
                ownership: format!("{}{}", pocket::MANAGED_OWNERSHIP_PREFIX, project.id),
                volume_prefix: format!("{}{}-", pocket::MANAGED_NAME_PREFIX, project.id),
                engine: project.effective_runtime_binding().engine,
                image_ids: collect_project_image_ids(project),
                backups_bytes,
                backup_count,
            }
        })
        .collect()
}

fn short_volume_label(volume_name: &str, prefix: &str) -> String {
    volume_name
        .strip_prefix(prefix)
        .filter(|rest| !rest.is_empty())
        .unwrap_or(volume_name)
        .to_owned()
}

fn unavailable_storage(target: &StorageTarget) -> PocketStorageUsage {
    PocketStorageUsage {
        id: target.id.clone(),
        data_bytes: None,
        image_bytes: None,
        image_count: target.image_ids.len(),
        backups_bytes: target.backups_bytes,
        backup_count: target.backup_count,
        total_bytes: None,
        volumes: Vec::new(),
    }
}

fn reconcile_engine_targets(
    targets: &[StorageTarget],
    listed_volumes: Option<&[VolumeInspect]>,
    volume_sizes: Option<&HashMap<String, u64>>,
    image_sizes: Option<&HashMap<String, u64>>,
) -> Vec<PocketStorageUsage> {
    targets
        .iter()
        .map(|target| {
            let mut owned_volumes: Vec<VolumeStorageUsage> = match listed_volumes {
                Some(vols) => vols
                    .iter()
                    .filter(|v| {
                        v.labels.get(pocket::OWNERSHIP_LABEL).map(String::as_str)
                            == Some(target.ownership.as_str())
                    })
                    .map(|v| VolumeStorageUsage {
                        name: v.name.clone(),
                        label: short_volume_label(&v.name, &target.volume_prefix),
                        bytes: volume_sizes.and_then(|sizes| sizes.get(&v.name).copied()),
                    })
                    .collect(),
                None => Vec::new(),
            };
            owned_volumes.sort_by(|a, b| a.label.cmp(&b.label).then_with(|| a.name.cmp(&b.name)));

            let data_bytes = match (listed_volumes, volume_sizes) {
                (Some(_), Some(_)) => {
                    if owned_volumes.iter().all(|v| v.bytes.is_some()) {
                        Some(
                            owned_volumes
                                .iter()
                                .fold(0u64, |acc, v| acc.saturating_add(v.bytes.unwrap_or(0))),
                        )
                    } else {
                        None
                    }
                }
                _ => None,
            };

            let image_bytes = match image_sizes {
                Some(sizes) if !target.image_ids.is_empty() => {
                    let mut sum = 0u64;
                    let mut all_found = true;
                    for id in &target.image_ids {
                        if let Some(&bytes) = sizes.get(id) {
                            sum = sum.saturating_add(bytes);
                        } else {
                            all_found = false;
                            break;
                        }
                    }
                    all_found.then_some(sum)
                }
                _ => None,
            };

            let total_bytes = match (data_bytes, image_bytes) {
                (Some(data), Some(image)) => Some(
                    data.saturating_add(image)
                        .saturating_add(target.backups_bytes),
                ),
                _ => None,
            };

            PocketStorageUsage {
                id: target.id.clone(),
                data_bytes,
                image_bytes,
                image_count: target.image_ids.len(),
                backups_bytes: target.backups_bytes,
                backup_count: target.backup_count,
                total_bytes,
                volumes: owned_volumes,
            }
        })
        .collect()
}

async fn sample_engine(
    rt: &ContainerRuntime,
    targets: &[StorageTarget],
    warnings: &mut Vec<String>,
) -> Vec<PocketStorageUsage> {
    let engine_name = rt.kind().display_name();
    let mut all_image_ids: Vec<String> = Vec::new();
    for target in targets {
        for id in &target.image_ids {
            if !all_image_ids.contains(id) {
                all_image_ids.push(id.clone());
            }
        }
    }

    let (vols_res, vol_sizes_res, img_sizes_res) = tokio::join!(
        rt.volume_list_detailed(),
        rt.volume_sizes(),
        rt.image_sizes(&all_image_ids),
    );

    let listed_volumes = match vols_res {
        Ok(vols) => Some(vols),
        Err(err) => {
            warnings.push(format!(
                "Pockets could not list volumes from {engine_name}. {err}"
            ));
            None
        }
    };
    let volume_sizes = match vol_sizes_res {
        Ok(sizes) => Some(sizes),
        Err(err) => {
            warnings.push(format!(
                "Pockets could not read volume sizes from {engine_name}. {err}"
            ));
            None
        }
    };
    let image_sizes = match img_sizes_res {
        Ok(sizes) => Some(sizes),
        Err(err) => {
            warnings.push(format!(
                "Pockets could not read image sizes from {engine_name}. {err}"
            ));
            None
        }
    };

    reconcile_engine_targets(
        targets,
        listed_volumes.as_deref(),
        volume_sizes.as_ref(),
        image_sizes.as_ref(),
    )
}

/// Samples Pockets-owned disk usage for all installed Pockets without blocking
/// mutating lifecycle operations.
pub async fn storage_snapshot(ctx: &crate::AppContext) -> Result<StorageSnapshot, String> {
    let mut warnings = Vec::new();
    let sampled_at_ms = now_ms();
    let store = ctx.store();

    let targets = match tokio::task::spawn_blocking(move || {
        let projects = store.list()?;
        Ok::<Vec<StorageTarget>, String>(installed_storage_targets(&store, &projects))
    })
    .await
    {
        Ok(Ok(targets)) => targets,
        Ok(Err(err)) => {
            warnings.push(format!(
                "Pockets could not read your installed Pockets. {err}"
            ));
            return Ok(StorageSnapshot {
                sampled_at_ms,
                pockets: Vec::new(),
                warnings,
            });
        }
        Err(_) => {
            warnings.push("Pockets could not finish reading your installed Pockets.".to_owned());
            return Ok(StorageSnapshot {
                sampled_at_ms,
                pockets: Vec::new(),
                warnings,
            });
        }
    };

    let mut results: Vec<Option<PocketStorageUsage>> = vec![None; targets.len()];
    for engine_kind in [EngineKind::Podman, EngineKind::Docker] {
        let indexed: Vec<(usize, StorageTarget)> = targets
            .iter()
            .enumerate()
            .filter(|(_, t)| t.engine == engine_kind)
            .map(|(i, t)| (i, t.clone()))
            .collect();
        if indexed.is_empty() {
            continue;
        }
        let slice_targets: Vec<StorageTarget> = indexed.iter().map(|(_, t)| t.clone()).collect();
        let slice_usage = match crate::engine::resolve_runtime(engine_kind).await {
            Ok((rt, _)) => sample_engine(&rt, &slice_targets, &mut warnings).await,
            Err(err) => {
                warnings.push(err);
                slice_targets.iter().map(unavailable_storage).collect()
            }
        };
        for ((orig_idx, _), usage) in indexed.into_iter().zip(slice_usage) {
            results[orig_idx] = Some(usage);
        }
    }

    let pockets = results
        .into_iter()
        .enumerate()
        .map(|(i, opt)| opt.unwrap_or_else(|| unavailable_storage(&targets[i])))
        .collect();

    Ok(StorageSnapshot {
        sampled_at_ms,
        pockets,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn target(
        id: &str,
        image_ids: Vec<&str>,
        backups_bytes: u64,
        backup_count: usize,
    ) -> StorageTarget {
        StorageTarget {
            id: id.to_owned(),
            ownership: format!("{}{}", pocket::MANAGED_OWNERSHIP_PREFIX, id),
            volume_prefix: format!("{}{}-", pocket::MANAGED_NAME_PREFIX, id),
            engine: EngineKind::Podman,
            image_ids: image_ids.into_iter().map(str::to_owned).collect(),
            backups_bytes,
            backup_count,
        }
    }

    fn vol(name: &str, owner: Option<&str>) -> VolumeInspect {
        let mut labels = BTreeMap::new();
        if let Some(o) = owner {
            labels.insert(pocket::OWNERSHIP_LABEL.to_owned(), o.to_owned());
        }
        VolumeInspect {
            name: name.to_owned(),
            labels,
        }
    }

    #[test]
    fn reconciles_owned_volumes_images_and_backups_while_ignoring_foreign_volumes() {
        let id_a = "0123456789abcdef0123456789abcdef";
        let id_b = "fedcba9876543210fedcba9876543210";
        let img1 = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
        let img2 = "sha256:2222222222222222222222222222222222222222222222222222222222222222";
        let targets = vec![
            target(id_a, vec![img1, img2], 500, 2),
            target(id_b, vec![img1], 0, 0),
        ];
        let vols = vec![
            vol(
                &format!("pockets-project-{id_a}-postgres-data"),
                Some(&format!("project-{id_a}")),
            ),
            vol(
                &format!("pockets-project-{id_a}-cache"),
                Some(&format!("project-{id_a}")),
            ),
            // Foreign volume wearing managed-looking name without matching ownership label
            vol(&format!("pockets-project-{id_b}-data"), Some("other-tool")),
            vol("unrelated-volume", None),
        ];
        let mut vol_sizes = HashMap::new();
        vol_sizes.insert(format!("pockets-project-{id_a}-postgres-data"), 8_000);
        vol_sizes.insert(format!("pockets-project-{id_a}-cache"), 2_000);
        vol_sizes.insert(format!("pockets-project-{id_b}-data"), 999_999);
        vol_sizes.insert("unrelated-volume".to_owned(), 555_555);

        let mut img_sizes = HashMap::new();
        img_sizes.insert(img1.to_owned(), 100_000);
        img_sizes.insert(img2.to_owned(), 50_000);

        let out =
            reconcile_engine_targets(&targets, Some(&vols), Some(&vol_sizes), Some(&img_sizes));
        assert_eq!(out.len(), 2);

        // Pocket A: 2 owned volumes (sorted alphabetically: cache, postgres-data), 2 images, 2 backups
        assert_eq!(out[0].data_bytes, Some(10_000));
        assert_eq!(out[0].image_bytes, Some(150_000));
        assert_eq!(out[0].image_count, 2);
        assert_eq!(out[0].backups_bytes, 500);
        assert_eq!(out[0].backup_count, 2);
        assert_eq!(out[0].total_bytes, Some(160_500));
        assert_eq!(out[0].volumes.len(), 2);
        assert_eq!(out[0].volumes[0].label, "cache");
        assert_eq!(out[0].volumes[0].bytes, Some(2_000));
        assert_eq!(out[0].volumes[1].label, "postgres-data");
        assert_eq!(out[0].volumes[1].bytes, Some(8_000));

        // Pocket B: foreign volume ignored, 0 owned volumes -> data_bytes = 0, image = 100_000
        assert_eq!(out[1].data_bytes, Some(0));
        assert_eq!(out[1].image_bytes, Some(100_000));
        assert_eq!(out[1].total_bytes, Some(100_000));
        assert!(out[1].volumes.is_empty());
    }

    #[test]
    fn missing_engine_metrics_stay_none_instead_of_fabricating_zero() {
        let id = "0123456789abcdef0123456789abcdef";
        let img = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
        let targets = vec![target(id, vec![img], 1_024, 1)];
        let vols = vec![vol(
            &format!("pockets-project-{id}-data"),
            Some(&format!("project-{id}")),
        )];
        let empty_sizes = HashMap::new();
        let mut img_sizes = HashMap::new();
        img_sizes.insert(img.to_owned(), 40_000);

        // Volume exists in `volume ls` but its size wasn't reported -> data_bytes & total_bytes are None.
        let out =
            reconcile_engine_targets(&targets, Some(&vols), Some(&empty_sizes), Some(&img_sizes));
        assert_eq!(out[0].data_bytes, None);
        assert_eq!(out[0].image_bytes, Some(40_000));
        assert_eq!(out[0].backups_bytes, 1_024);
        assert_eq!(out[0].total_bytes, None);
    }
}
