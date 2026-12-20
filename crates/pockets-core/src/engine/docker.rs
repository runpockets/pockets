//! Docker container runtime adapter.
//!
//! Supports local Docker Engine, Docker Desktop, OrbStack, Colima, Rancher
//! Desktop, and Docker inside WSL2. Rejects remote `ssh://` / `tcp://` /
//! `http(s)://` Docker contexts.
//!
//! Security & behavioural differences from Podman handled here:
//! - Secrets: standalone Docker Engine lacks `docker secret`, so secrets are
//!   delivered via an ephemeral `0600` `--env-file` staged in Pockets' private
//!   `tmp/` directory and unlinked immediately on completion or drop.
//! - Volume export/import: Docker lacks `volume export/import`, so transfers
//!   stream `tar --numeric-owner` through an ephemeral `--network=none`,
//!   `--read-only`, minimal-capability Alpine helper container.
//! - `ps` / `stats` / `network inspect`: parses Docker's NDJSON, comma-delimited
//!   labels, formatted CPU/memory strings, and PascalCase inspect schemas.
//! - Dual-network preview egress: creates on `bridge`, connects to the internal
//!   network via `docker network connect`, then starts, binding strictly to the
//!   internal network's IPv4 subnet.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use serde::Deserialize;
use uuid::Uuid;

use crate::builder::{self, BuildProgressHandle};
use crate::engine::{
    podman::read_bounded_logs, BuildSpec, ContainerStats, ContainerSummary, DualNetworkGatewaySpec,
    EngineDetection, EngineInventory, EngineKind, NetworkCreateSpec, NetworkInspect,
    RuntimeCapabilities, RuntimeIdentity, SecretsDeliveryMode, VolumeInspect,
};
use crate::pocket::{self, OWNERSHIP_LABEL};
use crate::runtime::{self, RuntimeState};

const DOCKER_EXE: &str = "docker";

/// Well-known local Docker binary locations checked in addition to `PATH`.
const KNOWN_DOCKER_LOCATIONS: [&str; 5] = [
    "/usr/local/bin/docker",
    "/opt/homebrew/bin/docker",
    "/Applications/Docker.app/Contents/Resources/bin/docker",
    "/usr/bin/docker",
    "/bin/docker",
];

/// Primary tiny Alpine image used for Docker volume tar export/import.
const DOCKER_VOLUME_HELPER_IMAGE: &str = "docker.io/library/alpine:3.21";

/// Fallback already-cached Alpine image (used by Pockets live preview) so
/// volume export/import works offline whenever preview was already initialized.
const DOCKER_VOLUME_HELPER_FALLBACK: &str = "docker.io/library/node:24-alpine";

const HELPER_PULL_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Debug, Clone)]
pub struct DockerAdapter {
    bin: PathBuf,
}

impl DockerAdapter {
    pub fn new(bin: PathBuf) -> Self {
        Self { bin }
    }

    pub fn binary(&self) -> &Path {
        &self.bin
    }

    pub async fn detect(&self) -> EngineDetection {
        probe_docker_binary(&self.bin).await
    }

    pub async fn image_exists(&self, image_ref: &str) -> Result<bool, String> {
        Ok(runtime::run(&self.bin, &["image", "inspect", image_ref])
            .await
            .is_ok())
    }

    pub async fn pull_image(&self, image_ref: &str, timeout: Duration) -> Result<(), String> {
        runtime::run_with_timeout(&self.bin, &["pull", image_ref], timeout)
            .await
            .map(|_| ())
    }

    pub async fn pull_image_with_progress(
        &self,
        image_ref: &str,
        stall_timeout: Duration,
        service: Option<&str>,
        manifest_hint: Option<&crate::engine::RemoteManifestSummary>,
        progress: &BuildProgressHandle,
    ) -> Result<(), String> {
        let args = vec!["pull".to_owned(), image_ref.to_owned()];
        builder::run_pull_command(
            &self.bin,
            &args,
            stall_timeout,
            "Docker",
            image_ref,
            service,
            manifest_hint,
            progress,
        )
        .await
    }

    pub async fn build_image(
        &self,
        spec: &BuildSpec,
        base_image_manifests: &HashMap<String, crate::engine::RemoteManifestSummary>,
        progress: &BuildProgressHandle,
    ) -> Result<String, String> {
        let context = spec
            .context
            .to_str()
            .ok_or("Build context path is not valid UTF-8.")?;
        let containerfile = spec
            .containerfile
            .to_str()
            .ok_or("Containerfile path is not valid UTF-8.")?;
        let iidfile = spec
            .iidfile
            .to_str()
            .ok_or("Image ID output path is not valid UTF-8.")?;
        let mut args = vec![
            "build".to_owned(),
            "--pull=false".to_owned(),
            "--add-host=host.docker.internal:127.0.0.1".to_owned(),
            "--add-host=host.containers.internal:127.0.0.1".to_owned(),
            "--file".to_owned(),
            containerfile.to_owned(),
            "--tag".to_owned(),
            spec.tag.clone(),
            "--iidfile".to_owned(),
            iidfile.to_owned(),
        ];
        if let Some(target) = &spec.target {
            args.push("--target".to_owned());
            args.push(target.clone());
        }
        for (k, v) in &spec.build_args {
            args.push("--build-arg".to_owned());
            args.push(format!("{k}={v}"));
        }
        args.push(context.to_owned());
        builder::run_build_command(
            &self.bin,
            &args,
            &[("DOCKER_BUILDKIT", "1"), ("BUILDKIT_PROGRESS", "plain")],
            &spec.iidfile,
            "Docker",
            base_image_manifests,
            progress,
        )
        .await
    }

