//! Session-scoped TCP forwarding for installed Pockets. A listener belongs to
//! the daemon that received approval. The CLI never restores a published port.
use std::collections::BTreeMap;
use std::ffi::CStr;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{sleep, timeout, Instant};

use crate::engine::ContainerRuntime;
use crate::pocket::{self, PocketState, Target};
use crate::{orchestrator, CancelToken};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Network {
    name: String,
    ip: Ipv4Addr,
    prefix: u8,
}

impl Network {
    fn from_interface(name: &str, ip: Ipv4Addr, mask: Ipv4Addr) -> Option<Self> {
        let bits = u32::from(mask);
        let prefix = bits.leading_ones();
        // Only contiguous prefixes wholly inside one private IPv4 range.
        let min = match ip.octets() {
            [10, ..] => 8,
            [172, 16..=31, ..] => 12,
            [192, 168, ..] => 16,
            _ => return None,
        };
        if !(min..=30).contains(&prefix) || bits != u32::MAX << (32 - prefix) {
            return None;
        }
        let network = Self {
            name: name.into(),
            ip,
            prefix: prefix as u8,
        };
        network.permits(ip).then_some(network)
    }

    fn permits(&self, peer: Ipv4Addr) -> bool {
        let mask = u32::MAX << (32 - self.prefix);
        let addr = u32::from(peer);
        let subnet = u32::from(self.ip) & mask;
        addr & mask == subnet && addr != subnet && addr != (subnet | !mask)
    }

    fn present(&self) -> bool {
        #[cfg(test)]
        if self.name == "test" && self.ip == Ipv4Addr::LOCALHOST && self.prefix == 8 {
            return true;
        }
        interfaces().is_ok_and(|list| list.contains(self))
    }
}

/// Read the host's interfaces without contacting a remote address or guessing a /24.
pub fn interfaces() -> Result<Vec<Network>, String> {
    let mut result = Vec::new();
    let mut head = std::ptr::null_mut();
    // SAFETY: getifaddrs initializes a list on success, owned until freeifaddrs.
    // Dereference only non-null AF_INET entries and copy all values before freeing.
    unsafe {
        if libc::getifaddrs(&mut head) != 0 {
            return Err(format!(
                "Could not list local networks: {}",
                std::io::Error::last_os_error()
            ));
        }
        let mut current = head;
        while let Some(item) = current.as_ref() {
            current = item.ifa_next;
            let flags = item.ifa_flags as i32;
            let required = libc::IFF_UP | libc::IFF_RUNNING | libc::IFF_BROADCAST;
            if flags & required != required
                || flags & (libc::IFF_LOOPBACK | libc::IFF_POINTOPOINT) != 0
                || item.ifa_name.is_null()
                || item.ifa_addr.is_null()
                || item.ifa_netmask.is_null()
                || (*item.ifa_addr).sa_family as i32 != libc::AF_INET
            {
                continue;
            }
            let Ok(name) = CStr::from_ptr(item.ifa_name).to_str() else {
                continue;
            };
            if [
                "docker",
                "veth",
                "br-",
                "podman",
                "virbr",
                "vboxnet",
                "vmnet",
                "utun",
                "tailscale",
                "awdl",
                "llw",
            ]
            .iter()
            .any(|prefix| name.starts_with(prefix))
            {
                continue;
            }
            let ip = (*item.ifa_addr.cast::<libc::sockaddr_in>()).sin_addr.s_addr;
            let mask = (*item.ifa_netmask.cast::<libc::sockaddr_in>())
                .sin_addr
                .s_addr;
            if let Some(net) =
                Network::from_interface(name, ip.to_ne_bytes().into(), mask.to_ne_bytes().into())
            {
                result.push(net);
            }
        }
        libc::freeifaddrs(head);
    }
    result.sort();
    result.dedup();
    Ok(result)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    network: Network,
    port: u16,
}

impl Settings {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.port < 1024 {
            return Err("Choose a TCP port from 1024 to 65535.".into());
        }
        if !self.network.present() {
            return Err(
                "The selected network changed. Refresh and choose a current local address.".into(),
            );
        }
        Ok(())
    }
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ShareView {
    pub settings: Settings,
    pub active: bool,
    pub message: Option<String>,
}

/// The browser only chooses the listening socket. These values come from the
/// installed project's verified engine mapping, never an RPC argument.
pub(crate) enum Owner {
    Single(Target),
    Service {
        project_id: String,
        name: String,
    },
    #[cfg(test)]
    Test,
}

pub(crate) struct Endpoint {
    pub runtime: ContainerRuntime,
    pub owner: Owner,
    pub port: u16,
}

