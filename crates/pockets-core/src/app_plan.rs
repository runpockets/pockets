//! Unified internal orchestration IR (`AppPlan`).
//!
//! Every Pocket format — legacy `pockets.dev/v1alpha1`, native multi-service
//! `pockets.dev/v1alpha2`, and Compose-backed `pockets.dev/v1alpha2` — compiles
//! into a single validated [`AppPlan`] that drives image builds/pulls,
//! networking, DAG startup/shutdown, logs, monitoring, and backup coverage.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::engine::{EngineKind, RuntimeCapabilities};
use crate::manifest::{
    self, Architecture, BackupPolicy, DependencyCondition, FolderAccess, HealthcheckSpec, Manifest,
    ManifestV2, RestartPolicy, VolumeType, WorkloadKind,
};

/// Default per-service cgroup memory ceiling when a Compose file or v2 manifest
/// does not declare an explicit `mem_limit` / `resources.memory`. Cgroup memory
/// limits are ceilings (not pre-allocated RAM), so 2 GiB avoids OOM kills on
/// real self-hosted apps (e.g. Jellyfin, Nextcloud, Paperless) while still
/// bounding runaway leaks.
pub const DEFAULT_SERVICE_MEMORY_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const DEFAULT_SERVICE_PIDS_LIMIT: u32 = 512;
pub const DEFAULT_STOP_GRACE_SECS: u32 = 5;
pub const DEFAULT_DATABASE_STOP_GRACE_SECS: u32 = 15;

