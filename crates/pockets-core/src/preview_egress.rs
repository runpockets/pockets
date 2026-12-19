//! A per-Pocket gateway on two bridges. The app joins only its internal bridge.
//! Gateway code is bundled by Desktop and binds exclusively to that bridge.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::net::Ipv4Addr;

use serde::Deserialize;

use crate::engine::{ContainerRuntime, DualNetworkGatewaySpec, NetworkCreateSpec};
use crate::{pocket::OWNERSHIP_LABEL, projects::validate_project_id, runtime};

const CONTAINER_PREFIX: &str = "pockets-egress-";
const NETWORK_PREFIX: &str = "pockets-egress-net-";
const GATEWAY: &str = concat!(
    include_str!("assets/preview-egress.cjs"),
    "\nmodule.exports.run(process.argv[1], process.argv[2], process.argv[3]);"
);
const HEALTH: &str = "async function ready(){ for(let i=0;i<20;i++){try{const r=await fetch(process.argv[1],{signal:AbortSignal.timeout(300)}); if(r.ok)return;}catch{} await new Promise(r=>setTimeout(r,100));}process.exitCode=1;}ready();";

struct Scope {
    container: String,
    network: String,
    owner: String,
}

impl Scope {
    fn new(id: &str) -> Result<Self, String> {
        validate_project_id(id)?;
        Ok(Self {
            container: format!("{CONTAINER_PREFIX}{id}"),
            network: format!("{NETWORK_PREFIX}{id}"),
            owner: format!("egress-{id}"),
        })
    }

    fn label(&self) -> String {
        format!("{OWNERSHIP_LABEL}={}", self.owner)
    }
}