impl Endpoint {
    async fn still_owned(&self) -> bool {
        match &self.owner {
            Owner::Single(target) => pocket::inspect_target_with_runtime(&self.runtime, target)
                .await
                .is_ok_and(|status| {
                    status.state == PocketState::Running
                        && status.url.as_deref().and_then(pocket::loopback_url_port)
                            == Some(self.port)
                }),
            Owner::Service { project_id, name } => {
                orchestrator::owns_entrypoint_port(&self.runtime, project_id, name, self.port).await
            }
            #[cfg(test)]
            Owner::Test => true,
        }
    }
}

// Connections arriving together can share an inspection only when it began
// after each connection was established. Never cache approval for a later one.
type OwnershipCheck = Arc<Mutex<Option<(Instant, bool)>>>;

async fn forward_client(mut client: TcpStream, endpoint: Arc<Endpoint>, checks: OwnershipCheck) {
    // Connect first to pin the destination socket, then verify ownership
    // before relaying anything in either direction.
    let connect = TcpStream::connect((Ipv4Addr::LOCALHOST, endpoint.port));
    let Ok(Ok(mut upstream)) = timeout(Duration::from_secs(3), connect).await else {
        return;
    };
    let connected = Instant::now();
    {
        let mut last = checks.lock().await;
        if last.is_none_or(|(started, _)| started < connected) {
            let started = Instant::now();
            let owned = timeout(Duration::from_secs(5), endpoint.still_owned())
                .await
                .unwrap_or(false);
            *last = Some((started, owned));
        }
        if !last.is_some_and(|(_, owned)| owned) {
            return;
        }
    }
    let _ = client.set_nodelay(true);
    let _ = upstream.set_nodelay(true);
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
}

struct Forwarder {
    endpoint: Arc<Endpoint>,
    cancel: CancelToken,
    task: JoinHandle<()>,
}

impl Drop for Forwarder {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl Forwarder {
    async fn stop(mut self) {
        self.cancel.cancel();
        let _ = (&mut self.task).await;
    }

    fn start(listener: TcpListener, network: Network, endpoint: Endpoint) -> Self {
        let cancel = CancelToken::new();
        let signal = cancel.clone();
        let target = Arc::new(endpoint);
        let endpoint = target.clone();
        let task = tokio::spawn(async move {
            let mut clients = JoinSet::new();
            let checks = Arc::new(Mutex::new(None));
            let monitor = async {
                loop {
                    sleep(Duration::from_secs(2)).await;
                    if !network.present() {
                        break;
                    }
                }
            };
            tokio::pin!(monitor);
            loop {
                tokio::select! {
                    biased;
                    _ = signal.cancelled() => break,
                    _ = &mut monitor => break,
                    _ = clients.join_next(), if !clients.is_empty() => {},
                    accepted = listener.accept(), if clients.len() < 128 => {
                        let (client, peer) = match accepted {
                            Ok((client, std::net::SocketAddr::V4(peer))) => (client, peer),
                            Err(err) if matches!(err.kind(), std::io::ErrorKind::ConnectionAborted | std::io::ErrorKind::Interrupted) => continue,
                            _ => break,
                        };
                        if !network.permits(*peer.ip()) {
                            continue;
                        }
                        if !network.present() {
                            break;
                        }
                        clients.spawn(forward_client(client, endpoint.clone(), checks.clone()));
                    }
                }
            }
            drop(listener);
            clients.shutdown().await;
        });
        Self {
            cancel,
            task,
            endpoint: target,
        }
    }
}

struct Share {
    settings: Settings,
    running: Option<Forwarder>,
    message: Option<String>,
}

impl Share {
    async fn pause(&mut self) {
        self.message = self.view().message;
        if let Some(proxy) = self.running.take() {
            proxy.stop().await;
        }
    }

    fn view(&self) -> ShareView {
        let ended = self.running.as_ref().is_some_and(|r| r.task.is_finished());
        ShareView {
            settings: self.settings.clone(),
            active: self.running.is_some() && !ended,
            message: if ended {
                Some("The listener stopped. Check your network and share again.".into())
            } else {
                self.message.clone()
            },
        }
    }
}

#[derive(Clone, Default)]
pub struct LanShares {
    entries: Arc<Mutex<BTreeMap<String, Share>>>,
}

fn bind(settings: &Settings, endpoint: Endpoint) -> Result<Forwarder, String> {
    settings.validate()?;
    let addr = SocketAddrV4::new(settings.network.ip, settings.port);
    // Let a stopped Pocket restart while its old connections are in TIME_WAIT.
    // Never set SO_REUSEPORT or fall back to another address.
    let socket = tokio::net::TcpSocket::new_v4().map_err(|e| e.to_string())?;
    socket.set_reuseaddr(true).map_err(|e| e.to_string())?;
    let listener = socket
        .bind(addr.into())
        .and_then(|_| socket.listen(128))
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::AddrInUse {
                format!(
                    "{addr} is already in use. Choose another port or stop the existing forwarder."
                )
            } else {
                format!("Cannot listen on {addr}: {e}")
            }
        })?;
    Ok(Forwarder::start(
        listener,
        settings.network.clone(),
        endpoint,
    ))
}