    pub async fn list_containers(
        &self,
        name_filter: Option<&str>,
    ) -> Result<Vec<ContainerSummary>, String> {
        let filter_arg = name_filter.map(|f| format!("name={f}"));
        let mut args: Vec<&str> = vec!["ps", "--all", "--no-trunc"];
        if let Some(ref f) = filter_arg {
            args.push("--filter");
            args.push(f);
        }
        args.extend(["--format", "{{json .}}"]);
        let output = runtime::run(&self.bin, &args).await?;
        parse_docker_ps(&output.stdout)
    }

    pub async fn inspect_container_raw(&self, id_or_name: &str) -> Result<Vec<u8>, String> {
        let output = runtime::run(&self.bin, &["inspect", id_or_name]).await?;
        Ok(output.stdout)
    }

    pub async fn container_stats(
        &self,
        container_ids: &[String],
    ) -> Result<HashMap<String, ContainerStats>, String> {
        if container_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut args: Vec<&str> = vec![
            "stats",
            "--no-stream",
            "--no-trunc",
            "--format",
            "{{json .}}",
        ];
        args.extend(container_ids.iter().map(String::as_str));
        let output = runtime::run(&self.bin, &args).await?;
        parse_docker_stats(&output.stdout)
    }

    pub async fn stop_container(&self, id: &str, timeout_secs: u32) -> Result<(), String> {
        let secs = timeout_secs.to_string();
        let cmd_timeout = Duration::from_secs(u64::from(timeout_secs).saturating_add(15));
        runtime::run_with_timeout(&self.bin, &["stop", "--time", &secs, id], cmd_timeout)
            .await
            .map(|_| ())
    }

    pub async fn restart_container(&self, id: &str, timeout_secs: u32) -> Result<(), String> {
        let secs = timeout_secs.to_string();
        let cmd_timeout = Duration::from_secs(u64::from(timeout_secs).saturating_add(15));
        runtime::run_with_timeout(&self.bin, &["restart", "--time", &secs, id], cmd_timeout)
            .await
            .map(|_| ())
    }

    pub async fn remove_container(&self, id: &str, force: bool) -> Result<(), String> {
        // Docker `rm` does not accept `--time`; `-f` stops & removes directly.
        let args: &[&str] = if force {
            &["rm", "-f", id]
        } else {
            &["rm", id]
        };
        runtime::run(&self.bin, args).await.map(|_| ())
    }

    pub async fn container_logs(&self, id: &str, tail: u32) -> Result<String, String> {
        read_bounded_logs(&self.bin, id, tail, "Docker").await
    }

    pub async fn exec_command(&self, id: &str, args: &[&str]) -> Result<Output, String> {
        let mut cmd = Vec::with_capacity(args.len() + 2);
        cmd.push("exec");
        cmd.push(id);
        cmd.extend_from_slice(args);
        runtime::run(&self.bin, &cmd).await
    }

