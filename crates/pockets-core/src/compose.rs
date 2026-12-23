//! Safe Compose parser, security validator, and compiler into [`AppPlan`].
//!
//! Parses upstream `compose.yaml` / `docker-compose.yml` files stored inside a
//! Pocket's validated source snapshot without ever invoking `docker compose` or
//! `podman-compose`, without reading the host process environment (`std::env`),
//! and without reading any host file outside the snapshot directory.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_yaml_ng::{Mapping, Value};

use crate::app_plan::{
    topological_sort_services, AppPlan, CompatibilityPlan, EntrypointPlan, ExternalFolderPlan,
    ResourceLimits, ServiceHealthcheckPlan, ServiceImageSource, ServiceMount, ServicePlan,
    ServiceSecurityPlan, VolumePlan, DEFAULT_DATABASE_STOP_GRACE_SECS, DEFAULT_STOP_GRACE_SECS,
};
use crate::manifest::{
    self, BackupPolicy, ComposeSpec, DependencyCondition, HealthcheckSpec, Manifest, RestartPolicy,
    VolumeType, WorkloadKind,
};

const MAX_COMPOSE_BYTES: usize = 256 * 1024;
const MAX_YAML_ANCHORS: usize = 64;
const MAX_YAML_ALIASES: usize = 128;
const MAX_EXPANDED_NODES: usize = 8_192;
const MAX_YAML_DEPTH: usize = 32;
const MAX_INTERP_DEPTH: usize = 16;

/// Controls how `${VAR:?err}` variables declared in `manifest.runtimeVariables`
/// are handled during compilation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompileMode {
    /// Static validation during import / review: declared `runtimeVariables`
    /// may be absent (they will be collected before runtime).
    StaticValidation,
    /// Concrete execution: every required variable must be supplied in
    /// `runtime_values`.
    RuntimeExecution,
}

/// Compiles a Compose-backed `pockets.dev/v1alpha2` [`Manifest`] + its
/// validated `snapshot_root` directory into a unified [`AppPlan`].
pub fn compile_compose_app_plan(
    manifest: &Manifest,
    snapshot_root: &Path,
    runtime_values: &BTreeMap<String, String>,
    mode: CompileMode,
) -> Result<AppPlan, String> {
    compile_with_image_values(
        manifest,
        snapshot_root,
        runtime_values,
        mode,
        mode,
        &BTreeMap::new(),
    )
}

/// Keep build-time image selection separate from environment, commands,
/// build arguments and other Compose interpolation.
/// Callers must supply only declared plain settings from the installed environment.
pub fn compile_build_plan(
    manifest: &Manifest,
    snapshot_root: &Path,
    image_values: &BTreeMap<String, String>,
) -> Result<AppPlan, String> {
    if !manifest.is_compose() {
        return AppPlan::from_manifest(manifest);
    }
    compile_with_image_values(
        manifest,
        snapshot_root,
        &BTreeMap::new(),
        CompileMode::StaticValidation,
        CompileMode::RuntimeExecution,
        image_values,
    )
}

fn compile_with_image_values(
    manifest: &Manifest,
    snapshot_root: &Path,
    runtime_values: &BTreeMap<String, String>,
    mode: CompileMode,
    image_mode: CompileMode,
    image_values: &BTreeMap<String, String>,
) -> Result<AppPlan, String> {
    let v2 = manifest
        .v2
        .as_ref()
        .ok_or("Expected a pockets.dev/v1alpha2 manifest for Compose compilation.")?;
    let compose = v2
        .compose
        .as_ref()
        .ok_or("Manifest does not contain a `compose` section.")?;

    let mut merged = load_bounded_compose_yaml(snapshot_root, &compose.file)?;
    for override_file in &compose.override_files {
        let ov = load_bounded_compose_yaml(snapshot_root, override_file)?;
        deep_merge_yaml(&mut merged, ov)?;
    }

    // Controlled interpolation environment: NEVER reads host `std::env`.
    // Built strictly from declared runtime_values (and optional snapshot-local `.env.defaults`).
    let mut interp_vars: BTreeMap<String, String> = BTreeMap::new();
    let defaults_path = snapshot_root.join(".env.defaults");
    if defaults_path.is_file() {
        if let Ok(parsed) = parse_env_file_in_snapshot(snapshot_root, ".env.defaults") {
            interp_vars.extend(parsed);
        }
    }
    let mut image_vars = interp_vars.clone();
    for var in &manifest.runtime_variables {
        if var.kind == crate::runtime_settings::VariableKind::Plain {
            if let Some(value) = image_values
                .get(&var.name)
                .or_else(|| runtime_values.get(&var.name))
            {
                image_vars.insert(var.name.clone(), value.clone());
            }
        }
    }
    for (k, v) in runtime_values {
        interp_vars.insert(k.clone(), v.clone());
    }

    let declared_vars: BTreeSet<String> = manifest
        .runtime_variables
        .iter()
        .map(|v| v.name.clone())
        .collect();
    let secret_vars: BTreeSet<String> = manifest
        .runtime_variables
        .iter()
        .filter(|v| v.kind == crate::runtime_settings::VariableKind::Secret)
        .map(|v| v.name.clone())
        .collect();

    let Some(root_map) = merged.as_mapping() else {
        return Err("Compose file root must be a YAML mapping.".to_owned());
    };

    // Validate top-level keys (allow extension fields `x-*`).
    validate_top_level_keys(root_map)?;

    // Reject unsupported top-level `secrets:` (host file secrets cannot be safely mapped).
    if let Some(secrets_val) = map_get(root_map, "secrets") {
        if secrets_val.as_mapping().is_some_and(|m| !m.is_empty()) {
            return Err(
                "Compose top-level `secrets:` files are not supported by Pockets. \
                 Declare secrets in `pocket.yaml` `runtimeVariables` and pass them via `environment`."
                    .to_owned(),
            );
        }
    }

    // Parse top-level `volumes:`.
    let compose_volumes = parse_top_level_volumes(root_map)?;
    // Parse top-level `networks:`.
    let (declared_networks, internal_networks) = parse_top_level_networks(root_map)?;
    // Parse top-level `configs:` (snapshot-relative read-only files only).
    let compose_configs = parse_top_level_configs(root_map, snapshot_root)?;

    let Some(services_val) = map_get(root_map, "services") else {
        return Err("Compose file must define a `services` mapping.".to_owned());
    };
    let Some(services_map) = services_val.as_mapping() else {
        return Err("Compose `services` must be a YAML mapping.".to_owned());
    };
    if services_map.is_empty() {
        return Err("Compose `services` must contain at least one service.".to_owned());
    }

    let active_profiles: BTreeSet<&str> = compose.profiles.iter().map(String::as_str).collect();
    let mut warnings = Vec::new();
    if !v2.volumes.is_empty() {
        warnings.push("Compose ignores top-level pocket.yaml volumes. Move their storage and backup settings to compose.volumeBindings.".to_owned());
    }
    let mut services: BTreeMap<String, ServicePlan> = BTreeMap::new();
    let mut referenced_volumes: BTreeSet<String> = BTreeSet::new();

    for (raw_name, raw_svc) in services_map {
        let Some(svc_name) = raw_name.as_str() else {
            return Err("Compose service names must be strings.".to_owned());
        };
        manifest::validate_resource_name("compose service name", svc_name)?;
        let Some(svc_map) = raw_svc.as_mapping() else {
            return Err(format!("Compose service {svc_name:?} must be a mapping."));
        };

        // Profiles filtering: services with `profiles:` are included only if matched.
        if let Some(prof_val) = map_get(svc_map, "profiles") {
            let svc_profiles =
                parse_string_list(prof_val, &format!("services.{svc_name}.profiles"))?;
            if !svc_profiles.is_empty()
                && !svc_profiles
                    .iter()
                    .any(|p| active_profiles.contains(p.as_str()))
            {
                continue;
            }
        }

        let mut plan = compile_service(
            svc_name,
            svc_map,
            compose,
            snapshot_root,
            &interp_vars,
            &image_vars,
            &declared_vars,
            &secret_vars,
            &compose_volumes,
            &declared_networks,
            &compose_configs,
            mode,
            image_mode,
            &mut referenced_volumes,
            &mut warnings,
        )?;
        let source_build_args = manifest.source_build_args();
        if !source_build_args.is_empty() {
            if let ServiceImageSource::LocalBuild { build_args, .. } = &mut plan.source {
                for (k, v) in source_build_args {
                    build_args.entry(k).or_insert(v);
                }
            }
        }
        services.insert(svc_name.to_owned(), plan);
    }

    if services.is_empty() {
        return Err("No Compose services are active for the configured profiles.".to_owned());
    }
    if services.len() > manifest::MAX_SERVICES {
        return Err(format!(
            "Compose stack defines {} active services, exceeding Pockets' limit of {}.",
            services.len(),
            manifest::MAX_SERVICES
        ));
    }

    if !services.contains_key(&compose.entrypoint.service) {
        return Err(format!(
            "compose.entrypoint.service {:?} does not match any active service in {}.",
            compose.entrypoint.service, compose.file
        ));
    }

    // Attach externalFolderBindings from `pocket.yaml` onto target services.
    let mut external_folders: BTreeMap<String, ExternalFolderPlan> = BTreeMap::new();
    for (folder_name, binding) in &compose.external_folder_bindings {
        let Some(target_svc) = services.get_mut(&binding.service) else {
            return Err(format!(
                "compose.externalFolderBindings.{folder_name} targets unknown service {:?}.",
                binding.service
            ));
        };
        if target_svc.mounts.iter().any(|m| match m {
            ServiceMount::Volume { target, .. }
            | ServiceMount::ExternalFolder { target, .. }
            | ServiceMount::ReadOnlyConfig { target, .. } => target == &binding.mount_target,
        }) {
            return Err(format!(
                "compose.externalFolderBindings.{folder_name} mount target {:?} collides with an existing mount on service {:?}.",
                binding.mount_target, binding.service
            ));
        }
        target_svc.mounts.push(ServiceMount::ExternalFolder {
            folder_name: folder_name.clone(),
            target: binding.mount_target.clone(),
            access: binding.access,
        });
        external_folders.insert(
            folder_name.clone(),
            ExternalFolderPlan {
                name: folder_name.clone(),
                description: binding.description.clone(),
                access: binding.access,
                required: binding.required,
            },
        );
    }

    // Build unified VolumePlan map from referenced Compose volumes + `compose.volumeBindings`.
    let mut volumes: BTreeMap<String, VolumePlan> = BTreeMap::new();
    for vol_name in &referenced_volumes {
        if let Some(binding) = compose.volume_bindings.get(vol_name) {
            volumes.insert(
                vol_name.clone(),
                VolumePlan {
                    name: vol_name.clone(),
                    volume_type: binding.volume_type,
                    backup_policy: binding.backup_policy,
                    workload: binding.workload.unwrap_or(WorkloadKind::Generic),
                    description: binding.description.clone(),
                },
            );
        } else {
            volumes.insert(
                vol_name.clone(),
                VolumePlan {
                    name: vol_name.clone(),
                    volume_type: VolumeType::Managed,
                    backup_policy: BackupPolicy::Auto,
                    workload: WorkloadKind::Generic,
                    description: None,
                },
            );
        }
    }
    for bound_vol in compose.volume_bindings.keys() {
        if !referenced_volumes.contains(bound_vol) && !compose_volumes.contains(bound_vol) {
            return Err(format!(
                "compose.volumeBindings.{bound_vol} does not match any volume in {}.",
                compose.file
            ));
        }
    }

    // Adjust default stop grace period for services mounting database volumes,
    // and warn when database/cache services omit `cap_add` / `user:` under
    // Pockets' default `--cap-drop=ALL`.
    for svc in services.values_mut() {
        let mounts_db = svc.mounts.iter().any(|m| match m {
            ServiceMount::Volume { volume_name, .. } => volumes
                .get(volume_name)
                .is_some_and(|v| v.workload == WorkloadKind::Database),
            _ => false,
        });
        if mounts_db && svc.stop_grace_period_secs < DEFAULT_DATABASE_STOP_GRACE_SECS {
            svc.stop_grace_period_secs = DEFAULT_DATABASE_STOP_GRACE_SECS;
        }
        if svc.security.capabilities.is_empty()
            && svc.user.is_none()
            && (mounts_db || uses_privilege_dropping_db_or_cache_image(&svc.source))
        {
            warnings.push(format!(
                "Service {:?} runs a database/cache image without `cap_add` or `user:`. \
                 Pockets drops all Linux capabilities by default (--cap-drop=ALL), so official \
                 entrypoints that run `chown`/`gosu` usually need \
                 `cap_add: [CHOWN, DAC_OVERRIDE, FOWNER, SETGID, SETUID]`.",
                svc.name
            ));
        }
    }

    // Init-only services (`depends_on: { condition: service_completed_successfully }`)
    // default to `restart: no` when no explicit `restart:` policy was declared.
    let init_services: BTreeSet<String> = services
        .values()
        .flat_map(|svc| {
            svc.depends_on
                .iter()
                .filter(|(_, cond)| **cond == DependencyCondition::Completed)
                .map(|(dep, _)| dep.clone())
        })
        .collect();
    for init_name in &init_services {
        let explicit_restart = services_map
            .get(Value::String(init_name.clone()))
            .and_then(Value::as_mapping)
            .and_then(|m| map_get(m, "restart"))
            .is_some_and(|v| !v.is_null());
        if !explicit_restart {
            if let Some(svc) = services.get_mut(init_name) {
                svc.restart = RestartPolicy::No;
            }
        }
    }

    // Validate depends_on references and compute deterministic DAG startup order.
    let startup_order = topological_sort_services(&services)?;
    let is_multi_service = services.len() > 1;
    let custom_networks: BTreeSet<String> = declared_networks
        .into_iter()
        .filter(|name| name != "default")
        .collect();

    Ok(AppPlan {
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
            service: compose.entrypoint.service.clone(),
            port: compose.entrypoint.port,
            healthcheck: compose.entrypoint.healthcheck.clone(),
        },
        services,
        startup_order,
        volumes,
        external_folders,
        custom_networks,
        internal_networks,
        warnings,
    })
}