impl LanShares {
    pub(crate) async fn check_networks(&self) {
        let mut entries = self.entries.lock().await;
        for entry in entries.values_mut() {
            if entry.message.is_none() && !entry.settings.network.present() {
                entry.pause().await;
                entry.message = Some(
                    "The network changed. Turn off sharing and choose a network again.".into(),
                );
            }
        }
    }

    pub(crate) async fn check_owner(&self, id: &str) {
        let target = self
            .entries
            .lock()
            .await
            .get(id)
            .and_then(|s| s.running.as_ref())
            .map(|r| r.endpoint.clone());
        if let Some(target) = target {
            if !target.still_owned().await {
                self.pause(id).await;
            }
        }
    }

    pub async fn list(&self) -> BTreeMap<String, ShareView> {
        self.entries
            .lock()
            .await
            .iter()
            .map(|(id, share)| (id.clone(), share.view()))
            .collect()
    }

    pub(crate) async fn enable(
        &self,
        id: String,
        settings: Settings,
        endpoint: Endpoint,
    ) -> Result<(), String> {
        let mut entries = self.entries.lock().await;
        if entries.contains_key(&id) {
            return Err("Turn off the existing LAN share before changing its settings.".into());
        }
        let running = Some(bind(&settings, endpoint)?);
        entries.insert(
            id,
            Share {
                settings,
                running,
                message: None,
            },
        );
        Ok(())
    }

    pub(crate) async fn pause(&self, id: &str) {
        if let Some(entry) = self.entries.lock().await.get_mut(id) {
            entry.pause().await;
        }
    }

    pub(crate) async fn disable(&self, id: &str) {
        if let Some(mut entry) = self.entries.lock().await.remove(id) {
            entry.pause().await;
        }
    }

    pub async fn shutdown(&self) {
        let mut entries = self.entries.lock().await;
        for (_, mut entry) in std::mem::take(&mut *entries) {
            entry.pause().await;
        }
    }