    pub async fn volume_list(&self, name_filter: Option<&str>) -> Result<Vec<String>, String> {
        let filter_arg = name_filter.map(|f| format!("name={f}"));
        let mut args: Vec<&str> = vec!["volume", "ls"];
        if let Some(ref f) = filter_arg {
            args.push("--filter");
            args.push(f);
        }
        args.extend(["--format", "{{.Name}}"]);
        let output = runtime::run(&self.bin, &args).await?;
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect())
    }

    pub async fn volume_list_detailed(&self) -> Result<Vec<VolumeInspect>, String> {
        let output = runtime::run(&self.bin, &["volume", "ls", "--format", "{{json .}}"]).await?;
        parse_docker_volumes_detailed(&output.stdout)
    }

    pub async fn volume_sizes(&self) -> Result<HashMap<String, u64>, String> {
        let output =
            runtime::run_with_timeout(&self.bin, &["system", "df", "-v"], Duration::from_secs(30))
                .await?;
        crate::engine::parse_system_df_volume_sizes(&output.stdout, "Docker")
    }

    pub async fn volume_inspect(&self, name: &str) -> Result<VolumeInspect, String> {
        let output = runtime::run(&self.bin, &["volume", "inspect", name]).await?;
        parse_docker_volume_inspect(&output.stdout, name)
    }

    pub async fn volume_create(
        &self,
        name: &str,
        labels: &BTreeMap<String, String>,
    ) -> Result<(), String> {
        let mut args = vec!["volume".to_owned(), "create".to_owned()];
        for (k, v) in labels {
            args.push("--label".to_owned());
            args.push(format!("{k}={v}"));
        }
        args.push(name.to_owned());
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        runtime::run(&self.bin, &refs).await.map(|_| ())
    }

    pub async fn volume_remove(&self, name: &str) -> Result<(), String> {
        runtime::run(&self.bin, &["volume", "rm", name])
            .await
            .map(|_| ())
    }

    /// Resolves a tiny cached Alpine helper image for Docker volume tar
    /// transfers, pulling `alpine:3.21` only if neither helper image is cached.
    async fn ensure_volume_helper_image(&self) -> Result<&'static str, String> {
        if self.image_exists(DOCKER_VOLUME_HELPER_IMAGE).await? {
            return Ok(DOCKER_VOLUME_HELPER_IMAGE);
        }
        if self.image_exists(DOCKER_VOLUME_HELPER_FALLBACK).await? {
            return Ok(DOCKER_VOLUME_HELPER_FALLBACK);
        }
        self.pull_image(DOCKER_VOLUME_HELPER_IMAGE, HELPER_PULL_TIMEOUT)
            .await
            .map_err(|err| {
                format!(
                    "Docker volume backup/restore requires the tiny helper image \
                     {DOCKER_VOLUME_HELPER_IMAGE}, which is not cached locally and could not be \
                     pulled. Connect to the internet once or pull it manually. {err}"
                )
            })?;
        Ok(DOCKER_VOLUME_HELPER_IMAGE)
    }

    /// Exports a Docker named volume as a standard POSIX tar stream preserving
    /// container-relative numeric UIDs/GIDs and permissions.
    pub async fn volume_export(
        &self,
        name: &str,
        destination: &Path,
        timeout: Duration,
        max_bytes: Option<u64>,
    ) -> Result<(), String> {
        self.volume_export_cancellable(name, destination, timeout, max_bytes, None)
            .await
    }

    /// Like [`Self::volume_export`], aborting the helper container promptly when
    /// `cancel` is triggered.
    pub async fn volume_export_cancellable(
        &self,
        name: &str,
        destination: &Path,
        timeout: Duration,
        max_bytes: Option<u64>,
        cancel: Option<&crate::CancelToken>,
    ) -> Result<(), String> {
        if cancel.is_some_and(crate::CancelToken::is_cancelled) {
            return Err(runtime::BACKUP_EXPORT_CANCELLED.to_owned());
        }
        let helper = self.ensure_volume_helper_image().await?;
        if cancel.is_some_and(crate::CancelToken::is_cancelled) {
            return Err(runtime::BACKUP_EXPORT_CANCELLED.to_owned());
        }
        let container_name = format!("pockets-vol-export-{}", uuid::Uuid::new_v4().simple());
        let mount = format!("{name}:/vol:ro");
        let res = runtime::run_to_file_cancellable(
            &self.bin,
            &[
                "run",
                "--rm",
                "--name",
                &container_name,
                "--network=none",
                "--read-only",
                "--memory=256m",
                "--pids-limit=32",
                "--cap-drop=ALL",
                "--cap-add=DAC_READ_SEARCH",
                "--cap-add=DAC_OVERRIDE",
                "--security-opt=no-new-privileges",
                "--volume",
                &mount,
                helper,
                "tar",
                "--numeric-owner",
                "-cf",
                "-",
                "-C",
                "/vol",
                ".",
            ],
            destination,
            timeout,
            max_bytes,
            cancel,
        )
        .await;
        if res.is_err() {
            // Killing the `docker run` CLI disconnects stdout, but force-removing
            // the named ephemeral helper ensures the daemon stops it immediately.
            let _ = runtime::run(&self.bin, &["rm", "-f", &container_name]).await;
        }
        res
    }

    /// Imports a POSIX tar stream into a Docker named volume preserving
    /// container-relative numeric UIDs/GIDs and permissions.
    pub async fn volume_import(
        &self,
        name: &str,
        source: &Path,
        timeout: Duration,
    ) -> Result<(), String> {
        let helper = self.ensure_volume_helper_image().await?;
        let mount = format!("{name}:/vol:rw");
        runtime::run_from_file(
            &self.bin,
            &[
                "run",
                "--rm",
                "-i",
                "--network=none",
                "--read-only",
                "--memory=256m",
                "--pids-limit=32",
                "--cap-drop=ALL",
                "--cap-add=CHOWN",
                "--cap-add=FOWNER",
                "--cap-add=DAC_OVERRIDE",
                "--security-opt=no-new-privileges",
                "--volume",
                &mount,
                helper,
                "tar",
                "--numeric-owner",
                "-xf",
                "-",
                "-C",
                "/vol",
            ],
            source,
            timeout,
        )
        .await
    }

    pub async fn network_list(&self, name_filter: Option<&str>) -> Result<Vec<String>, String> {
        let filter_arg = name_filter.map(|f| format!("name={f}"));
        let mut args: Vec<&str> = vec!["network", "ls"];
        if let Some(ref f) = filter_arg {
            args.push("--filter");
            args.push(f);
        }
        args.extend(["--format", "{{.Name}}"]);
        let output = runtime::run(&self.bin, &args).await?;
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect())
    }

    pub async fn network_inspect(&self, name: &str) -> Result<NetworkInspect, String> {
        let output = runtime::run(&self.bin, &["network", "inspect", name]).await?;
        parse_docker_network_inspect(&output.stdout, name)
    }

    pub async fn network_create(&self, spec: &NetworkCreateSpec) -> Result<(), String> {
        let mut args = vec![
            "network".to_owned(),
            "create".to_owned(),
            "--driver".to_owned(),
            "bridge".to_owned(),
        ];
        if spec.internal {
            args.push("--internal".to_owned());
        }
        // Note: Docker does not support `--disable-dns`.
        for (k, v) in &spec.labels {
            args.push("--label".to_owned());
            args.push(format!("{k}={v}"));
        }
        args.push(spec.name.clone());
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        runtime::run(&self.bin, &refs).await.map(|_| ())
    }

    pub async fn network_connect(&self, network: &str, container: &str) -> Result<(), String> {
        runtime::run(&self.bin, &["network", "connect", network, container])
            .await
            .map(|_| ())
    }

    pub async fn network_remove(&self, name: &str) -> Result<(), String> {
        runtime::run(&self.bin, &["network", "rm", name])
            .await
            .map(|_| ())
    }

    /// Provisions a dual-homed preview HTTPS egress gateway on Docker:
    /// `docker create` on `bridge` -> `docker network connect <internal>` -> `docker start`.
    pub async fn start_dual_network_gateway(
        &self,
        spec: &DualNetworkGatewaySpec,
    ) -> Result<(), String> {
        let subnet = spec.internal_subnet.as_deref().ok_or(
            "Docker did not report an IPv4 subnet for the isolated HTTPS gateway network.",
        )?;
        let mut create_args: Vec<&str> = vec![
            "create",
            "--pull=never",
            "--name",
            &spec.container_name,
            "--label",
            &spec.ownership_label,
            "--network",
            "bridge",
        ];
        if spec.ingress_target.is_some() {
            create_args.extend(["--publish", "127.0.0.1:0:3138"]);
        }
        create_args.extend([
            "--memory=192m",
            "--pids-limit=64",
            "--read-only",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges",
            "--user=1000:1000",
            &spec.image,
            "node",
            "-e",
            &spec.gateway_script,
            &spec.hosts_json,
            subnet,
        ]);
        if let Some(target) = spec.ingress_target.as_deref() {
            create_args.push(target);
        }
        if !runtime::run_private(&self.bin, &create_args, None).await {
            return Err("Docker could not create the HTTPS gateway container. Check that Docker's default bridge network is available.".into());
        }
        if let Err(err) = self
            .network_connect(&spec.internal_network, &spec.container_name)
            .await
        {
            let _ = self.remove_container(&spec.container_name, true).await;
            return Err(format!(
                "Docker could not connect the HTTPS gateway to the isolated preview bridge: {err}"
            ));
        }
        if !runtime::run_private(&self.bin, &["start", &spec.container_name], None).await {
            let _ = self.remove_container(&spec.container_name, true).await;
            return Err("Docker could not start the HTTPS gateway container.".into());
        }
        Ok(())
    }

    /// Launches a container on Docker, passing runtime secrets and plain
    /// variables through an ephemeral `0600` `--env-file` staged in
    /// `staging_dir` and deleted immediately upon exit or cancellation.
    pub async fn run_with_ephemeral_env_file(
        &self,
        mut base_args: Vec<String>,
        values: &BTreeMap<String, String>,
        staging_dir: &Path,
    ) -> Result<(), String> {
        if values.is_empty() {
            let refs: Vec<&str> = base_args.iter().map(String::as_str).collect();
            return runtime::run(&self.bin, &refs).await.map(|_| ());
        }
        for (k, v) in values {
            if k.contains('\n') || k.contains('\r') || k.contains('=') {
                return Err(format!("Invalid runtime variable name {k:?}."));
            }
            if v.contains('\n') || v.contains('\r') {
                return Err(format!(
                    "Runtime variable {k} contains a newline, which is not supported by Docker \
                     --env-file delivery."
                ));
            }
        }

        let env_path = write_ephemeral_env_file(staging_dir, values)?;
        let _cleanup_guard = EphemeralEnvFileGuard(env_path.clone());
        let env_arg = env_path
            .to_str()
            .ok_or("Temporary environment file path is not valid UTF-8.")?
            .to_owned();

        // Splice `--env-file <path>` immediately after `"run"` or `"create"`.
        if matches!(
            base_args.first().map(String::as_str),
            Some("run" | "create")
        ) {
            base_args.splice(1..1, ["--env-file".to_owned(), env_arg]);
        } else {
            return Err(
                "Internal error: Docker launch args must begin with `run` or `create`.".into(),
            );
        }

        let refs: Vec<&str> = base_args.iter().map(String::as_str).collect();
        if runtime::run_private(&self.bin, &refs, None).await {
            Ok(())
        } else {
            Err("Docker could not launch the container with its runtime variables. Check Docker and try again.".into())
        }
    }

    pub async fn inventory_pockets_resources(&self) -> EngineInventory {
        let mut inv = EngineInventory {
            engine: Some(EngineKind::Docker),
            ..Default::default()
        };
        let Ok(containers) = self.list_containers(None).await else {
            return inv;
        };
        inv.engine_reachable = true;
        for c in containers {
            let name = c.names.first().cloned().unwrap_or_else(|| c.id.clone());
            let clean = name.trim_start_matches('/').to_owned();
            if c.label(OWNERSHIP_LABEL).is_some()
                || clean.starts_with("pockets-project-")
                || clean.starts_with("pockets-preview-")
                || clean.starts_with("pockets-egress-")
                || clean == pocket::CONTAINER_NAME
            {
                inv.pockets_containers.push(clean);
            } else {
                inv.other_containers.push(clean);
            }
        }
        if let Ok(vols) = self.volume_list(None).await {
            for v in vols {
                let is_ours = v.starts_with("pockets-project-")
                    || v.starts_with("pockets-preview-")
                    || v.starts_with("pockets-nas-")
                    || v == "pockets-hello-pocket-data"
                    || self
                        .volume_inspect(&v)
                        .await
                        .ok()
                        .is_some_and(|meta| meta.labels.contains_key(OWNERSHIP_LABEL));
                if is_ours {
                    inv.pockets_volumes.push(v);
                } else {
                    inv.other_volumes.push(v);
                }
            }
        }
        if let Ok(nets) = self.network_list(None).await {
            for n in nets {
                if n == "pockets-preview"
                    || n.starts_with("pockets-offline-")
                    || n.starts_with("pockets-egress-net-")
                    || n.starts_with("pockets-net-")
                {
                    inv.pockets_networks.push(n);
                }
            }
        }
        if let Ok(out) = runtime::run(
            &self.bin,
            &["images", "--format", "{{.Repository}}:{{.Tag}}"],
        )
        .await
        {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                let img = line.trim();
                if img.contains("pockets-managed-") || img.contains("pockets-hello") {
                    inv.pockets_images.push(img.to_owned());
                }
            }
        }
        inv
    }
}