pub(crate) struct Gateway {
    pub network: String,
    pub url: String,
    pub ingress_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Container {
    id: String,
    name: String,
    config: ContainerConfig,
    network_settings: Option<NetworkSettings>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ContainerConfig {
    labels: Option<BTreeMap<String, String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct NetworkSettings {
    networks: Option<BTreeMap<String, NetworkAttachment>>,
    ports: Option<HashMap<String, Option<Vec<PortBinding>>>>,
}

#[derive(Deserialize)]
struct PortBinding {
    #[serde(rename = "HostIp", default)]
    host_ip: Option<String>,
    #[serde(rename = "HostPort", default)]
    host_port: Option<String>,
}

fn extract_ingress_url(
    ports: Option<&HashMap<String, Option<Vec<PortBinding>>>>,
) -> Option<String> {
    let bindings = ports?.get("3138/tcp")?.as_ref()?;
    let [binding] = bindings.as_slice() else {
        return None;
    };
    if binding.host_ip.as_deref()? != "127.0.0.1" {
        return None;
    }
    let port: u16 = binding.host_port.as_deref()?.parse().ok()?;
    if port == 0 {
        return None;
    }
    Some(format!("http://127.0.0.1:{port}"))
}

#[derive(Deserialize)]
struct NetworkAttachment {
    #[serde(rename = "IPAddress")]
    ip: String,
}

fn owned(labels: &Option<BTreeMap<String, String>>, scope: &Scope) -> bool {
    labels.as_ref().and_then(|map| map.get(OWNERSHIP_LABEL)) == Some(&scope.owner)
}

fn safe_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

async fn remove_owned(rt: &ContainerRuntime, scope: &Scope) -> Result<(), String> {
    let filter = format!("^{}$", scope.container);
    let rows = rt.list_containers(Some(&filter)).await?;
    if let Some(row) = rows.iter().find(|c| c.has_name(&scope.container)) {
        let raw = rt.inspect_container_raw(&scope.container).await?;
        let entries: Vec<Container> = serde_json::from_slice(&raw).map_err(|_| {
            "Container engine returned unexpected HTTPS gateway metadata.".to_owned()
        })?;
        let [container]: [Container; 1] = entries.try_into().map_err(|_| {
            "Container engine returned unexpected HTTPS gateway metadata.".to_owned()
        })?;
        if container.name.trim_start_matches('/') != scope.container
            || !safe_id(&container.id)
            || !owned(&container.config.labels, scope)
        {
            return Err("Pockets refused to remove a foreign HTTPS gateway container.".into());
        }
        // Podman can spend the full command budget waiting for PID 1 to
        // handle SIGTERM during forced removal. Stop this disposable gateway
        // with the same zero grace period as the preview before removing it.
        if row.state.eq_ignore_ascii_case("running") {
            rt.stop_container(&container.id, 0).await?;
        }
        rt.remove_container(&container.id, true).await?;
    }

    let net_filter = format!("^{}$", scope.network);
    let nets = rt.network_list(Some(&net_filter)).await?;
    if nets.iter().any(|name| name == &scope.network) {
        let net = rt.network_inspect(&scope.network).await?;
        let net_owned = net.labels.get(OWNERSHIP_LABEL) == Some(&scope.owner);
        if net.name != scope.network || !safe_id(&net.id) || !net_owned {
            return Err("Pockets refused to remove a foreign HTTPS gateway network.".into());
        }
        rt.network_remove(&net.id).await?;
    }
    Ok(())
}

pub(crate) async fn stop_with_runtime(rt: &ContainerRuntime, id: &str) -> Result<(), String> {
    remove_owned(rt, &Scope::new(id)?).await
}

pub(crate) async fn ingress_url_with_runtime(
    rt: &ContainerRuntime,
    id: &str,
) -> Result<Option<String>, String> {
    let scope = Scope::new(id)?;
    let filter = format!("^{}$", scope.container);
    let rows = rt.list_containers(Some(&filter)).await?;
    if !rows.iter().any(|c| c.has_name(&scope.container)) {
        return Ok(None);
    }
    let raw = rt.inspect_container_raw(&scope.container).await?;
    let entries: Vec<Container> = serde_json::from_slice(&raw)
        .map_err(|_| "Container engine returned unexpected HTTPS gateway metadata.".to_owned())?;
    let [container]: [Container; 1] = entries
        .try_into()
        .map_err(|_| "Container engine returned unexpected HTTPS gateway metadata.".to_owned())?;
    if container.name.trim_start_matches('/') != scope.container
        || !safe_id(&container.id)
        || !owned(&container.config.labels, &scope)
    {
        return Err("Pockets refused to use a foreign HTTPS gateway container.".into());
    }
    Ok(extract_ingress_url(
        container
            .network_settings
            .as_ref()
            .and_then(|ns| ns.ports.as_ref()),
    ))
}

pub(crate) async fn start_with_runtime(
    rt: &ContainerRuntime,
    id: &str,
    hosts: &[String],
    image: &str,
    ingress_target: Option<&str>,
) -> Result<Gateway, String> {
    let scope = Scope::new(id)?;
    let result = provision(rt, &scope, hosts, image, ingress_target).await;
    if let Err(error) = result {
        return match remove_owned(rt, &scope).await {
            Ok(()) => Err(error),
            Err(cleanup) => Err(format!("{error} Gateway cleanup also failed. {cleanup}")),
        };
    }
    result
}

async fn provision(
    rt: &ContainerRuntime,
    scope: &Scope,
    hosts: &[String],
    image: &str,
    ingress_target: Option<&str>,
) -> Result<Gateway, String> {
    let mut labels = BTreeMap::new();
    labels.insert(OWNERSHIP_LABEL.to_owned(), scope.owner.clone());
    rt.network_create(&NetworkCreateSpec {
        name: scope.network.clone(),
        internal: true,
        disable_dns: rt.supports_disable_dns_flag(),
        labels,
    })
    .await?;

    let network = rt.network_inspect(&scope.network).await?;
    let net_owned = network.labels.get(OWNERSHIP_LABEL) == Some(&scope.owner);
    if network.name != scope.network
        || network.driver != "bridge"
        || !network.internal
        || (rt.supports_disable_dns_flag() && network.dns_enabled == Some(true))
        || !net_owned
    {
        return Err(format!(
            "{} did not create the expected isolated HTTPS gateway network.",
            rt.kind().display_name()
        ));
    }

    let hosts_json = serde_json::to_string(hosts).expect("hosts are strings");
    rt.start_dual_network_gateway(&DualNetworkGatewaySpec {
        container_name: scope.container.clone(),
        internal_network: scope.network.clone(),
        internal_subnet: network.ipv4_subnets.first().cloned(),
        ingress_target: ingress_target.map(str::to_owned),
        ownership_label: scope.label(),
        image: image.to_owned(),
        gateway_script: GATEWAY.to_owned(),
        hosts_json,
    })
    .await?;

    let raw = rt.inspect_container_raw(&scope.container).await?;
    let entries: Vec<Container> = serde_json::from_slice(&raw)
        .map_err(|_| "Container engine returned unexpected HTTPS gateway metadata.".to_owned())?;
    let [container]: [Container; 1] = entries
        .try_into()
        .map_err(|_| "Container engine returned unexpected HTTPS gateway metadata.".to_owned())?;
    if container.name.trim_start_matches('/') != scope.container
        || !safe_id(&container.id)
        || !owned(&container.config.labels, scope)
    {
        return Err(format!(
            "{} did not create the expected HTTPS gateway container.",
            rt.kind().display_name()
        ));
    }
    let ingress_url = if ingress_target.is_some() {
        Some(
            extract_ingress_url(
                container
                    .network_settings
                    .as_ref()
                    .and_then(|ns| ns.ports.as_ref()),
            )
            .ok_or("The preview gateway has no verified loopback ingress port.")?,
        )
    } else {
        None
    };
    let address = container
        .network_settings
        .and_then(|net| net.networks)
        .and_then(|networks| networks.get(&scope.network)?.ip.parse::<Ipv4Addr>().ok())
        .filter(|ip| !ip.is_unspecified() && !ip.is_loopback())
        .ok_or("The HTTPS gateway has no address on the isolated bridge.")?;
    let url = format!("http://{address}:3137");
    if !runtime::run_private(
        rt.binary(),
        &[
            "exec",
            &container.id,
            "node",
            "-e",
            HEALTH,
            &format!("{url}/health"),
        ],
        None,
    )
    .await
    {
        return Err("The HTTPS gateway did not become ready on the isolated bridge.".into());
    }
    Ok(Gateway {
        network: scope.network.clone(),
        url,
        ingress_url,
    })
}

pub(crate) async fn sweep_with_runtime(
    rt: &ContainerRuntime,
    protected: &HashSet<String>,
) -> Vec<String> {
    let mut issues = Vec::new();
    let mut ids = BTreeSet::new();
    match rt.network_list(Some("^pockets-egress-net-")).await {
        Ok(names) => {
            for name in names {
                if let Some(id) = name.trim_start_matches('/').strip_prefix(NETWORK_PREFIX) {
                    if validate_project_id(id).is_ok() && !protected.contains(id) {
                        ids.insert(id.to_owned());
                    }
                }
            }
        }
        Err(error) => issues.push(error),
    }
    match rt.list_containers(Some("^pockets-egress-")).await {
        Ok(containers) => {
            for c in containers {
                for name in c.names {
                    if let Some(id) = name.trim_start_matches('/').strip_prefix(CONTAINER_PREFIX) {
                        if validate_project_id(id).is_ok() && !protected.contains(id) {
                            ids.insert(id.to_owned());
                        }
                    }
                }
            }
        }
        Err(error) => issues.push(error),
    }
    for id in ids {
        if let Err(error) = stop_with_runtime(rt, &id).await {
            issues.push(error);
        }
    }
    issues
}