    pub(crate) async fn resume(&self, id: &str, endpoint: Endpoint) {
        let mut entries = self.entries.lock().await;
        if let Some(entry) = entries.get_mut(id) {
            if entry.running.is_none() && entry.message.is_none() {
                match bind(&entry.settings, endpoint) {
                    Ok(proxy) => entry.running = Some(proxy),
                    Err(err) => entry.message = Some(err),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn settings(port: u16) -> Settings {
        Settings {
            port,
            network: Network {
                name: "test".into(),
                ip: Ipv4Addr::LOCALHOST,
                prefix: 8,
            },
        }
    }
    fn endpoint(port: u16) -> Endpoint {
        Endpoint {
            port,
            runtime: ContainerRuntime::podman("/missing-engine"),
            owner: Owner::Test,
        }
    }

    #[test]
    fn only_hosts_in_actual_private_subnet_are_accepted() {
        let n =
            Network::from_interface("en0", [172, 20, 10, 3].into(), [255, 255, 255, 240].into())
                .unwrap();
        assert_eq!(n.prefix, 28);
        for addr in [[172, 20, 10, 1], [172, 20, 10, 14]] {
            assert!(n.permits(addr.into()));
        }
        for addr in [
            [172, 20, 10, 0],
            [172, 20, 10, 15],
            [172, 20, 10, 16],
            [192, 168, 0, 3],
            [127, 0, 0, 1],
        ] {
            assert!(!n.permits(addr.into()));
        }
        for addr in [
            [0, 0, 0, 0],
            [127, 0, 0, 1],
            [100, 64, 0, 1],
            [169, 254, 0, 1],
            [172, 32, 1, 1],
            [203, 0, 113, 1],
        ] {
            assert!(
                Network::from_interface("en0", addr.into(), [255, 255, 255, 0].into()).is_none()
            );
        }
        for mask in [
            [255, 0, 0, 0],
            [255, 255, 0, 128],
            [255, 255, 255, 255],
            [0; 4],
        ] {
            assert!(Network::from_interface("en0", n.ip, mask.into()).is_none());
        }
    }

    #[test]
    fn reject_privileged_port_forged_network_and_arbitrary_destination() {
        assert!(settings(1023).validate().is_err());
        let mut bad = settings(1024);
        bad.network.prefix = 0;
        assert!(bad.validate().is_err());
        let mut value = serde_json::to_value(settings(25565)).unwrap();
        value["target"] = serde_json::json!("127.0.0.1:18786");
        assert!(serde_json::from_value::<Settings>(value).is_err());
    }

    #[tokio::test]
    async fn port_conflicts_are_reported_and_do_not_create_a_share() {
        let held = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let shares = LanShares::default();
        let port = held.local_addr().unwrap().port();
        let err = shares
            .enable("id".into(), settings(port), endpoint(18806))
            .await
            .unwrap_err();
        assert!(err.contains("already in use"), "{err}");
        assert!(shares.list().await.is_empty());
    }

    /// Runs in a process of its own. On macOS a program started by a parallel
    /// test can briefly inherit the listener and keep its port open.
    #[tokio::test]
    async fn forwards_http_and_binary_tcp_until_paused_or_revoked() {
        const ALONE: &str = "POCKETS_LAN_TEST_ALONE";
        if std::env::var_os(ALONE).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "lan::tests::forwards_http_and_binary_tcp_until_paused_or_revoked",
                ])
                .env(ALONE, "1")
                .output()
                .unwrap();
            let log = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && log.contains("1 passed"),
                "{log}{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        timeout(Duration::from_secs(5), async {
            let upstream = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let port = upstream.local_addr().unwrap().port();
            // Below every system's automatic range, so no other process is
            // given this port while the share is paused.
            let first = 20_000 + (std::process::id() % 10_000) as u16;
            let addr = (first..first + 100)
                .find_map(|port| std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).ok())
                .expect("a free port")
                .local_addr()
                .unwrap();
            let shares = LanShares::default();
            shares
                .enable("id".into(), settings(addr.port()), endpoint(port))
                .await
                .unwrap();
            assert!(shares.list().await["id"].active);
            let mut clients = vec![];
            for data in [
                b"GET / HTTP/1.1\r\nHost: local\r\n\r\n".as_slice(),
                b"\x00\x01\xff\xfe\x00",
            ] {
                let mut client = TcpStream::connect(addr).await.unwrap();
                client.write_all(data).await.unwrap();
                let (mut server, _) = upstream.accept().await.unwrap();
                let mut buf = vec![0; data.len()];
                server.read_exact(&mut buf).await.unwrap();
                assert_eq!(buf, data);
                server.write_all(b"OK").await.unwrap();
                let mut answer = [0; 2];
                client.read_exact(&mut answer).await.unwrap();
                assert_eq!(&answer, b"OK");
                clients.push((client, server));
            }
            shares.pause("id").await;
            for (mut client, mut server) in clients {
                assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
                assert_eq!(server.read(&mut [0]).await.unwrap(), 0);
            }
            assert!(!shares.list().await["id"].active);
            assert!(TcpStream::connect(addr).await.is_err());
            shares.resume("id", endpoint(port)).await;
            let share = &shares.list().await["id"];
            assert!(share.active, "{share:?}");
            let _connected = TcpStream::connect(addr).await.unwrap();
            shares.disable("id").await;
            shares.resume("id", endpoint(port)).await;
            assert!(shares.list().await.is_empty());
            assert!(TcpStream::connect(addr).await.is_err());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn no_bytes_reach_a_port_without_verified_ownership() {
        timeout(Duration::from_secs(5), async {
            let upstream = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let addr = listener.local_addr().unwrap();
            let mut unowned = endpoint(upstream.local_addr().unwrap().port());
            unowned.owner = Owner::Service {
                project_id: "a".repeat(32),
                name: "web".into(),
            };
            let proxy = Forwarder::start(listener, settings(addr.port()).network, unowned);
            let mut client = TcpStream::connect(addr).await.unwrap();
            client.write_all(b"private").await.unwrap();
            let (mut server, _) = upstream.accept().await.unwrap();
            assert_eq!(server.read(&mut [0]).await.unwrap(), 0);
            proxy.stop().await;
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn network_loss_while_paused_requires_new_approval() {
        let shares = LanShares::default();
        let mut old = settings(25565);
        old.network.name = "gone".into();
        shares.entries.lock().await.insert(
            "id".into(),
            Share {
                settings: old,
                running: None,
                message: None,
            },
        );
        shares.check_networks().await;
        shares.entries.lock().await.get_mut("id").unwrap().settings = settings(25565);
        shares.resume("id", endpoint(18806)).await;
        let view = &shares.list().await["id"];
        assert!(!view.active && view.message.is_some());
        shares.shutdown().await;
        assert!(shares.list().await.is_empty());
    }
}