struct EphemeralEnvFileGuard(PathBuf);

impl Drop for EphemeralEnvFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn write_ephemeral_env_file(
    staging_dir: &Path,
    values: &BTreeMap<String, String>,
) -> Result<PathBuf, String> {
    use std::io::Write;
    #[cfg(unix)]
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    std::fs::create_dir_all(staging_dir)
        .map_err(|err| format!("Could not prepare private runtime staging directory: {err}"))?;
    #[cfg(unix)]
    {
        let _ = std::fs::set_permissions(staging_dir, std::fs::Permissions::from_mode(0o700));
    }

    let path = staging_dir.join(format!(
        ".pockets-env-{}-{}.tmp",
        std::process::id(),
        Uuid::new_v4().simple()
    ));
    let mut opts = std::fs::OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts
        .open(&path)
        .map_err(|err| format!("Could not stage runtime environment file: {err}"))?;
    for (k, v) in values {
        if let Err(err) = writeln!(file, "{k}={v}") {
            let _ = std::fs::remove_file(&path);
            return Err(format!("Could not write runtime environment file: {err}"));
        }
    }
    if let Err(err) = file.sync_all() {
        let _ = std::fs::remove_file(&path);
        return Err(format!("Could not flush runtime environment file: {err}"));
    }
    Ok(path)
}