/// Complete, validated orchestration plan for a Pocket.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppPlan {
    pub pocket_id: String,
    pub version: String,
    pub is_v2: bool,
    pub is_multi_service: bool,
    pub compatibility: CompatibilityPlan,
    pub entrypoint: EntrypointPlan,
    pub services: BTreeMap<String, ServicePlan>,
    /// Deterministic topological startup order (dependencies before dependents).
    pub startup_order: Vec<String>,
    pub volumes: BTreeMap<String, VolumePlan>,
    pub external_folders: BTreeMap<String, ExternalFolderPlan>,
    /// All non-default named networks declared by the Pocket (both internal and bridge).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub custom_networks: BTreeSet<String>,
    /// Named internal-only networks declared by the Pocket (e.g. `backend`).
    pub internal_networks: BTreeSet<String>,
    /// Non-fatal compilation advisories (e.g. stripped host ports from Compose).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompatibilityPlan {
    pub architectures: Vec<Architecture>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_preference: Option<EngineKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_runtime: Option<EngineKind>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntrypointPlan {
    pub service: String,
    pub port: u16,
    pub healthcheck: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServicePlan {
    pub name: String,
    pub source: ServiceImageSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Static / interpolated plain environment variables for this service.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub environment: BTreeMap<String, String>,
    /// Declared `runtimeVariables` keys that should be injected into this service.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub secret_env_keys: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub depends_on: BTreeMap<String, DependencyCondition>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mounts: Vec<ServiceMount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub healthcheck: Option<ServiceHealthcheckPlan>,
    pub resources: ResourceLimits,
    pub security: ServiceSecurityPlan,
    pub stop_grace_period_secs: u32,
    pub restart: RestartPolicy,
    /// Network memberships (`"default"` for the main Pocket bridge, plus any
    /// declared internal-only network names).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub networks: Vec<String>,
    pub is_entrypoint: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ServiceImageSource {
    /// Prebuilt OCI image pulled from a registry (and pinned by digest).
    Prebuilt { image: String },
    /// Locally built image from a Containerfile/Dockerfile inside the snapshot.
    LocalBuild {
        context: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        containerfile: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        build_args: BTreeMap<String, String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ServiceMount {
    Volume {
        volume_name: String,
        target: String,
        read_only: bool,
    },
    ExternalFolder {
        folder_name: String,
        target: String,
        access: FolderAccess,
    },
    /// Read-only config file copied from the validated source snapshot.
    ReadOnlyConfig {
        snapshot_rel_path: String,
        target: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceHealthcheckPlan {
    pub test: Vec<String>,
    pub interval_secs: u32,
    pub timeout_secs: u32,
    pub retries: u32,
    pub start_period_secs: u32,
}

impl ServiceHealthcheckPlan {
    pub fn from_spec(field_prefix: &str, spec: &HealthcheckSpec) -> Result<Self, String> {
        let interval_secs = match &spec.interval {
            Some(v) => manifest::parse_duration_secs(&format!("{field_prefix}.interval"), v)?,
            None => 10,
        };
        let timeout_secs = match &spec.timeout {
            Some(v) => manifest::parse_duration_secs(&format!("{field_prefix}.timeout"), v)?,
            None => 5,
        };
        let start_period_secs = match &spec.start_period {
            Some(v) => manifest::parse_duration_secs(&format!("{field_prefix}.startPeriod"), v)?,
            None => 0,
        };
        Ok(Self {
            test: spec.test.clone(),
            interval_secs: interval_secs.max(1),
            timeout_secs: timeout_secs.max(1),
            retries: spec.retries.unwrap_or(5).clamp(1, 30),
            start_period_secs,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceLimits {
    pub memory_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<f64>,
    pub pids_limit: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shm_size_bytes: Option<u64>,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            memory_bytes: DEFAULT_SERVICE_MEMORY_BYTES,
            cpus: None,
            pids_limit: DEFAULT_SERVICE_PIDS_LIMIT,
            shm_size_bytes: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceSecurityPlan {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub read_only_rootfs: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VolumePlan {
    pub name: String,
    pub volume_type: VolumeType,
    pub backup_policy: BackupPolicy,
    pub workload: WorkloadKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalFolderPlan {
    pub name: String,
    pub description: String,
    pub access: FolderAccess,
    pub required: bool,
}

impl AppPlan {
    /// Lowers a `v1alpha1` or native `v1alpha2` [`Manifest`] into an [`AppPlan`].
    /// Compose-backed manifests must be compiled via [`crate::compose::compile_compose_app_plan`]
    /// so the Compose YAML and snapshot-relative files are loaded and validated.
    pub fn from_manifest(manifest: &Manifest) -> Result<Self, String> {
        if let Some(v2) = &manifest.v2 {
            if v2.compose.is_some() {
                return Err(
                    "Compose-backed manifests must be compiled with the source snapshot."
                        .to_owned(),
                );
            }
            Self::from_v2_native(manifest, v2)
        } else {
            Ok(Self::from_v1(manifest))
        }
    }

    /// Lowers a legacy `pockets.dev/v1alpha1` manifest into a 1-service [`AppPlan`].
    pub fn from_v1(manifest: &Manifest) -> Self {
        let mut volumes = BTreeMap::new();
        volumes.insert(
            manifest.storage.name.clone(),
            VolumePlan {
                name: manifest.storage.name.clone(),
                volume_type: VolumeType::Managed,
                backup_policy: BackupPolicy::Auto,
                workload: WorkloadKind::Generic,
                description: None,
            },
        );
        let secret_env_keys: BTreeSet<String> = manifest
            .runtime_variables
            .iter()
            .map(|v| v.name.clone())
            .collect();
        let service = ServicePlan {
            name: "app".to_owned(),
            source: ServiceImageSource::LocalBuild {
                context: ".".to_owned(),
                containerfile: Some("Containerfile".to_owned()),
                target: None,
                build_args: manifest.source_build_args(),
            },
            command: None,
            entrypoint: None,
            working_dir: None,
            user: None,
            environment: BTreeMap::new(),
            secret_env_keys,
            depends_on: BTreeMap::new(),
            mounts: vec![ServiceMount::Volume {
                volume_name: manifest.storage.name.clone(),
                target: manifest.storage.path.clone(),
                read_only: false,
            }],
            healthcheck: None,
            resources: ResourceLimits::default(),
            security: ServiceSecurityPlan::default(),
            stop_grace_period_secs: DEFAULT_STOP_GRACE_SECS,
            restart: RestartPolicy::UnlessStopped,
            networks: vec!["default".to_owned()],
            is_entrypoint: true,
        };
        let mut services = BTreeMap::new();
        services.insert("app".to_owned(), service);
        Self {
            pocket_id: manifest.metadata.id.clone(),
            version: manifest.metadata.version.clone(),
            is_v2: false,
            is_multi_service: false,
            compatibility: CompatibilityPlan {
                architectures: manifest.runtime.architectures.clone(),
                runtime_preference: None,
                required_runtime: None,
            },
            entrypoint: EntrypointPlan {
                service: "app".to_owned(),
                port: manifest.web.port,
                healthcheck: manifest.web.healthcheck.clone(),
            },
            services,
            startup_order: vec!["app".to_owned()],
            volumes,
            external_folders: BTreeMap::new(),
            custom_networks: BTreeSet::new(),
            internal_networks: BTreeSet::new(),
            warnings: Vec::new(),
        }
    }

    fn from_v2_native(manifest: &Manifest, v2: &ManifestV2) -> Result<Self, String> {
        let ep = v2
            .entrypoint
            .as_ref()
            .ok_or("v1alpha2 native manifest is missing entrypoint")?;
        let mut volumes = BTreeMap::new();
        for (name, spec) in &v2.volumes {
            volumes.insert(
                name.clone(),
                VolumePlan {
                    name: name.clone(),
                    volume_type: spec.volume_type,
                    backup_policy: spec.backup_policy,
                    workload: spec.workload.unwrap_or(WorkloadKind::Generic),
                    description: spec.description.clone(),
                },
            );
        }
        let mut external_folders = BTreeMap::new();
        for (name, spec) in &v2.external_folders {
            external_folders.insert(
                name.clone(),
                ExternalFolderPlan {
                    name: name.clone(),
                    description: spec.description.clone(),
                    access: spec.access,
                    required: spec.required,
                },
            );
        }
        let custom_networks: BTreeSet<String> = v2
            .networks
            .keys()
            .filter(|name| name.as_str() != "default")
            .cloned()
            .collect();
        let internal_networks: BTreeSet<String> = v2
            .networks
            .iter()
            .filter(|(_, n)| n.internal)
            .map(|(name, _)| name.clone())
            .collect();

        let source_build_args = manifest.source_build_args();
        let mut services = BTreeMap::new();
        for (svc_name, spec) in &v2.services {
            let source = if let Some(build) = &spec.build {
                let mut build_args = source_build_args.clone();
                build_args.extend(build.args.clone());
                ServiceImageSource::LocalBuild {
                    context: build.context.clone(),
                    containerfile: build.file_name().map(str::to_owned),
                    target: build.target.clone(),
                    build_args,
                }
            } else if let Some(image) = &spec.image {
                ServiceImageSource::Prebuilt {
                    image: image.clone(),
                }
            } else {
                return Err(format!("service {svc_name:?} has neither build nor image"));
            };

            let mut mounts = Vec::new();
            let mut has_db_volume = false;
            for v in &spec.volumes {
                if volumes
                    .get(&v.source)
                    .is_some_and(|vp| vp.workload == WorkloadKind::Database)
                {
                    has_db_volume = true;
                }
                mounts.push(ServiceMount::Volume {
                    volume_name: v.source.clone(),
                    target: v.target.clone(),
                    read_only: v.read_only,
                });
            }
            for ext in &spec.external_folders {
                let declared = external_folders
                    .get(&ext.source)
                    .ok_or_else(|| format!("undeclared external folder {:?}", ext.source))?;
                mounts.push(ServiceMount::ExternalFolder {
                    folder_name: ext.source.clone(),
                    target: ext.target.clone(),
                    access: ext.access.unwrap_or(declared.access),
                });
            }

            let mut resources = ResourceLimits::default();
            if let Some(res) = &spec.resources {
                if let Some(mem) = &res.memory {
                    resources.memory_bytes = manifest::parse_byte_size(
                        &format!("services.{svc_name}.resources.memory"),
                        mem,
                    )?;
                }
                if let Some(cpus) = &res.cpus {
                    resources.cpus = Some(
                        cpus.parse::<f64>()
                            .map_err(|_| format!("invalid cpus for {svc_name}: {cpus:?}"))?,
                    );
                }
                if let Some(pids) = res.pids {
                    resources.pids_limit = pids;
                }
                if let Some(shm) = &res.shm_size {
                    resources.shm_size_bytes = Some(manifest::parse_byte_size(
                        &format!("services.{svc_name}.resources.shmSize"),
                        shm,
                    )?);
                }
            }

            let mut security = ServiceSecurityPlan::default();
            if let Some(sec) = &spec.security {
                for cap in &sec.capabilities {
                    security
                        .capabilities
                        .push(manifest::normalize_allowed_capability(
                            &format!("services.{svc_name}.security.capabilities"),
                            cap,
                        )?);
                }
                security.read_only_rootfs = sec.read_only_rootfs;
            }

            let healthcheck = match &spec.healthcheck {
                Some(hc) => Some(ServiceHealthcheckPlan::from_spec(
                    &format!("services.{svc_name}.healthcheck"),
                    hc,
                )?),
                None => None,
            };

            let stop_grace_period_secs = match &spec.stop_grace_period {
                Some(v) => manifest::parse_duration_secs(
                    &format!("services.{svc_name}.stopGracePeriod"),
                    v,
                )?,
                None if has_db_volume => DEFAULT_DATABASE_STOP_GRACE_SECS,
                None => DEFAULT_STOP_GRACE_SECS,
            };

            let depends_on: BTreeMap<String, DependencyCondition> = spec
                .depends_on
                .iter()
                .map(|(dep, dspec)| (dep.clone(), dspec.condition))
                .collect();

            let networks = if spec.networks.is_empty() {
                vec!["default".to_owned()]
            } else {
                spec.networks.clone()
            };

            services.insert(
                svc_name.clone(),
                ServicePlan {
                    name: svc_name.clone(),
                    source,
                    command: spec.command.clone(),
                    entrypoint: spec.entrypoint.clone(),
                    working_dir: spec.working_dir.clone(),
                    user: spec.user.clone(),
                    environment: spec.environment.clone(),
                    secret_env_keys: spec.secrets.iter().cloned().collect(),
                    depends_on,
                    mounts,
                    healthcheck,
                    resources,
                    security,
                    stop_grace_period_secs,
                    restart: spec.restart.unwrap_or_default(),
                    networks,
                    is_entrypoint: svc_name == &ep.service,
                },
            );
        }

        let startup_order = topological_sort_services(&services)?;
        let is_multi_service = services.len() > 1;
        Ok(Self {
            pocket_id: manifest.metadata.id.clone(),
            version: manifest.metadata.version.clone(),
            is_v2: true,
            is_multi_service,
            compatibility: CompatibilityPlan {
                architectures: v2.compatibility.architectures.clone(),
                runtime_preference: v2.compatibility.runtime_preference,
                required_runtime: v2.compatibility.required_runtime,
            },
            entrypoint: EntrypointPlan {
                service: ep.service.clone(),
                port: ep.port,
                healthcheck: ep.healthcheck.clone(),
            },
            services,
            startup_order,
            volumes,
            external_folders,
            custom_networks,
            internal_networks,
            warnings: Vec::new(),
        })
    }

    /// Total configured memory budget across all services in this Pocket.
    pub fn total_memory_bytes(&self) -> u64 {
        self.services
            .values()
            .fold(0u64, |acc, s| acc.saturating_add(s.resources.memory_bytes))
    }

    /// Total explicitly configured CPU cores across all services (if any).
    pub fn total_cpus(&self) -> f64 {
        self.services
            .values()
            .filter_map(|s| s.resources.cpus)
            .sum()
    }

    /// Checks whether this Pocket's aggregate resource budget exceeds the
    /// detected container engine / VM resources, returning clear warnings.
    pub fn check_engine_resources(&self, caps: &RuntimeCapabilities) -> Vec<String> {
        let mut warnings = Vec::new();
        let needed = self.total_memory_bytes();
        if let Some(avail) = caps.memory_bytes {
            // Warn if aggregate service limits exceed 85% of available VM RAM.
            let threshold = (avail as f64 * 0.85) as u64;
            if needed > threshold {
                let needed_gib = needed as f64 / (1024.0 * 1024.0 * 1024.0);
                let avail_gib = avail as f64 / (1024.0 * 1024.0 * 1024.0);
                warnings.push(format!(
                    "This Pocket budgets {needed_gib:.1} GiB RAM across {} service(s), which is \
                     close to or exceeds the {avail_gib:.1} GiB available to your container engine.",
                    self.services.len()
                ));
            }
        }
        let cpus_needed = self.total_cpus();
        if let Some(avail_cpus) = caps.cpu_cores {
            if cpus_needed > avail_cpus as f64 {
                warnings.push(format!(
                    "This Pocket requests {cpus_needed:.1} CPUs across its services, which exceeds \
                     the {avail_cpus} CPU(s) available to your container engine."
                ));
            }
        }
        warnings
    }

    /// Lists services requesting any allowlisted Linux capabilities, for
    /// pre-install security disclosure.
    pub fn requested_capabilities(&self) -> BTreeMap<String, Vec<String>> {
        let mut out = BTreeMap::new();
        for (name, svc) in &self.services {
            if !svc.security.capabilities.is_empty() {
                out.insert(name.clone(), svc.security.capabilities.clone());
            }
        }
        out
    }

    /// Reverse topological order (dependents before dependencies) for graceful shutdown.
    pub fn shutdown_order(&self) -> Vec<String> {
        self.startup_order.iter().rev().cloned().collect()
    }
}

/// Deterministic Kahn's topological sort over `services`. Rejects dependency
/// cycles with a clear diagnostic naming the services caught in the cycle.
pub fn topological_sort_services(
    services: &BTreeMap<String, ServicePlan>,
) -> Result<Vec<String>, String> {
    let mut in_degree: BTreeMap<String, usize> = BTreeMap::new();
    let mut dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for name in services.keys() {
        in_degree.insert(name.clone(), 0);
        dependents.insert(name.clone(), Vec::new());
    }
    for (name, svc) in services {
        for dep in svc.depends_on.keys() {
            if !services.contains_key(dep) {
                return Err(format!(
                    "Service {name:?} depends on unknown service {dep:?}."
                ));
            }
            if dep == name {
                return Err(format!("Service {name:?} cannot depend on itself."));
            }
            *in_degree.get_mut(name).unwrap() += 1;
            dependents.get_mut(dep).unwrap().push(name.clone());
        }
    }

    let mut ready: BTreeSet<String> = in_degree
        .iter()
        .filter(|&(_, &deg)| deg == 0)
        .map(|(name, _)| name.clone())
        .collect();
    let mut order = Vec::with_capacity(services.len());

    while let Some(next) = ready.pop_first() {
        order.push(next.clone());
        if let Some(children) = dependents.get(&next) {
            for child in children {
                let deg = in_degree.get_mut(child).unwrap();
                *deg -= 1;
                if *deg == 0 {
                    ready.insert(child.clone());
                }
            }
        }
    }

    if order.len() != services.len() {
        let cycle_members: Vec<&str> = in_degree
            .iter()
            .filter(|&(_, &deg)| deg > 0)
            .map(|(name, _)| name.as_str())
            .collect();
        return Err(format!(
            "Circular service dependency detected involving: {}.",
            cycle_members.join(", ")
        ));
    }
    Ok(order)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::parse_manifest;

    #[test]
    fn lowers_v1_manifest_into_single_service_plan() {
        let manifest = manifest::bundled_manifest().expect("bundled manifest");
        let plan = AppPlan::from_manifest(&manifest).expect("lower v1");
        assert!(!plan.is_v2);
        assert!(!plan.is_multi_service);
        assert_eq!(plan.startup_order, vec!["app"]);
        assert_eq!(plan.entrypoint.service, "app");
        assert_eq!(plan.entrypoint.port, 8080);
        assert_eq!(plan.total_memory_bytes(), DEFAULT_SERVICE_MEMORY_BYTES);
    }

    #[test]
    fn lowers_v2_native_multi_service_manifest_in_dag_order() {
        let yaml = r#"
apiVersion: pockets.dev/v1alpha2
kind: Pocket
metadata:
  id: personal-finance
  name: Personal Finance
  version: "1.0.0"
  description: Personal budgeting with Postgres and background worker.
compatibility:
  architectures: [arm64, amd64]
  runtimePreference: docker
entrypoint:
  service: app
  port: 3000
  healthcheck: /health
services:
  app:
    build:
      context: .
      containerfile: Containerfile
    dependsOn:
      database:
        condition: healthy
    secrets: [DATABASE_PASSWORD]
    resources:
      memory: 1g
  worker:
    image: docker.io/library/node:24-alpine
    command: ["node", "worker.js"]
    dependsOn:
      database:
        condition: healthy
      app:
        condition: started
    resources:
      memory: 512m
  database:
    image: docker.io/library/postgres:17-alpine
    volumes:
      - source: db_data
        target: /var/lib/postgresql/data
    security:
      capabilities: [CHOWN, SETUID, SETGID, DAC_OVERRIDE, FOWNER]
    resources:
      memory: 1g
      shmSize: 128m
volumes:
  db_data:
    type: managed
    backupPolicy: auto
    workload: database
runtimeVariables:
  - name: DATABASE_PASSWORD
    kind: secret
    required: true
    purpose: Database password.
"#;
        let manifest = parse_manifest(yaml).expect("valid v2 native manifest");
        let plan = AppPlan::from_manifest(&manifest).expect("lower v2");
        assert!(plan.is_v2);
        assert!(plan.is_multi_service);
        assert_eq!(plan.startup_order, vec!["database", "app", "worker"]);
        assert_eq!(plan.shutdown_order(), vec!["worker", "app", "database"]);
        assert_eq!(
            plan.services["database"].stop_grace_period_secs,
            DEFAULT_DATABASE_STOP_GRACE_SECS
        );
        assert_eq!(plan.total_memory_bytes(), (1024 + 1024 + 512) * 1024 * 1024);

        let mut small_vm = RuntimeCapabilities::empty(EngineKind::Podman);
        small_vm.memory_bytes = Some(2 * 1024 * 1024 * 1024);
        let warnings = plan.check_engine_resources(&small_vm);
        assert!(
            warnings.len() == 1 && warnings[0].contains("2.5 GiB"),
            "expected VM RAM warning, got {warnings:?}"
        );
    }

    #[test]
    fn rejects_circular_service_dependencies() {
        let yaml = r#"
apiVersion: pockets.dev/v1alpha2
kind: Pocket
metadata:
  id: cyclic-app
  name: Cyclic
  version: "0.1.0"
  description: Invalid circular dependency test.
compatibility:
  architectures: [arm64, amd64]
entrypoint:
  service: a
  port: 8080
  healthcheck: /health
services:
  a:
    image: docker.io/library/alpine:3.20
    dependsOn:
      b:
        condition: started
  b:
    image: docker.io/library/alpine:3.20
    dependsOn:
      a:
        condition: started
"#;
        let manifest = parse_manifest(yaml).expect("syntax valid");
        let err = AppPlan::from_manifest(&manifest).expect_err("must reject cycle");
        assert!(err.contains("Circular service dependency"), "got: {err}");
    }

    #[test]
    fn parses_all_pinned_real_world_compose_pocket_manifests() {
        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/compose");
        for app in [
            "immich",
            "paperless-ngx",
            "jellyfin",
            "nextcloud",
            "n8n",
            "actual-budget",
        ] {
            let path = base.join(app).join("pocket.yaml");
            let yaml = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
            let m = parse_manifest(&yaml)
                .unwrap_or_else(|e| panic!("parse {} failed: {e}", path.display()));
            assert!(m.is_v2(), "{app} must be v2");
            assert!(m.is_compose(), "{app} must be compose");
            assert!(
                !m.requires_root_containerfile(),
                "{app} must not require root Containerfile"
            );
        }
    }

    #[test]
    fn propagates_source_build_args_into_v2_local_builds() {
        let yaml = r#"
apiVersion: pockets.dev/v1alpha2
kind: Pocket
metadata:
  id: staker-console
  name: Staker Console
  version: "0.2.0"
  description: Multi-repo validator console.
compatibility:
  architectures: [arm64, amd64]
entrypoint:
  service: web
  port: 3000
  healthcheck: /health
services:
  web:
    build:
      context: .
      containerfile: Containerfile
      args:
        OVERRIDE_ARG: custom
  deposit-backend:
    build:
      context: ./deposit-backend
      containerfile: Containerfile
sources:
  deposit-backend:
    repo: ethstaker/deposit-backend
    branch: master
    commit: 0462928a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e
    buildArg: DEPOSIT_BACKEND_COMMIT
  shared:
    repo: ethstaker/shared
    tag: v2.0.0
    buildArg: OVERRIDE_ARG
"#;
        let manifest = parse_manifest(yaml).expect("valid manifest");
        let plan = AppPlan::from_manifest(&manifest).expect("lower plan");
        match &plan.services["web"].source {
            ServiceImageSource::LocalBuild { build_args, .. } => {
                assert_eq!(
                    build_args.get("DEPOSIT_BACKEND_COMMIT").map(String::as_str),
                    Some("0462928a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e")
                );
                assert_eq!(
                    build_args.get("OVERRIDE_ARG").map(String::as_str),
                    Some("custom")
                );
            }
            other => panic!("expected LocalBuild, got {other:?}"),
        }
        match &plan.services["deposit-backend"].source {
            ServiceImageSource::LocalBuild { build_args, .. } => {
                assert_eq!(
                    build_args.get("DEPOSIT_BACKEND_COMMIT").map(String::as_str),
                    Some("0462928a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e")
                );
                assert_eq!(
                    build_args.get("OVERRIDE_ARG").map(String::as_str),
                    Some("v2.0.0")
                );
            }
            other => panic!("expected LocalBuild, got {other:?}"),
        }
    }
}