fn uses_privilege_dropping_db_or_cache_image(source: &ServiceImageSource) -> bool {
    let ServiceImageSource::Prebuilt { image } = source else {
        return false;
    };
    let without_digest = image.split('@').next().unwrap_or(image);
    let last_seg = without_digest.rsplit('/').next().unwrap_or(without_digest);
    let repo_name = last_seg
        .split(':')
        .next()
        .unwrap_or(last_seg)
        .to_ascii_lowercase();
    matches!(
        repo_name.as_str(),
        "postgres"
            | "postgis"
            | "timescaledb"
            | "timescaledb-ha"
            | "mariadb"
            | "mysql"
            | "percona"
            | "percona-server"
            | "mongo"
            | "mongodb"
            | "redis"
            | "valkey"
            | "rabbitmq"
    )
}

pub(crate) fn image_sources(plan: &AppPlan) -> BTreeMap<String, String> {
    plan.services
        .iter()
        .filter_map(|(name, service)| match &service.source {
            ServiceImageSource::Prebuilt { image } => Some((name.clone(), image.clone())),
            _ => None,
        })
        .collect()
}

pub fn compile_app_plan(
    manifest: &Manifest,
    snapshot_root: &Path,
    runtime_values: &BTreeMap<String, String>,
    mode: CompileMode,
) -> Result<AppPlan, String> {
    if manifest.is_compose() {
        compile_compose_app_plan(manifest, snapshot_root, runtime_values, mode)
    } else {
        AppPlan::from_manifest(manifest)
    }
}

// ---------------------------------------------------------------------------
// Bounded YAML loading & merge
// ---------------------------------------------------------------------------

/// Marker comment placed at the top of a stub `compose.yaml` generated by
/// Pockets' "Set up wrapper with AI" flow until adapted by the user's agent.
pub const PLACEHOLDER_COMPOSE_MARKER: &str = "# POCKETS-WRAPPER-PLACEHOLDER";

const EXCLUDED_SNAPSHOT_DIRS: &[&str] = &[
    "data",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    "dist",
    "target",
    ".git",
];

/// Resolves `rel_path` strictly inside `snapshot_root`, rejecting symlinks on
/// `snapshot_root`, every intermediate directory component, and the leaf file,
/// rejecting excluded/hidden intermediate directories, and confirming canonical
/// containment within `snapshot_root`.
pub(crate) fn resolve_contained_snapshot_file(
    snapshot_root: &Path,
    rel_path: &str,
    label: &str,
) -> Result<(PathBuf, u64), String> {
    manifest::validate_relative_snapshot_path(label, rel_path)?;
    let root_meta = std::fs::symlink_metadata(snapshot_root)
        .map_err(|e| format!("{label} root could not be inspected: {e}"))?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err(format!(
            "{label} root must be a regular directory inside the Pocket folder."
        ));
    }
    let canonical_root = std::fs::canonicalize(snapshot_root)
        .map_err(|e| format!("{label} root could not be resolved: {e}"))?;

    let clean = rel_path.strip_prefix("./").unwrap_or(rel_path);
    if clean.is_empty() || clean == "." {
        return Err(format!(
            "{label} {rel_path:?} must refer to a regular file inside the Pocket folder."
        ));
    }
    let segments: Vec<&str> = clean.split('/').collect();
    let mut cur = snapshot_root.to_path_buf();
    for (idx, seg) in segments.iter().enumerate() {
        let is_last = idx + 1 == segments.len();
        if !is_last && (seg.starts_with('.') || EXCLUDED_SNAPSHOT_DIRS.contains(seg)) {
            return Err(format!(
                "{label} {rel_path:?} cannot traverse hidden or excluded directory {seg:?}."
            ));
        }
        cur.push(seg);
        let meta = std::fs::symlink_metadata(&cur)
            .map_err(|e| format!("{label} {rel_path:?} could not be read: {e}"))?;
        if meta.file_type().is_symlink() {
            return Err(format!(
                "{label} {rel_path:?} must not traverse or point to a symbolic link."
            ));
        }
        if is_last {
            if !meta.is_file() {
                return Err(format!(
                    "{label} {rel_path:?} must be a regular file inside the Pocket folder."
                ));
            }
            let canonical_leaf = std::fs::canonicalize(&cur)
                .map_err(|e| format!("{label} {rel_path:?} could not be resolved: {e}"))?;
            if !canonical_leaf.starts_with(&canonical_root) {
                return Err(format!("{label} {rel_path:?} escapes the Pocket folder."));
            }
            return Ok((cur, meta.len()));
        } else if !meta.is_dir() {
            return Err(format!(
                "{label} {rel_path:?} has a non-directory path component {seg:?}."
            ));
        }
    }
    Err(format!(
        "{label} {rel_path:?} must be a regular file inside the Pocket folder."
    ))
}

/// Reads a contained snapshot file up to `max_bytes` as UTF-8, checking
/// intermediate symlinks and canonical containment before reading.
pub(crate) fn read_contained_snapshot_utf8(
    snapshot_root: &Path,
    rel_path: &str,
    label: &str,
    max_bytes: usize,
) -> Result<String, String> {
    use std::io::Read;

    let (full, len) = resolve_contained_snapshot_file(snapshot_root, rel_path, label)?;
    if len as usize > max_bytes {
        return Err(format!(
            "{label} {rel_path:?} exceeds Pockets' {} KiB limit.",
            max_bytes / 1024
        ));
    }
    let file = std::fs::File::open(&full)
        .map_err(|e| format!("{label} {rel_path:?} could not be opened: {e}"))?;
    let mut buf = Vec::with_capacity((len as usize).min(max_bytes));
    file.take((max_bytes + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| format!("{label} {rel_path:?} could not be read: {e}"))?;
    if buf.len() > max_bytes {
        return Err(format!(
            "{label} {rel_path:?} exceeds Pockets' {} KiB limit.",
            max_bytes / 1024
        ));
    }
    String::from_utf8(buf)
        .map_err(|e| format!("{label} {rel_path:?} could not be read as UTF-8: {e}"))
}

pub(crate) fn load_bounded_compose_yaml(
    snapshot_root: &Path,
    rel_path: &str,
) -> Result<Value, String> {
    let raw =
        read_contained_snapshot_utf8(snapshot_root, rel_path, "Compose file", MAX_COMPOSE_BYTES)?;
    if raw.contains(PLACEHOLDER_COMPOSE_MARKER) {
        return Err(format!(
            "Compose file {rel_path:?} is still the unadapted Pockets wrapper placeholder. Adapt it in your coding tool (see POCKETS.md) and remove the {PLACEHOLDER_COMPOSE_MARKER} header before building."
        ));
    }
    parse_bounded_yaml_str(&raw, rel_path)
}

pub(crate) fn parse_bounded_yaml_str(raw: &str, label: &str) -> Result<Value, String> {
    if raw.len() > MAX_COMPOSE_BYTES {
        return Err(format!("Compose YAML {label:?} exceeds 256 KiB limit."));
    }
    check_anchor_alias_budget(raw, label)?;
    let mut value: Value = serde_yaml_ng::from_str(raw)
        .map_err(|e| format!("Invalid Compose YAML in {label:?}: {e}"))?;
    value
        .apply_merge()
        .map_err(|e| format!("Invalid YAML anchor merge in {label:?}: {e}"))?;
    let mut node_count = 0usize;
    verify_yaml_bounds(&value, 0, &mut node_count, label)?;
    Ok(value)
}

fn is_sensitive_env_key(key: &str) -> bool {
    let upper = key.trim().to_ascii_uppercase().replace('-', "_");
    [
        "PASSWORD",
        "PASSWD",
        "SECRET",
        "SECRET_KEY",
        "TOKEN",
        "API_KEY",
        "APIKEY",
        "PRIVATE_KEY",
        "ACCESS_KEY",
    ]
    .iter()
    .any(|suffix| upper == *suffix || upper.ends_with(&format!("_{suffix}")))
}

fn is_safe_secret_ref(value: &str) -> bool {
    let value = value.trim();
    if value.is_empty() {
        return true;
    }
    // Bare (`$VAR`, `${VAR}`), required (`${VAR:?msg}`, `${VAR?msg}`), and
    // empty-default (`${VAR:-}`, `${VAR-}`) references are safe. Non-empty
    // defaults may contain hardcoded credentials.
    if let Some(reference) = value.strip_prefix('$') {
        let name = if let Some(inner) = reference
            .strip_prefix('{')
            .and_then(|s| s.strip_suffix('}'))
        {
            if inner.contains('}') {
                return false;
            }
            if let Some((lhs, _)) = inner.split_once('?') {
                lhs.strip_suffix(':').unwrap_or(lhs)
            } else if let Some(lhs) = inner.strip_suffix(":-").or_else(|| inner.strip_suffix('-')) {
                lhs
            } else {
                inner
            }
        } else {
            reference
        };
        return is_valid_env_var_name(name);
    }
    false
}

fn is_inline_secret_entry(key: &str, value: &str) -> bool {
    is_sensitive_env_key(key) && !is_safe_secret_ref(value)
}

fn is_valid_env_var_name(name: &str) -> bool {
    !name.is_empty()
        && !name.as_bytes()[0].is_ascii_digit()
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Builds a safe `${VAR}` placeholder reference for a flagged inline secret.
/// When the original value is a `${VAR:-default}` or `${VAR-default}` expression,
/// preserves the referenced variable name so services sharing one variable stay linked.
fn replacement_secret_ref(key: &str, value: &str) -> String {
    let trimmed = value.trim();
    if let Some(inner) = trimmed.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
        // Ensure this is a single `${...}` expression rather than `${A:-x}${B:-y}`.
        let mut depth = 1usize;
        let mut closed_early = false;
        let bytes = inner.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                depth += 1;
                i += 2;
                continue;
            }
            if bytes[i] == b'}' {
                depth -= 1;
                if depth == 0 {
                    closed_early = true;
                    break;
                }
            }
            i += 1;
        }
        if !closed_early {
            if let Some((var_part, _)) = inner.split_once('-') {
                let name = var_part.trim_end_matches(':');
                if is_valid_env_var_name(name) {
                    return format!("${{{name}}}");
                }
            }
        }
    }
    let normalized: String = key
        .trim()
        .to_ascii_uppercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let name = if is_valid_env_var_name(&normalized) {
        normalized
    } else {
        format!("SECRET_{normalized}")
    };
    format!("${{{name}}}")
}

/// Returns sorted environment variable keys that appear to contain inline secrets
/// or secret default values. Never returns secret values.
pub(crate) fn find_inline_secret_keys(document: &Value) -> Vec<String> {
    let Some(services) = document.get("services").and_then(Value::as_mapping) else {
        return Vec::new();
    };
    let mut keys = BTreeSet::new();
    let mut inspect = |key: &str, value: &str| {
        let key = key.trim();
        if is_inline_secret_entry(key, value) {
            keys.insert(key.to_owned());
        }
    };
    for service in services.values() {
        match service.get("environment") {
            Some(Value::Mapping(env)) => {
                for (key, value) in env {
                    if let Some(key) = key.as_str() {
                        if !value.is_null() {
                            inspect(key, value.as_str().unwrap_or("<literal>"));
                        }
                    }
                }
            }
            Some(Value::Sequence(env)) => {
                for item in env {
                    if let Some((key, value)) = item.as_str().and_then(|s| s.split_once('=')) {
                        inspect(key, value);
                    }
                }
            }
            _ => {}
        }
    }
    keys.into_iter().collect()
}

/// Check before importing source. Report environment keys only, never values.
pub(crate) fn check_inline_secrets(document: &Value) -> Result<(), String> {
    let keys = find_inline_secret_keys(document);
    if keys.is_empty() {
        return Ok(());
    }
    Err(format!(
        "Possible inline secrets in {}. Replace each value with a variable reference such as ${{DB_PASSWORD}} before importing. Declare the variables as secrets in pocket.yaml and set them in Runtime variables.",
        keys.join(", ")
    ))
}

fn split_single_line_yaml_scalar(raw: &str) -> Option<(String, &str)> {
    let trimmed = raw.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let first = trimmed.as_bytes()[0];
    if first == b'"' {
        let bytes = trimmed.as_bytes();
        let mut i = 1;
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == b'"' {
                let quoted = &trimmed[..=i];
                let rest = &trimmed[i + 1..];
                if !rest.trim().is_empty() && !rest.trim_start().starts_with('#') {
                    return None;
                }
                let val: String = serde_yaml_ng::from_str(quoted).ok()?;
                return Some((val, rest));
            }
            i += 1;
        }
        return None;
    }
    if first == b'\'' {
        let bytes = trimmed.as_bytes();
        let mut i = 1;
        while i < bytes.len() {
            if bytes[i] == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                let quoted = &trimmed[..=i];
                let rest = &trimmed[i + 1..];
                if !rest.trim().is_empty() && !rest.trim_start().starts_with('#') {
                    return None;
                }
                let val: String = serde_yaml_ng::from_str(quoted).ok()?;
                return Some((val, rest));
            }
            i += 1;
        }
        return None;
    }
    if matches!(
        first,
        b'|' | b'>' | b'{' | b'[' | b'&' | b'*' | b'!' | b'%' | b'@' | b'`'
    ) {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut comment_start = None;
    for i in 1..bytes.len() {
        if bytes[i] == b'#' && bytes[i - 1].is_ascii_whitespace() {
            let mut ws = i;
            while ws > 0 && bytes[ws - 1].is_ascii_whitespace() {
                ws -= 1;
            }
            comment_start = Some(ws);
            break;
        }
    }
    let (val_part, rest) = match comment_start {
        Some(idx) => (&trimmed[..idx], &trimmed[idx..]),
        None => (trimmed.trim_end(), ""),
    };
    Some((val_part.trim_end().to_owned(), rest))
}