// ---------------------------------------------------------------------------
// Docker discovery, context validation, and provider detection
// ---------------------------------------------------------------------------

pub fn find_all_docker() -> Vec<PathBuf> {
    runtime::all_executables(&docker_candidate_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ))
}

fn docker_candidate_paths(path_env: &OsStr) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    for dir in std::env::split_paths(path_env) {
        let candidate = dir.join(DOCKER_EXE);
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }
    if let Some(home) = crate::fs_browser::user_home_dir() {
        let orb = home.join(".orbstack").join("bin").join(DOCKER_EXE);
        if !candidates.contains(&orb) {
            candidates.push(orb);
        }
    }
    for known in KNOWN_DOCKER_LOCATIONS {
        let candidate = PathBuf::from(known);
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }
    candidates
}

pub fn missing_docker_message() -> String {
    #[cfg(target_os = "macos")]
    {
        "Docker was not found on this Mac. Install a compatible local Docker provider \
         (such as OrbStack, Colima, or Docker Desktop) or use Podman."
            .to_owned()
    }
    #[cfg(not(target_os = "macos"))]
    {
        "Docker was not found on this computer. Install Docker Engine via your package manager \
         or use Podman."
            .to_owned()
    }
}

pub async fn detect_docker() -> EngineDetection {
    let executables = find_all_docker();
    if executables.is_empty() {
        return EngineDetection {
            engine: EngineKind::Docker,
            state: RuntimeState::Missing,
            message: missing_docker_message(),
            identity: None,
            capabilities: RuntimeCapabilities::empty(EngineKind::Docker),
            warnings: Vec::new(),
        };
    }

    let mut first_failure: Option<EngineDetection> = None;
    for bin in executables {
        let report = probe_docker_binary(&bin).await;
        if report.state == RuntimeState::Ready {
            return report;
        }
        if first_failure.is_none() {
            first_failure = Some(report);
        }
    }

    first_failure.unwrap_or_else(|| EngineDetection {
        engine: EngineKind::Docker,
        state: RuntimeState::Missing,
        message: missing_docker_message(),
        identity: None,
        capabilities: RuntimeCapabilities::empty(EngineKind::Docker),
        warnings: Vec::new(),
    })
}

pub(crate) async fn probe_docker_binary(bin: &Path) -> EngineDetection {
    let mut caps = RuntimeCapabilities::empty(EngineKind::Docker);
    // Run `--version` and `context ls` concurrently; inspect the active context
    // before calling `docker info` so we never touch a remote ssh:// or tcp:// daemon.
    let (version_res, ctx_res) = tokio::join!(
        runtime::run(bin, &["--version"]),
        runtime::run(bin, &["context", "ls", "--format", "{{json .}}"]),
    );

    let version = match version_res {
        Ok(output) => runtime::parse_version(&output.stdout),
        Err(err) => {
            return EngineDetection {
                engine: EngineKind::Docker,
                state: RuntimeState::Unavailable,
                message: format!("Docker at {} could not be run. {err}", bin.display()),
                identity: None,
                capabilities: caps,
                warnings: Vec::new(),
            };
        }
    };
    caps.version = version.clone();

    let active_ctx = ctx_res
        .ok()
        .and_then(|out| parse_active_docker_context(&out.stdout));

    if let Some(ref ctx) = active_ctx {
        if !crate::engine::is_local_endpoint(&ctx.docker_endpoint) {
            return EngineDetection {
                engine: EngineKind::Docker,
                state: RuntimeState::Unavailable,
                message: format!(
                    "Active Docker context {:?} points to a remote endpoint ({}). Pockets \
                     currently supports local Docker engines and local VM providers only.",
                    ctx.name, ctx.docker_endpoint
                ),
                identity: None,
                capabilities: caps,
                warnings: Vec::new(),
            };
        }
    }

    // Also inspect DOCKER_HOST if set explicitly in the environment.
    if let Ok(docker_host) = std::env::var("DOCKER_HOST") {
        if !docker_host.trim().is_empty() && !crate::engine::is_local_endpoint(&docker_host) {
            return EngineDetection {
                engine: EngineKind::Docker,
                state: RuntimeState::Unavailable,
                message: format!(
                    "DOCKER_HOST points to a remote endpoint ({docker_host}). Pockets currently \
                     supports local Docker engines and local VM providers only."
                ),
                identity: None,
                capabilities: caps,
                warnings: Vec::new(),
            };
        }
    }

    let info_output = match runtime::run(bin, &["info", "--format", "{{json .}}"]).await {
        Ok(output) => output,
        Err(err) => {
            let label = version
                .as_deref()
                .map(|v| format!("Docker {v}"))
                .unwrap_or_else(|| "Docker".to_owned());
            let provider_hint = active_ctx
                .as_ref()
                .and_then(|c| classify_docker_provider(Some(c), None))
                .map(|p| format!(" ({p})"))
                .unwrap_or_default();
            return EngineDetection {
                engine: EngineKind::Docker,
                state: RuntimeState::Unavailable,
                message: format!(
                    "{label}{provider_hint} is installed but the Docker daemon is not running. \
                     Start your Docker runtime and try again. {err}"
                ),
                identity: None,
                capabilities: caps,
                warnings: Vec::new(),
            };
        }
    };

    let info = match parse_docker_info(&info_output.stdout) {
        Some(info) if !info.server_version.is_empty() && !info.id.is_empty() => info,
        _ => {
            return EngineDetection {
                engine: EngineKind::Docker,
                state: RuntimeState::Unavailable,
                message: "Docker is installed but did not report a running daemon instance ID."
                    .to_owned(),
                identity: None,
                capabilities: caps,
                warnings: Vec::new(),
            };
        }
    };

    caps.version = Some(info.server_version.clone());
    caps.cpu_cores = info.ncpu;
    caps.memory_bytes = info.mem_total;
    caps.rootless = Some(info.rootless);
    caps.secrets_mode = SecretsDeliveryMode::EphemeralEnvFile;
    caps.native_volume_transfer = false;
    // Fail closed until Docker `--internal` loopback publishing is verified on
    // this daemon (Phase 1 security parity rule).
    caps.offline_internal_loopback_supported = false;

    let provider = classify_docker_provider(active_ctx.as_ref(), Some(&info));
    let identity = RuntimeIdentity {
        engine: EngineKind::Docker,
        instance_id: Some(info.id),
        provider,
        context: active_ctx.as_ref().map(|c| c.name.clone()),
        endpoint: active_ctx
            .as_ref()
            .map(|c| c.docker_endpoint.clone())
            .filter(|s| !s.is_empty()),
        binary_path: bin.to_path_buf(),
    };

    let mut warnings = Vec::new();
    if !info.rootless && !cfg!(target_os = "macos") {
        warnings.push(
            "Docker Engine is running rootful. Container processes still run with dropped \
             capabilities and no-new-privileges, and runtime secrets are delivered via an \
             ephemeral 0600 env-file."
                .to_owned(),
        );
    }

    let provider_label = identity.display_provider();
    EngineDetection {
        engine: EngineKind::Docker,
        state: RuntimeState::Ready,
        message: format!(
            "{provider_label} (Docker {}) is ready.",
            info.server_version
        ),
        identity: Some(identity),
        capabilities: caps,
        warnings,
    }
}

