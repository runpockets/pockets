//! Podman container runtime adapter.
//!
//! Encapsulates all Podman-specific CLI subcommands, flags, JSON schemas,
//! macOS Podman Machine identity inspection, native volume export/import,
//! and Podman stats parsing.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use serde::Deserialize;

use crate::builder::{self, BuildProgressHandle};
use crate::engine::{
    BuildSpec, ContainerStats, ContainerSummary, DualNetworkGatewaySpec, EngineDetection,
    EngineInventory, EngineKind, NetworkCreateSpec, NetworkInspect, RuntimeCapabilities,
    RuntimeIdentity, SecretsDeliveryMode, VolumeInspect,
};
use crate::pocket::{self, OWNERSHIP_LABEL};
use crate::runtime::{self, RuntimeState};

#[derive(Debug, Clone)]
pub struct PodmanAdapter {
    bin: PathBuf,
}

impl PodmanAdapter {
    pub fn new(bin: PathBuf) -> Self {
        Self { bin }
    }

    pub fn binary(&self) -> &Path {
        &self.bin
    }

    pub async fn detect(&self) -> EngineDetection {
        probe_podman_binary(&self.bin).await
    }

    pub async fn image_exists(&self, image_ref: &str) -> Result<bool, String> {
        let qualified = crate::manifest::normalize_podman_image_ref(image_ref);
        if runtime::run(&self.bin, &["image", "exists", qualified.as_ref()])
            .await
            .is_ok()
        {
            return Ok(true);
        }
        if qualified.as_ref() != image_ref {
            return Ok(runtime::run(&self.bin, &["image", "exists", image_ref])
                .await
                .is_ok());
        }
        Ok(false)
    }

    pub async fn pull_image(&self, image_ref: &str, timeout: Duration) -> Result<(), String> {
        let qualified = crate::manifest::normalize_podman_image_ref(image_ref);
        runtime::run_with_timeout(&self.bin, &["pull", qualified.as_ref()], timeout)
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
        let qualified = crate::manifest::normalize_podman_image_ref(image_ref);
        let args = vec!["pull".to_owned(), qualified.as_ref().to_owned()];
        builder::run_pull_command(
            &self.bin,
            &args,
            stall_timeout,
            "Podman",
            qualified.as_ref(),
            service,
            manifest_hint,
            progress,
        )
        .await
    }

    async fn engine_has_unqualified_search_registries(&self) -> Option<bool> {
        let out = runtime::run(&self.bin, &["info", "--format", "json"])
            .await
            .ok()?;
        parse_podman_info(&out.stdout).has_unqualified_search_registries
    }

    /// Keep Podman's registry configuration intact, including mirrors and
    /// blocked registries. Only qualify literal FROM names if the engine
    /// explicitly reports no search registries. Works for local and VM builds.
    pub(crate) async fn prepare_containerfile(
        &self,
        source: &Path,
        output_dir: &Path,
    ) -> Result<Option<TempFileGuard>, String> {
        let Ok(text) = std::fs::read_to_string(source) else {
            return Ok(None);
        };
        let Some(normalized) = normalize_containerfile_from_refs(&text) else {
            return Ok(None);
        };
        if self.engine_has_unqualified_search_registries().await != Some(false) {
            return Ok(None);
        }
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let path = output_dir.join(format!("pockets-{}.Containerfile", uuid::Uuid::new_v4()));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| format!("Could not stage the Podman Containerfile: {e}"))?;
        let guard = TempFileGuard { path };
        file.write_all(normalized.as_bytes())
            .map_err(|e| format!("Could not write the Podman Containerfile: {e}"))?;
        Ok(Some(guard))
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
        let iidfile = spec
            .iidfile
            .to_str()
            .ok_or("Image ID output path is not valid UTF-8.")?;

        let output_dir = spec
            .iidfile
            .parent()
            .ok_or("Missing build output directory.")?;
        let temporary = self
            .prepare_containerfile(&spec.containerfile, output_dir)
            .await?;
        let effective_containerfile = temporary
            .as_ref()
            .map_or(spec.containerfile.as_path(), |file| file.path());
        let containerfile = effective_containerfile
            .to_str()
            .ok_or("Containerfile path is not valid UTF-8.")?;

        let mut args = vec![
            "build".to_owned(),
            "--pull=missing".to_owned(),
            "--http-proxy=false".to_owned(),
            "--network=private".to_owned(),
            "--add-host=host.docker.internal:127.0.0.1".to_owned(),
            "--add-host=host.containers.internal:127.0.0.1".to_owned(),
            "--jobs=1".to_owned(),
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
            &[],
            &spec.iidfile,
            "Podman",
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
        let mut args: Vec<&str> = vec!["ps", "--all"];
        if let Some(ref f) = filter_arg {
            args.push("--filter");
            args.push(f);
        }
        args.extend(["--format", "json"]);
        let output = runtime::run(&self.bin, &args).await?;
        parse_podman_ps(&output.stdout)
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
        parse_podman_stats(&output.stdout)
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
        let args: &[&str] = if force {
            &["rm", "-f", id]
        } else {
            &["rm", id]
        };
        runtime::run(&self.bin, args).await.map(|_| ())
    }