fn try_sanitize_inline_secrets_preserving_lines(
    raw: &str,
    flagged_keys: &BTreeSet<String>,
) -> Option<String> {
    let mut out = String::with_capacity(raw.len());
    let mut changed = false;

    for raw_line in raw.split_inclusive('\n') {
        let (line_body, line_ending) = if let Some(body) = raw_line.strip_suffix("\r\n") {
            (body, "\r\n")
        } else if let Some(body) = raw_line.strip_suffix('\n') {
            (body, "\n")
        } else {
            (raw_line, "")
        };

        let indent_len = line_body.len() - line_body.trim_start_matches([' ', '\t']).len();
        let indent = &line_body[..indent_len];
        let content = &line_body[indent_len..];

        let mut replaced_line: Option<String> = None;

        if !content.is_empty() && !content.starts_with('#') {
            if let Some(after_dash) = content.strip_prefix('-') {
                let ws_len = after_dash.len() - after_dash.trim_start_matches([' ', '\t']).len();
                if ws_len > 0 {
                    let dash_prefix = &content[..1 + ws_len];
                    let item_raw = &after_dash[ws_len..];
                    if let Some((scalar, trailing)) = split_single_line_yaml_scalar(item_raw) {
                        if let Some((key, val)) = scalar.split_once('=') {
                            let key_trimmed = key.trim();
                            if flagged_keys.contains(key_trimmed)
                                && is_inline_secret_entry(key_trimmed, val)
                            {
                                let replacement = replacement_secret_ref(key_trimmed, val);
                                replaced_line = Some(format!(
                                    "{indent}{dash_prefix}{key_trimmed}={replacement}{trailing}{line_ending}"
                                ));
                            }
                        }
                    }
                }
            } else if let Some((key_raw, after_colon)) = content.split_once(':') {
                if after_colon.starts_with(' ') || after_colon.starts_with('\t') {
                    let key_trimmed = key_raw.trim();
                    if flagged_keys.contains(key_trimmed) {
                        if let Some((val, trailing)) = split_single_line_yaml_scalar(after_colon) {
                            if is_inline_secret_entry(key_trimmed, &val) {
                                let replacement = replacement_secret_ref(key_trimmed, &val);
                                replaced_line = Some(format!(
                                    "{indent}{key_raw}: {replacement}{trailing}{line_ending}"
                                ));
                            }
                        }
                    }
                }
            }
        }

        if let Some(new_line) = replaced_line {
            out.push_str(&new_line);
            changed = true;
        } else {
            out.push_str(raw_line);
        }
    }

    changed.then_some(out)
}