// ---------------------------------------------------------------------------
// Docker JSON / NDJSON / human-unit parsers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
struct DockerContextRow {
    #[serde(rename = "Name", default)]
    name: String,
    #[serde(rename = "Current", default)]
    current: bool,
    #[serde(rename = "Description", default)]
    description: String,
    #[serde(rename = "DockerEndpoint", default)]
    docker_endpoint: String,
}

fn parse_active_docker_context(stdout: &[u8]) -> Option<DockerContextRow> {
    let text = String::from_utf8_lossy(stdout);
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(row) = serde_json::from_str::<DockerContextRow>(line) {
            if row.current {
                return Some(row);
            }
        }
    }
    None
}

struct DockerInfoSummary {
    id: String,
    server_version: String,
    ncpu: Option<u32>,
    mem_total: Option<u64>,
    operating_system: String,
    name: String,
    rootless: bool,
}

fn parse_docker_info(stdout: &[u8]) -> Option<DockerInfoSummary> {
    let v: serde_json::Value = serde_json::from_slice(stdout).ok()?;
    let id = v.get("ID")?.as_str()?.trim().to_owned();
    let server_version = v
        .get("ServerVersion")
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .trim()
        .to_owned();
    let ncpu = v
        .get("NCPU")
        .and_then(|c| c.as_u64())
        .and_then(|c| u32::try_from(c).ok())
        .filter(|&c| c > 0);
    let mem_total = v
        .get("MemTotal")
        .and_then(|m| m.as_u64())
        .filter(|&m| m > 0);
    let operating_system = v
        .get("OperatingSystem")
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_owned();
    let name = v
        .get("Name")
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_owned();
    let rootless = v
        .get("SecurityOptions")
        .and_then(|s| s.as_array())
        .is_some_and(|arr| {
            arr.iter()
                .filter_map(|item| item.as_str())
                .any(|opt| opt.eq_ignore_ascii_case("name=rootless") || opt == "rootless")
        });
    Some(DockerInfoSummary {
        id,
        server_version,
        ncpu,
        mem_total,
        operating_system,
        name,
        rootless,
    })
}

fn classify_docker_provider(
    ctx: Option<&DockerContextRow>,
    info: Option<&DockerInfoSummary>,
) -> Option<String> {
    let haystack = format!(
        "{} {} {} {} {}",
        ctx.map(|c| c.name.as_str()).unwrap_or(""),
        ctx.map(|c| c.description.as_str()).unwrap_or(""),
        ctx.map(|c| c.docker_endpoint.as_str()).unwrap_or(""),
        info.map(|i| i.operating_system.as_str()).unwrap_or(""),
        info.map(|i| i.name.as_str()).unwrap_or(""),
    )
    .to_ascii_lowercase();

    if haystack.contains("orbstack") {
        Some("orbstack".to_owned())
    } else if haystack.contains("colima") {
        Some("colima".to_owned())
    } else if haystack.contains("rancher") {
        Some("rancher-desktop".to_owned())
    } else if haystack.contains("docker desktop") || haystack.contains("desktop-linux") {
        Some("docker-desktop".to_owned())
    } else if info.is_some() {
        Some("docker-engine".to_owned())
    } else {
        None
    }
}

#[derive(Deserialize)]
struct DockerPsRow {
    #[serde(rename = "ID")]
    id: String,
    #[serde(rename = "Names", default)]
    names: String,
    #[serde(rename = "Labels", default)]
    labels: String,
    #[serde(rename = "State", default)]
    state: String,
}

pub(crate) fn parse_docker_ps(stdout: &[u8]) -> Result<Vec<ContainerSummary>, String> {
    let text = String::from_utf8_lossy(stdout);
    let mut rows = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let row: DockerPsRow = serde_json::from_str(line)
            .map_err(|err| format!("could not parse `docker ps` output: {err}"))?;
        let names = row
            .names
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        let labels = parse_docker_label_string(&row.labels);
        rows.push(ContainerSummary {
            id: row.id,
            names,
            labels,
            state: row.state.to_ascii_lowercase(),
        });
    }
    Ok(rows)
}