    pub async fn container_logs(&self, id: &str, tail: u32) -> Result<String, String> {
        read_bounded_logs(&self.bin, id, tail, "Podman").await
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
        args.extend(["--format", "json"]);
        let output = runtime::run(&self.bin, &args).await?;
        parse_podman_volume_names(&output.stdout)
    }

    pub async fn volume_list_detailed(&self) -> Result<Vec<VolumeInspect>, String> {
        let output = runtime::run(&self.bin, &["volume", "ls", "--format", "json"]).await?;
        parse_podman_volumes_detailed(&output.stdout)
    }

    pub async fn volume_sizes(&self) -> Result<HashMap<String, u64>, String> {
        let output =
            runtime::run_with_timeout(&self.bin, &["system", "df", "-v"], Duration::from_secs(30))
                .await?;
        crate::engine::parse_system_df_volume_sizes(&output.stdout, "Podman")
    }

    pub async fn volume_inspect(&self, name: &str) -> Result<VolumeInspect, String> {
        let output = runtime::run(&self.bin, &["volume", "inspect", name]).await?;
        parse_podman_volume_inspect(&output.stdout, name)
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

    pub async fn volume_export_cancellable(
        &self,
        name: &str,
        destination: &Path,
        timeout: Duration,
        max_bytes: Option<u64>,
        cancel: Option<&crate::CancelToken>,
    ) -> Result<(), String> {
        runtime::run_to_file_cancellable(
            &self.bin,
            &["volume", "export", name],
            destination,
            timeout,
            max_bytes,
            cancel,
        )
        .await
    }

    pub async fn volume_import(
        &self,
        name: &str,
        source: &Path,
        timeout: Duration,
    ) -> Result<(), String> {
        runtime::run_from_file(&self.bin, &["volume", "import", name, "-"], source, timeout).await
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
        parse_podman_network_inspect(&output.stdout, name)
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
        if spec.disable_dns {
            args.push("--disable-dns".to_owned());
        }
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

    pub async fn start_dual_network_gateway(
        &self,
        spec: &DualNetworkGatewaySpec,
    ) -> Result<(), String> {
        let attachment = format!("{}:interface_name=pockets-in", spec.internal_network);
        let args = [
            "run",
            "--detach",
            "--pull=never",
            "--name",
            &spec.container_name,
            "--label",
            &spec.ownership_label,
            "--network",
            &attachment,
            "--network",
            "podman",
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
        ];
        if !runtime::run_private(&self.bin, &args, None).await {
            return Err("Podman could not start the HTTPS gateway. Check that its standard podman bridge is available.".into());
        }
        Ok(())
    }

    pub async fn run_with_plain_args(&self, args: Vec<String>) -> Result<(), String> {
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        runtime::run(&self.bin, &refs).await.map(|_| ())
    }

    pub async fn inventory_pockets_resources(&self) -> EngineInventory {
        let mut inv = EngineInventory {
            engine: Some(EngineKind::Podman),
            ..Default::default()
        };
        let Ok(containers) = self.list_containers(None).await else {
            return inv;
        };
        // A container-only inventory cannot authorize removing a VM.
        let Ok(vols) = self.volume_list(None).await else {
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
        for v in vols {
            let is_ours = v.starts_with("pockets-project-")
                || v.starts_with("pockets-preview-")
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
        if let Ok(out) = runtime::run(&self.bin, &["secret", "ls", "--format", "{{.Name}}"]).await {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                let name = line.trim();
                if name.starts_with("pockets-runtime-") {
                    inv.pockets_secrets.push(name.to_owned());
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

// ---------------------------------------------------------------------------
// Podman discovery & identity inspection

// Keep the raw machine ID private. The graph root alone is often identical
// on two Linux hosts with the same account name.
pub(crate) fn local_machine_id() -> Option<String> {
    ["/etc/machine-id", "/var/lib/dbus/machine-id"]
        .into_iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .find(|id| !matches!(id.trim(), "" | "uninitialized"))
}

pub(crate) fn native_identity(root: &str, machine: Option<&str>) -> String {
    use sha2::{Digest, Sha256};
    match machine.map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => format!(
            "native-v2:{:x}",
            Sha256::digest(format!("pockets-podman\0{id}\0{root}"))
        ),
        None => format!("native:{root}"),
    }
}

#[test]
fn same_graph_root_on_different_hosts_requires_recovery() {
    let root = "/home/user/.local/share/containers/storage";
    let a = native_identity(root, Some("host-a"));
    assert_ne!(a, native_identity(root, Some("host-b")));
    assert!(!a.contains("host-a"));
    assert_eq!(a, native_identity(root, Some("host-a\n")));
}
// ---------------------------------------------------------------------------

pub async fn detect_podman() -> EngineDetection {
    let executables = runtime::find_all_podman();
    if executables.is_empty() {
        return EngineDetection {
            engine: EngineKind::Podman,
            state: RuntimeState::Missing,
            message: runtime::missing_podman_message(),
            identity: None,
            capabilities: RuntimeCapabilities::empty(EngineKind::Podman),
            warnings: Vec::new(),
        };
    }

    let mut first_failure: Option<EngineDetection> = None;
    for bin in executables {
        let report = probe_podman_binary(&bin).await;
        if report.state == RuntimeState::Ready {
            return report;
        }
        if first_failure.is_none() {
            first_failure = Some(report);
        }
    }

    first_failure.unwrap_or_else(|| EngineDetection {
        engine: EngineKind::Podman,
        state: RuntimeState::Missing,
        message: runtime::missing_podman_message(),
        identity: None,
        capabilities: RuntimeCapabilities::empty(EngineKind::Podman),
        warnings: Vec::new(),
    })
}

pub(crate) async fn probe_podman_binary(bin: &Path) -> EngineDetection {
    let mut caps = RuntimeCapabilities::empty(EngineKind::Podman);
    // Inspect CONTAINER_HOST before running `podman info` so we never touch a
    // remote ssh:// or tcp:// daemon.
    if let Ok(container_host) = std::env::var("CONTAINER_HOST") {
        if !container_host.trim().is_empty() && !crate::engine::is_local_endpoint(&container_host) {
            if let Ok(output) = runtime::run(bin, &["--version"]).await {
                caps.version = runtime::parse_version(&output.stdout);
            }
            return EngineDetection {
                engine: EngineKind::Podman,
                state: RuntimeState::Unavailable,
                message: format!(
                    "CONTAINER_HOST points to a remote endpoint ({container_host}). Pockets \
                     currently supports local Podman engines and local Podman machines only."
                ),
                identity: None,
                capabilities: caps,
                warnings: Vec::new(),
            };
        }
    }
    #[cfg(target_os = "macos")]
    let (version_res, info_res, machine_res) = tokio::join!(
        runtime::run(bin, &["--version"]),
        runtime::run(bin, &["info", "--format", "json"]),
        runtime::run(bin, &["machine", "list", "--format", "json"]),
    );
    #[cfg(not(target_os = "macos"))]
    let (version_res, info_res) = tokio::join!(
        runtime::run(bin, &["--version"]),
        runtime::run(bin, &["info", "--format", "json"]),
    );

    let version = match version_res {
        Ok(output) => runtime::parse_version(&output.stdout),
        Err(err) => {
            return EngineDetection {
                engine: EngineKind::Podman,
                state: RuntimeState::Unavailable,
                message: format!("Podman at {} could not be run. {err}", bin.display()),
                identity: None,
                capabilities: caps,
                warnings: Vec::new(),
            };
        }
    };
    caps.version = version.clone();

    let info_output = match info_res {
        Ok(output) => output,
        Err(err) => {
            let label = version.as_deref().unwrap_or("Podman");
            let guidance = if cfg!(target_os = "macos") {
                "If you use a Podman machine, start it and try again."
            } else {
                "Check that Podman can run locally for your user (for example `podman info`) and try again."
            };
            return EngineDetection {
                engine: EngineKind::Podman,
                state: RuntimeState::Unavailable,
                message: format!(
                    "{label} is installed but the container engine is not responding. \
                     {guidance} {err}"
                ),
                identity: None,
                capabilities: caps,
                warnings: Vec::new(),
            };
        }
    };

    let parsed = parse_podman_info(&info_output.stdout);
    caps.cpu_cores = parsed.cpus;
    caps.memory_bytes = parsed.mem_total;
    caps.rootless = parsed.rootless;
    caps.secrets_mode = SecretsDeliveryMode::NativeEngineSecrets;
    caps.native_volume_transfer = true;
    caps.offline_internal_loopback_supported = true;

    #[allow(unused_mut)]
    let mut provider = if cfg!(target_os = "macos") {
        Some("podman-machine".to_owned())
    } else {
        Some("podman-native".to_owned())
    };
    #[allow(unused_mut)]
    let mut context: Option<String> = None;
    #[allow(unused_mut)]
    let mut instance_id = parsed
        .graph_root
        .as_ref()
        .map(|root| native_identity(root, local_machine_id().as_deref()));

    #[cfg(target_os = "macos")]
    {
        if let Ok(m_out) = machine_res {
            if let Some(active_machine) = parse_active_podman_machine(&m_out.stdout) {
                context = Some(active_machine.name.clone());
                if !active_machine.vm_type.is_empty() {
                    provider = Some(format!(
                        "podman-machine-{}",
                        active_machine.vm_type.to_ascii_lowercase()
                    ));
                }
                let created = active_machine.created.trim();
                instance_id = Some(if created.is_empty() {
                    format!("machine:{}", active_machine.name)
                } else {
                    format!("machine:{}:{created}", active_machine.name)
                });
                if let Ok(mounts_out) = runtime::run_with_timeout(
                    bin,
                    &[
                        "machine",
                        "ssh",
                        &active_machine.name,
                        "--",
                        "cat",
                        "/proc/mounts",
                    ],
                    Duration::from_secs(5),
                )
                .await
                {
                    caps.external_drives_shared =
                        Some(proc_mounts_shares_volumes(&mounts_out.stdout));
                }
            }
        }
    }

    // A path alone cannot distinguish a copied data directory from
    // this machine. Never apply a pending rollback on that evidence.
    #[cfg(target_os = "linux")]
    if !instance_id
        .as_deref()
        .is_some_and(|id| id.starts_with("native-v2:"))
    {
        return EngineDetection {
            engine: EngineKind::Podman,
            state: RuntimeState::Unavailable,
            message: "Pockets needs a local machine ID and Podman storage path to identify this engine safely.".into(),
            identity: None,
            capabilities: caps,
            warnings: Vec::new(),
        };
    }

    let endpoint = parsed.remote_socket.clone();
    if let Some(ep) = &endpoint {
        if !crate::engine::is_local_endpoint(ep) {
            return EngineDetection {
                engine: EngineKind::Podman,
                state: RuntimeState::Unavailable,
                message: format!(
                    "Podman is configured to use a remote endpoint ({ep}). Pockets currently \
                     supports local Podman engines and local Podman machines only."
                ),
                identity: None,
                capabilities: caps,
                warnings: Vec::new(),
            };
        }
    }

    let identity = RuntimeIdentity {
        engine: EngineKind::Podman,
        instance_id,
        provider,
        context,
        endpoint,
        binary_path: bin.to_path_buf(),
    };

    EngineDetection {
        engine: EngineKind::Podman,
        state: RuntimeState::Ready,
        message: match &version {
            Some(v) => format!("Podman {v} is ready."),
            None => "Podman is ready.".to_owned(),
        },
        identity: Some(identity),
        capabilities: caps,
        warnings: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Parsing helpers
// ---------------------------------------------------------------------------

struct PodmanInfoSummary {
    cpus: Option<u32>,
    mem_total: Option<u64>,
    rootless: Option<bool>,
    graph_root: Option<String>,
    remote_socket: Option<String>,
    has_unqualified_search_registries: Option<bool>,
}

fn parse_podman_info(stdout: &[u8]) -> PodmanInfoSummary {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(stdout) else {
        return PodmanInfoSummary {
            cpus: None,
            mem_total: None,
            rootless: None,
            graph_root: None,
            remote_socket: None,
            has_unqualified_search_registries: None,
        };
    };
    let host = v.get("host");
    let cpus = host
        .and_then(|h| h.get("cpus"))
        .and_then(|c| c.as_u64())
        .and_then(|c| u32::try_from(c).ok())
        .filter(|&c| c > 0);
    let mem_total = host
        .and_then(|h| h.get("memTotal"))
        .and_then(|m| m.as_u64())
        .filter(|&m| m > 0);
    let rootless = host
        .and_then(|h| h.get("security"))
        .and_then(|s| s.get("rootless"))
        .and_then(|r| r.as_bool());
    let graph_root = v
        .get("store")
        .and_then(|s| s.get("graphRoot"))
        .and_then(|g| g.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let remote_socket = host
        .and_then(|h| h.get("remoteSocket"))
        .and_then(|rs| rs.get("path"))
        .and_then(|p| p.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let has_unqualified_search_registries = v
        .get("registries")
        .and_then(serde_json::Value::as_object)
        .map(|regs| {
            regs.get("search")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|arr| {
                    arr.iter()
                        .filter_map(serde_json::Value::as_str)
                        .any(|s| !s.trim().is_empty())
                })
        });
    PodmanInfoSummary {
        cpus,
        mem_total,
        rootless,
        graph_root,
        remote_socket,
        has_unqualified_search_registries,
    }
}

/// Removes a temporary build helper file when dropped.
pub(crate) struct TempFileGuard {
    path: PathBuf,
}

impl TempFileGuard {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Insert registry prefixes into the original bytes. Preserve continuation
/// escapes, comments, whitespace, line endings and heredoc data verbatim.
fn normalize_containerfile_from_refs(text: &str) -> Option<String> {
    let mut output = String::new();
    let mut cursor = 0;
    for (offset, image) in crate::containerfile::base_images(text) {
        if let crate::manifest::ImageRefQualification::Unqualified { qualified } =
            crate::manifest::classify_image_ref(&image)
        {
            output.push_str(&text[cursor..offset]);
            output.push_str(qualified.strip_suffix(&image)?);
            cursor = offset;
        }
    }
    if output.is_empty() {
        return None;
    }
    output.push_str(&text[cursor..]);
    Some(output)
}

#[cfg(target_os = "macos")]
#[derive(Deserialize)]
struct MachineListItem {
    #[serde(rename = "Name", default)]
    name: String,
    #[serde(rename = "Running", default)]
    running: bool,
    #[serde(rename = "Default", default)]
    is_default: bool,
    #[serde(rename = "Created", default)]
    created: String,
    #[serde(rename = "VMType", default)]
    vm_type: String,
}

#[cfg(any(target_os = "macos", test))]
/// Returns true when the Podman Linux VM's `/proc/mounts` includes a mount at
/// `/Volumes` (meaning external drives and macOS-mounted NAS shares under
/// `/Volumes` are reachable by container bind mounts).
pub(crate) fn proc_mounts_shares_volumes(stdout: &[u8]) -> bool {
    let text = String::from_utf8_lossy(stdout);
    text.lines().any(|line| {
        let mut parts = line.split_whitespace();
        let _dev = parts.next();
        matches!(parts.next(), Some("/Volumes"))
    })
}

#[cfg(target_os = "macos")]
fn parse_active_podman_machine(stdout: &[u8]) -> Option<MachineListItem> {
    let items: Vec<MachineListItem> = serde_json::from_slice(stdout).ok()?;
    items
        .into_iter()
        .find(|m| m.running && m.is_default)
        .or_else(|| {
            serde_json::from_slice::<Vec<MachineListItem>>(stdout)
                .ok()?
                .into_iter()
                .find(|m| m.running)
        })
}

#[derive(Deserialize)]
struct PodmanPsRow {
    #[serde(rename = "Id")]
    id: String,
    #[serde(rename = "Names")]
    names: PodmanPsNames,
    #[serde(rename = "Labels", default)]
    labels: Option<HashMap<String, String>>,
    #[serde(rename = "State", default)]
    state: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PodmanPsNames {
    One(String),
    Many(Vec<String>),
}

pub(crate) fn parse_podman_ps(stdout: &[u8]) -> Result<Vec<ContainerSummary>, String> {
    let trimmed = String::from_utf8_lossy(stdout);
    let trimmed = trimmed.trim();
    if trimmed.is_empty() || trimmed == "null" {
        return Ok(Vec::new());
    }
    let rows: Vec<PodmanPsRow> = serde_json::from_str(trimmed)
        .map_err(|err| format!("could not parse `podman ps` output: {err}"))?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let names = match row.names {
                PodmanPsNames::One(s) => vec![s],
                PodmanPsNames::Many(v) => v,
            };
            ContainerSummary {
                id: row.id,
                names,
                labels: row.labels.unwrap_or_default(),
                state: row.state,
            }
        })
        .collect())
}

pub(crate) fn parse_podman_stats(stdout: &[u8]) -> Result<HashMap<String, ContainerStats>, String> {
    let text = String::from_utf8_lossy(stdout);
    let mut samples = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let value: serde_json::Value = serde_json::from_str(line)
            .map_err(|err| format!("could not parse `podman stats` output: {err}"))?;
        let id = value
            .get("ContainerID")
            .and_then(serde_json::Value::as_str)
            .filter(|id| pocket::is_safe_container_id(id))
            .ok_or("`podman stats` output carries a row without a usable ContainerID")?;
        let cpu_percent = value
            .get("CPU")
            .and_then(serde_json::Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0);
        let memory_bytes = value
            .get("MemUsage")
            .and_then(serde_json::Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0 && *v < u64::MAX as f64)
            .map(|v| v.round() as u64);
        let memory_limit_bytes = value
            .get("MemLimit")
            .and_then(serde_json::Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0 && *v < u64::MAX as f64)
            .map(|v| v.round() as u64);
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

#[derive(Deserialize)]
struct PodmanVolumeEntry {
    #[serde(rename = "Name", default)]
    name: String,
    #[serde(rename = "Labels", default)]
    labels: Option<BTreeMap<String, String>>,
}

fn parse_podman_volume_names(stdout: &[u8]) -> Result<Vec<String>, String> {
    Ok(parse_podman_volumes_detailed(stdout)?
        .into_iter()
        .map(|v| v.name)
        .collect())
}

fn parse_podman_volumes_detailed(stdout: &[u8]) -> Result<Vec<VolumeInspect>, String> {
    let text = String::from_utf8_lossy(stdout);
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed == "null" {
        return Ok(Vec::new());
    }
    let entries: Vec<PodmanVolumeEntry> = serde_json::from_str(trimmed)
        .map_err(|err| format!("could not parse `podman volume ls` output: {err}"))?;
    Ok(entries
        .into_iter()
        .filter(|e| !e.name.is_empty())
        .map(|e| VolumeInspect {
            name: e.name,
            labels: e.labels.unwrap_or_default(),
        })
        .collect())
}

fn parse_podman_volume_inspect(stdout: &[u8], expected: &str) -> Result<VolumeInspect, String> {
    let entries: Vec<PodmanVolumeEntry> = serde_json::from_slice(stdout)
        .map_err(|err| format!("could not parse `podman volume inspect` output: {err}"))?;
    let [entry]: [PodmanVolumeEntry; 1] = entries.try_into().map_err(|_| {
        format!("`podman volume inspect` did not return a single result for {expected}")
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
struct PodmanNetworkEntry {
    #[serde(alias = "Id", default)]
    id: String,
    #[serde(alias = "Name", default)]
    name: String,
    #[serde(alias = "Driver", default)]
    driver: String,
    #[serde(alias = "Internal", default)]
    internal: bool,
    #[serde(default)]
    dns_enabled: Option<bool>,
    #[serde(alias = "Labels", default)]
    labels: Option<BTreeMap<String, String>>,
    #[serde(default)]
    subnets: Option<Vec<PodmanSubnet>>,
}

#[derive(Deserialize)]
struct PodmanSubnet {
    subnet: String,
}

fn parse_podman_network_inspect(stdout: &[u8], expected: &str) -> Result<NetworkInspect, String> {
    let entries: Vec<PodmanNetworkEntry> = serde_json::from_slice(stdout)
        .map_err(|err| format!("could not parse `podman network inspect` output: {err}"))?;
    let [entry]: [PodmanNetworkEntry; 1] = entries.try_into().map_err(|_| {
        format!("`podman network inspect` did not return a single result for {expected}")
    })?;
    let ipv4_subnets = entry
        .subnets
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.subnet)
        .filter(|s| !s.contains(':'))
        .collect();
    Ok(NetworkInspect {
        id: entry.id,
        name: entry.name,
        driver: entry.driver,
        internal: entry.internal,
        dns_enabled: entry.dns_enabled,
        labels: entry.labels.unwrap_or_default(),
        ipv4_subnets,
    })
}

/// Shared bounded log reader for both Podman and Docker containers (clamped
/// line count, 64 KiB cap, 5s timeout, ANSI/control/bidi stripped).
pub(crate) async fn read_bounded_logs(
    bin: &Path,
    container_id: &str,
    tail: u32,
    engine_label: &str,
) -> Result<String, String> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;

    let clamped = tail.clamp(1, pocket::MAX_LOG_TAIL).to_string();
    let mut child = tokio::process::Command::new(bin)
        .args(["logs", "--tail", &clamped, container_id])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| format!("Could not read Pocket logs: {err}"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "Pocket log stdout was not piped.".to_owned())?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| "Pocket log stderr was not piped.".to_owned())?;
    let collect = async {
        let mut log = crate::builder::BoundedLog::default();
        let mut out = vec![0u8; 4096];
        let mut err = vec![0u8; 4096];
        let mut reading_out = true;
        let mut reading_err = true;
        while reading_out || reading_err {
            tokio::select! {
                read = stdout.read(&mut out), if reading_out => {
                    let count = read?;
                    reading_out = count > 0;
                    log.extend(&out[..count]);
                }
                read = stderr.read(&mut err), if reading_err => {
                    let count = read?;
                    reading_err = count > 0;
                    log.extend(&err[..count]);
                }
            }
        }
        Ok::<_, std::io::Error>((child.wait().await?, log))
    };
    let (status, log) = tokio::time::timeout(Duration::from_secs(5), collect)
        .await
        .map_err(|_| "Reading Pocket logs timed out.".to_owned())?
        .map_err(|err| format!("Could not read Pocket logs: {err}"))?;
    if !status.success() {
        return Err(format!(
            "{engine_label} could not read logs for this Pocket."
        ));
    }
    Ok(pocket::sanitize_log_text(&log.text()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_mounts_shares_volumes_detects_volumes_mount() {
        let without = b"a2a0 /Users virtiofs rw 0 0\n7170 /private virtiofs rw 0 0\n";
        assert!(!proc_mounts_shares_volumes(without));

        let with = b"a2a0 /Users virtiofs rw 0 0\n9999 /Volumes virtiofs rw 0 0\n";
        assert!(proc_mounts_shares_volumes(with));
    }

    #[test]
    fn parses_podman_stats_mem_usage_and_limit() {
        let id = "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2";
        let raw = format!(
            r#"{{"ContainerID":"{id}","CPU":3.25,"MemUsage":57430016,"MemLimit":2147483648}}"#
        );
        let stats = parse_podman_stats(raw.as_bytes()).unwrap();
        let sample = stats.get(id).unwrap();
        assert_eq!(sample.cpu_percent, Some(3.25));
        assert_eq!(sample.memory_bytes, Some(57_430_016));
        assert_eq!(sample.memory_limit_bytes, Some(2 * 1024 * 1024 * 1024));
    }

    #[cfg(unix)]
    fn write_fake_podman(dir: &Path, script: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("podman");
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn podman_probe_accepts_native_linux_socket_paths() {
        let dir = tempfile::tempdir().unwrap();
        let bin = write_fake_podman(
            dir.path(),
            r#"#!/bin/sh
case "$1" in
  --version)
    echo "podman version 4.9.3"
    ;;
  info)
    echo '{"host":{"cpus":4,"memTotal":8589934592,"security":{"rootless":true},"remoteSocket":{"exists":false,"path":"/run/user/1000/podman/podman.sock"}},"store":{"graphRoot":"/home/ubuntu/.local/share/containers/storage"}}'
    ;;
  machine)
    echo '[]'
    ;;
esac
"#,
        );
        let det = probe_podman_binary(&bin).await;
        assert_eq!(det.state, RuntimeState::Ready, "{}", det.message);
        assert_eq!(det.capabilities.version.as_deref(), Some("4.9.3"));
        assert_eq!(det.capabilities.cpu_cores, Some(4));
        assert_eq!(det.capabilities.memory_bytes, Some(8_589_934_592));
        assert_eq!(det.capabilities.rootless, Some(true));
        let identity = det.identity.expect("identity");
        assert_eq!(
            identity.endpoint.as_deref(),
            Some("/run/user/1000/podman/podman.sock")
        );
        assert_eq!(
            identity.instance_id.as_deref(),
            Some(
                native_identity(
                    "/home/ubuntu/.local/share/containers/storage",
                    local_machine_id().as_deref()
                )
                .as_str()
            )
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn podman_probe_accepts_rootful_linux_socket_path() {
        let dir = tempfile::tempdir().unwrap();
        let bin = write_fake_podman(
            dir.path(),
            r#"#!/bin/sh
case "$1" in
  --version)
    echo "podman version 4.9.3"
    ;;
  info)
    echo '{"host":{"cpus":2,"memTotal":4294967296,"security":{"rootless":false},"remoteSocket":{"exists":true,"path":"/run/podman/podman.sock"}},"store":{"graphRoot":"/var/lib/containers/storage"}}'
    ;;
  machine)
    echo '[]'
    ;;
esac
"#,
        );
        let det = probe_podman_binary(&bin).await;
        assert_eq!(det.state, RuntimeState::Ready, "{}", det.message);
        assert_eq!(det.capabilities.rootless, Some(false));
        let identity = det.identity.expect("identity");
        assert_eq!(
            identity.endpoint.as_deref(),
            Some("/run/podman/podman.sock")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn podman_probe_rejects_remote_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let bin = write_fake_podman(
            dir.path(),
            r#"#!/bin/sh
case "$1" in
  --version)
    echo "podman version 4.9.3"
    ;;
  info)
    echo '{"host":{"cpus":2,"memTotal":4294967296,"security":{"rootless":true},"remoteSocket":{"exists":true,"path":"ssh://user@remote-host/run/podman/podman.sock"}},"store":{"graphRoot":"/var/lib/containers/storage"}}'
    ;;
  machine)
    echo '[]'
    ;;
esac
"#,
        );
        let det = probe_podman_binary(&bin).await;
        assert_eq!(det.state, RuntimeState::Unavailable);
        assert!(det.message.contains("remote endpoint"));
    }

    #[test]
    fn normalizes_unqualified_containerfile_from_refs_preserving_stages_and_qualified() {
        let hex64 = "b".repeat(64);
        let input = format!(
            "# Comment\n\
             FROM --platform=$BUILDPLATFORM node:24-alpine AS builder\n\
             WORKDIR /app\n\
             FROM builder AS tester\n\
             RUN npm test\n\
             FROM itzg/minecraft-server:latest\n\
             FROM ghcr.io/org/tool:1.0\n\
             FROM localhost:5000/custom:dev\n\
             FROM docker.io/library/alpine:3.20@sha256:{hex64}\n\
             FROM scratch\n\
             FROM $BASE\n"
        );
        let rewritten = normalize_containerfile_from_refs(&input).expect("should rewrite");
        let expected = format!(
            "# Comment\n\
             FROM --platform=$BUILDPLATFORM docker.io/library/node:24-alpine AS builder\n\
             WORKDIR /app\n\
             FROM builder AS tester\n\
             RUN npm test\n\
             FROM docker.io/itzg/minecraft-server:latest\n\
             FROM ghcr.io/org/tool:1.0\n\
             FROM localhost:5000/custom:dev\n\
             FROM docker.io/library/alpine:3.20@sha256:{hex64}\n\
             FROM scratch\n\
             FROM $BASE\n"
        );
        assert_eq!(rewritten, expected);

        // Already-qualified Containerfile needs no temporary rewrite.
        assert_eq!(normalize_containerfile_from_refs(&expected), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn podman_pull_exists_and_inspect_normalize_short_names_and_keep_qualified_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("invocations.log");
        let fake_id = format!("sha256:{}", "a".repeat(64));
        let bin = write_fake_podman(
            dir.path(),
            &format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$*\" >> '{}'\n\
                 case \"$1\" in\n\
                   pull) exit 0 ;;\n\
                   image)\n\
                     if [ \"$2\" = \"exists\" ]; then exit 0; fi\n\
                     if [ \"$2\" = \"inspect\" ]; then echo '{} 12345'; exit 0; fi\n\
                     ;;\n\
                 esac\n\
                 exit 0\n",
                log_path.display(),
                fake_id
            ),
        );

        let adapter = PodmanAdapter::new(bin.clone());
        let rt = crate::engine::ContainerRuntime::podman(bin);
        let progress = BuildProgressHandle::new();

        adapter
            .pull_image("redis:7-alpine", Duration::from_secs(10))
            .await
            .expect("pull redis");
        adapter
            .pull_image_with_progress(
                "itzg/minecraft-server:latest",
                Duration::from_secs(10),
                Some("mc"),
                None,
                &progress,
            )
            .await
            .expect("pull mc");
        adapter
            .pull_image("ghcr.io/org/app:1.0", Duration::from_secs(10))
            .await
            .expect("pull ghcr");
        adapter
            .pull_image("localhost:5000/app:dev", Duration::from_secs(10))
            .await
            .expect("pull localhost");
        assert!(adapter
            .image_exists("itzg/minecraft-server:latest")
            .await
            .unwrap());
        assert!(adapter.image_exists(&fake_id).await.unwrap());
        let (inspected_id, size) = rt
            .image_inspect_id_and_size("itzg/minecraft-server:latest")
            .await
            .expect("inspect");
        assert_eq!(inspected_id, fake_id);
        assert_eq!(size, Some(12345));

        let log = std::fs::read_to_string(&log_path).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(
            lines,
            vec![
                "pull docker.io/library/redis:7-alpine",
                "pull docker.io/itzg/minecraft-server:latest",
                "pull ghcr.io/org/app:1.0",
                "pull localhost:5000/app:dev",
                "image exists docker.io/itzg/minecraft-server:latest",
                &format!("image exists {fake_id}"),
                "image inspect --format {{.Id}} {{.Size}} docker.io/itzg/minecraft-server:latest",
            ]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn podman_build_normalizes_unqualified_from_when_engine_has_no_search_registries() {
        let dir = tempfile::tempdir().unwrap();
        let ctx_dir = dir.path().join("ctx");
        let out_dir = dir.path().join("out");
        std::fs::create_dir_all(&ctx_dir).unwrap();
        std::fs::create_dir_all(&out_dir).unwrap();
        let cf_path = ctx_dir.join("Containerfile");
        std::fs::write(
            &cf_path,
            "FROM node:24-alpine AS builder\nFROM builder\nUSER node\n",
        )
        .unwrap();
        let captured_cf = dir.path().join("captured-cf.txt");
        let captured_config = dir.path().join("registries-env");
        let fake_id = format!("sha256:{}", "c".repeat(64));

        let bin = write_fake_podman(
            dir.path(),
            &format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = \"info\" ]; then\n\
                   echo '{{\"host\":{{\"cpus\":2}},\"registries\":{{}}}}'\n\
                   exit 0\n\
                 fi\n\
                 if [ \"$1\" = \"build\" ]; then\n\
                   file=\"\"\n\
                   iid=\"\"\n\
                   shift\n\
                   while [ $# -gt 0 ]; do\n\
                     case \"$1\" in\n\
                       --file) file=\"$2\"; shift 2 ;;\n\
                       --iidfile) iid=\"$2\"; shift 2 ;;\n\
                       *) shift ;;\n\
                     esac\n\
                   done\n\
                   printf '%s' \"$CONTAINERS_REGISTRIES_CONF\" > '{}'\n\
                   cp \"$file\" '{}'\n\
                   printf '%s\\n' '{}' > \"$iid\"\n\
                   exit 0\n\
                 fi\n\
                 exit 1\n",
                captured_config.display(),
                captured_cf.display(),
                fake_id
            ),
        );

        let adapter = PodmanAdapter::new(bin);
        let spec = BuildSpec {
            context: ctx_dir,
            containerfile: cf_path,
            tag: "localhost/pockets-managed-test:build".to_owned(),
            iidfile: out_dir.join("image.iid"),
            target: None,
            build_args: BTreeMap::new(),
        };
        let progress = BuildProgressHandle::new();
        let id = adapter
            .build_image(&spec, &HashMap::new(), &progress)
            .await
            .expect("build succeeds");
        assert_eq!(id, fake_id);

        // Preserve the host's default config or explicit override. A temporary
        // registries.conf could drop mirror and block rules even for qualified FROMs.
        assert_eq!(
            std::fs::read(&captured_config).unwrap(),
            std::env::var_os("CONTAINERS_REGISTRIES_CONF")
                .unwrap_or_default()
                .as_encoded_bytes()
        );
        let seen = std::fs::read_to_string(&captured_cf).unwrap();
        assert_eq!(
            seen,
            "FROM docker.io/library/node:24-alpine AS builder\nFROM builder\nUSER node\n"
        );
        assert!(!std::fs::read_dir(&out_dir)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("pockets-")));
    }

    #[test]
    fn qualifies_continued_from_in_place() {
        let source = "FROM \\\n  alpine:3.20\n";
        assert_eq!(
            normalize_containerfile_from_refs(source).unwrap(),
            source.replace("alpine", "docker.io/library/alpine")
        );
    }

    #[test]
    fn preserves_heredoc_sql() {
        let source = "FROM scratch\nCOPY <<EOF /app/query.sql\nSELECT *\nFROM customers\nEOF\n";
        assert_eq!(normalize_containerfile_from_refs(source), None);
    }

    #[test]
    fn only_real_bases_are_rewritten_or_probed() {
        let source = concat!(
            "FROM --platform=$BUILDPLATFORM \\\r\n# base\r\n  alpi\\\r\nne:3.20 AS \\\r\n  build\r\n",
            "RUN echo ok \\\r\n FROM customers\r\n",
            "COPY <<'SQL' <<-DATA /app/\r\nFROM customers\r\nSQL\r\nFROM sales\r\n\tDATA\r\n",
            "FROM build AS final\r\nFROM redis:7"
        );
        assert_eq!(
            builder::extract_containerfile_base_images(source),
            ["alpine:3.20", "redis:7"]
        );
        assert_eq!(
            normalize_containerfile_from_refs(source).unwrap(),
            source
                .replace("alpi", "docker.io/library/alpi")
                .replace("redis", "docker.io/library/redis")
        );
    }

    #[tokio::test]
    async fn preserves_containerfile_if_search_is_configured_or_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("Containerfile");
        std::fs::write(&file, "FROM redis:7\n").unwrap();
        for info in [
            r#"{"registries":{"search":["private.example"]}}"#,
            "{}",
            "invalid",
        ] {
            let bin = write_fake_podman(dir.path(), &format!("#!/bin/sh\necho '{info}'\n"));
            let adapter = PodmanAdapter::new(bin);
            assert!(adapter
                .prepare_containerfile(&file, dir.path())
                .await
                .unwrap()
                .is_none());
        }
    }
}