fn sanitize_env_value(env_val: &mut Value) {
    match env_val {
        Value::Mapping(env) => {
            for (k, v) in env.iter_mut() {
                if let Some(key) = k.as_str() {
                    if !v.is_null() {
                        let raw_val = v.as_str().unwrap_or("<literal>");
                        if is_inline_secret_entry(key, raw_val) {
                            *v = Value::String(replacement_secret_ref(key, raw_val));
                        }
                    }
                }
            }
        }
        Value::Sequence(env) => {
            for item in env.iter_mut() {
                if let Some(s) = item.as_str() {
                    if let Some((key, val)) = s.split_once('=') {
                        let key_trimmed = key.trim();
                        if is_inline_secret_entry(key_trimmed, val) {
                            let replacement = replacement_secret_ref(key_trimmed, val);
                            *item = Value::String(format!("{key_trimmed}={replacement}"));
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

fn sanitize_extension_value(val: &mut Value, flagged_keys: &BTreeSet<String>) {
    match val {
        Value::Mapping(map) => {
            for (k, v) in map.iter_mut() {
                if let Some(key) = k.as_str() {
                    if key == "environment" {
                        sanitize_env_value(v);
                        continue;
                    }
                    if flagged_keys.contains(key.trim()) && !v.is_null() {
                        let raw_val = v.as_str().unwrap_or("<literal>");
                        if is_inline_secret_entry(key, raw_val) {
                            *v = Value::String(replacement_secret_ref(key, raw_val));
                            continue;
                        }
                    }
                }
                sanitize_extension_value(v, flagged_keys);
            }
        }
        Value::Sequence(seq) => {
            for item in seq.iter_mut() {
                if let Some(s) = item.as_str() {
                    if let Some((key, raw_val)) = s.split_once('=') {
                        let key_trimmed = key.trim();
                        if flagged_keys.contains(key_trimmed)
                            && is_inline_secret_entry(key_trimmed, raw_val)
                        {
                            let replacement = replacement_secret_ref(key_trimmed, raw_val);
                            *item = Value::String(format!("{key_trimmed}={replacement}"));
                            continue;
                        }
                    }
                }
                sanitize_extension_value(item, flagged_keys);
            }
        }
        _ => {}
    }
}

/// Replaces inline secret literals and `${VAR:-default}` fallbacks in an upstream
/// Compose YAML string with safe `${VAR}` variable references.
///
/// Returns `(sanitized_yaml, sanitized_keys)`. When no inline secrets are present,
/// returns the original YAML verbatim with an empty key list.
pub(crate) fn sanitize_inline_secrets_yaml(
    raw: &str,
    label: &str,
) -> Result<(String, Vec<String>), String> {
    let mut doc = parse_bounded_yaml_str(raw, label)?;
    let keys = find_inline_secret_keys(&doc);
    if keys.is_empty() {
        return Ok((raw.to_owned(), Vec::new()));
    }

    let flagged: BTreeSet<String> = keys.iter().cloned().collect();
    if let Some(candidate) = try_sanitize_inline_secrets_preserving_lines(raw, &flagged) {
        if let Ok(reparsed) = parse_bounded_yaml_str(&candidate, label) {
            if find_inline_secret_keys(&reparsed).is_empty() {
                return Ok((candidate, keys));
            }
        }
    }

    if let Some(root) = doc.as_mapping_mut() {
        if let Some(services) = root
            .get_mut(Value::String("services".into()))
            .and_then(Value::as_mapping_mut)
        {
            for service in services.values_mut() {
                if let Some(env_val) = service
                    .as_mapping_mut()
                    .and_then(|smap| smap.get_mut(Value::String("environment".into())))
                {
                    sanitize_env_value(env_val);
                }
            }
        }
        for (k, v) in root.iter_mut() {
            if k.as_str().is_some_and(|name| name.starts_with("x-")) {
                sanitize_extension_value(v, &flagged);
            }
        }
    }

    let serialized = serde_yaml_ng::to_string(&doc)
        .map_err(|e| format!("Could not serialize sanitized Compose YAML {label:?}: {e}"))?;
    check_inline_secrets(&parse_bounded_yaml_str(&serialized, label)?)?;
    Ok((serialized, keys))
}

/// Scans raw YAML text before parsing to catch anchor-expansion bombs early.
fn check_anchor_alias_budget(raw: &str, label: &str) -> Result<(), String> {
    let mut anchors = 0usize;
    let mut aliases = 0usize;
    for line in raw.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') {
            continue;
        }
        let mut in_single = false;
        let mut in_double = false;
        let bytes = trimmed.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if b == b'\'' && !in_double {
                in_single = !in_single;
            } else if b == b'"' && !in_single {
                in_double = !in_double;
            } else if !in_single && !in_double {
                if b == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
                    break;
                }
                let boundary =
                    i == 0 || matches!(bytes[i - 1], b' ' | b'\t' | b':' | b'[' | b',' | b'-');
                let has_ident = i + 1 < bytes.len()
                    && (bytes[i + 1].is_ascii_alphanumeric()
                        || matches!(bytes[i + 1], b'_' | b'-'));
                if boundary && has_ident {
                    if b == b'&' {
                        anchors += 1;
                    } else if b == b'*' {
                        aliases += 1;
                    }
                }
            }
            i += 1;
        }
    }
    if anchors > MAX_YAML_ANCHORS || aliases > MAX_YAML_ALIASES {
        return Err(format!(
            "Compose YAML {label:?} exceeds safe YAML anchor/alias limits (anchors={anchors}, aliases={aliases})."
        ));
    }
    Ok(())
}

fn verify_yaml_bounds(
    value: &Value,
    depth: usize,
    node_count: &mut usize,
    label: &str,
) -> Result<(), String> {
    if depth > MAX_YAML_DEPTH {
        return Err(format!(
            "Compose YAML {label:?} exceeds maximum nesting depth ({MAX_YAML_DEPTH})."
        ));
    }
    *node_count += 1;
    if *node_count > MAX_EXPANDED_NODES {
        return Err(format!(
            "Compose YAML {label:?} exceeds safe expanded node budget ({MAX_EXPANDED_NODES}); check for recursive or overly large YAML anchors."
        ));
    }
    match value {
        Value::Sequence(seq) => {
            for item in seq {
                verify_yaml_bounds(item, depth + 1, node_count, label)?;
            }
        }
        Value::Mapping(map) => {
            for (k, v) in map {
                verify_yaml_bounds(k, depth + 1, node_count, label)?;
                verify_yaml_bounds(v, depth + 1, node_count, label)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn deep_merge_yaml(base: &mut Value, overlay: Value) -> Result<(), String> {
    match (base, overlay) {
        (Value::Mapping(base_map), Value::Mapping(overlay_map)) => {
            for (k, v) in overlay_map {
                if let Some(existing) = base_map.get_mut(&k) {
                    deep_merge_yaml(existing, v)?;
                } else {
                    base_map.insert(k, v);
                }
            }
        }
        (slot, other) => {
            *slot = other;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Top-level Compose sections
// ---------------------------------------------------------------------------

fn map_get<'a>(map: &'a Mapping, key: &str) -> Option<&'a Value> {
    map.get(Value::String(key.to_owned()))
}

fn validate_top_level_keys(root: &Mapping) -> Result<(), String> {
    const ALLOWED: &[&str] = &[
        "version", "name", "services", "volumes", "networks", "configs", "secrets",
    ];
    for k in root.keys() {
        let Some(name) = k.as_str() else {
            return Err("Compose top-level keys must be strings.".to_owned());
        };
        if name.starts_with("x-") || ALLOWED.contains(&name) {
            continue;
        }
        return Err(format!(
            "Unsupported top-level Compose key {name:?} is not supported by Pockets."
        ));
    }
    Ok(())
}

fn parse_top_level_volumes(root: &Mapping) -> Result<BTreeSet<String>, String> {
    let mut volumes = BTreeSet::new();
    let Some(val) = map_get(root, "volumes") else {
        return Ok(volumes);
    };
    if val.is_null() {
        return Ok(volumes);
    }
    let Some(map) = val.as_mapping() else {
        return Err("Compose `volumes` must be a YAML mapping.".to_owned());
    };
    for (k, v) in map {
        let Some(name) = k.as_str() else {
            return Err("Compose volume names must be strings.".to_owned());
        };
        manifest::validate_resource_name("compose volume name", name)?;
        if let Some(vmap) = v.as_mapping() {
            if map_get(vmap, "external").is_some_and(is_truthy) {
                return Err(format!(
                    "Compose volume {name:?} uses `external: true`, which is not supported by Pockets."
                ));
            }
            if let Some(opts) = map_get(vmap, "driver_opts").and_then(Value::as_mapping) {
                if !opts.is_empty() {
                    return Err(format!(
                        "Compose volume {name:?} uses custom `driver_opts`, which is not supported by Pockets."
                    ));
                }
            }
        }
        volumes.insert(name.to_owned());
    }
    Ok(volumes)
}

fn parse_top_level_networks(
    root: &Mapping,
) -> Result<(BTreeSet<String>, BTreeSet<String>), String> {
    let mut all = BTreeSet::new();
    let mut internal = BTreeSet::new();
    all.insert("default".to_owned());
    let Some(val) = map_get(root, "networks") else {
        return Ok((all, internal));
    };
    if val.is_null() {
        return Ok((all, internal));
    }
    let Some(map) = val.as_mapping() else {
        return Err("Compose `networks` must be a YAML mapping.".to_owned());
    };
    for (k, v) in map {
        let Some(name) = k.as_str() else {
            return Err("Compose network names must be strings.".to_owned());
        };
        manifest::validate_resource_name("compose network name", name)?;
        if let Some(nmap) = v.as_mapping() {
            if map_get(nmap, "external").is_some_and(is_truthy) {
                return Err(format!(
                    "Compose network {name:?} uses `external: true`, which is not supported by Pockets."
                ));
            }
            if map_get(nmap, "internal").is_some_and(is_truthy) {
                internal.insert(name.to_owned());
            }
        }
        all.insert(name.to_owned());
    }
    Ok((all, internal))
}

fn parse_top_level_configs(
    root: &Mapping,
    snapshot_root: &Path,
) -> Result<BTreeMap<String, String>, String> {
    let mut configs = BTreeMap::new();
    let Some(val) = map_get(root, "configs") else {
        return Ok(configs);
    };
    if val.is_null() {
        return Ok(configs);
    }
    let Some(map) = val.as_mapping() else {
        return Err("Compose `configs` must be a YAML mapping.".to_owned());
    };
    for (k, v) in map {
        let Some(name) = k.as_str() else {
            return Err("Compose config names must be strings.".to_owned());
        };
        manifest::validate_resource_name("compose config name", name)?;
        let Some(cmap) = v.as_mapping() else {
            return Err(format!(
                "Compose config {name:?} must be a mapping with `file:`."
            ));
        };
        if map_get(cmap, "external").is_some_and(is_truthy) {
            return Err(format!(
                "Compose config {name:?} uses `external: true`, which is not supported by Pockets."
            ));
        }
        let Some(file) = map_get(cmap, "file").and_then(Value::as_str) else {
            return Err(format!(
                "Compose config {name:?} must specify a snapshot-relative `file:` path."
            ));
        };
        let field = format!("configs.{name}.file");
        resolve_contained_snapshot_file(snapshot_root, file, &field)?;
        let clean = file.strip_prefix("./").unwrap_or(file);
        configs.insert(name.to_owned(), clean.to_owned());
    }
    Ok(configs)
}

// ---------------------------------------------------------------------------
// Per-service compilation & security gate
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn compile_service(
    svc_name: &str,
    svc_map: &Mapping,
    compose: &ComposeSpec,
    snapshot_root: &Path,
    interp_vars: &BTreeMap<String, String>,
    image_vars: &BTreeMap<String, String>,
    declared_vars: &BTreeSet<String>,
    secret_vars: &BTreeSet<String>,
    compose_volumes: &BTreeSet<String>,
    declared_networks: &BTreeSet<String>,
    compose_configs: &BTreeMap<String, String>,
    mode: CompileMode,
    image_mode: CompileMode,
    referenced_volumes: &mut BTreeSet<String>,
    warnings: &mut Vec<String>,
) -> Result<ServicePlan, String> {
    enforce_service_security_denylist(svc_name, svc_map)?;

    // Reject unknown/unsupported service keys rather than silently ignoring them.
    const SUPPORTED_SERVICE_KEYS: &[&str] = &[
        "image",
        "build",
        "container_name",
        "hostname",
        "command",
        "entrypoint",
        "working_dir",
        "user",
        "environment",
        "env_file",
        "depends_on",
        "volumes",
        "configs",
        "ports",
        "expose",
        "healthcheck",
        "restart",
        "stop_grace_period",
        "shm_size",
        "mem_limit",
        "cpus",
        "pids_limit",
        "deploy",
        "cap_add",
        "cap_drop",
        "read_only",
        "labels",
        "logging",
        "networks",
        "profiles",
        "stdin_open",
        "tty",
        "init",
    ];
    for key in svc_map.keys() {
        let Some(k) = key.as_str() else {
            return Err(format!(
                "Compose service {svc_name:?} keys must be strings."
            ));
        };
        if k.starts_with("x-") || SUPPORTED_SERVICE_KEYS.contains(&k) {
            continue;
        }
        return Err(format!(
            "Compose service {svc_name:?} uses unsupported key {k:?}. \
             Remove or adapt it before running in Pockets."
        ));
    }

    if map_get(svc_map, "ports").is_some() {
        warnings.push(format!(
            "Service {svc_name:?} declared Compose `ports:`; Pockets ignores host port bindings \
             and exposes only entrypoint {:?} on 127.0.0.1.",
            compose.entrypoint.service
        ));
    }

    // Validate a declared image even when a local build takes precedence.
    let image = if let Some(img_val) = map_get(svc_map, "image") {
        let field = format!("services.{svc_name}.image");
        let raw_img = scalar_to_string(img_val, &field)?;
        let vars = extract_referenced_vars(&raw_img);
        if vars.iter().any(|name| secret_vars.contains(name)) {
            return Err(format!(
                "{field} cannot reference secret runtime variables."
            ));
        }
        let resolved = interpolate_string(&raw_img, image_vars, declared_vars, image_mode, &field)?;
        // An unset declared tag can leave a trailing colon during review.
        // Check the repository now and require a concrete tag before pulling.
        if image_mode == CompileMode::StaticValidation
            && resolved.ends_with(':')
            && raw_img.contains(":$")
            && vars
                .iter()
                .any(|name| declared_vars.contains(name) && !image_vars.contains_key(name))
        {
            manifest::validate_image(&field, &format!("{resolved}tag"))?;
        } else {
            manifest::validate_image(&field, &resolved)?;
        }
        Some(resolved)
    } else {
        None
    };
    let source = if let Some(build_val) = map_get(svc_map, "build") {
        parse_build_source(svc_name, build_val, interp_vars, declared_vars, mode)?
    } else if let Some(image) = image {
        ServiceImageSource::Prebuilt { image }
    } else {
        return Err(format!(
            "Compose service {svc_name:?} must specify either `image` or `build`."
        ));
    };

    // 2. Command, entrypoint, working_dir, user.
    let command = match map_get(svc_map, "command") {
        Some(v) if !v.is_null() => Some(parse_cmd_array(
            v,
            &format!("services.{svc_name}.command"),
            interp_vars,
            declared_vars,
            mode,
        )?),
        _ => None,
    };
    let entrypoint = match map_get(svc_map, "entrypoint") {
        Some(v) if !v.is_null() => Some(parse_cmd_array(
            v,
            &format!("services.{svc_name}.entrypoint"),
            interp_vars,
            declared_vars,
            mode,
        )?),
        _ => None,
    };
    let working_dir = match map_get(svc_map, "working_dir") {
        Some(v) if !v.is_null() => {
            let wd = scalar_to_string(v, &format!("services.{svc_name}.working_dir"))?;
            manifest::validate_storage_path(&format!("services.{svc_name}.working_dir"), &wd)?;
            Some(wd)
        }
        _ => None,
    };
    let user = match map_get(svc_map, "user") {
        Some(v) if !v.is_null() => {
            let raw_u = scalar_to_string(v, &format!("services.{svc_name}.user"))?;
            let u = interpolate_string(
                &raw_u,
                interp_vars,
                declared_vars,
                mode,
                &format!("services.{svc_name}.user"),
            )?;
            manifest::validate_user_spec(&format!("services.{svc_name}.user"), &u)?;
            Some(u)
        }
        _ => None,
    };

    // 3. `env_file` (snapshot-relative only) + `environment` (map or KEY=VAL list).
    let mut environment: BTreeMap<String, String> = BTreeMap::new();
    let mut secret_env_keys: BTreeSet<String> = BTreeSet::new();
    if let Some(env_file_val) = map_get(svc_map, "env_file") {
        let env_paths = parse_env_file_paths(env_file_val, svc_name)?;
        for rel in env_paths {
            let loaded = parse_env_file_in_snapshot(snapshot_root, &rel)?;
            for (k, v) in loaded {
                environment.insert(k, v);
            }
        }
    }
    if let Some(env_val) = map_get(svc_map, "environment") {
        parse_service_environment(
            svc_name,
            env_val,
            interp_vars,
            declared_vars,
            secret_vars,
            mode,
            &mut environment,
            &mut secret_env_keys,
        )?;
    }

    // 4. `depends_on` (short list or long map).
    let depends_on = match map_get(svc_map, "depends_on") {
        Some(v) if !v.is_null() => parse_depends_on(svc_name, v)?,
        _ => BTreeMap::new(),
    };

    // 5. `volumes` (named volumes only — raw host binds strictly rejected!) + `configs`.
    let mut mounts = Vec::new();
    let mut targets = BTreeSet::new();
    if let Some(vols_val) = map_get(svc_map, "volumes") {
        parse_service_volumes(
            svc_name,
            vols_val,
            compose_volumes,
            interp_vars,
            declared_vars,
            mode,
            &mut mounts,
            &mut targets,
            referenced_volumes,
        )?;
    }
    if let Some(cfg_val) = map_get(svc_map, "configs") {
        parse_service_configs(
            svc_name,
            cfg_val,
            compose_configs,
            &mut mounts,
            &mut targets,
        )?;
    }

    // 6. `healthcheck`.
    let healthcheck = match map_get(svc_map, "healthcheck") {
        Some(v) if !v.is_null() => {
            parse_healthcheck(svc_name, v, interp_vars, declared_vars, mode)?
        }
        _ => None,
    };

    // 7. Resources (`mem_limit`, `cpus`, `pids_limit`, `shm_size`, `deploy.resources.limits`).
    let resources = parse_service_resources(svc_name, svc_map)?;

    // 8. Security (`cap_add` allowlisted only, `read_only`).
    let mut security = ServiceSecurityPlan::default();
    if let Some(cap_val) = map_get(svc_map, "cap_add") {
        let caps = parse_string_list(cap_val, &format!("services.{svc_name}.cap_add"))?;
        for cap in caps {
            let norm = manifest::normalize_allowed_capability(
                &format!("services.{svc_name}.cap_add"),
                &cap,
            )?;
            if !security.capabilities.contains(&norm) {
                security.capabilities.push(norm);
            }
        }
    }
    if map_get(svc_map, "read_only").is_some_and(is_truthy) {
        security.read_only_rootfs = true;
    }

    // 9. `stop_grace_period` & `restart`.
    let stop_grace_period_secs = match map_get(svc_map, "stop_grace_period") {
        Some(v) if !v.is_null() => {
            let raw = scalar_to_string(v, &format!("services.{svc_name}.stop_grace_period"))?;
            let secs = manifest::parse_duration_secs(
                &format!("services.{svc_name}.stop_grace_period"),
                &raw,
            )?;
            if secs > 60 {
                return Err(format!(
                    "services.{svc_name}.stop_grace_period must be at most 60s (got {raw:?})."
                ));
            }
            secs
        }
        _ => DEFAULT_STOP_GRACE_SECS,
    };
    let restart = match map_get(svc_map, "restart") {
        Some(v) if !v.is_null() => {
            let raw = scalar_to_string(v, &format!("services.{svc_name}.restart"))?;
            match raw.as_str() {
                "no" => RestartPolicy::No,
                "always" => RestartPolicy::Always,
                "unless-stopped" => RestartPolicy::UnlessStopped,
                "on-failure" => RestartPolicy::OnFailure,
                other => {
                    return Err(format!(
                        "services.{svc_name}.restart has unsupported policy {other:?}."
                    ));
                }
            }
        }
        _ => RestartPolicy::UnlessStopped,
    };

    // 10. `networks`.
    let networks = match map_get(svc_map, "networks") {
        Some(v) if !v.is_null() => {
            let list = parse_service_networks(svc_name, v)?;
            for net in &list {
                if !declared_networks.contains(net) {
                    return Err(format!(
                        "services.{svc_name}.networks references undeclared network {net:?}."
                    ));
                }
            }
            list
        }
        _ => vec!["default".to_owned()],
    };

    Ok(ServicePlan {
        name: svc_name.to_owned(),
        source,
        command,
        entrypoint,
        working_dir,
        user,
        environment,
        secret_env_keys,
        depends_on,
        mounts,
        healthcheck,
        resources,
        security,
        stop_grace_period_secs,
        restart,
        networks,
        is_entrypoint: svc_name == compose.entrypoint.service,
    })
}

fn enforce_service_security_denylist(svc_name: &str, svc_map: &Mapping) -> Result<(), String> {
    if map_get(svc_map, "privileged").is_some_and(is_truthy) {
        return Err(format!(
            "Compose service {svc_name:?} requests `privileged: true`, which is forbidden by Pockets."
        ));
    }
    if let Some(nm) = map_get(svc_map, "network_mode") {
        if !nm.is_null() {
            return Err(format!(
                "Compose service {svc_name:?} uses `network_mode`, which is forbidden by Pockets."
            ));
        }
    }
    for forbidden_ns in [
        "pid",
        "ipc",
        "uts",
        "userns_mode",
        "cgroup",
        "cgroup_parent",
    ] {
        if let Some(v) = map_get(svc_map, forbidden_ns) {
            if !v.is_null() {
                return Err(format!(
                    "Compose service {svc_name:?} uses `{forbidden_ns}`, which is forbidden by Pockets."
                ));
            }
        }
    }
    if let Some(devs) = map_get(svc_map, "devices") {
        if !devs.is_null() {
            return Err(format!(
                "Compose service {svc_name:?} requests host `devices`, which is forbidden by Pockets."
            ));
        }
    }
    if let Some(sec_opt) = map_get(svc_map, "security_opt") {
        if !sec_opt.is_null() {
            return Err(format!(
                "Compose service {svc_name:?} sets `security_opt`, which is forbidden by Pockets."
            ));
        }
    }
    if let Some(eh) = map_get(svc_map, "extra_hosts") {
        if !eh.is_null() {
            return Err(format!(
                "Compose service {svc_name:?} sets `extra_hosts`, which is forbidden by Pockets."
            ));
        }
    }
    if let Some(s) = map_get(svc_map, "secrets") {
        if !s.is_null() {
            return Err(format!(
                "Compose service {svc_name:?} uses file-based `secrets:`; use `runtimeVariables` + `environment` instead."
            ));
        }
    }
    if let Some(vf) = map_get(svc_map, "volumes_from") {
        if !vf.is_null() {
            return Err(format!(
                "Compose service {svc_name:?} uses `volumes_from`, which is not supported by Pockets."
            ));
        }
    }
    Ok(())
}

fn parse_build_source(
    svc_name: &str,
    val: &Value,
    interp_vars: &BTreeMap<String, String>,
    declared_vars: &BTreeSet<String>,
    mode: CompileMode,
) -> Result<ServiceImageSource, String> {
    if let Some(ctx_raw) = val.as_str() {
        let ctx = interpolate_string(
            ctx_raw,
            interp_vars,
            declared_vars,
            mode,
            &format!("services.{svc_name}.build"),
        )?;
        manifest::validate_relative_snapshot_path(&format!("services.{svc_name}.build"), &ctx)?;
        return Ok(ServiceImageSource::LocalBuild {
            context: ctx,
            containerfile: None,
            target: None,
            build_args: BTreeMap::new(),
        });
    }
    let Some(map) = val.as_mapping() else {
        return Err(format!(
            "services.{svc_name}.build must be a relative path string or mapping."
        ));
    };
    let context = match map_get(map, "context") {
        Some(v) => {
            let s = scalar_to_string(v, &format!("services.{svc_name}.build.context"))?;
            interpolate_string(
                &s,
                interp_vars,
                declared_vars,
                mode,
                &format!("services.{svc_name}.build.context"),
            )?
        }
        None => ".".to_owned(),
    };
    manifest::validate_relative_snapshot_path(
        &format!("services.{svc_name}.build.context"),
        &context,
    )?;
    let containerfile = match map_get(map, "dockerfile").or_else(|| map_get(map, "containerfile")) {
        Some(v) if !v.is_null() => {
            let s = scalar_to_string(v, &format!("services.{svc_name}.build.dockerfile"))?;
            manifest::validate_relative_snapshot_path(
                &format!("services.{svc_name}.build.dockerfile"),
                &s,
            )?;
            Some(s)
        }
        _ => None,
    };
    let target = match map_get(map, "target") {
        Some(v) if !v.is_null() => Some(scalar_to_string(
            v,
            &format!("services.{svc_name}.build.target"),
        )?),
        _ => None,
    };
    let mut build_args = BTreeMap::new();
    if let Some(args_val) = map_get(map, "args") {
        if let Some(amap) = args_val.as_mapping() {
            for (k, v) in amap {
                let key = scalar_to_string(k, &format!("services.{svc_name}.build.args key"))?;
                let raw_v = scalar_to_string(v, &format!("services.{svc_name}.build.args.{key}"))?;
                let resolved = interpolate_string(
                    &raw_v,
                    interp_vars,
                    declared_vars,
                    mode,
                    &format!("services.{svc_name}.build.args.{key}"),
                )?;
                build_args.insert(key, resolved);
            }
        } else if let Some(seq) = args_val.as_sequence() {
            for item in seq {
                let line = scalar_to_string(item, &format!("services.{svc_name}.build.args"))?;
                if let Some((k, v)) = line.split_once('=') {
                    let resolved = interpolate_string(
                        v,
                        interp_vars,
                        declared_vars,
                        mode,
                        &format!("services.{svc_name}.build.args.{k}"),
                    )?;
                    build_args.insert(k.to_owned(), resolved);
                }
            }
        }
    }
    Ok(ServiceImageSource::LocalBuild {
        context,
        containerfile,
        target,
        build_args,
    })
}

fn parse_env_file_paths(val: &Value, svc_name: &str) -> Result<Vec<String>, String> {
    let mut paths = Vec::new();
    if let Some(s) = val.as_str() {
        manifest::validate_relative_snapshot_path(&format!("services.{svc_name}.env_file"), s)?;
        paths.push(s.to_owned());
        return Ok(paths);
    }
    let Some(seq) = val.as_sequence() else {
        return Err(format!(
            "services.{svc_name}.env_file must be a relative path or list of paths."
        ));
    };
    for (idx, item) in seq.iter().enumerate() {
        let field = format!("services.{svc_name}.env_file[{idx}]");
        if let Some(s) = item.as_str() {
            manifest::validate_relative_snapshot_path(&field, s)?;
            paths.push(s.to_owned());
        } else if let Some(m) = item.as_mapping() {
            let Some(p) = map_get(m, "path").and_then(Value::as_str) else {
                return Err(format!("{field} mapping must contain a string `path`."));
            };
            manifest::validate_relative_snapshot_path(&field, p)?;
            paths.push(p.to_owned());
        } else {
            return Err(format!("{field} must be a path string or mapping."));
        }
    }
    Ok(paths)
}

fn parse_env_file_in_snapshot(
    snapshot_root: &Path,
    rel_path: &str,
) -> Result<BTreeMap<String, String>, String> {
    manifest::validate_relative_snapshot_path("env_file", rel_path)?;
    let clean = rel_path.strip_prefix("./").unwrap_or(rel_path);
    let file_name = clean.rsplit('/').next().unwrap_or(clean);
    if file_name.starts_with(".env") && !matches!(file_name, ".env.defaults" | ".env.example") {
        return Err(format!(
            "Compose `env_file` cannot read {rel_path:?} (only `.env.defaults` and `.env.example` are permitted; secrets must be configured through Pockets `runtimeVariables`)."
        ));
    }
    let content =
        read_contained_snapshot_utf8(snapshot_root, rel_path, "Compose env_file", 64 * 1024)?;
    let mut vars = BTreeMap::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((k, raw_v)) = trimmed.split_once('=') else {
            continue;
        };
        let key = k.trim();
        if key.is_empty() {
            continue;
        }
        validate_compose_env_key(&format!("Compose env_file {rel_path:?}"), key)?;
        let val = strip_quotes(raw_v.trim());
        vars.insert(key.to_owned(), val);
    }
    Ok(vars)
}

fn strip_quotes(s: &str) -> String {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s[1..s.len() - 1].to_owned()
    } else {
        s.to_owned()
    }
}

fn validate_compose_env_key(scope: &str, key: &str) -> Result<(), String> {
    if key.is_empty()
        || key.starts_with('#')
        || key.bytes().any(|b| b < 0x20 || b == 0x7f)
        || key.contains('=')
        || key.contains(',')
    {
        return Err(format!("{scope} has invalid variable name {key:?}."));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn parse_service_environment(
    svc_name: &str,
    val: &Value,
    interp_vars: &BTreeMap<String, String>,
    declared_vars: &BTreeSet<String>,
    secret_vars: &BTreeSet<String>,
    mode: CompileMode,
    environment: &mut BTreeMap<String, String>,
    secret_env_keys: &mut BTreeSet<String>,
) -> Result<(), String> {
    // `(key, value, already_resolved)` — passthrough list entries (`- MY_VAR`)
    // already look up their resolved value from `interp_vars` and must NOT be
    // interpolated a second time (which would corrupt `$`-containing secrets).
    let mut pairs: Vec<(String, String, bool)> = Vec::new();
    if let Some(map) = val.as_mapping() {
        for (k, v) in map {
            let key = scalar_to_string(k, &format!("services.{svc_name}.environment key"))?;
            let val_str = if v.is_null() {
                String::new()
            } else {
                scalar_to_string(v, &format!("services.{svc_name}.environment.{key}"))?
            };
            pairs.push((key, val_str, false));
        }
    } else if let Some(seq) = val.as_sequence() {
        for item in seq {
            let entry = scalar_to_string(item, &format!("services.{svc_name}.environment"))?;
            if let Some((k, v)) = entry.split_once('=') {
                pairs.push((k.to_owned(), v.to_owned(), false));
            } else {
                let k = entry.trim().to_owned();
                let v = interp_vars.get(&k).cloned().unwrap_or_default();
                pairs.push((k, v, true));
            }
        }
    } else if !val.is_null() {
        return Err(format!(
            "services.{svc_name}.environment must be a mapping or list of KEY=VALUE strings."
        ));
    }

    for (key, raw_val, already_resolved) in pairs {
        validate_compose_env_key(&format!("services.{svc_name}.environment"), &key)?;
        if secret_vars.contains(&key) {
            secret_env_keys.insert(key.clone());
        }
        if already_resolved {
            environment.insert(key, raw_val);
            continue;
        }
        // Track any referenced secret variables so Pockets handles them through
        // its secret delivery channel rather than exposing them in plain metadata.
        for referenced in extract_referenced_vars(&raw_val) {
            if secret_vars.contains(&referenced) {
                secret_env_keys.insert(key.clone());
            }
        }
        let resolved = interpolate_string(
            &raw_val,
            interp_vars,
            declared_vars,
            mode,
            &format!("services.{svc_name}.environment.{key}"),
        )?;
        environment.insert(key, resolved);
    }
    Ok(())
}

fn parse_depends_on(
    svc_name: &str,
    val: &Value,
) -> Result<BTreeMap<String, DependencyCondition>, String> {
    let mut deps = BTreeMap::new();
    if let Some(seq) = val.as_sequence() {
        for item in seq {
            let dep = scalar_to_string(item, &format!("services.{svc_name}.depends_on"))?;
            deps.insert(dep, DependencyCondition::Started);
        }
    } else if let Some(map) = val.as_mapping() {
        for (k, v) in map {
            let dep = scalar_to_string(k, &format!("services.{svc_name}.depends_on key"))?;
            let cond = if let Some(dmap) = v.as_mapping() {
                match map_get(dmap, "condition").and_then(Value::as_str) {
                    None | Some("service_started") => DependencyCondition::Started,
                    Some("service_healthy") => DependencyCondition::Healthy,
                    Some("service_completed_successfully") => DependencyCondition::Completed,
                    Some(other) => {
                        return Err(format!(
                            "services.{svc_name}.depends_on.{dep} has unsupported condition {other:?}."
                        ));
                    }
                }
            } else {
                DependencyCondition::Started
            };
            deps.insert(dep, cond);
        }
    } else {
        return Err(format!(
            "services.{svc_name}.depends_on must be a list or mapping."
        ));
    }
    Ok(deps)
}

#[allow(clippy::too_many_arguments)]
fn parse_service_volumes(
    svc_name: &str,
    val: &Value,
    compose_volumes: &BTreeSet<String>,
    interp_vars: &BTreeMap<String, String>,
    declared_vars: &BTreeSet<String>,
    mode: CompileMode,
    mounts: &mut Vec<ServiceMount>,
    targets: &mut BTreeSet<String>,
    referenced_volumes: &mut BTreeSet<String>,
) -> Result<(), String> {
    let Some(seq) = val.as_sequence() else {
        return Err(format!("services.{svc_name}.volumes must be a sequence."));
    };
    for (idx, item) in seq.iter().enumerate() {
        let field = format!("services.{svc_name}.volumes[{idx}]");
        let (source, target, read_only) = if let Some(raw_str) = item.as_str() {
            let resolved = interpolate_string(raw_str, interp_vars, declared_vars, mode, &field)?;
            let parts: Vec<&str> = resolved.split(':').collect();
            if parts.len() < 2 || parts.len() > 3 {
                return Err(format!(
                    "{field} must use `volume_name:/container/path[:ro]`; anonymous or malformed mounts ({resolved:?}) are not allowed."
                ));
            }
            let src = parts[0].to_owned();
            let dst = parts[1].to_owned();
            let ro = parts
                .get(2)
                .is_some_and(|opts| opts.split(',').any(|tok| tok == "ro"));
            (src, dst, ro)
        } else if let Some(map) = item.as_mapping() {
            let kind = map_get(map, "type")
                .and_then(Value::as_str)
                .unwrap_or("volume");
            if kind != "volume" {
                return Err(format!(
                    "{field} uses mount type {kind:?}; raw host bind mounts are forbidden in Compose files. \
                     Use named volumes or `pocket.yaml` `externalFolderBindings`."
                ));
            }
            let src = map_get(map, "source")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("{field} volume mount must specify `source`."))?;
            let dst = map_get(map, "target")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("{field} volume mount must specify `target`."))?;
            let ro = map_get(map, "read_only").is_some_and(is_truthy);
            (src.to_owned(), dst.to_owned(), ro)
        } else {
            return Err(format!("{field} must be a volume mount string or mapping."));
        };

        // Strictly reject host paths, engine sockets, or undeclared bind mounts!
        if source.contains('/') || source.starts_with('.') || source.starts_with('~') {
            return Err(format!(
                "{field} attempts a raw host bind mount ({source:?}), which is forbidden by Pockets. \
                 Use a named Compose volume or declare an explicit user-approved `externalFolderBindings` entry in `pocket.yaml`."
            ));
        }
        manifest::validate_resource_name(&format!("{field}.source"), &source)?;
        manifest::validate_storage_path(&format!("{field}.target"), &target)?;
        if !compose_volumes.contains(&source) {
            return Err(format!(
                "{field} references volume {source:?} which is not declared in top-level `volumes:`."
            ));
        }
        if !targets.insert(target.clone()) {
            return Err(format!(
                "services.{svc_name} mounts duplicate target path {target:?}."
            ));
        }
        referenced_volumes.insert(source.clone());
        mounts.push(ServiceMount::Volume {
            volume_name: source,
            target,
            read_only,
        });
    }
    Ok(())
}

fn parse_service_configs(
    svc_name: &str,
    val: &Value,
    compose_configs: &BTreeMap<String, String>,
    mounts: &mut Vec<ServiceMount>,
    targets: &mut BTreeSet<String>,
) -> Result<(), String> {
    let Some(seq) = val.as_sequence() else {
        return Err(format!("services.{svc_name}.configs must be a sequence."));
    };
    for (idx, item) in seq.iter().enumerate() {
        let field = format!("services.{svc_name}.configs[{idx}]");
        let (src, target) = if let Some(s) = item.as_str() {
            (s.to_owned(), format!("/{s}"))
        } else if let Some(map) = item.as_mapping() {
            let src = map_get(map, "source")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("{field} must specify `source`."))?;
            let target = map_get(map, "target")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("/{src}"));
            (src.to_owned(), target)
        } else {
            return Err(format!("{field} must be a config name or mapping."));
        };
        let Some(rel_path) = compose_configs.get(&src) else {
            return Err(format!(
                "{field} references undeclared top-level config {src:?}."
            ));
        };
        manifest::validate_storage_path(&format!("{field}.target"), &target)?;
        if !targets.insert(target.clone()) {
            return Err(format!(
                "services.{svc_name} mounts duplicate target path {target:?}."
            ));
        }
        mounts.push(ServiceMount::ReadOnlyConfig {
            snapshot_rel_path: rel_path.clone(),
            target,
        });
    }
    Ok(())
}

fn parse_healthcheck(
    svc_name: &str,
    val: &Value,
    interp_vars: &BTreeMap<String, String>,
    declared_vars: &BTreeSet<String>,
    mode: CompileMode,
) -> Result<Option<ServiceHealthcheckPlan>, String> {
    let Some(map) = val.as_mapping() else {
        return Err(format!(
            "services.{svc_name}.healthcheck must be a mapping."
        ));
    };
    if map_get(map, "disable").is_some_and(is_truthy) {
        return Ok(None);
    }
    let Some(test_val) = map_get(map, "test") else {
        return Ok(None);
    };
    let test = if let Some(s) = test_val.as_str() {
        let resolved = interpolate_string(
            s,
            interp_vars,
            declared_vars,
            mode,
            &format!("services.{svc_name}.healthcheck.test"),
        )?;
        vec!["CMD-SHELL".to_owned(), resolved]
    } else if let Some(seq) = test_val.as_sequence() {
        let mut arr = Vec::with_capacity(seq.len());
        for item in seq {
            let raw = scalar_to_string(item, &format!("services.{svc_name}.healthcheck.test"))?;
            arr.push(interpolate_string(
                &raw,
                interp_vars,
                declared_vars,
                mode,
                &format!("services.{svc_name}.healthcheck.test"),
            )?);
        }
        if arr.first().map(String::as_str) == Some("NONE") {
            return Ok(None);
        }
        arr
    } else {
        return Err(format!(
            "services.{svc_name}.healthcheck.test must be a string or list."
        ));
    };
    let spec = HealthcheckSpec {
        test,
        interval: map_get(map, "interval")
            .and_then(Value::as_str)
            .map(str::to_owned),
        timeout: map_get(map, "timeout")
            .and_then(Value::as_str)
            .map(str::to_owned),
        retries: map_get(map, "retries")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok()),
        start_period: map_get(map, "start_period")
            .and_then(Value::as_str)
            .map(str::to_owned),
    };
    Ok(Some(ServiceHealthcheckPlan::from_spec(
        &format!("services.{svc_name}.healthcheck"),
        &spec,
    )?))
}

fn parse_service_resources(svc_name: &str, svc_map: &Mapping) -> Result<ResourceLimits, String> {
    let mut limits = ResourceLimits::default();
    if let Some(mem) = map_get(svc_map, "mem_limit") {
        let s = scalar_to_string(mem, &format!("services.{svc_name}.mem_limit"))?;
        limits.memory_bytes = parse_bounded_memory(&format!("services.{svc_name}.mem_limit"), &s)?;
    }
    if let Some(shm) = map_get(svc_map, "shm_size") {
        let s = scalar_to_string(shm, &format!("services.{svc_name}.shm_size"))?;
        let bytes = manifest::parse_byte_size(&format!("services.{svc_name}.shm_size"), &s)?;
        if !(4 * 1024 * 1024..=2 * 1024 * 1024 * 1024).contains(&bytes) {
            return Err(format!(
                "services.{svc_name}.shm_size must be between 4m and 2g (got {s:?})."
            ));
        }
        limits.shm_size_bytes = Some(bytes);
    }
    if let Some(pids) = map_get(svc_map, "pids_limit").and_then(Value::as_u64) {
        let p = u32::try_from(pids)
            .map_err(|_| format!("services.{svc_name}.pids_limit out of range"))?;
        if !(16..=4096).contains(&p) {
            return Err(format!(
                "services.{svc_name}.pids_limit must be between 16 and 4096 (got {p})."
            ));
        }
        limits.pids_limit = p;
    }
    if let Some(cpus) = map_get(svc_map, "cpus") {
        let s = scalar_to_string(cpus, &format!("services.{svc_name}.cpus"))?;
        limits.cpus = Some(parse_bounded_cpus(
            &format!("services.{svc_name}.cpus"),
            &s,
        )?);
    }
    if let Some(deploy) = map_get(svc_map, "deploy").and_then(Value::as_mapping) {
        if let Some(mode_val) = map_get(deploy, "mode").and_then(Value::as_str) {
            if mode_val != "replicated" {
                return Err(format!(
                    "services.{svc_name}.deploy.mode={mode_val:?} is not supported by Pockets."
                ));
            }
        }
        if let Some(replicas) = map_get(deploy, "replicas").and_then(Value::as_u64) {
            if replicas != 1 {
                return Err(format!(
                    "services.{svc_name}.deploy.replicas={replicas} is not supported; Pockets runs one instance per service."
                ));
            }
        }
        if let Some(res_limits) = map_get(deploy, "resources")
            .and_then(Value::as_mapping)
            .and_then(|r| map_get(r, "limits"))
            .and_then(Value::as_mapping)
        {
            if let Some(mem) = map_get(res_limits, "memory") {
                let s = scalar_to_string(
                    mem,
                    &format!("services.{svc_name}.deploy.resources.limits.memory"),
                )?;
                limits.memory_bytes = parse_bounded_memory(
                    &format!("services.{svc_name}.deploy.resources.limits.memory"),
                    &s,
                )?;
            }
            if let Some(cpus) = map_get(res_limits, "cpus") {
                let s = scalar_to_string(
                    cpus,
                    &format!("services.{svc_name}.deploy.resources.limits.cpus"),
                )?;
                limits.cpus = Some(parse_bounded_cpus(
                    &format!("services.{svc_name}.deploy.resources.limits.cpus"),
                    &s,
                )?);
            }
            if let Some(pids) = map_get(res_limits, "pids").and_then(Value::as_u64) {
                let p = u32::try_from(pids).map_err(|_| {
                    format!("services.{svc_name}.deploy.resources.limits.pids out of range")
                })?;
                if !(16..=4096).contains(&p) {
                    return Err(format!(
                        "services.{svc_name}.deploy.resources.limits.pids must be between 16 and 4096."
                    ));
                }
                limits.pids_limit = p;
            }
        }
    }
    Ok(limits)
}

fn parse_bounded_memory(field: &str, raw: &str) -> Result<u64, String> {
    let bytes = manifest::parse_byte_size(field, raw)?;
    if !(16 * 1024 * 1024..=64 * 1024 * 1024 * 1024).contains(&bytes) {
        return Err(format!(
            "{field} must be between 16m and 64g (got {raw:?})."
        ));
    }
    Ok(bytes)
}

/// Estimate service memory from the already parsed, bounded Compose document.
/// Services without explicit limits use the default service budget.
pub(crate) fn summarize_compose_memory(root: &Value) -> (u64, u32) {
    let Some(services) = root
        .as_mapping()
        .and_then(|m| map_get(m, "services"))
        .and_then(Value::as_mapping)
    else {
        return (crate::app_plan::DEFAULT_SERVICE_MEMORY_BYTES, 1);
    };

    let mut total_bytes: u64 = 0;
    let mut count: u32 = 0;
    for (svc_key, svc_val) in services {
        let Some(svc_name) = svc_key.as_str() else {
            continue;
        };
        let mut mem_bytes = crate::app_plan::DEFAULT_SERVICE_MEMORY_BYTES;
        if let Some(svc_map) = svc_val.as_mapping() {
            if let Some(mem) = map_get(svc_map, "mem_limit") {
                if let Ok(s) = scalar_to_string(mem, &format!("services.{svc_name}.mem_limit")) {
                    if let Ok(parsed) =
                        parse_bounded_memory(&format!("services.{svc_name}.mem_limit"), &s)
                    {
                        mem_bytes = parsed;
                    }
                }
            }
            if let Some(mem) = map_get(svc_map, "deploy")
                .and_then(Value::as_mapping)
                .and_then(|d| map_get(d, "resources"))
                .and_then(Value::as_mapping)
                .and_then(|r| map_get(r, "limits"))
                .and_then(Value::as_mapping)
                .and_then(|l| map_get(l, "memory"))
            {
                if let Ok(s) = scalar_to_string(
                    mem,
                    &format!("services.{svc_name}.deploy.resources.limits.memory"),
                ) {
                    if let Ok(parsed) = parse_bounded_memory(
                        &format!("services.{svc_name}.deploy.resources.limits.memory"),
                        &s,
                    ) {
                        mem_bytes = parsed;
                    }
                }
            }
        }
        total_bytes = total_bytes.saturating_add(mem_bytes);
        count = count.saturating_add(1);
    }

    if count == 0 {
        return (crate::app_plan::DEFAULT_SERVICE_MEMORY_BYTES, 1);
    }
    (total_bytes, count)
}

fn parse_bounded_cpus(field: &str, raw: &str) -> Result<f64, String> {
    let val: f64 = raw
        .parse()
        .map_err(|_| format!("{field} must be a positive number (got {raw:?})."))?;
    if !val.is_finite() || val <= 0.0 || val > 16.0 {
        return Err(format!("{field} must be between 0 and 16 (got {raw:?})."));
    }
    Ok(val)
}

fn parse_service_networks(svc_name: &str, val: &Value) -> Result<Vec<String>, String> {
    if let Some(seq) = val.as_sequence() {
        let mut out = Vec::new();
        for item in seq {
            out.push(scalar_to_string(
                item,
                &format!("services.{svc_name}.networks"),
            )?);
        }
        return Ok(out);
    }
    if let Some(map) = val.as_mapping() {
        let mut out = Vec::new();
        for k in map.keys() {
            out.push(scalar_to_string(
                k,
                &format!("services.{svc_name}.networks key"),
            )?);
        }
        return Ok(out);
    }
    Err(format!(
        "services.{svc_name}.networks must be a list or mapping."
    ))
}

// ---------------------------------------------------------------------------
// Controlled Compose interpolation (NEVER touches host std::env)
// ---------------------------------------------------------------------------

/// Interpolates Compose `$VAR`, `${VAR}`, `${VAR:-default}`, `${VAR-default}`,
/// `${VAR:?err}`, `${VAR?err}`, and `$$` strictly against `vars` (never host `std::env`).
pub fn interpolate_string(
    input: &str,
    vars: &BTreeMap<String, String>,
    declared_vars: &BTreeSet<String>,
    mode: CompileMode,
    field: &str,
) -> Result<String, String> {
    interpolate_string_depth(input, vars, declared_vars, mode, field, 0)
}

fn interpolate_string_depth(
    input: &str,
    vars: &BTreeMap<String, String>,
    declared_vars: &BTreeSet<String>,
    mode: CompileMode,
    field: &str,
    recursion_depth: usize,
) -> Result<String, String> {
    if recursion_depth > MAX_INTERP_DEPTH {
        return Err(format!(
            "{field} exceeds maximum variable interpolation nesting depth ({MAX_INTERP_DEPTH})."
        ));
    }
    let mut out = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '$' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        if i + 1 >= chars.len() {
            out.push('$');
            break;
        }
        match chars[i + 1] {
            '$' => {
                out.push('$');
                i += 2;
            }
            '{' => {
                let start = i + 2;
                let mut depth = 1usize;
                let mut end = start;
                while end < chars.len() && depth > 0 {
                    if chars[end] == '$' && end + 1 < chars.len() && chars[end + 1] == '{' {
                        depth += 1;
                        end += 2;
                        continue;
                    }
                    if chars[end] == '}' {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    end += 1;
                }
                if depth != 0 {
                    return Err(format!(
                        "{field} has an unclosed `${{...}}` interpolation expression."
                    ));
                }
                let expr: String = chars[start..end].iter().collect();
                let resolved =
                    eval_braced_expr(&expr, vars, declared_vars, mode, field, recursion_depth + 1)?;
                out.push_str(&resolved);
                i = end + 1;
            }
            c if c.is_ascii_alphabetic() || c == '_' => {
                let start = i + 1;
                let mut end = start;
                while end < chars.len() && (chars[end].is_ascii_alphanumeric() || chars[end] == '_')
                {
                    end += 1;
                }
                let name: String = chars[start..end].iter().collect();
                if let Some(val) = vars.get(&name) {
                    out.push_str(val);
                }
                i = end;
            }
            _ => {
                out.push('$');
                i += 1;
            }
        }
    }
    Ok(out)
}

fn eval_braced_expr(
    expr: &str,
    vars: &BTreeMap<String, String>,
    declared_vars: &BTreeSet<String>,
    mode: CompileMode,
    field: &str,
    recursion_depth: usize,
) -> Result<String, String> {
    if recursion_depth > MAX_INTERP_DEPTH {
        return Err(format!(
            "{field} exceeds maximum variable interpolation nesting depth ({MAX_INTERP_DEPTH})."
        ));
    }
    // Split variable name from optional operator (`:-`, `-`, `:?`, `?`).
    let name_end = expr
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(expr.len());
    let name = &expr[..name_end];
    if name.is_empty() {
        return Err(format!(
            "{field} has invalid empty `${{}}` variable expression."
        ));
    }
    let rest = &expr[name_end..];
    let present = vars.get(name);
    match rest {
        "" => Ok(present.cloned().unwrap_or_default()),
        r if r.starts_with(":-") => {
            let default_raw = &r[2..];
            match present {
                Some(v) if !v.is_empty() => Ok(v.clone()),
                _ => interpolate_string_depth(
                    default_raw,
                    vars,
                    declared_vars,
                    mode,
                    field,
                    recursion_depth,
                ),
            }
        }
        r if r.starts_with('-') => {
            let default_raw = &r[1..];
            match present {
                Some(v) => Ok(v.clone()),
                None => interpolate_string_depth(
                    default_raw,
                    vars,
                    declared_vars,
                    mode,
                    field,
                    recursion_depth,
                ),
            }
        }
        r if r.starts_with(":?") => {
            let msg = &r[2..];
            match present {
                Some(v) if !v.is_empty() => Ok(v.clone()),
                _ if mode == CompileMode::StaticValidation && declared_vars.contains(name) => {
                    Ok(String::new())
                }
                _ => Err(format!(
                    "{field} requires variable {name}: {}",
                    if msg.is_empty() {
                        "value is required"
                    } else {
                        msg
                    }
                )),
            }
        }
        r if r.starts_with('?') => {
            let msg = &r[1..];
            match present {
                Some(v) => Ok(v.clone()),
                None if mode == CompileMode::StaticValidation && declared_vars.contains(name) => {
                    Ok(String::new())
                }
                None => Err(format!(
                    "{field} requires variable {name}: {}",
                    if msg.is_empty() {
                        "value is required"
                    } else {
                        msg
                    }
                )),
            }
        }
        other => Err(format!(
            "{field} uses unsupported interpolation syntax `${{{name}{other}}}`."
        )),
    }
}

fn extract_referenced_vars(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '$' && i + 1 < chars.len() {
            if chars[i + 1] == '$' {
                i += 2;
                continue;
            }
            if chars[i + 1] == '{' {
                let start = i + 2;
                let mut end = start;
                while end < chars.len() && (chars[end].is_ascii_alphanumeric() || chars[end] == '_')
                {
                    end += 1;
                }
                if end > start {
                    out.push(chars[start..end].iter().collect());
                }
                i = end;
                continue;
            }
            if chars[i + 1].is_ascii_alphabetic() || chars[i + 1] == '_' {
                let start = i + 1;
                let mut end = start;
                while end < chars.len() && (chars[end].is_ascii_alphanumeric() || chars[end] == '_')
                {
                    end += 1;
                }
                out.push(chars[start..end].iter().collect());
                i = end;
                continue;
            }
        }
        i += 1;
    }
    out
}

// ---------------------------------------------------------------------------
// Scalar / list helpers
// ---------------------------------------------------------------------------

fn is_truthy(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::String(s) => matches!(s.to_ascii_lowercase().as_str(), "true" | "1" | "yes"),
        Value::Number(n) => n.as_i64().is_some_and(|i| i != 0),
        _ => false,
    }
}

fn scalar_to_string(v: &Value, field: &str) -> Result<String, String> {
    match v {
        Value::String(s) => Ok(s.clone()),
        Value::Number(n) => Ok(n.to_string()),
        Value::Bool(b) => Ok(b.to_string()),
        _ => Err(format!("{field} must be a scalar value.")),
    }
}

fn parse_string_list(v: &Value, field: &str) -> Result<Vec<String>, String> {
    let Some(seq) = v.as_sequence() else {
        return Err(format!("{field} must be a list of strings."));
    };
    let mut out = Vec::with_capacity(seq.len());
    for item in seq {
        out.push(scalar_to_string(item, field)?);
    }
    Ok(out)
}

fn parse_cmd_array(
    v: &Value,
    field: &str,
    interp_vars: &BTreeMap<String, String>,
    declared_vars: &BTreeSet<String>,
    mode: CompileMode,
) -> Result<Vec<String>, String> {
    if let Some(s) = v.as_str() {
        let resolved = interpolate_string(s, interp_vars, declared_vars, mode, field)?;
        return Ok(vec!["sh".to_owned(), "-c".to_owned(), resolved]);
    }
    let Some(seq) = v.as_sequence() else {
        return Err(format!("{field} must be a string or list of arguments."));
    };
    let mut out = Vec::with_capacity(seq.len());
    for item in seq {
        let raw = scalar_to_string(item, field)?;
        out.push(interpolate_string(
            &raw,
            interp_vars,
            declared_vars,
            mode,
            field,
        )?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::parse_manifest;

    fn compose_fixture(name: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/compose")
            .join(name)
    }

    #[test]
    fn compiles_all_six_pinned_real_world_oss_compose_fixtures() {
        for app in [
            "immich",
            "paperless-ngx",
            "jellyfin",
            "nextcloud",
            "n8n",
            "actual-budget",
        ] {
            let dir = compose_fixture(app);
            let yaml = std::fs::read_to_string(dir.join("pocket.yaml")).expect("read pocket.yaml");
            let manifest = parse_manifest(&yaml).expect("parse pocket.yaml");
            let plan = compile_compose_app_plan(
                &manifest,
                &dir,
                &BTreeMap::new(),
                CompileMode::StaticValidation,
            )
            .unwrap_or_else(|e| panic!("failed to compile {app}: {e}"));

            assert!(plan.is_v2);
            assert!(plan.services.contains_key(&plan.entrypoint.service));
            assert_eq!(plan.startup_order.len(), plan.services.len());
        }
    }

    #[test]
    fn immich_fixture_compiles_dag_env_file_shm_and_runtime_secrets() {
        let dir = compose_fixture("immich");
        let manifest =
            parse_manifest(&std::fs::read_to_string(dir.join("pocket.yaml")).unwrap()).unwrap();

        // Runtime mode must fail when required DB_PASSWORD is absent!
        let missing_err = compile_compose_app_plan(
            &manifest,
            &dir,
            &BTreeMap::new(),
            CompileMode::RuntimeExecution,
        )
        .expect_err("must reject missing DB_PASSWORD at runtime");
        assert!(missing_err.contains("DB_PASSWORD"), "got: {missing_err}");

        let mut vars = BTreeMap::new();
        vars.insert("DB_PASSWORD".to_owned(), "s3cret-pass".to_owned());
        let plan = compile_compose_app_plan(&manifest, &dir, &vars, CompileMode::RuntimeExecution)
            .expect("compile immich with secrets");

        assert_eq!(plan.services.len(), 4);
        // database and redis must start before immich-server!
        let pos = |name: &str| plan.startup_order.iter().position(|s| s == name).unwrap();
        assert!(pos("database") < pos("immich-server"));
        assert!(pos("redis") < pos("immich-server"));

        // .env.defaults resolved IMMICH_VERSION to v1.132.3!
        assert_eq!(
            plan.services["immich-server"].source,
            ServiceImageSource::Prebuilt {
                image: "ghcr.io/immich-app/immich-server:v1.132.3".to_owned()
            }
        );
        // shm_size parsed as 128 MiB
        assert_eq!(
            plan.services["database"].resources.shm_size_bytes,
            Some(128 * 1024 * 1024)
        );
        // ML deploy.resources.limits.memory parsed as 2 GiB
        assert_eq!(
            plan.services["immich-machine-learning"]
                .resources
                .memory_bytes,
            2 * 1024 * 1024 * 1024
        );
        // DB_PASSWORD recorded as secret key on both services
        assert!(plan.services["immich-server"]
            .secret_env_keys
            .contains("DB_PASSWORD"));
        assert!(plan.services["database"]
            .secret_env_keys
            .contains("POSTGRES_PASSWORD"));
        // External folder binding attached to immich-server as read-only
        assert!(plan.external_folders.contains_key("external-library"));
    }

    #[test]
    fn nextcloud_fixture_expands_yaml_anchors_configs_and_internal_networks() {
        let dir = compose_fixture("nextcloud");
        let manifest =
            parse_manifest(&std::fs::read_to_string(dir.join("pocket.yaml")).unwrap()).unwrap();
        let mut vars = BTreeMap::new();
        vars.insert("MYSQL_ROOT_PASSWORD".to_owned(), "rootpw".to_owned());
        vars.insert("MYSQL_PASSWORD".to_owned(), "apppw".to_owned());
        let plan = compile_compose_app_plan(&manifest, &dir, &vars, CompileMode::RuntimeExecution)
            .expect("compile nextcloud");

        // YAML anchor `<<: *default-restart` set restart: always on all 3 services
        for svc in plan.services.values() {
            assert_eq!(svc.restart, RestartPolicy::Always);
        }
        // `backend` internal network captured
        assert!(plan.internal_networks.contains("backend"));
        // Read-only config mounted on `app`
        assert!(plan.services["app"].mounts.iter().any(|m| matches!(
            m,
            ServiceMount::ReadOnlyConfig { snapshot_rel_path, target }
            if snapshot_rel_path == "php-limits.ini"
                && target == "/usr/local/etc/php/conf.d/pockets-limits.ini"
        )));
    }

    #[test]
    fn n8n_fixture_excludes_unactivated_profile_service() {
        let dir = compose_fixture("n8n");
        let manifest =
            parse_manifest(&std::fs::read_to_string(dir.join("pocket.yaml")).unwrap()).unwrap();
        let plan = compile_compose_app_plan(
            &manifest,
            &dir,
            &BTreeMap::new(),
            CompileMode::StaticValidation,
        )
        .expect("compile n8n");
        assert_eq!(plan.services.len(), 2);
        assert!(!plan.services.contains_key("debug-tools"));
        assert_eq!(plan.services["postgres"].stop_grace_period_secs, 20);
    }

    #[test]
    fn interpolation_never_reads_host_process_environment() {
        // Even if PATH or HOME exists in host std::env, Compose interpolation MUST NOT leak it.
        let out = interpolate_string(
            "home=${HOME:-isolated}:path=$PATH",
            &BTreeMap::new(),
            &BTreeSet::new(),
            CompileMode::RuntimeExecution,
            "test",
        )
        .expect("interpolate");
        assert_eq!(out, "home=isolated:path=");
    }

    #[test]
    fn security_gate_rejects_malicious_and_unsafe_compose_features() {
        let base_manifest = parse_manifest(
            r#"
apiVersion: pockets.dev/v1alpha2
kind: Pocket
metadata:
  id: test-app
  name: Test App
  version: "1.0.0"
  description: Security gate fixture.
compatibility:
  architectures: [arm64, amd64]
compose:
  file: compose.yaml
  entrypoint:
    service: app
    port: 8080
    healthcheck: /health
"#,
        )
        .unwrap();

        let malicious_cases: &[(&str, &str)] = &[
            (
                "privileged",
                "services:\n  app:\n    image: docker.io/library/alpine:3.20\n    privileged: true\n",
            ),
            (
                "host network",
                "services:\n  app:\n    image: docker.io/library/alpine:3.20\n    network_mode: host\n",
            ),
            (
                "host pid",
                "services:\n  app:\n    image: docker.io/library/alpine:3.20\n    pid: host\n",
            ),
            (
                "devices",
                "services:\n  app:\n    image: docker.io/library/alpine:3.20\n    devices:\n      - /dev/dri:/dev/dri\n",
            ),
            (
                "SYS_ADMIN capability",
                "services:\n  app:\n    image: docker.io/library/alpine:3.20\n    cap_add:\n      - SYS_ADMIN\n",
            ),
            (
                "docker.sock bind mount",
                "services:\n  app:\n    image: docker.io/library/alpine:3.20\n    volumes:\n      - /var/run/docker.sock:/var/run/docker.sock\n",
            ),
            (
                "raw host bind mount",
                "services:\n  app:\n    image: docker.io/library/alpine:3.20\n    volumes:\n      - /etc:/host-etc:ro\n",
            ),
            (
                "security_opt unconfined",
                "services:\n  app:\n    image: docker.io/library/alpine:3.20\n    security_opt:\n      - seccomp:unconfined\n",
            ),
            (
                "env_file traversal",
                "services:\n  app:\n    image: docker.io/library/alpine:3.20\n    env_file:\n      - ../outside.env\n",
            ),
            (
                "dotenv secret file",
                "services:\n  app:\n    image: docker.io/library/alpine:3.20\n    env_file:\n      - .env\n",
            ),
            (
                "external volume",
                "services:\n  app:\n    image: docker.io/library/alpine:3.20\n    volumes:\n      - ext:/data\nvolumes:\n  ext:\n    external: true\n",
            ),
            (
                "deploy replicas > 1",
                "services:\n  app:\n    image: docker.io/library/alpine:3.20\n    deploy:\n      replicas: 3\n",
            ),
        ];

        for (label, compose_yaml) in malicious_cases {
            let tmp = tempfile::tempdir().unwrap();
            std::fs::write(tmp.path().join("compose.yaml"), compose_yaml).unwrap();
            let err = compile_compose_app_plan(
                &base_manifest,
                tmp.path(),
                &BTreeMap::new(),
                CompileMode::StaticValidation,
            )
            .expect_err(&format!("expected security gate to reject {label}"));
            assert!(!err.is_empty(), "{label} returned empty error");
        }
    }

    #[test]
    fn rejects_yaml_anchor_expansion_bomb() {
        let mut bomb =
            String::from("a: &a [\"x\",\"x\",\"x\",\"x\",\"x\",\"x\",\"x\",\"x\",\"x\"]\n");
        let mut prev = "a";
        for next in ["b", "c", "d", "e", "f", "g"] {
            bomb.push_str(&format!(
                "{next}: &{next} [*{prev},*{prev},*{prev},*{prev},*{prev},*{prev},*{prev},*{prev},*{prev}]\n"
            ));
            prev = next;
        }
        let err = parse_bounded_yaml_str(&bomb, "bomb.yaml")
            .expect_err("YAML anchor bomb must be rejected");
        assert!(
            err.contains("node budget")
                || err.contains("anchor/alias")
                || err.contains("repetition limit"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn warns_when_database_or_cache_service_omits_entrypoint_cap_add() {
        let manifest = manifest::parse_manifest(
            r#"
apiVersion: pockets.dev/v1alpha2
kind: Pocket
metadata:
  id: cap-warn-test
  name: Cap Warn Test
  version: "1.0.0"
  description: Test cap_add warnings
compatibility:
  architectures: [arm64, amd64]
compose:
  file: compose.yaml
  entrypoint:
    service: app
    port: 8080
    healthcheck: /health
"#,
        )
        .unwrap();

        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("compose.yaml"),
            r#"
services:
  app:
    image: docker.io/library/alpine:3.20
  database:
    image: ghcr.io/immich-app/postgres:14-vectorchord0.4.3-pgvectors0.2.0
  redis:
    image: docker.io/valkey/valkey:9
  db_with_caps:
    image: docker.io/library/postgres:17-alpine
    cap_add: [CHOWN, DAC_OVERRIDE, FOWNER, SETGID, SETUID]
"#,
        )
        .unwrap();

        let plan = compile_compose_app_plan(
            &manifest,
            tmp.path(),
            &BTreeMap::new(),
            CompileMode::StaticValidation,
        )
        .expect("compiles");

        assert!(plan
            .warnings
            .iter()
            .any(|w| w.contains("\"database\"") && w.contains("cap_add")));
        assert!(plan
            .warnings
            .iter()
            .any(|w| w.contains("\"redis\"") && w.contains("cap_add")));
        assert!(!plan.warnings.iter().any(|w| w.contains("\"db_with_caps\"")));
        assert!(!plan.warnings.iter().any(|w| w.contains("\"app\"")));
    }

    #[test]
    fn summarizes_compose_memory_from_str_with_limits_and_defaults() {
        let yaml = r#"
services:
  immich-server:
    image: ghcr.io/immich-app/immich-server:v1.132.0
    mem_limit: 2g
  immich-machine-learning:
    image: ghcr.io/immich-app/immich-machine-learning:v1.132.0
    deploy:
      resources:
        limits:
          memory: 4g
  database:
    image: ghcr.io/immich-app/postgres:14
  redis:
    image: docker.io/valkey/valkey:9
    mem_limit: 512m
"#;
        let doc = parse_bounded_yaml_str(yaml, "compose.yaml").unwrap();
        let (total, count) = summarize_compose_memory(&doc);
        assert_eq!(count, 4);
        // 2 GiB + 4 GiB + 2 GiB (default) + 512 MiB = 8.5 GiB
        let expected = (2 * 1024 + 4 * 1024 + 2 * 1024 + 512) * 1024 * 1024;
        assert_eq!(total, expected);
    }

    #[test]
    fn declared_image_tag_is_deferred_only_during_static_review() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = parse_manifest(
            r#"apiVersion: pockets.dev/v1alpha2
kind: Pocket
metadata: {id: demo, name: Demo, version: "1", description: Test image tags.}
compatibility: {architectures: [arm64, amd64]}
compose:
  file: compose.yaml
  entrypoint: {service: web, port: 8080, healthcheck: /}
runtimeVariables:
  - {name: VERSION, kind: plain, purpose: Image tag}
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("compose.yaml"),
            "services:\n  web:\n    image: example/app:${VERSION:?Please set the tag}\n",
        )
        .unwrap();
        let empty = BTreeMap::new();
        compile_app_plan(&manifest, dir.path(), &empty, CompileMode::StaticValidation).unwrap();
        assert!(compile_build_plan(&manifest, dir.path(), &empty).is_err());
        let values = BTreeMap::from([("VERSION".to_owned(), "v1".to_owned())]);
        let plan = compile_build_plan(&manifest, dir.path(), &values).unwrap();
        assert_eq!(image_sources(&plan)["web"], "example/app:v1");
    }

    #[test]
    fn declared_plain_image_selection_matches_launch_and_ignores_secret_inputs() {
        let dir = compose_fixture("immich");
        let yaml = std::fs::read_to_string(dir.join("pocket.yaml")).unwrap();
        let m = parse_manifest(&format!(
            "{yaml}\n  - name: IMMICH_VERSION\n    kind: plain\n    purpose: Image tag\n"
        ))
        .unwrap();
        let vars = BTreeMap::from([
            ("IMMICH_VERSION".to_string(), "v2.0.0".to_string()),
            ("DB_PASSWORD".to_string(), "private-value".to_string()),
        ]);
        let build = compile_build_plan(&m, &dir, &vars).unwrap();
        let run = compile_app_plan(&m, &dir, &vars, CompileMode::RuntimeExecution).unwrap();
        assert_eq!(image_sources(&build), image_sources(&run));
        for name in ["immich-server", "immich-machine-learning"] {
            assert!(image_sources(&build)[name].ends_with(":v2.0.0"));
        }
        assert!(!format!("{build:?}").contains("private-value"));
        let m = parse_manifest(&format!(
            "{yaml}\n  - name: IMMICH_VERSION\n    kind: secret\n    purpose: Image tag\n"
        ))
        .unwrap();
        assert!(compile_build_plan(&m, &dir, &vars)
            .unwrap_err()
            .contains("secret runtime variables"));
    }

    #[test]
    fn sanitize_inline_secrets_preserves_comments_and_linked_var_names() {
        let yaml = r#"# Dawarich upstream compose
services:
  dawarich_db:
    image: postgis/postgis:17-3.5-alpine
    environment:
      POSTGRES_USER: postgres
      POSTGRES_PASSWORD: ${POSTGRES_PASSWORD:-super-dev-pass} # db secret
      ALREADY_SAFE: ${ALREADY_SAFE}
      REQUIRED_TOKEN: ${REQUIRED_TOKEN:?must be set}
  dawarich_app:
    image: freikin/dawarich:0.25.0
    environment:
      DATABASE_PASSWORD: ${POSTGRES_PASSWORD:-super-dev-pass}
      APP_SECRET: "hardcoded#secret-val" # keep comment
      - API_TOKEN=demo-token-value # seq comment
      - "JWT_SECRET=${CUSTOM_JWT:-fallback-jwt}"
"#;
        // Split mapping and sequence across separate services for valid YAML.
        let yaml = yaml.replace(
            "      APP_SECRET: \"hardcoded#secret-val\" # keep comment\n      - API_TOKEN=demo-token-value # seq comment\n      - \"JWT_SECRET=${CUSTOM_JWT:-fallback-jwt}\"",
            "      APP_SECRET: \"hardcoded#secret-val\" # keep comment\n  dawarich_worker:\n    image: freikin/dawarich:0.25.0\n    environment:\n      - API_TOKEN=demo-token-value # seq comment\n      - \"JWT_SECRET=${CUSTOM_JWT:-fallback-jwt}\"",
        );

        let (sanitized, keys) =
            sanitize_inline_secrets_yaml(&yaml, "docker/docker-compose.yml").expect("sanitizes");
        assert_eq!(
            keys,
            vec![
                "API_TOKEN",
                "APP_SECRET",
                "DATABASE_PASSWORD",
                "JWT_SECRET",
                "POSTGRES_PASSWORD",
            ]
        );
        assert!(sanitized.contains("# Dawarich upstream compose"));
        assert!(sanitized.contains("POSTGRES_PASSWORD: ${POSTGRES_PASSWORD} # db secret"));
        assert!(sanitized.contains("DATABASE_PASSWORD: ${POSTGRES_PASSWORD}"));
        assert!(sanitized.contains("APP_SECRET: ${APP_SECRET} # keep comment"));
        assert!(sanitized.contains("- API_TOKEN=${API_TOKEN} # seq comment"));
        assert!(sanitized.contains("- JWT_SECRET=${CUSTOM_JWT}"));
        assert!(sanitized.contains("POSTGRES_USER: postgres"));
        assert!(sanitized.contains("ALREADY_SAFE: ${ALREADY_SAFE}"));
        assert!(sanitized.contains("REQUIRED_TOKEN: ${REQUIRED_TOKEN:?must be set}"));
        for leaked in [
            "super-dev-pass",
            "hardcoded#secret-val",
            "demo-token-value",
            "fallback-jwt",
        ] {
            assert!(!sanitized.contains(leaked), "leaked {leaked}: {sanitized}");
        }
        let reparsed = parse_bounded_yaml_str(&sanitized, "docker/docker-compose.yml").unwrap();
        check_inline_secrets(&reparsed).expect("sanitized yaml passes check");
    }

    #[test]
    fn sanitize_inline_secrets_falls_back_to_ast_for_flow_and_anchors() {
        let yaml = r#"x-common-env: &common_env
  DB_PASSWORD: anchor-secret-value
services:
  db:
    image: postgres:17
    environment:
      <<: *common_env
      POSTGRES_USER: postgres
  api:
    image: nginx:1.28
    environment: {API_KEY: "flow-secret-value"}
  worker:
    image: nginx:1.28
    environment: ["ACCESS_KEY=seq-flow-secret"]
"#;
        let (sanitized, keys) =
            sanitize_inline_secrets_yaml(yaml, "compose.yaml").expect("sanitizes via AST");
        assert_eq!(keys, vec!["ACCESS_KEY", "API_KEY", "DB_PASSWORD"]);
        for leaked in [
            "anchor-secret-value",
            "flow-secret-value",
            "seq-flow-secret",
        ] {
            assert!(!sanitized.contains(leaked), "leaked {leaked}: {sanitized}");
        }
        let reparsed = parse_bounded_yaml_str(&sanitized, "compose.yaml").unwrap();
        check_inline_secrets(&reparsed).expect("sanitized yaml passes check");
    }

    #[test]
    fn sanitize_inline_secrets_returns_unchanged_when_clean() {
        let yaml = "services:\n  web:\n    image: nginx:1.28\n    environment:\n      DB_PASSWORD: ${DB_PASSWORD}\n";
        let (sanitized, keys) = sanitize_inline_secrets_yaml(yaml, "compose.yaml").unwrap();
        assert!(keys.is_empty());
        assert_eq!(sanitized, yaml);
    }

    #[test]
    fn inline_secret_check_resolves_yaml_environment_forms_and_numeric_literals() {
        let doc = parse_bounded_yaml_str(
            r#"x-defaults: &defaults
  DB_PASSWORD: dummy
services:
  map:
    "environment": { <<: *defaults, SECRET_KEY: "$12345" }
  list:
    environment:
    - API_TOKEN=dummy
    - SAFE_TOKEN=$_TOKEN2
"#,
            "compose.yaml",
        )
        .unwrap();
        assert_eq!(
            find_inline_secret_keys(&doc),
            ["API_TOKEN", "DB_PASSWORD", "SECRET_KEY"]
        );
        assert_eq!(
            interpolate_string(
                "$12345",
                &BTreeMap::new(),
                &BTreeSet::new(),
                CompileMode::RuntimeExecution,
                "SECRET_KEY"
            )
            .unwrap(),
            "$12345"
        );
    }

    #[test]
    fn inline_secret_check_allows_empty_defaults_and_rejects_non_empty_fallbacks() {
        let safe_yaml = r#"services:
  mc:
    image: itzg/minecraft-server:latest
    environment:
      RCON_PASSWORD: "${RCON_PASSWORD:-}"
      DASHBOARD_PASSWORD: "${DASHBOARD_PASSWORD-}"
      PLAYIT_SECRET_KEY: "${PLAYIT_SECRET_KEY:-}"
      BARE_TOKEN: $BARE_TOKEN
      BRACED_SECRET: ${BRACED_SECRET}
      REQUIRED_API_KEY: ${REQUIRED_API_KEY:?must be set}
      EMPTY_PASS: ""
      NULL_PASS:
  seq:
    image: alpine:3.21
    environment:
      - RCON_PASSWORD=${RCON_PASSWORD:-}
      - DASHBOARD_PASSWORD=${DASHBOARD_PASSWORD-}
      - SECRET_KEY
"#;
        let doc = parse_bounded_yaml_str(safe_yaml, "docker-compose.yml").unwrap();
        check_inline_secrets(&doc).expect("empty default secret refs must be accepted");
        let (sanitized, keys) =
            sanitize_inline_secrets_yaml(safe_yaml, "docker-compose.yml").unwrap();
        assert!(keys.is_empty());
        assert_eq!(sanitized, safe_yaml);

        for (case, val) in [
            ("non-empty colon-dash default", "${RCON_PASSWORD:-changeme}"),
            ("non-empty dash default", "${RCON_PASSWORD-changeme}"),
            ("whitespace default", "${RCON_PASSWORD:- }"),
            ("double-dash default", "${RCON_PASSWORD:--}"),
            ("trailing literal after ref", "${RCON_PASSWORD:-}extra"),
            (
                "chained expression with secret default",
                "${RCON_PASSWORD:?set}${OTHER:-secret}",
            ),
            ("empty var name with colon-dash", "${:-}"),
            ("plain literal", "hunter2"),
            ("literal beginning with a dollar and digits", "$12345"),
            ("invalid required variable", "${1TOKEN:?message}"),
            ("invalid empty default", "${9PASS:-}"),
        ] {
            assert!(
                !is_safe_secret_ref(val),
                "expected '{case}' ({val}) to be rejected as unsafe secret ref"
            );
        }

        let secret_key_yaml = r#"services:
  web:
    image: nginx:1.28
    environment:
      PLAYIT_SECRET_KEY: "hardcoded-key"
      SECRET_KEY: "${SECRET_KEY:-fallback}"
"#;
        let bad_doc = parse_bounded_yaml_str(secret_key_yaml, "compose.yaml").unwrap();
        let keys = find_inline_secret_keys(&bad_doc);
        assert_eq!(keys, vec!["PLAYIT_SECRET_KEY", "SECRET_KEY"]);
    }
}