/// Parses Docker's comma-delimited `Labels` string from `docker ps --format '{{json .}}'`,
/// preserving JSON or comma-containing values cleanly where possible (best-effort
/// on keys matching standard Docker label characters `[A-Za-z0-9._-]`).
pub(crate) fn parse_docker_label_string(raw: &str) -> HashMap<String, String> {
    let mut labels = HashMap::new();
    if raw.trim().is_empty() {
        return labels;
    }
    for segment in raw.split(',') {
        if let Some((key, val)) = segment.split_once('=') {
            let key = key.trim();
            if !key.is_empty() {
                labels.insert(key.to_owned(), val.to_owned());
            }
        }
    }
    labels
}

pub(crate) fn parse_docker_stats(stdout: &[u8]) -> Result<HashMap<String, ContainerStats>, String> {
    let text = String::from_utf8_lossy(stdout);
    let mut samples = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let value: serde_json::Value = serde_json::from_str(line)
            .map_err(|err| format!("could not parse `docker stats` output: {err}"))?;
        let id = value
            .get("ID")
            .or_else(|| value.get("Container"))
            .and_then(serde_json::Value::as_str)
            .filter(|id| pocket::is_safe_container_id(id))
            .ok_or("`docker stats` output carries a row without a usable ID")?;
        let cpu_percent = value
            .get("CPUPerc")
            .and_then(serde_json::Value::as_str)
            .and_then(parse_percent_string);
        let mem_usage_raw = value.get("MemUsage").and_then(serde_json::Value::as_str);
        let memory_bytes = mem_usage_raw
            .and_then(|s| s.split('/').next())
            .and_then(parse_human_bytes);
        let memory_limit_bytes = mem_usage_raw
            .and_then(|s| s.split('/').nth(1))
            .and_then(parse_human_bytes)
            .filter(|&v| v > 0);
        samples.insert(
            id.to_owned(),
            ContainerStats {
                cpu_percent,
                memory_bytes,
                memory_limit_bytes,
            },
        );
    }
    Ok(samples)
}

pub(crate) fn parse_percent_string(raw: &str) -> Option<f64> {
    let trimmed = raw.trim().strip_suffix('%')?.trim();
    let val: f64 = trimmed.parse().ok()?;
    (val.is_finite() && val >= 0.0).then_some(val)
}

pub(crate) fn parse_human_bytes(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let split_idx = trimmed
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(trimmed.len());
    let num: f64 = trimmed[..split_idx].trim().parse().ok()?;
    if !num.is_finite() || num < 0.0 {
        return None;
    }
    let unit = trimmed[split_idx..].trim();
    let mult: f64 = match unit {
        "" | "B" | "b" => 1.0,
        "KiB" => 1024.0,
        "MiB" => 1024.0 * 1024.0,
        "GiB" => 1024.0 * 1024.0 * 1024.0,
        "TiB" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        "kB" | "KB" => 1_000.0,
        "MB" => 1_000_000.0,
        "GB" => 1_000_000_000.0,
        "TB" => 1_000_000_000_000.0,
        _ => return None,
    };
    let bytes = num * mult;
    if bytes.is_finite() && bytes >= 0.0 && bytes < u64::MAX as f64 {
        Some(bytes.round() as u64)
    } else {
        None
    }
}

#[derive(Deserialize)]
struct DockerVolumeListRow {
    #[serde(rename = "Name", default)]
    name: String,
    #[serde(rename = "Labels", default)]
    labels: String,
}

pub(crate) fn parse_docker_volumes_detailed(stdout: &[u8]) -> Result<Vec<VolumeInspect>, String> {
    let text = String::from_utf8_lossy(stdout);
    let mut volumes = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let row: DockerVolumeListRow = serde_json::from_str(trimmed)
            .map_err(|err| format!("could not parse `docker volume ls` output: {err}"))?;
        if row.name.is_empty() {
            continue;
        }
        let labels = parse_docker_label_string(&row.labels).into_iter().collect();
        volumes.push(VolumeInspect {
            name: row.name,
            labels,
        });
    }
    Ok(volumes)
}

#[derive(Deserialize)]
struct DockerVolumeInspectEntry {
    #[serde(rename = "Name", default)]
    name: String,
    #[serde(rename = "Labels", default)]
    labels: Option<BTreeMap<String, String>>,
}

fn parse_docker_volume_inspect(stdout: &[u8], expected: &str) -> Result<VolumeInspect, String> {
    let entries: Vec<DockerVolumeInspectEntry> = serde_json::from_slice(stdout)
        .map_err(|err| format!("could not parse `docker volume inspect` output: {err}"))?;
    let [entry]: [DockerVolumeInspectEntry; 1] = entries.try_into().map_err(|_| {
        format!("`docker volume inspect` did not return a single result for {expected}")
    })?;
    Ok(VolumeInspect {
        name: if entry.name.is_empty() {
            expected.to_owned()
        } else {
            entry.name
        },
        labels: entry.labels.unwrap_or_default(),
    })
}

#[derive(Deserialize)]
struct DockerNetworkInspectEntry {
    #[serde(rename = "Id", default)]
    id: String,
    #[serde(rename = "Name", default)]
    name: String,
    #[serde(rename = "Driver", default)]
    driver: String,
    #[serde(rename = "Internal", default)]
    internal: bool,
    #[serde(rename = "Labels", default)]
    labels: Option<BTreeMap<String, String>>,
    #[serde(rename = "IPAM", default)]
    ipam: Option<DockerIpam>,
}

#[derive(Deserialize)]
struct DockerIpam {
    #[serde(rename = "Config", default)]
    config: Option<Vec<DockerIpamConfig>>,
}

#[derive(Deserialize)]
struct DockerIpamConfig {
    #[serde(rename = "Subnet", default)]
    subnet: Option<String>,
}

fn parse_docker_network_inspect(stdout: &[u8], expected: &str) -> Result<NetworkInspect, String> {
    let entries: Vec<DockerNetworkInspectEntry> = serde_json::from_slice(stdout)
        .map_err(|err| format!("could not parse `docker network inspect` output: {err}"))?;
    let [entry]: [DockerNetworkInspectEntry; 1] = entries.try_into().map_err(|_| {
        format!("`docker network inspect` did not return a single result for {expected}")
    })?;
    let ipv4_subnets = entry
        .ipam
        .and_then(|ipam| ipam.config)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|cfg| cfg.subnet)
        .filter(|s| !s.contains(':'))
        .collect();
    Ok(NetworkInspect {
        id: entry.id,
        name: entry.name,
        driver: entry.driver,
        internal: entry.internal,
        dns_enabled: None,
        labels: entry.labels.unwrap_or_default(),
        ipv4_subnets,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_fake_docker(dir: &Path, body: &str) -> PathBuf {
        let bin = dir.join("docker");
        std::fs::write(&bin, format!("#!/bin/sh\n{body}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        bin
    }

    #[test]
    fn parses_docker_ps_ndjson_and_labels() {
        let raw = concat!(
            r#"{"ID":"a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2","Names":"pockets-hello-pocket","Labels":"dev.pockets.managed=hello-pocket,other=1","State":"running"}"#,
            "\n",
            r#"{"ID":"b1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2","Names":"foreign","Labels":"","State":"exited"}"#,
            "\n"
        );
        let rows = parse_docker_ps(raw.as_bytes()).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].has_name("pockets-hello-pocket"));
        assert_eq!(rows[0].label(OWNERSHIP_LABEL), Some("hello-pocket"));
        assert_eq!(rows[0].state, "running");
        assert_eq!(rows[1].state, "exited");
    }

    #[test]
    fn parses_docker_stats_human_units_and_percent() {
        let id = "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2";
        let raw = format!(r#"{{"ID":"{id}","CPUPerc":"12.50%","MemUsage":"25.5MiB / 512MiB"}}"#);
        let stats = parse_docker_stats(raw.as_bytes()).unwrap();
        let sample = stats.get(id).unwrap();
        assert_eq!(sample.cpu_percent, Some(12.5));
        assert_eq!(sample.memory_bytes, Some((25.5 * 1024.0 * 1024.0) as u64));
        assert_eq!(sample.memory_limit_bytes, Some(512 * 1024 * 1024));
        assert_eq!(
            parse_human_bytes("1.5GiB"),
            Some((1.5 * 1024.0 * 1024.0 * 1024.0) as u64)
        );
        assert_eq!(parse_human_bytes("500kB"), Some(500_000));
        assert_eq!(parse_percent_string("0.00%"), Some(0.0));
        assert_eq!(parse_percent_string("--"), None);
    }

    #[tokio::test]
    async fn docker_probe_rejects_remote_ssh_context() {
        let dir = tempfile::tempdir().unwrap();
        let bin = write_fake_docker(
            dir.path(),
            r#"
if [ "$1" = "--version" ]; then
  echo "Docker version 29.4.0, build 9d7ad9f"
  exit 0
fi
if [ "$1" = "context" ] && [ "$2" = "ls" ]; then
  echo '{"Current":true,"Description":"Remote","DockerEndpoint":"ssh://ubuntu@prod","Name":"remote-prod"}'
  exit 0
fi
exit 1
"#,
        );
        let report = probe_docker_binary(&bin).await;
        assert_eq!(report.state, RuntimeState::Unavailable);
        assert!(report.message.contains("remote endpoint"));
    }

    #[tokio::test]
    async fn docker_probe_extracts_instance_id_and_provider() {
        let dir = tempfile::tempdir().unwrap();
        let bin = write_fake_docker(
            dir.path(),
            r#"
if [ "$1" = "--version" ]; then
  echo "Docker version 29.4.0, build 9d7ad9f"
  exit 0
fi
if [ "$1" = "context" ] && [ "$2" = "ls" ]; then
  echo '{"Current":true,"Description":"OrbStack","DockerEndpoint":"unix:///Users/me/.orbstack/run/docker.sock","Name":"orbstack"}'
  exit 0
fi
if [ "$1" = "info" ]; then
  echo '{"ID":"ABCD-1234-EFGH","ServerVersion":"29.4.0","NCPU":8,"MemTotal":8589934592,"OperatingSystem":"OrbStack","Name":"orbstack","SecurityOptions":["name=seccomp"]}'
  exit 0
fi
exit 1
"#,
        );
        let report = probe_docker_binary(&bin).await;
        assert_eq!(report.state, RuntimeState::Ready);
        let id = report.identity.unwrap();
        assert_eq!(id.instance_id.as_deref(), Some("ABCD-1234-EFGH"));
        assert_eq!(id.provider.as_deref(), Some("orbstack"));
        assert_eq!(report.capabilities.cpu_cores, Some(8));
        assert_eq!(report.capabilities.memory_bytes, Some(8_589_934_592));
    }

    #[tokio::test]
    async fn docker_ephemeral_env_file_is_written_0600_and_deleted_after_run() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("tmp");
        let captured = dir.path().join("captured.txt");
        let bin = write_fake_docker(
            dir.path(),
            &format!(
                r#"
envfile=""
while [ $# -gt 0 ]; do
  if [ "$1" = "--env-file" ]; then
    envfile="$2"
    shift 2
    continue
  fi
  shift
done
cat "$envfile" > "{}"
exit 0
"#,
                captured.display()
            ),
        );
        let adapter = DockerAdapter::new(bin);
        let mut vars = BTreeMap::new();
        vars.insert("API_KEY".to_owned(), "super-secret".to_owned());
        adapter
            .run_with_ephemeral_env_file(vec!["run".to_owned(), "img".to_owned()], &vars, &staging)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&captured).unwrap().trim(),
            "API_KEY=super-secret"
        );
        // Temporary env file must be deleted immediately after run.
        let remaining: Vec<_> = std::fs::read_dir(&staging).unwrap().collect();
        assert!(
            remaining.is_empty(),
            "ephemeral env file must be cleaned up"
        );
    }
}
