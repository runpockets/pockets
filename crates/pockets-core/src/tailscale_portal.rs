//! Lightweight loopback HTTP portal (`127.0.0.1:18787`) backing Tailscale
//! Serve on HTTPS port 443 (`https://<node>.<tailnet>.ts.net`).
//!
//! Why loopback HTTP instead of `tailscale serve <dir>`?
//! On macOS, the App Store and Standalone GUI variants of `Tailscale.app` run
//! inside Apple's Network Extension sandbox and cannot serve local directories.
//! Proxying a loopback port (`http://127.0.0.1:18787`) works on every Tailscale
//! variant without `sudo` and lets us serve real `302 Found` redirects for
//! `/<pocket-slug>` plus a live HTML launcher and mobile Pocket shell at `/`.
//!
//! Port `18787` sits just below the managed Pocket range (`18788..=32767` in
//! `local_sites.rs`) so it never collides with an installed Pocket.

use std::borrow::Cow;
use std::collections::HashMap;
use std::future::Future;
use std::net::Ipv4Addr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Mutex};

use crate::favicon::{probe_running_pocket_favicon, FaviconAsset};

/// Fixed loopback port for the Tailscale launcher & named-slug redirector.
pub(crate) const PORTAL_LOCAL_PORT: u16 = 18787;

/// Hard cap on incoming HTTP request head size (16 KiB) so large cookies from
/// shared Pockets on the same tailnet hostname do not silently truncate headers.
const MAX_REQUEST_BYTES: usize = 16 * 1024;

/// Hard read/write timeout per connection so a slow client cannot hold a task.
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(5);

/// Bounded probe timeout when resolving a running Pocket's live favicon.
const FAVICON_PROBE_TIMEOUT: Duration = Duration::from_millis(600);

/// Maximum time to wait for a Pocket start/stop lifecycle call triggered from the launcher.
const CONTROL_ACTION_TIMEOUT: Duration = Duration::from_secs(60);

/// Bounded timeout for probing whether a running Pocket can be embedded in the portal iframe.
const PROBE_TIMEOUT: Duration = Duration::from_millis(2000);

/// Maximum response head bytes read when probing a Pocket's framing headers.
const MAX_PROBE_HEAD_BYTES: usize = 16 * 1024;

/// Maximum same-origin redirects followed during a Pocket embeddability probe.
const MAX_PROBE_REDIRECTS: usize = 3;

const SECURITY_HEADERS: &str = "X-Content-Type-Options: nosniff\r\n\
X-Frame-Options: DENY\r\n\
Referrer-Policy: no-referrer\r\n\
Connection: close\r\n";

const DEFAULT_CSP: &str = "default-src 'none'; img-src 'self'; manifest-src 'self'; style-src 'unsafe-inline'; frame-src 'none'; base-uri 'none'; frame-ancestors 'none'";
const FAVICON_CSP: &str = "default-src 'none'; sandbox; img-src 'self' data:; style-src 'unsafe-inline'; form-action 'none'; base-uri 'none'; frame-ancestors 'none'";

const FAVICON_SVG: &[u8] = include_bytes!("../../../apps/desktop/public/favicon.svg");
const FAVICON_ICO: &[u8] = include_bytes!("../../../apps/desktop/public/favicon.ico");
const ICON_SVG: &[u8] = include_bytes!("../../../apps/desktop/public/icon.svg");
const APPLE_TOUCH_ICON_PNG: &[u8] =
    include_bytes!("../../../apps/desktop/public/apple-touch-icon.png");
const ICON_192_PNG: &[u8] = include_bytes!("../../../apps/desktop/public/icon-192.png");
const ICON_512_PNG: &[u8] = include_bytes!("../../../apps/desktop/public/icon-512.png");
const PORTAL_JS: &[u8] = include_bytes!("assets/tailscale-portal.js");

const PORTAL_MANIFEST_JSON: &[u8] = br##"{
  "name": "Pockets",
  "short_name": "Pockets",
  "description": "Local-first home for personal self-hosted web apps.",
  "start_url": "/",
  "display": "standalone",
  "background_color": "#000000",
  "theme_color": "#000000",
  "icons": [
    {
      "src": "/icon.svg",
      "sizes": "any",
      "type": "image/svg+xml",
      "purpose": "any"
    },
    {
      "src": "/icon-192.png",
      "sizes": "192x192",
      "type": "image/png",
      "purpose": "any"
    },
    {
      "src": "/icon-512.png",
      "sizes": "512x512",
      "type": "image/png",
      "purpose": "any"
    },
    {
      "src": "/icon-512.png",
      "sizes": "512x512",
      "type": "image/png",
      "purpose": "maskable"
    }
  ]
}
"##;

const HEAD_META_LINKS: &str = r##"<meta name="theme-color" content="#f9f9f9" media="(prefers-color-scheme: light)" />
<meta name="theme-color" content="#000000" media="(prefers-color-scheme: dark)" />
<meta name="apple-mobile-web-app-title" content="Pockets" />
<meta name="apple-mobile-web-app-capable" content="yes" />
<meta name="apple-mobile-web-app-status-bar-style" content="default" />
<meta name="mobile-web-app-capable" content="yes" />
<link rel="icon" type="image/svg+xml" href="/favicon.svg" />
<link rel="icon" type="image/png" sizes="192x192" href="/icon-192.png" />
<link rel="icon" href="/favicon.ico" sizes="32x32" />
<link rel="apple-touch-icon" sizes="180x180" href="/apple-touch-icon.png" />
<link rel="manifest" href="/manifest.webmanifest" />"##;

const SVG_POCKETS_MARK: &str = r##"<svg class="pockets-mark" width="18" height="18" viewBox="0 0 500 500" fill="none" aria-hidden="true" focusable="false"><path d="M0 0 H500 V228 H92 V500 H0 V136 H408 V92 H0 Z" fill="currentColor"/><rect x="136" y="272" width="364" height="92" fill="var(--brand-mark-accent, #6BCB8B)"/><rect x="136" y="408" width="364" height="92" fill="var(--brand-mark-muted, #7A7A76)"/></svg>"##;

const SVG_CHEVRON_DOWN: &str = r#"<svg class="shell-chevron" width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true" focusable="false"><path d="m6 9 6 6 6-6"/></svg>"#;

const SVG_FULLSCREEN: &str = r#"<svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true" focusable="false"><path d="M8 3H5a2 2 0 0 0-2 2v3"/><path d="M21 8V5a2 2 0 0 0-2-2h-3"/><path d="M3 16v3a2 2 0 0 0 2 2h3"/><path d="M16 21h3a2 2 0 0 0 2-2v-3"/></svg>"#;

const SVG_MORE: &str = r#"<svg width="18" height="18" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true" focusable="false"><circle cx="5" cy="12" r="1.75"/><circle cx="12" cy="12" r="1.75"/><circle cx="19" cy="12" r="1.75"/></svg>"#;

const SVG_RELOAD: &str = r#"<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true" focusable="false"><path d="M20 12a8 8 0 1 1-2.34-5.66"/><path d="M20 4v4h-4"/></svg>"#;

const SVG_EXTERNAL: &str = r#"<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true" focusable="false"><path d="M14 4h6v6"/><path d="M20 4 11 13"/><path d="M18 13v6a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1V7a1 1 0 0 1 1-1h6"/></svg>"#;

const SVG_COPY: &str = r#"<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true" focusable="false"><rect x="8" y="8" width="12" height="12" rx="2"/><path d="M6 16H5a1 1 0 0 1-1-1V5a1 1 0 0 1 1-1h10a1 1 0 0 1 1 1v1"/></svg>"#;

const SVG_GRID: &str = r#"<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true" focusable="false"><rect x="3" y="3" width="7" height="7"/><rect x="14" y="3" width="7" height="7"/><rect x="14" y="14" width="7" height="7"/><rect x="3" y="14" width="7" height="7"/></svg>"#;

/// One Pocket entry shown on the Tailscale launcher and reachable via `/<slug>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PortalEntry {
    pub id: String,
    pub slug: String,
    pub name: String,
    pub description: String,
    /// Active Tailscale HTTPS port (`Some(18788)`) when running & served, or
    /// `None` while the Pocket is stopped/paused.
    pub port: Option<u16>,
    /// Resolved favicon asset for the Pocket switcher dropdown, if available.
    pub favicon: Option<FaviconAsset>,
}

/// Authoritative in-memory snapshot served by the portal listener.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PortalSnapshot {
    pub dns_name: String,
    pub entries: Vec<PortalEntry>,
}

struct RunningPortal {
    shutdown: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

/// Lifecycle action triggered from the Tailscale launcher's Start/Stop buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PortalAction {
    Start,
    Stop,
}

pub(crate) type LifecycleHandler = Arc<
    dyn Fn(String, PortalAction) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>>
        + Send
        + Sync,
>;

type FaviconCache = Arc<RwLock<HashMap<(String, u16), FaviconAsset>>>;
type SharedLifecycleHandler = Arc<RwLock<Option<LifecycleHandler>>>;

/// Managed state owning the optional `127.0.0.1:18787` portal server.
pub struct TailscalePortal {
    snapshot: Arc<RwLock<PortalSnapshot>>,
    favicon_cache: FaviconCache,
    lifecycle_handler: SharedLifecycleHandler,
    control_token: Arc<String>,
    running: Arc<AtomicBool>,
    handle: Mutex<Option<RunningPortal>>,
}

impl Default for TailscalePortal {
    fn default() -> Self {
        let token = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        Self {
            snapshot: Arc::new(RwLock::new(PortalSnapshot::default())),
            favicon_cache: Arc::new(RwLock::new(HashMap::new())),
            lifecycle_handler: Arc::new(RwLock::new(None)),
            control_token: Arc::new(token),
            running: Arc::new(AtomicBool::new(false)),
            handle: Mutex::new(None),
        }
    }
}

impl TailscalePortal {
    pub(crate) fn set_lifecycle_handler(&self, handler: LifecycleHandler) {
        if let Ok(mut guard) = self.lifecycle_handler.write() {
            *guard = Some(handler);
        }
    }

    pub(crate) fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    pub(crate) fn update_snapshot(&self, mut next: PortalSnapshot) {
        if let Ok(cache) = self.favicon_cache.read() {
            for entry in &mut next.entries {
                if entry.favicon.is_none() {
                    if let Some(port) = entry.port {
                        if let Some(cached) = cache.get(&(entry.id.clone(), port)) {
                            entry.favicon = Some(cached.clone());
                        }
                    }
                }
            }
        }
        if let Ok(mut guard) = self.snapshot.write() {
            *guard = next;
        }
    }

    /// Updates the snapshot and starts the `127.0.0.1:18787` listener if not
    /// already running.
    pub(crate) async fn ensure_running(&self, next: PortalSnapshot) -> Result<(), String> {
        self.update_snapshot(next);
        let snap_ref = Arc::clone(&self.snapshot);
        let cache_ref = Arc::clone(&self.favicon_cache);
        tokio::spawn(async move {
            populate_missing_favicons(&snap_ref, &cache_ref).await;
        });

        let mut guard = self.handle.lock().await;
        if guard
            .as_ref()
            .is_some_and(|handle| !handle.task.is_finished())
        {
            return Ok(());
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, PORTAL_LOCAL_PORT))
            .await
            .map_err(|err| {
                format!("Could not bind Tailscale portal on 127.0.0.1:{PORTAL_LOCAL_PORT}: {err}")
            })?;
        let (tx, mut rx) = watch::channel(false);
        let snapshot = Arc::clone(&self.snapshot);
        let favicon_cache = Arc::clone(&self.favicon_cache);
        let lifecycle_handler = Arc::clone(&self.lifecycle_handler);
        let control_token = Arc::clone(&self.control_token);
        let running = Arc::clone(&self.running);
        running.store(true, Ordering::Release);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = rx.changed() => {
                        if changed.is_err() || *rx.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, _)) => {
                                let snapshot = Arc::clone(&snapshot);
                                let favicon_cache = Arc::clone(&favicon_cache);
                                let lifecycle_handler = Arc::clone(&lifecycle_handler);
                                let control_token = Arc::clone(&control_token);
                                tokio::spawn(async move {
                                    let _ = handle_connection(
                                        stream,
                                        snapshot,
                                        favicon_cache,
                                        lifecycle_handler,
                                        &control_token,
                                    )
                                    .await;
                                });
                            }
                            Err(_) => {
                                tokio::time::sleep(Duration::from_millis(25)).await;
                                continue;
                            }
                        }
                    }
                }
            }
            running.store(false, Ordering::Release);
        });
        *guard = Some(RunningPortal { shutdown: tx, task });
        Ok(())
    }

    /// Stops the portal listener and clears the snapshot.
    pub async fn stop(&self) {
        self.update_snapshot(PortalSnapshot::default());
        if let Ok(mut cache) = self.favicon_cache.write() {
            cache.clear();
        }
        let mut guard = self.handle.lock().await;
        if let Some(handle) = guard.take() {
            let _ = handle.shutdown.send(true);
            handle.task.abort();
            let _ = handle.task.await;
        }
        self.running.store(false, Ordering::Release);
    }
}

async fn populate_missing_favicons(
    snapshot: &Arc<RwLock<PortalSnapshot>>,
    favicon_cache: &FaviconCache,
) {
    let pending: Vec<(String, u16)> = {
        let Ok(snap) = snapshot.read() else {
            return;
        };
        let Ok(cache) = favicon_cache.read() else {
            return;
        };
        snap.entries
            .iter()
            .filter_map(|entry| {
                let port = entry.port?;
                let key = (entry.id.clone(), port);
                if entry.favicon.is_some() || cache.contains_key(&key) {
                    None
                } else {
                    Some(key)
                }
            })
            .collect()
    };
    if pending.is_empty() {
        return;
    }

    let mut probed = Vec::new();
    for (id, port) in pending {
        if let Some(favicon) = probe_running_pocket_favicon(port).await {
            probed.push((id, port, favicon));
        }
    }
    if probed.is_empty() {
        return;
    }

    if let Ok(mut cache) = favicon_cache.write() {
        for (id, port, favicon) in &probed {
            cache.insert((id.clone(), *port), favicon.clone());
        }
    }
    if let Ok(mut snap) = snapshot.write() {
        for entry in &mut snap.entries {
            if entry.favicon.is_none() {
                if let Some(port) = entry.port {
                    if let Some((_, _, favicon)) = probed
                        .iter()
                        .find(|(id, p, _)| id == &entry.id && *p == port)
                    {
                        entry.favicon = Some(favicon.clone());
                    }
                }
            }
        }
    }
}

#[derive(Debug, Default)]
struct RequestHeaders {
    host: Option<String>,
    origin: Option<String>,
    sec_fetch_site: Option<String>,
    portal_header: Option<String>,
    portal_token: Option<String>,
}

fn parse_request_headers(head: &str) -> RequestHeaders {
    let mut headers = RequestHeaders::default();
    for line in head.lines().skip(1) {
        if line.is_empty() {
            break;
        }
        if let Some((name, val)) = line.split_once(':') {
            let trimmed_val = val.trim();
            if name.eq_ignore_ascii_case("host") {
                headers.host = Some(trimmed_val.to_owned());
            } else if name.eq_ignore_ascii_case("origin") {
                headers.origin = Some(trimmed_val.to_owned());
            } else if name.eq_ignore_ascii_case("sec-fetch-site") {
                headers.sec_fetch_site = Some(trimmed_val.to_owned());
            } else if name.eq_ignore_ascii_case("x-pockets-portal") {
                headers.portal_header = Some(trimmed_val.to_owned());
            } else if name.eq_ignore_ascii_case("x-pockets-portal-token") {
                headers.portal_token = Some(trimmed_val.to_owned());
            }
        }
    }
    headers
}

fn host_matches_portal(host: Option<&str>, dns_name: &str) -> bool {
    let Some(raw) = host.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    if dns_name.is_empty() {
        return false;
    }
    let expected_port = format!("{dns_name}:443");
    raw.eq_ignore_ascii_case(dns_name) || raw.eq_ignore_ascii_case(&expected_port)
}

fn constant_time_eq_bytes(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn validate_control_request(
    target: &str,
    headers: &RequestHeaders,
    snapshot: &PortalSnapshot,
    expected_control_token: &str,
) -> Result<(String, PortalAction), HttpResponse> {
    if target.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(HttpResponse::json(
            "400 Bad Request",
            serde_json::json!({ "ok": false, "error": "Invalid request path." }),
        ));
    }
    let raw_path = target.split_once('?').map(|(p, _)| p).unwrap_or(target);
    let trimmed = raw_path.trim_start_matches('/');
    let Some(rest) = trimmed.strip_prefix("_control/") else {
        return Err(HttpResponse::html(
            "405 Method Not Allowed",
            render_simple_page(
                "Method not allowed",
                "Only GET and HEAD requests are supported.",
                false,
            ),
        ));
    };

    if !host_matches_portal(headers.host.as_deref(), &snapshot.dns_name) {
        return Err(HttpResponse::json(
            "403 Forbidden",
            serde_json::json!({ "ok": false, "error": "Refused request with unexpected Host header." }),
        ));
    }
    if !expected_control_token.is_empty() {
        let token_ok = headers.portal_token.as_deref().is_some_and(|provided| {
            constant_time_eq_bytes(provided.as_bytes(), expected_control_token.as_bytes())
        });
        if !token_ok {
            return Err(HttpResponse::json(
                "403 Forbidden",
                serde_json::json!({ "ok": false, "error": "Invalid or missing portal control token. Reload the launcher and try again." }),
            ));
        }
    }
    if headers.portal_header.as_deref() != Some("1") {
        return Err(HttpResponse::json(
            "403 Forbidden",
            serde_json::json!({ "ok": false, "error": "Missing required portal header." }),
        ));
    }
    if let Some(site) = headers.sec_fetch_site.as_deref() {
        if !site.eq_ignore_ascii_case("same-origin") {
            return Err(HttpResponse::json(
                "403 Forbidden",
                serde_json::json!({ "ok": false, "error": "Refused cross-origin control request." }),
            ));
        }
    }
    let expected_origin = format!("https://{}", snapshot.dns_name);
    let origin_ok = !snapshot.dns_name.is_empty()
        && headers
            .origin
            .as_deref()
            .is_some_and(|origin| origin.eq_ignore_ascii_case(&expected_origin));
    if !origin_ok {
        return Err(HttpResponse::json(
            "403 Forbidden",
            serde_json::json!({ "ok": false, "error": "Refused control request from untrusted origin." }),
        ));
    }

    let Some((slug, action_str)) = rest.split_once('/') else {
        return Err(HttpResponse::json(
            "404 Not Found",
            serde_json::json!({ "ok": false, "error": "Unknown control route." }),
        ));
    };
    let action = match action_str {
        "start" => PortalAction::Start,
        "stop" => PortalAction::Stop,
        _ => {
            return Err(HttpResponse::json(
                "404 Not Found",
                serde_json::json!({ "ok": false, "error": "Unknown control action." }),
            ));
        }
    };

    let Some(entry) = snapshot
        .entries
        .iter()
        .find(|entry| entry.slug.eq_ignore_ascii_case(slug))
    else {
        return Err(HttpResponse::json(
            "404 Not Found",
            serde_json::json!({ "ok": false, "error": "No shared Pocket matches this address." }),
        ));
    };

    Ok((entry.id.clone(), action))
}

fn is_probe_target(target: &str) -> bool {
    let raw_path = target.split_once('?').map(|(p, _)| p).unwrap_or(target);
    raw_path.trim_start_matches('/').starts_with("_probe/")
}

fn percent_decode_path_segment(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| raw.to_owned())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FrameEmbedCheck {
    Allowed,
    Blocked { header: String, message: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RedirectTarget {
    SameOriginPath(String),
    CrossOrigin(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProbeVerdict {
    Embeddable,
    Blocked {
        reason: &'static str,
        header: Option<String>,
        message: String,
    },
    Unreachable {
        message: String,
    },
}

fn csp_host_matches(pattern: &str, portal_dns: &str) -> bool {
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return false;
    }
    if pattern == "*" {
        return true;
    }
    if let Some(suffix) = pattern.strip_prefix("*.") {
        if suffix.is_empty() {
            return false;
        }
        let dns_lower = portal_dns.to_ascii_lowercase();
        let dot_suffix = format!(".{}", suffix.to_ascii_lowercase());
        return dns_lower.len() > dot_suffix.len() && dns_lower.ends_with(&dot_suffix);
    }
    pattern.eq_ignore_ascii_case(portal_dns)
}

fn csp_source_allows_portal(token: &str, portal_dns: &str, pocket_port: u16) -> bool {
    let trimmed = token.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("'none'") {
        return false;
    }
    if trimmed.eq_ignore_ascii_case("'self'") {
        return pocket_port == 443;
    }
    if trimmed == "*" || trimmed.eq_ignore_ascii_case("https:") {
        return true;
    }
    // Reject other schemes like `http:`, `data:`, etc.
    if trimmed.ends_with(':') && !trimmed.contains("://") {
        return false;
    }
    let rest = if let Some((scheme, after)) = trimmed.split_once("://") {
        if !scheme.eq_ignore_ascii_case("https") {
            return false;
        }
        after
    } else {
        trimmed
    };
    // Strip optional path suffix.
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return false;
    }
    let (host, port_opt) = match authority.rsplit_once(':') {
        Some((h, p)) if !h.contains(']') => (h, Some(p)),
        _ => (authority, None),
    };
    if !csp_host_matches(host, portal_dns) {
        return false;
    }
    match port_opt {
        None => true, // Default HTTPS port 443 matches the portal origin.
        Some("*") => true,
        Some("443") => true,
        Some(_) => false,
    }
}

fn evaluate_frame_headers(
    headers: &[(String, String)],
    portal_dns: &str,
    pocket_port: u16,
) -> FrameEmbedCheck {
    let mut has_frame_ancestors = false;

    for (name, value) in headers {
        if name.eq_ignore_ascii_case("content-security-policy") {
            for directive in value.split(';') {
                let mut parts = directive.split_whitespace();
                let Some(dir_name) = parts.next() else {
                    continue;
                };
                if !dir_name.eq_ignore_ascii_case("frame-ancestors") {
                    continue;
                }
                has_frame_ancestors = true;
                let sources: Vec<&str> = parts.collect();
                let allowed = sources
                    .iter()
                    .any(|src| csp_source_allows_portal(src, portal_dns, pocket_port));
                if !allowed {
                    let raw_dir = directive.trim();
                    return FrameEmbedCheck::Blocked {
                        header: format!("Content-Security-Policy: {raw_dir}"),
                        message: format!(
                            "This Pocket blocks embedded viewing ({raw_dir}) from https://{portal_dns}. Open it directly in a new tab instead."
                        ),
                    };
                }
            }
        }
    }

    // Per CSP3, a `frame-ancestors` directive obsoletes `X-Frame-Options`.
    if !has_frame_ancestors {
        let portal_origin = format!("https://{portal_dns}");
        for (name, value) in headers {
            if !name.eq_ignore_ascii_case("x-frame-options") {
                continue;
            }
            for token in value.split(',') {
                let norm = token.trim();
                if norm.is_empty() {
                    continue;
                }
                if norm.eq_ignore_ascii_case("DENY") {
                    return FrameEmbedCheck::Blocked {
                        header: "X-Frame-Options: DENY".to_owned(),
                        message: "This Pocket sets X-Frame-Options: DENY, which prevents embedded viewing in Safari. Open it directly in a new tab instead.".to_owned(),
                    };
                }
                if norm.eq_ignore_ascii_case("SAMEORIGIN") && pocket_port != 443 {
                    return FrameEmbedCheck::Blocked {
                        header: "X-Frame-Options: SAMEORIGIN".to_owned(),
                        message: format!(
                            "This Pocket sets X-Frame-Options: SAMEORIGIN, which Safari blocks across ports (:443 to :{pocket_port}). Open it directly in a new tab instead."
                        ),
                    };
                }
                if let Some(rest) = norm.strip_prefix("ALLOW-FROM ").or_else(|| {
                    norm.get(..11)
                        .filter(|p| p.eq_ignore_ascii_case("ALLOW-FROM "))
                        .map(|_| &norm[11..])
                }) {
                    let allowed_origin = rest.trim().trim_end_matches('/');
                    if !allowed_origin.eq_ignore_ascii_case(&portal_origin) {
                        return FrameEmbedCheck::Blocked {
                            header: format!("X-Frame-Options: {norm}"),
                            message: "This Pocket restricts framing via X-Frame-Options. Open it directly in a new tab instead.".to_owned(),
                        };
                    }
                }
            }
        }
    }

    FrameEmbedCheck::Allowed
}

fn resolve_probe_redirect(
    current_path: &str,
    location: &str,
    dns_name: &str,
    pocket_port: u16,
) -> RedirectTarget {
    let loc = location.trim();
    if loc.is_empty() || loc.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return RedirectTarget::CrossOrigin(loc.to_owned());
    }
    let normalized = if loc.starts_with("//") {
        Cow::Owned(format!("https:{loc}"))
    } else {
        Cow::Borrowed(loc)
    };
    if normalized.starts_with('/') {
        let without_fragment = normalized
            .split_once('#')
            .map(|(before, _)| before)
            .unwrap_or(&normalized);
        return RedirectTarget::SameOriginPath(without_fragment.to_owned());
    }
    if let Some((scheme, rest)) = normalized.split_once("://") {
        let expected_authority = format!("{dns_name}:{pocket_port}");
        let (authority, tail) = match rest.find(['/', '?', '#']) {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, ""),
        };
        if scheme.eq_ignore_ascii_case("https")
            && authority.eq_ignore_ascii_case(&expected_authority)
        {
            let without_fragment = tail
                .split_once('#')
                .map(|(before, _)| before)
                .unwrap_or(tail);
            let next_path = if without_fragment.is_empty() {
                "/".to_owned()
            } else if without_fragment.starts_with('?') {
                format!("/{without_fragment}")
            } else {
                without_fragment.to_owned()
            };
            return RedirectTarget::SameOriginPath(next_path);
        }
        return RedirectTarget::CrossOrigin(normalized.into_owned());
    }
    // Relative path without leading slash.
    let without_fragment = normalized
        .split_once('#')
        .map(|(before, _)| before)
        .unwrap_or(&normalized);
    if without_fragment.starts_with('?') {
        let base_path = current_path
            .split_once('?')
            .map(|(p, _)| p)
            .unwrap_or(current_path);
        return RedirectTarget::SameOriginPath(format!("{base_path}{without_fragment}"));
    }
    let base_path = current_path
        .split_once('?')
        .map(|(p, _)| p)
        .unwrap_or(current_path);
    let dir = match base_path.rfind('/') {
        Some(idx) => &base_path[..=idx],
        None => "/",
    };
    RedirectTarget::SameOriginPath(format!("{dir}{without_fragment}"))
}

fn parse_http_head(raw: &[u8]) -> Option<(u16, Vec<(String, String)>)> {
    let head_str = String::from_utf8_lossy(raw);
    let mut lines = head_str.lines();
    let status_line = lines.next()?;
    let status_code: u16 = status_line.split_whitespace().nth(1)?.parse().ok()?;
    let mut headers = Vec::new();
    for line in lines {
        let trimmed = line.trim_end_matches('\r');
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            headers.push((name.trim().to_owned(), value.trim().to_owned()));
        }
    }
    Some((status_code, headers))
}

async fn fetch_loopback_head(
    port: u16,
    dns_name: &str,
    path: &str,
) -> Result<(u16, Vec<(String, String)>), String> {
    let fut = async {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .map_err(|err| format!("connection failed: {err}"))?;
        let req = format!(
            "GET {path} HTTP/1.1\r\n\
             Host: {dns_name}:{port}\r\n\
             X-Forwarded-Proto: https\r\n\
             X-Forwarded-Host: {dns_name}:{port}\r\n\
             Accept: text/html,application/xhtml+xml,*/*;q=0.8\r\n\
             Connection: close\r\n\r\n"
        );
        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|err| format!("write failed: {err}"))?;

        let mut buf = vec![0u8; MAX_PROBE_HEAD_BYTES];
        let mut filled = 0usize;
        while filled < buf.len() {
            let n = stream
                .read(&mut buf[filled..])
                .await
                .map_err(|err| format!("read failed: {err}"))?;
            if n == 0 {
                break;
            }
            filled += n;
            if let Some(pos) = buf[..filled].windows(4).position(|w| w == b"\r\n\r\n") {
                filled = pos + 4;
                break;
            }
        }
        if filled == 0 {
            return Err("empty response".to_owned());
        }
        parse_http_head(&buf[..filled]).ok_or_else(|| "invalid HTTP response".to_owned())
    };

    tokio::time::timeout(PROBE_TIMEOUT, fut)
        .await
        .map_err(|_| "timed out".to_owned())?
}

async fn probe_pocket_embeddability_with<F, Fut>(
    port: u16,
    dns_name: &str,
    pocket_name: &str,
    mut fetch_head: F,
) -> ProbeVerdict
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Result<(u16, Vec<(String, String)>), String>>,
{
    let mut current_path = "/".to_owned();
    for _ in 0..=MAX_PROBE_REDIRECTS {
        let (status, headers) = match fetch_head(current_path.clone()).await {
            Ok(res) => res,
            Err(_) => {
                return ProbeVerdict::Unreachable {
                    message: format!(
                        "{pocket_name} did not respond on port {port}. Check that it is running or try opening it directly in a new tab."
                    ),
                };
            }
        };

        if let FrameEmbedCheck::Blocked { header, message } =
            evaluate_frame_headers(&headers, dns_name, port)
        {
            return ProbeVerdict::Blocked {
                reason: "frame_blocked",
                header: Some(header),
                message,
            };
        }

        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if let Some((_, location)) = headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("location"))
            {
                match resolve_probe_redirect(&current_path, location, dns_name, port) {
                    RedirectTarget::SameOriginPath(next_path) => {
                        current_path = next_path;
                        continue;
                    }
                    RedirectTarget::CrossOrigin(dest) => {
                        return ProbeVerdict::Blocked {
                            reason: "redirect_blocked",
                            header: Some(format!("Location: {dest}")),
                            message: format!(
                                "{pocket_name} redirects to another address ({dest}), which cannot load inside the launcher frame. Open it directly in a new tab instead."
                            ),
                        };
                    }
                }
            }
        }

        return ProbeVerdict::Embeddable;
    }

    ProbeVerdict::Embeddable
}

async fn handle_probe_request(
    target: &str,
    headers: &RequestHeaders,
    snapshot: &PortalSnapshot,
) -> HttpResponse {
    handle_probe_request_with(target, headers, snapshot, |port, dns, path| async move {
        fetch_loopback_head(port, &dns, &path).await
    })
    .await
}

async fn handle_probe_request_with<F, Fut>(
    target: &str,
    headers: &RequestHeaders,
    snapshot: &PortalSnapshot,
    mut fetch_head: F,
) -> HttpResponse
where
    F: FnMut(u16, String, String) -> Fut,
    Fut: Future<Output = Result<(u16, Vec<(String, String)>), String>>,
{
    if target.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return HttpResponse::json(
            "400 Bad Request",
            serde_json::json!({
                "ok": false,
                "embeddable": false,
                "reason": "bad_request",
                "message": "Invalid probe path."
            }),
        );
    }
    if !host_matches_portal(headers.host.as_deref(), &snapshot.dns_name) {
        return HttpResponse::json(
            "403 Forbidden",
            serde_json::json!({
                "ok": false,
                "embeddable": false,
                "reason": "forbidden",
                "message": "Refused request with unexpected Host header."
            }),
        );
    }
    if let Some(site) = headers.sec_fetch_site.as_deref() {
        if !site.eq_ignore_ascii_case("same-origin") {
            return HttpResponse::json(
                "403 Forbidden",
                serde_json::json!({
                    "ok": false,
                    "embeddable": false,
                    "reason": "forbidden",
                    "message": "Refused cross-origin probe request."
                }),
            );
        }
    }

    let raw_path = target.split_once('?').map(|(p, _)| p).unwrap_or(target);
    let trimmed = raw_path.trim_start_matches('/');
    let Some(raw_key) = trimmed.strip_prefix("_probe/") else {
        return HttpResponse::json(
            "404 Not Found",
            serde_json::json!({
                "ok": false,
                "embeddable": false,
                "reason": "not_found",
                "message": "Unknown probe route."
            }),
        );
    };
    if raw_key.is_empty() || raw_key.contains('/') {
        return HttpResponse::json(
            "404 Not Found",
            serde_json::json!({
                "ok": false,
                "embeddable": false,
                "reason": "not_found",
                "message": "No shared Pocket matches this address."
            }),
        );
    }

    let key = percent_decode_path_segment(raw_key);
    let Some(entry) = snapshot
        .entries
        .iter()
        .find(|entry| entry.slug.eq_ignore_ascii_case(&key) || entry.id.eq_ignore_ascii_case(&key))
    else {
        return HttpResponse::json(
            "404 Not Found",
            serde_json::json!({
                "ok": false,
                "embeddable": false,
                "reason": "not_found",
                "message": "No shared Pocket matches this address."
            }),
        );
    };

    let Some(port) = entry.port else {
        return HttpResponse::json(
            "200 OK",
            serde_json::json!({
                "ok": true,
                "embeddable": false,
                "reason": "stopped",
                "message": format!("{} is stopped. Start it from the launcher to open it.", entry.name)
            }),
        );
    };

    let direct_url = format!("https://{}:{port}/", snapshot.dns_name);
    let dns_owned = snapshot.dns_name.clone();
    match probe_pocket_embeddability_with(port, &snapshot.dns_name, &entry.name, |path| {
        fetch_head(port, dns_owned.clone(), path)
    })
    .await
    {
        ProbeVerdict::Embeddable => HttpResponse::json(
            "200 OK",
            serde_json::json!({
                "ok": true,
                "embeddable": true,
                "reason": "ok",
                "directUrl": direct_url
            }),
        ),
        ProbeVerdict::Blocked {
            reason,
            header,
            message,
        } => HttpResponse::json(
            "200 OK",
            serde_json::json!({
                "ok": true,
                "embeddable": false,
                "reason": reason,
                "header": header,
                "message": message,
                "directUrl": direct_url
            }),
        ),
        ProbeVerdict::Unreachable { message } => HttpResponse::json(
            "200 OK",
            serde_json::json!({
                "ok": true,
                "embeddable": false,
                "reason": "unreachable",
                "message": message,
                "directUrl": direct_url
            }),
        ),
    }
}

async fn handle_connection(
    mut stream: TcpStream,
    snapshot: Arc<RwLock<PortalSnapshot>>,
    favicon_cache: FaviconCache,
    lifecycle_handler: SharedLifecycleHandler,
    control_token: &str,
) -> Result<(), ()> {
    let mut buf = vec![0u8; MAX_REQUEST_BYTES];
    let mut filled = 0usize;
    let mut found_end = false;
    let read_result = tokio::time::timeout(CONNECTION_TIMEOUT, async {
        while filled < buf.len() {
            let n = stream.read(&mut buf[filled..]).await.map_err(|_| ())?;
            if n == 0 {
                break;
            }
            filled += n;
            if buf[..filled].windows(4).any(|w| w == b"\r\n\r\n") {
                found_end = true;
                break;
            }
        }
        Ok::<(), ()>(())
    })
    .await;
    if read_result.is_err() || filled == 0 {
        return Err(());
    }
    if !found_end && filled >= buf.len() {
        let resp = HttpResponse::html(
            "431 Request Header Fields Too Large",
            render_simple_page(
                "Request headers too large",
                "Clear large site cookies for this hostname and try again.",
                false,
            ),
        );
        let bytes = resp.to_http_bytes(false);
        let _ = tokio::time::timeout(CONNECTION_TIMEOUT, stream.write_all(&bytes)).await;
        let _ = stream.shutdown().await;
        return Ok(());
    }
    let head = String::from_utf8_lossy(&buf[..filled]);
    let request_line = head.lines().next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");
    let headers = parse_request_headers(&head);

    let snap_check = snapshot.read().map(|g| g.clone()).unwrap_or_default();
    let response = if !host_matches_portal(headers.host.as_deref(), &snap_check.dns_name) {
        HttpResponse::html(
            "403 Forbidden",
            render_simple_page(
                "Forbidden",
                "Open Pockets through its Tailscale hostname.",
                false,
            ),
        )
    } else if method == "POST" {
        let snap = snap_check;
        match validate_control_request(target, &headers, &snap, control_token) {
            Err(err_resp) => err_resp,
            Ok((project_id, action)) => {
                let handler = lifecycle_handler
                    .read()
                    .ok()
                    .and_then(|guard| guard.clone());
                match handler {
                    None => HttpResponse::json(
                        "503 Service Unavailable",
                        serde_json::json!({
                            "ok": false,
                            "error": "Pocket controls are unavailable in this session."
                        }),
                    ),
                    Some(cb) => {
                        match tokio::time::timeout(CONTROL_ACTION_TIMEOUT, cb(project_id, action))
                            .await
                        {
                            Ok(Ok(())) => {
                                HttpResponse::json("200 OK", serde_json::json!({ "ok": true }))
                            }
                            Ok(Err(err)) => HttpResponse::json(
                                "500 Internal Server Error",
                                serde_json::json!({ "ok": false, "error": err }),
                            ),
                            Err(_) => HttpResponse::json(
                                "504 Gateway Timeout",
                                serde_json::json!({
                                    "ok": false,
                                    "error": "Timed out waiting for Pocket to change state."
                                }),
                            ),
                        }
                    }
                }
            }
        }
    } else if method == "GET" && is_probe_target(target) {
        let snap = snap_check;
        handle_probe_request(target, &headers, &snap).await
    } else {
        let raw_path = target.split_once('?').map(|(p, _)| p).unwrap_or(target);
        let trimmed = raw_path.trim_start_matches('/');
        if (method == "GET" || method == "HEAD")
            && (trimmed.is_empty() || trimmed == "index.html" || trimmed.starts_with("_favicon/"))
        {
            let _ = tokio::time::timeout(
                FAVICON_PROBE_TIMEOUT,
                populate_missing_favicons(&snapshot, &favicon_cache),
            )
            .await;
        }
        let snap = snapshot.read().map(|g| g.clone()).unwrap_or_default();
        render_response_with_token(method, target, &snap, control_token)
    };

    let bytes = response.to_http_bytes(method == "HEAD");
    let _ = tokio::time::timeout(CONNECTION_TIMEOUT, stream.write_all(&bytes)).await;
    let _ = stream.shutdown().await;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct HttpResponse {
    pub status: &'static str,
    pub location: Option<String>,
    pub content_type: Option<&'static str>,
    pub cache_control: &'static str,
    pub csp: Cow<'static, str>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    fn html(status: &'static str, body: String) -> Self {
        Self::html_with_csp(status, body, Cow::Borrowed(DEFAULT_CSP))
    }

    fn html_with_csp(status: &'static str, body: String, csp: Cow<'static, str>) -> Self {
        Self {
            status,
            location: None,
            content_type: Some("text/html; charset=utf-8"),
            cache_control: "no-store",
            csp,
            body: body.into_bytes(),
        }
    }

    fn redirect(location: String) -> Self {
        Self {
            status: "302 Found",
            location: Some(location),
            content_type: None,
            cache_control: "no-store",
            csp: Cow::Borrowed(DEFAULT_CSP),
            body: Vec::new(),
        }
    }

    fn json(status: &'static str, value: serde_json::Value) -> Self {
        let body = serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec());
        Self {
            status,
            location: None,
            content_type: Some("application/json; charset=utf-8"),
            cache_control: "no-store",
            csp: Cow::Borrowed(DEFAULT_CSP),
            body,
        }
    }

    fn asset(
        content_type: &'static str,
        cache_control: &'static str,
        bytes: &'static [u8],
    ) -> Self {
        Self {
            status: "200 OK",
            location: None,
            content_type: Some(content_type),
            cache_control,
            csp: Cow::Borrowed(DEFAULT_CSP),
            body: bytes.to_vec(),
        }
    }

    fn to_http_bytes(&self, head_only: bool) -> Vec<u8> {
        let mut head = String::new();
        head.push_str("HTTP/1.1 ");
        head.push_str(self.status);
        head.push_str("\r\n");
        if let Some(loc) = &self.location {
            head.push_str("Location: ");
            head.push_str(loc);
            head.push_str("\r\n");
        }
        if let Some(content_type) = self.content_type {
            head.push_str("Content-Type: ");
            head.push_str(content_type);
            head.push_str("\r\n");
        }
        head.push_str(&format!("Content-Length: {}\r\n", self.body.len()));
        head.push_str("Cache-Control: ");
        head.push_str(self.cache_control);
        head.push_str("\r\n");
        head.push_str("Content-Security-Policy: ");
        head.push_str(&self.csp);
        head.push_str("\r\n");
        head.push_str(SECURITY_HEADERS);
        head.push_str("\r\n");

        let mut out = head.into_bytes();
        if !head_only {
            out.extend_from_slice(&self.body);
        }
        out
    }
}

fn is_valid_csp_host(host: &str) -> bool {
    !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
}

fn launcher_csp(snapshot: &PortalSnapshot) -> String {
    let mut frame_origins = Vec::new();
    if is_valid_csp_host(&snapshot.dns_name) {
        for entry in &snapshot.entries {
            if let Some(port) = entry.port {
                let origin = format!("https://{}:{port}", snapshot.dns_name);
                if !frame_origins.contains(&origin) {
                    frame_origins.push(origin);
                }
            }
        }
    }
    let frame_src = if frame_origins.is_empty() {
        "'none'".to_owned()
    } else {
        frame_origins.join(" ")
    };
    format!(
        "default-src 'none'; script-src 'self'; connect-src 'self'; img-src 'self'; manifest-src 'self'; style-src 'unsafe-inline'; frame-src {frame_src}; child-src {frame_src}; base-uri 'none'; frame-ancestors 'none'"
    )
}

fn static_portal_asset(path: &str) -> Option<HttpResponse> {
    match path {
        "favicon.svg" => Some(HttpResponse::asset(
            "image/svg+xml",
            "public, max-age=86400",
            FAVICON_SVG,
        )),
        "favicon.ico" => Some(HttpResponse::asset(
            "image/x-icon",
            "public, max-age=86400",
            FAVICON_ICO,
        )),
        "icon.svg" => Some(HttpResponse::asset(
            "image/svg+xml",
            "public, max-age=86400",
            ICON_SVG,
        )),
        "icon-192.png" => Some(HttpResponse::asset(
            "image/png",
            "public, max-age=86400",
            ICON_192_PNG,
        )),
        "icon-512.png" => Some(HttpResponse::asset(
            "image/png",
            "public, max-age=86400",
            ICON_512_PNG,
        )),
        "apple-touch-icon.png"
        | "apple-touch-icon-precomposed.png"
        | "apple-touch-icon-180x180.png"
        | "apple-touch-icon-180x180-precomposed.png" => Some(HttpResponse::asset(
            "image/png",
            "public, max-age=86400",
            APPLE_TOUCH_ICON_PNG,
        )),
        "manifest.webmanifest" => Some(HttpResponse::asset(
            "application/manifest+json; charset=utf-8",
            "no-cache",
            PORTAL_MANIFEST_JSON,
        )),
        "portal.js" => Some(HttpResponse::asset(
            "application/javascript; charset=utf-8",
            "no-cache",
            PORTAL_JS,
        )),
        _ => None,
    }
}

fn extract_query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key && !v.is_empty() {
                return Some(v);
            }
        }
    }
    None
}

/// Pure request router for the portal, unit-tested without binding a socket.
#[cfg(test)]
pub(crate) fn render_response(
    method: &str,
    target: &str,
    snapshot: &PortalSnapshot,
) -> HttpResponse {
    render_response_with_token(method, target, snapshot, "")
}

pub(crate) fn render_response_with_token(
    method: &str,
    target: &str,
    snapshot: &PortalSnapshot,
    control_token: &str,
) -> HttpResponse {
    if method != "GET" && method != "HEAD" {
        return HttpResponse::html(
            "405 Method Not Allowed",
            render_simple_page(
                "Method not allowed",
                "Only GET and HEAD requests are supported.",
                false,
            ),
        );
    }

    // Reject control characters before any URL/header handling.
    if target.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return HttpResponse::html(
            "400 Bad Request",
            render_simple_page("Bad request", "Invalid request path.", false),
        );
    }

    let (raw_path, query) = match target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (target, None),
    };
    let trimmed = raw_path.trim_start_matches('/');
    if trimmed.is_empty() || trimmed == "index.html" {
        let initial_slug = query.and_then(|q| extract_query_param(q, "pocket"));
        return HttpResponse::html_with_csp(
            "200 OK",
            render_launcher_page(snapshot, initial_slug, control_token),
            Cow::Owned(launcher_csp(snapshot)),
        );
    }
    if let Some(asset_response) = static_portal_asset(trimmed) {
        return asset_response;
    }
    if let Some(fav_slug) = trimmed.strip_prefix("_favicon/") {
        if !fav_slug.is_empty() && !fav_slug.contains('/') {
            if let Some(entry) = snapshot
                .entries
                .iter()
                .find(|entry| entry.slug.eq_ignore_ascii_case(fav_slug))
            {
                if let Some(asset) = &entry.favicon {
                    return HttpResponse {
                        status: "200 OK",
                        location: None,
                        content_type: Some(asset.content_type),
                        cache_control: "public, max-age=3600",
                        csp: Cow::Borrowed(FAVICON_CSP),
                        body: asset.bytes.clone(),
                    };
                }
            }
        }
        return HttpResponse::html(
            "404 Not Found",
            render_simple_page("Icon not found", "No icon exists for this Pocket.", true),
        );
    }

    let (slug, rest) = match trimmed.split_once('/') {
        Some((s, r)) => (s, r),
        None => (trimmed, ""),
    };

    if let Some(entry) = snapshot
        .entries
        .iter()
        .find(|entry| entry.slug.eq_ignore_ascii_case(slug))
    {
        if let Some(port) = entry.port {
            let mut dest = format!("https://{}:{port}/", snapshot.dns_name);
            if !rest.is_empty() {
                dest.push_str(rest);
            }
            if let Some(q) = query {
                dest.push('?');
                dest.push_str(q);
            }
            return HttpResponse::redirect(dest);
        }
        return HttpResponse::html(
            "503 Service Unavailable",
            render_simple_page(
                &format!("{} is stopped", entry.name),
                "Start this Pocket in Pockets to open it from this device.",
                true,
            ),
        );
    }

    HttpResponse::html(
        "404 Not Found",
        render_simple_page(
            "Pocket not found",
            "No shared Pocket matches this address.",
            true,
        ),
    )
}

fn pocket_monogram(name: &str) -> String {
    name.trim()
        .chars()
        .find(|ch| ch.is_alphanumeric())
        .or_else(|| name.trim().chars().next())
        .map(|ch| ch.to_uppercase().to_string())
        .unwrap_or_else(|| "P".to_owned())
}

fn render_switcher_icon(entry: &PortalEntry, slug_esc: &str) -> String {
    if entry.favicon.is_some() {
        format!(
            r#"<img class="switcher-favicon" src="/_favicon/{slug_esc}" alt="" width="18" height="18" />"#
        )
    } else {
        let initial = escape_html(&pocket_monogram(&entry.name));
        format!(r#"<span class="switcher-monogram" aria-hidden="true">{initial}</span>"#)
    }
}

fn render_launcher_page(
    snapshot: &PortalSnapshot,
    initial_slug: Option<&str>,
    control_token: &str,
) -> String {
    let active_entry = initial_slug.and_then(|slug| {
        snapshot.entries.iter().find(|entry| {
            entry.port.is_some()
                && (entry.slug.eq_ignore_ascii_case(slug) || entry.id.eq_ignore_ascii_case(slug))
        })
    });

    let mut active_items = String::new();
    let mut paused_items = String::new();
    let mut switcher_items = String::new();

    for entry in &snapshot.entries {
        let name = escape_html(&entry.name);
        let desc = escape_html(&entry.description);
        let slug = escape_html(&entry.slug);
        let icon_html = render_switcher_icon(entry, &slug);
        let is_current = active_entry.is_some_and(|cur| cur.slug.eq_ignore_ascii_case(&entry.slug));
        let checked = if is_current { "true" } else { "false" };
        let current_class = if is_current { " is-current" } else { "" };

        if let Some(port) = entry.port {
            let id_esc = escape_html(&entry.id);
            let href = escape_html(&format!("https://{}:{port}/", snapshot.dns_name));
            active_items.push_str(&format!(
                r#"<li class="card-wrap"><a class="card" href="{href}" data-pocket-slug="{slug}" data-pocket-id="{id_esc}" data-pocket-name="{name}" data-pocket-port="{port}"><div class="row"><span class="name">{name}</span><span class="status ok">Running</span></div><p class="desc">{desc}</p><div class="meta">/{slug} · :{port}</div></a><div class="card-actions"><button type="button" class="card-control card-stop" data-control-slug="{slug}" data-control-action="stop" aria-label="Stop {name}">Stop</button><a class="card-direct" href="{href}" target="_blank" rel="noopener noreferrer" aria-label="Open {name} directly" title="Open in browser">{SVG_EXTERNAL}</a></div></li>"#
            ));
            switcher_items.push_str(&format!(
                r#"<button type="button" class="switcher-row{current_class}" role="menuitemradio" aria-checked="{checked}" data-switch-slug="{slug}">{icon_html}<span class="switcher-name">{name}</span><span class="switcher-state ok">Running</span></button>"#
            ));
        } else {
            paused_items.push_str(&format!(
                r#"<li class="card-wrap"><div class="card paused"><div class="row"><span class="name">{name}</span><span class="status">Paused</span></div><p class="desc">{desc}</p><div class="meta">/{slug} · Stopped</div></div><div class="card-actions"><button type="button" class="card-control card-start" data-control-slug="{slug}" data-control-action="start" aria-label="Start {name}">Start</button></div></li>"#
            ));
            switcher_items.push_str(&format!(
                r#"<button type="button" class="switcher-row is-stopped" role="menuitemradio" aria-checked="false" data-switch-slug="{slug}" data-stopped="true" disabled>{icon_html}<span class="switcher-name">{name}</span><span class="switcher-state">Stopped</span></button>"#
            ));
        }
    }

    let body = if active_items.is_empty() && paused_items.is_empty() {
        r#"<p class="empty">No Pockets are currently shared on Tailscale. Turn on Tailscale sharing on any installed Pocket in Pockets.</p>"#.to_owned()
    } else {
        format!(r#"<ul class="grid">{active_items}{paused_items}</ul>"#)
    };
    let host = escape_html(&snapshot.dns_name);

    let (page_title, body_class, main_hidden, shell_hidden, shell_url, initial_iframe) =
        if let Some(entry) = active_entry {
            let port = entry.port.unwrap_or(443);
            let url = format!("https://{}:{port}/", snapshot.dns_name);
            let name_esc = escape_html(&entry.name);
            let url_esc = escape_html(&url);
            let iframe = format!(
                r#"<iframe class="shell-frame" title="{name_esc}" src="{url_esc}" referrerpolicy="no-referrer" allow="fullscreen; clipboard-write"></iframe>"#
            );
            (
                format!("{name_esc} — Pockets"),
                r#" class="shell-open""#.to_owned(),
                " hidden",
                "",
                url_esc,
                iframe,
            )
        } else {
            (
                "Pockets".to_owned(),
                String::new(),
                "",
                " hidden",
                "/".to_owned(),
                String::new(),
            )
        };

    let token_meta = if control_token.is_empty() {
        String::new()
    } else {
        format!(
            r#"<meta name="pockets-portal-token" content="{}" />"#,
            escape_html(control_token)
        )
    };

    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
{token_meta}
{HEAD_META_LINKS}
<title>{page_title}</title>
<style>{BASE_CSS}</style>
</head>
<body{body_class}>
<div class="ios-blur-fix" aria-hidden="true"></div>
<main{main_hidden}>
  <header class="launcher-header">
    <div class="brand">
      <img class="brand-icon" src="/favicon.svg" alt="" width="24" height="24" />
      <h1>Pockets</h1>
    </div>
    <p class="host">{host}</p>
  </header>
  {body}
</main>
<section id="pocket-shell" class="shell"{shell_hidden} aria-label="Active Pocket">
  <header class="shell-bar">
    <button type="button" id="shell-switcher-btn" class="shell-btn shell-switcher-btn" aria-label="Switch pocket" aria-haspopup="menu" aria-expanded="false" aria-controls="shell-switcher">
      {SVG_POCKETS_MARK}
      {SVG_CHEVRON_DOWN}
    </button>
    <div class="shell-spacer" aria-hidden="true"></div>
    <button type="button" id="shell-fullscreen" class="shell-btn shell-icon-btn" aria-label="Full screen">{SVG_FULLSCREEN}</button>
    <button type="button" id="shell-more" class="shell-btn shell-icon-btn" aria-label="More" aria-haspopup="menu" aria-expanded="false" aria-controls="shell-more-menu">{SVG_MORE}</button>
  </header>
  <div id="shell-pull-zone" class="shell-pull-zone" hidden aria-hidden="true">
    <span class="shell-grabber"></span>
  </div>
  <div id="shell-scrim" class="shell-scrim" hidden></div>
  <div id="shell-switcher" class="shell-switcher" role="menu" aria-label="Switch pocket" hidden>
    {switcher_items}
    <div class="menu-divider" role="separator"></div>
    <div class="switcher-footer">
      <a id="shell-switcher-all" class="switcher-row switcher-all" role="menuitem" href="/">
        {SVG_GRID}
        <span class="switcher-name">All pockets</span>
      </a>
      <button type="button" id="shell-toggle-stopped" class="switcher-toggle" role="switch" aria-checked="true" aria-label="Show stopped pockets">
        <span class="switcher-toggle-label">Stopped</span>
        <span class="switcher-switch" aria-hidden="true"><span class="switcher-switch-thumb"></span></span>
      </button>
    </div>
  </div>
  <div id="shell-more-menu" class="shell-menu" role="menu" aria-label="Pocket actions" hidden>
    <button type="button" id="shell-action-reload" class="menu-row" role="menuitem">{SVG_RELOAD}<span>Reload</span></button>
    <a id="shell-action-open" class="menu-row" role="menuitem" href="{shell_url}" target="_blank" rel="noopener noreferrer">{SVG_EXTERNAL}<span>Open in browser</span></a>
    <button type="button" id="shell-action-copy" class="menu-row" role="menuitem">{SVG_COPY}<span>Copy link</span></button>
  </div>
  <div id="shell-frame-host" class="shell-frame-host">{initial_iframe}</div>
  <div id="shell-frame-state" class="shell-frame-state" role="status" aria-live="polite" hidden>
    <div class="shell-state-card">
      <h2 id="shell-state-title" class="shell-state-title"></h2>
      <p id="shell-state-message" class="shell-state-message"></p>
      <code id="shell-state-url" class="shell-state-url" hidden></code>
      <div id="shell-state-actions" class="shell-state-actions" hidden>
        <a id="shell-state-open" class="shell-state-btn shell-state-primary" href="{shell_url}" target="_blank" rel="noopener noreferrer">{SVG_EXTERNAL}<span>Open in new tab</span></a>
        <button type="button" id="shell-state-retry" class="shell-state-btn">{SVG_RELOAD}<span>Retry</span></button>
        <a id="shell-state-home" class="shell-state-btn shell-state-quiet" href="/">{SVG_GRID}<span>All pockets</span></a>
      </div>
    </div>
  </div>
</section>
<div id="shell-toast" class="shell-toast" role="status" aria-live="polite" hidden>Link copied</div>
<script src="/portal.js" defer></script>
</body>
</html>"#
    )
}

fn render_simple_page(title: &str, message: &str, show_home_link: bool) -> String {
    let title_esc = escape_html(title);
    let msg_esc = escape_html(message);
    let link = if show_home_link {
        r#"<p class="back"><a href="/">View all shared Pockets</a></p>"#
    } else {
        ""
    };

    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
{HEAD_META_LINKS}
<title>{title_esc} — Pockets</title>
<style>{BASE_CSS}</style>
</head>
<body>
<main>
  <h1>{title_esc}</h1>
  <p class="empty">{msg_esc}</p>
  {link}
</main>
</body>
</html>"#
    )
}

fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

const BASE_CSS: &str = r#"
:root {
  color-scheme: light dark;
  --bg: #000000;
  --chrome: #000000;
  --surface: #141414;
  --hover-surface: #141414;
  --border: #262626;
  --text: #ececec;
  --text-2: #c4c4c4;
  --dim: #9b9b9b;
  --ok: #6bcb8b;
  --on-ok: #000000;
  --brand-mark-accent: #6bcb8b;
  --brand-mark-muted: #7a7a76;
  --bar-hover: rgba(255, 255, 255, 0.08);
  --scrim: rgba(0, 0, 0, 0.55);
  --shadow: 0 12px 28px rgba(0, 0, 0, 0.45);
  --bar-h: 44px;
  --bar-total-h: calc(var(--bar-h) + env(safe-area-inset-top, 0px));
}
@media (prefers-color-scheme: light) {
  :root {
    --bg: #ffffff;
    --chrome: #f9f9f9;
    --surface: #ffffff;
    --hover-surface: #efefef;
    --border: #ebebeb;
    --text: #0d0d0d;
    --text-2: #424242;
    --dim: #6b6b6b;
    --ok: #1a7f45;
    --on-ok: #ffffff;
    --brand-mark-accent: #35a866;
    --brand-mark-muted: #b0b0b0;
    --bar-hover: rgba(0, 0, 0, 0.05);
    --scrim: rgba(0, 0, 0, 0.35);
    --shadow: 0 12px 28px rgba(0, 0, 0, 0.12);
  }
}
* { box-sizing: border-box; }
html, body {
  background: var(--bg);
}
body {
  margin: 0;
  color: var(--text);
  font: 14px/1.6 ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
}
body.shell-open {
  height: 100%;
  overflow: hidden;
}
main {
  max-width: 44rem;
  margin: 0 auto;
  padding: calc(2rem + env(safe-area-inset-top, 0px)) calc(1.25rem + env(safe-area-inset-right, 0px)) calc(3rem + env(safe-area-inset-bottom, 0px)) calc(1.25rem + env(safe-area-inset-left, 0px));
}
main[hidden] { display: none; }
.launcher-header {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 0.5rem 1rem;
  padding-bottom: 1rem;
  border-bottom: 1px solid var(--border);
  margin-bottom: 1.25rem;
}
.brand { display: flex; align-items: center; gap: 0.6rem; }
.brand-icon { display: block; width: 24px; height: 24px; flex-shrink: 0; }
h1 { margin: 0; font-size: 1.25rem; font-weight: 700; }
.host { margin: 0; font-size: 0.85rem; color: var(--dim); }
.grid {
  list-style: none;
  margin: 0;
  padding: 0;
  display: grid;
  gap: 0.75rem;
}
.card-wrap { position: relative; }
.card {
  display: block;
  padding: 1rem 1.1rem;
  border: 1px solid var(--border);
  background: var(--surface);
  color: inherit;
  text-decoration: none;
  -webkit-tap-highlight-color: transparent;
}
a.card:focus-visible { border-color: var(--text); outline: none; }
.card.paused { opacity: 0.72; }
.card-actions {
  position: absolute;
  right: 0.5rem;
  bottom: 0.45rem;
  display: inline-flex;
  align-items: center;
  gap: 0.35rem;
}
.card-control {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  min-height: 32px;
  padding: 0 0.65rem;
  border: 1px solid var(--border);
  border-radius: 0;
  background: var(--bg);
  color: var(--text-2);
  font: inherit;
  font-size: 0.78rem;
  font-weight: 600;
  cursor: pointer;
  -webkit-tap-highlight-color: transparent;
}
.card-control:focus-visible:not(:disabled) {
  color: var(--text);
  border-color: var(--text);
  outline: none;
}
.card-control.card-start {
  color: var(--ok);
  border-color: var(--ok);
}
.card-control.card-start:focus-visible:not(:disabled) {
  background: var(--ok);
  color: var(--on-ok);
}
.card-control:disabled {
  opacity: 0.55;
  cursor: default;
}
.card-direct {
  width: 32px;
  height: 32px;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  color: var(--dim);
  text-decoration: none;
  border: 1px solid transparent;
  -webkit-tap-highlight-color: transparent;
}
.card-direct:focus-visible {
  color: var(--text);
  border-color: var(--border);
  background: var(--bg);
  outline: none;
}
.row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 0.75rem;
}
.name { font-size: 1rem; font-weight: 700; }
.status { font-size: 0.8rem; color: var(--dim); }
.status.ok { color: var(--ok); }
.desc { margin: 0.35rem 0 0.6rem; color: var(--text-2); }
.meta { font-size: 0.8rem; color: var(--dim); padding-right: 6.5rem; }
.empty { color: var(--dim); }
.back a { color: var(--text); }

/* Suppresses the iOS/iPadOS 26+ standalone PWA top-edge progressive blur
   that otherwise washes out the top header bar (WebKit bug #301994). */
@media (display-mode: standalone) {
  .ios-blur-fix {
    position: fixed;
    inset: 0 0 auto;
    height: 11px;
    z-index: 2147483647;
    pointer-events: none;
    background-color: var(--bg);
    -webkit-background-clip: text;
    background-clip: text;
  }
}

/* Mobile Pocket Shell */
.shell {
  --bar-bg: var(--chrome);
  --bar-fg: var(--text);
  --bar-fg-2: var(--text-2);
  --bar-dim: var(--dim);
  --bar-border: var(--border);
  position: fixed;
  inset: 0;
  display: flex;
  flex-direction: column;
  width: 100%;
  height: 100%;
  height: 100dvh;
  background: var(--bar-bg);
  z-index: 10;
}
.shell[hidden] { display: none; }
.shell-bar {
  position: fixed;
  top: 0;
  left: 0;
  right: 0;
  display: flex;
  align-items: center;
  min-height: var(--bar-total-h);
  padding: env(safe-area-inset-top, 0px) calc(2px + env(safe-area-inset-right, 0px)) 0 calc(6px + env(safe-area-inset-left, 0px));
  background: var(--bar-bg);
  border-bottom: 1px solid var(--bar-border);
  border-radius: 0;
  z-index: 28;
  transition: transform 180ms ease, opacity 120ms ease;
}
.shell.is-fullscreen::before {
  content: "";
  position: fixed;
  top: 0;
  left: 0;
  right: 0;
  height: env(safe-area-inset-top, 0px);
  background: var(--bar-bg);
  z-index: 29;
  pointer-events: none;
}
.shell.is-fullscreen .shell-bar {
  transform: translateY(calc(-1 * (var(--bar-h) + 1px)));
  opacity: 0;
  pointer-events: none;
}
.shell.is-fullscreen.is-pulling .shell-bar {
  transform: translateY(calc(-1 * (var(--bar-h) + 1px) + var(--pull-dy, 0px)));
  opacity: 1;
  transition: none;
}
.shell-btn {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  min-width: 44px;
  min-height: 44px;
  padding: 0;
  border: 0;
  border-radius: 0;
  background: transparent;
  color: var(--bar-fg-2);
  font: inherit;
  text-decoration: none;
  cursor: pointer;
  -webkit-tap-highlight-color: transparent;
}
.shell-btn:focus-visible {
  color: var(--bar-fg);
  background: var(--bar-hover);
  outline: none;
}
.shell-switcher-btn {
  min-width: 44px;
  height: 44px;
  padding: 0 10px;
  gap: 6px;
  flex-shrink: 0;
  color: var(--bar-fg);
}
.pockets-mark { display: block; flex-shrink: 0; }
.shell-chevron {
  flex-shrink: 0;
  color: var(--bar-dim);
}
.shell-spacer { flex: 1 1 auto; min-width: 4px; }
.shell-icon-btn {
  width: 44px;
  height: 44px;
  flex-shrink: 0;
}
.switcher-favicon {
  display: block;
  width: 18px;
  height: 18px;
  flex-shrink: 0;
  object-fit: contain;
}
.switcher-monogram {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 18px;
  height: 18px;
  flex-shrink: 0;
  border: 1px solid var(--border);
  background: var(--bg);
  color: var(--text-2);
  font-size: 11px;
  font-weight: 700;
  line-height: 1;
}

/* Top-edge pull-down zone & subtle hairline grabber in full-screen mode */
.shell-pull-zone {
  position: fixed;
  top: 0;
  left: 0;
  right: 0;
  height: calc(env(safe-area-inset-top, 0px) + 22px);
  z-index: 30;
  background: transparent;
  touch-action: none;
  user-select: none;
  -webkit-user-select: none;
}
.shell-pull-zone[hidden] { display: none; }
.shell-grabber {
  position: absolute;
  bottom: 7px;
  left: 50%;
  transform: translateX(-50%);
  width: 36px;
  height: 3px;
  border-radius: 2px;
  background: var(--bar-fg-2);
  opacity: 0.36;
  transition: opacity 140ms ease, width 140ms ease;
  pointer-events: none;
}
.shell-pull-zone.is-pulling .shell-grabber {
  opacity: 0.78;
  width: 44px;
}

/* Overlays: Scrim, Switcher, More Menu, Toast */
.shell-scrim {
  position: fixed;
  top: var(--bar-total-h);
  left: 0;
  right: 0;
  bottom: 0;
  background: var(--scrim);
  z-index: 25;
}
.shell-scrim[hidden] { display: none; }
.shell-switcher {
  position: fixed;
  top: var(--bar-total-h);
  left: 0;
  right: 0;
  z-index: 30;
  max-height: calc(100dvh - var(--bar-total-h) - 24px);
  overflow-y: auto;
  background: var(--chrome);
  border-bottom: 1px solid var(--border);
  border-radius: 0;
  box-shadow: var(--shadow);
  padding-left: env(safe-area-inset-left, 0px);
  padding-right: env(safe-area-inset-right, 0px);
}
.shell-switcher[hidden] { display: none; }
.switcher-row {
  display: flex;
  align-items: center;
  gap: 10px;
  width: 100%;
  min-height: 44px;
  padding: 0 16px;
  border: 0;
  border-radius: 0;
  background: transparent;
  color: var(--text-2);
  font: inherit;
  font-size: 14px;
  text-align: left;
  text-decoration: none;
  cursor: pointer;
  -webkit-tap-highlight-color: transparent;
}
.switcher-row.is-current,
.switcher-row[aria-checked="true"] {
  color: var(--text);
  font-weight: 600;
}
.switcher-row:focus-visible:not(:disabled) {
  background: var(--hover-surface);
  color: var(--text);
  outline: none;
}
.switcher-row.is-stopped,
.switcher-row:disabled {
  opacity: 0.55;
  cursor: default;
}
.shell-switcher.hide-stopped .switcher-row.is-stopped {
  display: none;
}
.switcher-name {
  flex: 1 1 auto;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.switcher-state {
  flex-shrink: 0;
  font-size: 12px;
  color: var(--dim);
}
.switcher-state.ok { color: var(--ok); }
.switcher-footer {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
}
.switcher-all {
  flex: 1 1 auto;
  width: auto;
  color: var(--text);
}
.switcher-toggle {
  display: inline-flex;
  align-items: center;
  gap: 8px;
  min-height: 44px;
  padding: 0 16px 0 10px;
  border: 0;
  border-radius: 0;
  background: transparent;
  color: var(--dim);
  font: inherit;
  font-size: 12px;
  flex-shrink: 0;
  cursor: pointer;
  -webkit-tap-highlight-color: transparent;
}
.switcher-toggle:focus-visible {
  color: var(--text);
  background: var(--hover-surface);
  outline: none;
}
.switcher-switch {
  position: relative;
  display: inline-block;
  width: 30px;
  height: 17px;
  border-radius: 9px;
  background: var(--border);
  transition: background 140ms ease;
}
.switcher-switch-thumb {
  position: absolute;
  top: 2px;
  left: 2px;
  width: 13px;
  height: 13px;
  border-radius: 50%;
  background: var(--text-2);
  transition: transform 140ms ease, background 140ms ease;
}
.switcher-toggle[aria-checked="true"] .switcher-switch {
  background: var(--ok);
}
.switcher-toggle[aria-checked="true"] .switcher-switch-thumb {
  transform: translateX(13px);
  background: var(--on-ok);
}
.menu-divider {
  height: 1px;
  background: var(--border);
  margin: 0;
}
.shell-menu {
  position: fixed;
  top: var(--bar-total-h);
  right: calc(env(safe-area-inset-right, 0px) + 4px);
  width: 220px;
  z-index: 30;
  background: var(--chrome);
  border: 1px solid var(--border);
  border-top: 0;
  border-radius: 0;
  box-shadow: var(--shadow);
}
.shell-menu[hidden] { display: none; }
.menu-row {
  display: flex;
  align-items: center;
  gap: 12px;
  width: 100%;
  min-height: 44px;
  padding: 0 14px;
  border: 0;
  border-radius: 0;
  background: transparent;
  color: var(--text);
  font: inherit;
  font-size: 14px;
  text-align: left;
  text-decoration: none;
  cursor: pointer;
  -webkit-tap-highlight-color: transparent;
}
.menu-row:focus-visible {
  background: var(--hover-surface);
  outline: none;
}
@media (hover: hover) and (pointer: fine) {
  a.card:hover { border-color: var(--text); }
  .card-control:hover:not(:disabled) { color: var(--text); border-color: var(--text); }
  .card-control.card-start:hover:not(:disabled) { background: var(--ok); color: var(--on-ok); }
  .card-direct:hover { color: var(--text); border-color: var(--border); background: var(--bg); }
  .shell-btn:hover { color: var(--bar-fg); background: var(--bar-hover); }
  .switcher-row:hover:not(:disabled) { background: var(--hover-surface); color: var(--text); }
  .switcher-toggle:hover { color: var(--text); background: var(--hover-surface); }
  .menu-row:hover { background: var(--hover-surface); }
}
.menu-row svg {
  flex-shrink: 0;
  color: var(--text-2);
}
.shell-toast {
  position: fixed;
  left: 50%;
  bottom: calc(env(safe-area-inset-bottom, 0px) + 20px);
  transform: translateX(-50%);
  z-index: 35;
  padding: 8px 14px;
  background: var(--surface);
  color: var(--text);
  border: 1px solid var(--border);
  border-radius: 0;
  font-size: 13px;
  box-shadow: var(--shadow);
  pointer-events: none;
}
.shell-toast[hidden] { display: none; }

/* Embedded Pocket Viewport
   Anchored via absolute viewport bounds rather than `height: 100%` inside an
   indefinite `flex: 1 1 auto` block so iOS/iPadOS Safari never collapses the
   embedded iframe to 0px (WebKit FlexBug #17 / #137730). */
.shell-frame-host {
  position: absolute;
  top: calc(var(--bar-total-h) + 1px);
  right: 0;
  bottom: 0;
  left: 0;
  display: flex;
  flex-direction: column;
  min-height: 0;
  width: 100%;
  overflow: hidden;
  background: var(--bar-bg);
}
.shell.is-fullscreen .shell-frame-host {
  top: env(safe-area-inset-top, 0px);
}
.shell-frame {
  position: absolute;
  inset: 0;
  display: block;
  width: 100%;
  height: 100%;
  min-height: 0;
  border: 0;
  background: var(--bar-bg);
}
.shell-frame-state {
  position: absolute;
  top: calc(var(--bar-total-h) + 1px);
  right: 0;
  bottom: 0;
  left: 0;
  z-index: 15;
  display: flex;
  align-items: center;
  justify-content: center;
  padding: 1.5rem calc(1.25rem + env(safe-area-inset-right, 0px)) calc(1.5rem + env(safe-area-inset-bottom, 0px)) calc(1.25rem + env(safe-area-inset-left, 0px));
  background: var(--bg);
  overflow-y: auto;
}
.shell.is-fullscreen .shell-frame-state {
  top: env(safe-area-inset-top, 0px);
}
.shell-frame-state[hidden] { display: none; }
.shell-state-card {
  width: 100%;
  max-width: 28rem;
  padding: 1.25rem;
  border: 1px solid var(--border);
  background: var(--surface);
  color: var(--text);
}
.shell-state-title {
  margin: 0 0 0.5rem;
  font-size: 1rem;
  font-weight: 700;
}
.shell-state-message {
  margin: 0;
  color: var(--text-2);
  font-size: 0.875rem;
  line-height: 1.55;
}
.shell-state-url {
  display: block;
  margin-top: 0.75rem;
  padding: 0.5rem 0.65rem;
  border: 1px solid var(--border);
  background: var(--bg);
  color: var(--dim);
  font-size: 0.78rem;
  word-break: break-all;
}
.shell-state-url[hidden] { display: none; }
.shell-state-actions {
  display: flex;
  flex-wrap: wrap;
  gap: 0.5rem;
  margin-top: 1rem;
}
.shell-state-actions[hidden] { display: none; }
.shell-state-btn {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  gap: 0.45rem;
  min-height: 44px;
  padding: 0 0.9rem;
  border: 1px solid var(--border);
  border-radius: 0;
  background: var(--bg);
  color: var(--text);
  font: inherit;
  font-size: 0.85rem;
  font-weight: 600;
  text-decoration: none;
  cursor: pointer;
  -webkit-tap-highlight-color: transparent;
}
.shell-state-btn:focus-visible {
  border-color: var(--text);
  outline: none;
}
.shell-state-primary {
  background: var(--ok);
  border-color: var(--ok);
  color: var(--on-ok);
}
.shell-state-primary svg { color: var(--on-ok); }
.shell-state-quiet { color: var(--text-2); }
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_snapshot() -> PortalSnapshot {
        PortalSnapshot {
            dns_name: "macbook-pro.tail00000.ts.net".to_owned(),
            entries: vec![
                PortalEntry {
                    id: "a".repeat(32),
                    slug: "notes".to_owned(),
                    name: "Notes <script>alert(1)</script>".to_owned(),
                    description: "Quick & private notes".to_owned(),
                    port: Some(18788),
                    favicon: Some(FaviconAsset {
                        bytes: b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>".to_vec(),
                        content_type: "image/svg+xml",
                    }),
                },
                PortalEntry {
                    id: "b".repeat(32),
                    slug: "timer".to_owned(),
                    name: "Timer".to_owned(),
                    description: "Kitchen timer".to_owned(),
                    port: None,
                    favicon: None,
                },
            ],
        }
    }

    fn body_str(res: &HttpResponse) -> &str {
        std::str::from_utf8(&res.body).expect("UTF-8 response body")
    }

    #[test]
    fn launcher_lists_active_and_paused_pockets_with_escaped_html() {
        let res = render_response("GET", "/", &sample_snapshot());
        assert_eq!(res.status, "200 OK");
        let html = body_str(&res);
        assert!(html.contains("https://macbook-pro.tail00000.ts.net:18788/"));
        assert!(html.contains("Notes &lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(html.contains("Paused"));
        assert!(html.contains("/notes"));
        assert!(html.contains("/timer"));
        assert!(html.contains(r#"rel="icon" type="image/svg+xml" href="/favicon.svg""#));
        assert!(
            html.contains(r#"rel="apple-touch-icon" sizes="180x180" href="/apple-touch-icon.png""#)
        );
        assert!(html.contains(r#"rel="manifest" href="/manifest.webmanifest""#));
        assert!(html.contains(r#"name="apple-mobile-web-app-title" content="Pockets""#));
        assert!(html.contains(r#"name="apple-mobile-web-app-status-bar-style" content="default""#));
        assert!(html.contains(r#"name="viewport" content="width=device-width, initial-scale=1""#));
        assert!(!html.contains("viewport-fit=cover"));
        assert!(html.contains(r#"class="ios-blur-fix" aria-hidden="true""#));
        assert!(BASE_CSS.contains("background-clip: text;"));
        assert!(BASE_CSS
            .contains(".shell-bar {\n  position: fixed;\n  top: 0;\n  left: 0;\n  right: 0;"));
        assert!(html.contains(
            r##"name="theme-color" content="#f9f9f9" media="(prefers-color-scheme: light)""##
        ));
        assert!(html.contains(
            r##"name="theme-color" content="#000000" media="(prefers-color-scheme: dark)""##
        ));
        assert!(BASE_CSS.contains("color-scheme: light dark;"));
        assert!(BASE_CSS.contains("@media (prefers-color-scheme: light)"));
        assert!(html.contains(r#"id="pocket-shell""#));
        assert!(html.contains(r#"<script src="/portal.js" defer></script>"#));
        assert!(html.contains(r#"data-pocket-slug="notes""#));
        assert!(res.csp.contains("script-src 'self'"));
        assert!(res
            .csp
            .contains("frame-src https://macbook-pro.tail00000.ts.net:18788;"));
    }

    #[test]
    fn refined_header_uses_logo_switcher_favicons_and_pull_down_fullscreen() {
        let snap = sample_snapshot();
        let res = render_response("GET", "/?pocket=notes", &snap);
        assert_eq!(res.status, "200 OK");
        let html = body_str(&res);

        // Extract the shell-bar header region specifically.
        let bar_start = html
            .find(r#"<header class="shell-bar">"#)
            .expect("shell bar");
        let bar_end = html[bar_start..].find("</header>").expect("shell bar end") + bar_start;
        let header_html = &html[bar_start..=bar_end];

        // Left button is the Pockets logo mark + chevron acting as the switcher (no wordmark, no green dot, no Pocket title).
        assert!(header_html.contains(r#"id="shell-switcher-btn""#));
        assert!(header_html.contains(r#"aria-haspopup="menu""#));
        assert!(header_html.contains(r#"aria-controls="shell-switcher""#));
        assert!(header_html.contains(r#"class="pockets-mark""#));
        assert!(!header_html.contains(">Pockets<"));
        assert!(!header_html.contains("status-dot"));
        assert!(!header_html.contains("Notes &lt;script&gt;"));

        // Full screen and More buttons with SVG icons, and no Unicode ↻ / ↗ / ⤢ glyphs anywhere on the page.
        assert!(header_html.contains(r#"aria-label="Full screen""#));
        assert!(header_html.contains(r#"aria-label="More""#));
        assert!(!html.contains('↻'));
        assert!(!html.contains('↗'));
        assert!(!html.contains('⤢'));

        // Full-screen uses top-edge pull-down grabber that slides the bar itself down (no floating pill).
        assert!(html.contains(r#"id="shell-pull-zone""#));
        assert!(html.contains(r#"class="shell-grabber""#));
        assert!(!html.contains(r#"id="shell-pull-indicator""#));
        assert!(!html.contains(r#"id="shell-pill""#));

        // CSS enforces >= 44px hit areas on header buttons and 44px bar height.
        assert!(BASE_CSS.contains("--bar-h: 44px;"));
        assert!(BASE_CSS.contains("min-width: 44px;"));
        assert!(BASE_CSS.contains("min-height: 44px;"));

        // More menu contains Reload, Open in browser, Copy link in exact order.
        let menu_start = html
            .find(r#"id="shell-more-menu""#)
            .expect("more menu present");
        let menu_end = html[menu_start..].find("</div>").expect("more menu end") + menu_start;
        let menu_html = &html[menu_start..menu_end];
        let reload_idx = menu_html.find(">Reload<").expect("Reload item");
        let open_idx = menu_html
            .find(">Open in browser<")
            .expect("Open in browser item");
        let copy_idx = menu_html.find(">Copy link<").expect("Copy link item");
        assert!(reload_idx < open_idx && open_idx < copy_idx);

        // Launcher cards expose Stop on running Pockets and Start on stopped Pockets.
        assert!(html.contains(r#"data-control-slug="notes" data-control-action="stop""#));
        assert!(html.contains(r#"data-control-slug="timer" data-control-action="start""#));
        assert!(res.csp.contains("connect-src 'self'"));

        // Switcher lists all shared Pockets (including stopped), has a toggle opposite All pockets, marks current, and escapes names.
        let sw_start = html
            .find(r#"id="shell-switcher""#)
            .expect("switcher present");
        let sw_end = html[sw_start..]
            .find(r#"id="shell-more-menu""#)
            .expect("switcher end")
            + sw_start;
        let sw_html = &html[sw_start..sw_end];
        assert!(!sw_html.contains("status-dot"));
        assert!(sw_html.contains(r#"aria-checked="true" data-switch-slug="notes""#));
        assert!(sw_html.contains(r#"class="switcher-favicon" src="/_favicon/notes""#));
        assert!(sw_html.contains("Notes &lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(!sw_html.contains("<script>alert(1)</script>"));
        assert!(sw_html.contains(r#"data-switch-slug="timer" data-stopped="true" disabled"#));
        assert!(sw_html.contains(r#"class="switcher-monogram" aria-hidden="true">T<"#));
        assert!(sw_html.contains("Stopped"));
        assert!(sw_html.contains(r#"id="shell-toggle-stopped""#));
        assert!(sw_html.contains(r#"role="switch""#));
        let notes_pos = sw_html.find(r#"data-switch-slug="notes""#).unwrap();
        let timer_pos = sw_html.find(r#"data-switch-slug="timer""#).unwrap();
        let all_pos = sw_html.find(">All pockets<").unwrap();
        let toggle_pos = sw_html.find(r#"id="shell-toggle-stopped""#).unwrap();
        assert!(notes_pos < all_pos && timer_pos < all_pos && all_pos < toggle_pos);

        // Pocket favicon endpoint serves the resolved icon and 404s when none exists.
        let fav_ok = render_response("GET", "/_favicon/notes", &snap);
        assert_eq!(fav_ok.status, "200 OK");
        assert_eq!(fav_ok.content_type, Some("image/svg+xml"));
        assert!(body_str(&fav_ok).contains("<svg"));
        let fav_missing = render_response("GET", "/_favicon/timer", &snap);
        assert_eq!(fav_missing.status, "404 Not Found");
    }

    #[test]
    fn serves_portal_shell_script_and_scopes_frame_src_to_active_pockets() {
        let snap = sample_snapshot();
        let js = render_response("GET", "/portal.js", &snap);
        assert_eq!(js.status, "200 OK");
        assert_eq!(
            js.content_type,
            Some("application/javascript; charset=utf-8")
        );
        assert_eq!(js.cache_control, "no-cache");
        assert!(body_str(&js).contains("#pocket/"));
        assert!(js.csp.contains("frame-src 'none'"));

        // Empty or paused-only snapshots disallow framing completely.
        let empty = PortalSnapshot {
            dns_name: "macbook-pro.tail00000.ts.net".to_owned(),
            entries: vec![PortalEntry {
                id: "b".repeat(32),
                slug: "timer".to_owned(),
                name: "Timer".to_owned(),
                description: "Paused".to_owned(),
                port: None,
                favicon: None,
            }],
        };
        let empty_res = render_response("GET", "/", &empty);
        assert!(empty_res.csp.contains("frame-src 'none'"));

        // Invalid DNS names never get interpolated into CSP headers.
        let bad_host = PortalSnapshot {
            dns_name: "evil.ts.net; script-src 'unsafe-inline'".to_owned(),
            entries: vec![PortalEntry {
                id: "a".repeat(32),
                slug: "notes".to_owned(),
                name: "Notes".to_owned(),
                description: "Notes".to_owned(),
                port: Some(18788),
                favicon: None,
            }],
        };
        let bad_res = render_response("GET", "/", &bad_host);
        assert!(bad_res.csp.contains("frame-src 'none'"));
        assert!(!bad_res.csp.contains("evil.ts.net"));
        assert!(!bad_res.csp.contains("script-src 'unsafe-inline'"));
    }

    #[test]
    fn serves_favicons_apple_touch_icons_and_web_manifest() {
        let snap = sample_snapshot();

        let svg = render_response("GET", "/favicon.svg", &snap);
        assert_eq!(svg.status, "200 OK");
        assert_eq!(svg.content_type, Some("image/svg+xml"));
        assert_eq!(svg.cache_control, "public, max-age=86400");
        assert!(body_str(&svg).contains("<svg"));

        let ico = render_response("GET", "/favicon.ico", &snap);
        assert_eq!(ico.status, "200 OK");
        assert_eq!(ico.content_type, Some("image/x-icon"));
        assert!(ico.body.starts_with(&[0x00, 0x00, 0x01, 0x00]));

        for touch_path in [
            "/apple-touch-icon.png",
            "/apple-touch-icon-precomposed.png",
            "/apple-touch-icon-180x180.png",
            "/apple-touch-icon-180x180-precomposed.png",
            "/icon-192.png",
            "/icon-512.png",
        ] {
            let png = render_response("GET", touch_path, &snap);
            assert_eq!(png.status, "200 OK", "path {touch_path}");
            assert_eq!(png.content_type, Some("image/png"), "path {touch_path}");
            assert_eq!(png.cache_control, "public, max-age=86400");
            assert!(
                png.body
                    .starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]),
                "path {touch_path} should be a valid PNG"
            );
        }

        let manifest = render_response("GET", "/manifest.webmanifest", &snap);
        assert_eq!(manifest.status, "200 OK");
        assert_eq!(
            manifest.content_type,
            Some("application/manifest+json; charset=utf-8")
        );
        assert_eq!(manifest.cache_control, "no-cache");
        let parsed: serde_json::Value =
            serde_json::from_slice(&manifest.body).expect("valid webmanifest JSON");
        assert_eq!(parsed["short_name"], "Pockets");
        assert_eq!(parsed["display"], "standalone");
        assert_eq!(parsed["theme_color"], "#000000");
        assert_eq!(parsed["background_color"], "#000000");

        // HEAD requests omit the binary body while preserving Content-Length and CSP.
        let head_wire = String::from_utf8(
            render_response("HEAD", "/apple-touch-icon.png", &snap).to_http_bytes(true),
        )
        .expect("HEAD response is ASCII headers");
        assert!(head_wire.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(head_wire.contains("Content-Type: image/png\r\n"));
        assert!(head_wire.contains(&format!(
            "Content-Length: {}\r\n",
            APPLE_TOUCH_ICON_PNG.len()
        )));
        assert!(head_wire.contains("img-src 'self'; manifest-src 'self'"));
        assert!(head_wire.ends_with("\r\n\r\n"));
    }

    #[test]
    fn named_slug_redirects_active_pockets_and_preserves_subpaths() {
        let snap = sample_snapshot();
        let root = render_response("GET", "/notes", &snap);
        assert_eq!(root.status, "302 Found");
        assert_eq!(
            root.location.as_deref(),
            Some("https://macbook-pro.tail00000.ts.net:18788/")
        );

        let deep = render_response("GET", "/NOTES/item/42?tab=edit", &snap);
        assert_eq!(deep.status, "302 Found");
        assert_eq!(
            deep.location.as_deref(),
            Some("https://macbook-pro.tail00000.ts.net:18788/item/42?tab=edit")
        );
    }

    #[test]
    fn paused_and_unknown_slugs_return_clear_status_pages() {
        let snap = sample_snapshot();
        let paused = render_response("GET", "/timer", &snap);
        assert_eq!(paused.status, "503 Service Unavailable");
        assert!(body_str(&paused).contains("Timer is stopped"));
        assert!(body_str(&paused).contains(r#"href="/apple-touch-icon.png""#));

        let missing = render_response("GET", "/nope", &snap);
        assert_eq!(missing.status, "404 Not Found");
        assert!(body_str(&missing).contains("Pocket not found"));
        assert!(body_str(&missing).contains(r#"href="/favicon.svg""#));
    }

    #[test]
    fn control_route_enforces_same_origin_csrf_guards_and_validates_slug_and_action() {
        let snap = sample_snapshot();
        let expected_token = "test-control-token-1234";
        let valid_headers = RequestHeaders {
            host: Some("macbook-pro.tail00000.ts.net".to_owned()),
            origin: Some("https://macbook-pro.tail00000.ts.net".to_owned()),
            sec_fetch_site: Some("same-origin".to_owned()),
            portal_header: Some("1".to_owned()),
            portal_token: Some(expected_token.to_owned()),
        };

        assert_eq!(
            validate_control_request(
                "/_control/notes/stop",
                &valid_headers,
                &snap,
                expected_token
            ),
            Ok(("a".repeat(32), PortalAction::Stop))
        );
        assert_eq!(
            validate_control_request(
                "/_control/timer/start",
                &valid_headers,
                &snap,
                expected_token
            ),
            Ok(("b".repeat(32), PortalAction::Start))
        );

        // Rejects missing or mismatched Host header (DNS rebinding / loopback probe).
        let bad_host = RequestHeaders {
            host: Some("127.0.0.1:18787".to_owned()),
            origin: valid_headers.origin.clone(),
            sec_fetch_site: valid_headers.sec_fetch_site.clone(),
            portal_header: valid_headers.portal_header.clone(),
            portal_token: valid_headers.portal_token.clone(),
        };
        assert_eq!(
            validate_control_request("/_control/notes/stop", &bad_host, &snap, expected_token)
                .unwrap_err()
                .status,
            "403 Forbidden"
        );

        // Rejects missing or wrong portal control token.
        let bad_token = RequestHeaders {
            host: valid_headers.host.clone(),
            origin: valid_headers.origin.clone(),
            sec_fetch_site: valid_headers.sec_fetch_site.clone(),
            portal_header: valid_headers.portal_header.clone(),
            portal_token: Some("wrong-token".to_owned()),
        };
        assert_eq!(
            validate_control_request("/_control/notes/stop", &bad_token, &snap, expected_token)
                .unwrap_err()
                .status,
            "403 Forbidden"
        );

        // Rejects missing custom header.
        let no_hdr = RequestHeaders {
            host: valid_headers.host.clone(),
            origin: valid_headers.origin.clone(),
            sec_fetch_site: valid_headers.sec_fetch_site.clone(),
            portal_header: None,
            portal_token: valid_headers.portal_token.clone(),
        };
        assert_eq!(
            validate_control_request("/_control/notes/stop", &no_hdr, &snap, expected_token)
                .unwrap_err()
                .status,
            "403 Forbidden"
        );

        // Rejects cross-port Pocket origin and external origins.
        for bad_origin in [
            None,
            Some("https://macbook-pro.tail00000.ts.net:18788".to_owned()),
            Some("https://evil.example".to_owned()),
        ] {
            let hdrs = RequestHeaders {
                host: valid_headers.host.clone(),
                origin: bad_origin,
                sec_fetch_site: Some("same-origin".to_owned()),
                portal_header: Some("1".to_owned()),
                portal_token: valid_headers.portal_token.clone(),
            };
            assert_eq!(
                validate_control_request("/_control/notes/stop", &hdrs, &snap, expected_token)
                    .unwrap_err()
                    .status,
                "403 Forbidden"
            );
        }

        // Rejects cross-site Sec-Fetch-Site.
        let cross_site = RequestHeaders {
            host: valid_headers.host.clone(),
            origin: valid_headers.origin.clone(),
            sec_fetch_site: Some("cross-site".to_owned()),
            portal_header: Some("1".to_owned()),
            portal_token: valid_headers.portal_token.clone(),
        };
        assert_eq!(
            validate_control_request("/_control/notes/stop", &cross_site, &snap, expected_token)
                .unwrap_err()
                .status,
            "403 Forbidden"
        );

        // Unknown slug or action -> 404; non-control POST -> 405.
        assert_eq!(
            validate_control_request(
                "/_control/unknown/start",
                &valid_headers,
                &snap,
                expected_token
            )
            .unwrap_err()
            .status,
            "404 Not Found"
        );
        assert_eq!(
            validate_control_request(
                "/_control/notes/delete",
                &valid_headers,
                &snap,
                expected_token
            )
            .unwrap_err()
            .status,
            "404 Not Found"
        );
        assert_eq!(
            validate_control_request("/notes", &valid_headers, &snap, expected_token)
                .unwrap_err()
                .status,
            "405 Method Not Allowed"
        );
    }

    #[test]
    fn rejects_non_get_methods_and_header_injection() {
        let snap = sample_snapshot();
        assert_eq!(
            render_response("POST", "/notes", &snap).status,
            "405 Method Not Allowed"
        );
        assert_eq!(
            render_response("GET", "/notes\r\nX-Evil: 1", &snap).status,
            "400 Bad Request"
        );
    }

    #[test]
    fn mobile_webkit_layout_csp_id_routing_and_fallback_markup() {
        let snap = sample_snapshot();
        let res = render_response("GET", "/", &snap);
        assert_eq!(res.status, "200 OK");
        let html = body_str(&res);

        // CSP sets both frame-src and child-src to the exact Tailscale HTTPS Pocket origin.
        assert!(res
            .csp
            .contains("frame-src https://macbook-pro.tail00000.ts.net:18788;"));
        assert!(res
            .csp
            .contains("child-src https://macbook-pro.tail00000.ts.net:18788;"));

        // Cards include data-pocket-id and data-pocket-port alongside the Tailscale HTTPS href.
        assert!(html.contains(&format!(r#"data-pocket-id="{}""#, "a".repeat(32))));
        assert!(html.contains(r#"data-pocket-port="18788""#));

        // SSR `/?pocket=<id>` resolves by project ID as well as slug.
        let by_id = render_response("GET", &format!("/?pocket={}", "a".repeat(32)), &snap);
        assert_eq!(by_id.status, "200 OK");
        assert!(body_str(&by_id).contains(r#"src="https://macbook-pro.tail00000.ts.net:18788/""#));

        // Fallback overlay includes a direct "Open in new tab" action and retry control.
        assert!(html.contains(r#"id="shell-frame-state""#));
        assert!(html.contains(r#"id="shell-state-open""#));
        assert!(html.contains(">Open in new tab<"));
        assert!(html.contains(r#"id="shell-state-retry""#));

        // Mobile/WebKit CSS avoids FlexBug #17 (`height: 100%` inside indefinite flex item)
        // by anchoring `.shell-frame-host` and `.shell-frame` to explicit viewport bounds.
        assert!(BASE_CSS.contains("height: 100%;\n  height: 100dvh;"));
        assert!(BASE_CSS.contains(
            ".shell-frame-host {\n  position: absolute;\n  top: calc(var(--bar-total-h) + 1px);\n  right: 0;\n  bottom: 0;\n  left: 0;"
        ));
        assert!(BASE_CSS.contains(
            ".shell-frame {\n  position: absolute;\n  inset: 0;\n  display: block;\n  width: 100%;\n  height: 100%;"
        ));
    }

    #[test]
    fn evaluate_frame_headers_detects_cross_port_xfo_and_csp_frame_ancestors() {
        let dns = "pve-host.tail1234.ts.net";
        let port = 18791;

        // No framing restrictions -> embeddable.
        assert_eq!(
            evaluate_frame_headers(&[], dns, port),
            FrameEmbedCheck::Allowed
        );

        // X-Frame-Options: DENY -> blocked.
        let deny = vec![("X-Frame-Options".to_owned(), "DENY".to_owned())];
        assert!(matches!(
            evaluate_frame_headers(&deny, dns, port),
            FrameEmbedCheck::Blocked { ref header, .. } if header == "X-Frame-Options: DENY"
        ));

        // X-Frame-Options: SAMEORIGIN -> blocked across ports (:443 vs :18791).
        let sameorigin = vec![("X-Frame-Options".to_owned(), "SAMEORIGIN".to_owned())];
        assert!(matches!(
            evaluate_frame_headers(&sameorigin, dns, port),
            FrameEmbedCheck::Blocked { ref header, .. } if header == "X-Frame-Options: SAMEORIGIN"
        ));

        // CSP frame-ancestors 'none' and 'self' -> blocked across ports.
        for val in [
            "default-src 'self'; frame-ancestors 'none'",
            "frame-ancestors 'self'",
            "frame-ancestors https://pve-host.tail1234.ts.net:18791",
            "frame-ancestors http://pve-host.tail1234.ts.net",
        ] {
            let hdrs = vec![("Content-Security-Policy".to_owned(), val.to_owned())];
            assert!(
                matches!(
                    evaluate_frame_headers(&hdrs, dns, port),
                    FrameEmbedCheck::Blocked { .. }
                ),
                "expected blocked for CSP: {val}"
            );
        }

        // CSP frame-ancestors explicitly permitting the portal origin overrides legacy XFO per CSP3.
        for val in [
            "frame-ancestors https://pve-host.tail1234.ts.net",
            "frame-ancestors https://pve-host.tail1234.ts.net:443",
            "frame-ancestors https://*.ts.net",
            "frame-ancestors https:",
            "frame-ancestors *",
        ] {
            let hdrs = vec![
                ("X-Frame-Options".to_owned(), "SAMEORIGIN".to_owned()),
                ("Content-Security-Policy".to_owned(), val.to_owned()),
            ];
            assert_eq!(
                evaluate_frame_headers(&hdrs, dns, port),
                FrameEmbedCheck::Allowed,
                "expected allowed for CSP: {val}"
            );
        }

        // Multiple CSP headers are intersected: one permissive + one restrictive -> blocked.
        let multi = vec![
            (
                "Content-Security-Policy".to_owned(),
                "frame-ancestors https://pve-host.tail1234.ts.net".to_owned(),
            ),
            (
                "Content-Security-Policy".to_owned(),
                "frame-ancestors 'self'".to_owned(),
            ),
        ];
        assert!(matches!(
            evaluate_frame_headers(&multi, dns, port),
            FrameEmbedCheck::Blocked { .. }
        ));
    }

    #[test]
    fn resolve_probe_redirect_distinguishes_same_origin_from_mixed_or_external() {
        let dns = "pve-host.tail1234.ts.net";
        let port = 18791;

        assert_eq!(
            resolve_probe_redirect("/", "/login?next=%2F", dns, port),
            RedirectTarget::SameOriginPath("/login?next=%2F".to_owned())
        );
        assert_eq!(
            resolve_probe_redirect("/app/index", "home", dns, port),
            RedirectTarget::SameOriginPath("/app/home".to_owned())
        );
        assert_eq!(
            resolve_probe_redirect(
                "/",
                "https://pve-host.tail1234.ts.net:18791/dashboard#top",
                dns,
                port
            ),
            RedirectTarget::SameOriginPath("/dashboard".to_owned())
        );

        // Downgraded loopback / HTTP / external redirects cannot load inside the HTTPS iframe.
        for bad in [
            "http://127.0.0.1:18791/login",
            "http://localhost:18791/login",
            "http://192.168.1.50:18791/",
            "http://pve-host.tail1234.ts.net:18791/",
            "https://other-host.tail1234.ts.net:18791/",
        ] {
            assert!(
                matches!(
                    resolve_probe_redirect("/", bad, dns, port),
                    RedirectTarget::CrossOrigin(_)
                ),
                "expected CrossOrigin for redirect: {bad}"
            );
        }
    }

    #[tokio::test]
    async fn probe_endpoint_reports_embeddable_blocked_redirect_stopped_and_unreachable() {
        let dns = "pve-host.tail1234.ts.net";
        let headers = RequestHeaders {
            host: Some(dns.to_owned()),
            origin: None,
            sec_fetch_site: Some("same-origin".to_owned()),
            portal_header: Some("1".to_owned()),
            portal_token: None,
        };

        let ok_port = 18791;
        let xfo_port = 18792;
        let redir_port = 18793;
        let dead_port = 18794;

        let mock_fetch = |port: u16, _dns: String, path: String| async move {
            let raw = match (port, path.as_str()) {
                (18791, "/") => {
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 2\r\n\r\n"
                }
                (18792, "/") => {
                    "HTTP/1.1 302 Found\r\nLocation: /login\r\nContent-Length: 0\r\n\r\n"
                }
                (18792, "/login") => {
                    "HTTP/1.1 200 OK\r\nX-Frame-Options: SAMEORIGIN\r\nContent-Length: 5\r\n\r\n"
                }
                (18793, "/") => {
                    "HTTP/1.1 302 Found\r\nLocation: http://localhost:3000/login\r\nContent-Length: 0\r\n\r\n"
                }
                _ => return Err("connection refused".to_owned()),
            };
            parse_http_head(raw.as_bytes()).ok_or_else(|| "invalid head".to_owned())
        };

        let snap = PortalSnapshot {
            dns_name: dns.to_owned(),
            entries: vec![
                PortalEntry {
                    id: "1".repeat(32),
                    slug: "clean".to_owned(),
                    name: "Clean".to_owned(),
                    description: "Clean app".to_owned(),
                    port: Some(ok_port),
                    favicon: None,
                },
                PortalEntry {
                    id: "2".repeat(32),
                    slug: "xfo".to_owned(),
                    name: "Locked App".to_owned(),
                    description: "Sends XFO".to_owned(),
                    port: Some(xfo_port),
                    favicon: None,
                },
                PortalEntry {
                    id: "3".repeat(32),
                    slug: "redir".to_owned(),
                    name: "Bad Redirect".to_owned(),
                    description: "Redirects to http localhost".to_owned(),
                    port: Some(redir_port),
                    favicon: None,
                },
                PortalEntry {
                    id: "4".repeat(32),
                    slug: "stopped".to_owned(),
                    name: "Stopped App".to_owned(),
                    description: "Not running".to_owned(),
                    port: None,
                    favicon: None,
                },
                PortalEntry {
                    id: "5".repeat(32),
                    slug: "dead".to_owned(),
                    name: "Dead App".to_owned(),
                    description: "Port closed".to_owned(),
                    port: Some(dead_port),
                    favicon: None,
                },
            ],
        };

        // Clean Pocket by slug and by project ID.
        for path in ["/_probe/clean", &format!("/_probe/{}", "1".repeat(32))] {
            let res = handle_probe_request_with(path, &headers, &snap, mock_fetch).await;
            assert_eq!(res.status, "200 OK");
            let json: serde_json::Value = serde_json::from_slice(&res.body).unwrap();
            assert_eq!(json["embeddable"], true, "probe response: {json}");
            assert_eq!(json["reason"], "ok");
            assert_eq!(json["directUrl"], format!("https://{dns}:{ok_port}/"));
        }

        // X-Frame-Options: SAMEORIGIN caught after same-origin redirect.
        let xfo_res = handle_probe_request_with("/_probe/xfo", &headers, &snap, mock_fetch).await;
        assert_eq!(xfo_res.status, "200 OK");
        let xfo_json: serde_json::Value = serde_json::from_slice(&xfo_res.body).unwrap();
        assert_eq!(xfo_json["embeddable"], false);
        assert_eq!(xfo_json["reason"], "frame_blocked");
        assert_eq!(xfo_json["header"], "X-Frame-Options: SAMEORIGIN");
        assert_eq!(xfo_json["directUrl"], format!("https://{dns}:{xfo_port}/"));

        // Redirect to http://localhost caught as redirect_blocked.
        let redir_res =
            handle_probe_request_with("/_probe/redir", &headers, &snap, mock_fetch).await;
        let redir_json: serde_json::Value = serde_json::from_slice(&redir_res.body).unwrap();
        assert_eq!(redir_json["embeddable"], false);
        assert_eq!(redir_json["reason"], "redirect_blocked");
        assert_eq!(
            redir_json["directUrl"],
            format!("https://{dns}:{redir_port}/")
        );

        // Stopped Pocket.
        let stopped_res =
            handle_probe_request_with("/_probe/stopped", &headers, &snap, mock_fetch).await;
        let stopped_json: serde_json::Value = serde_json::from_slice(&stopped_res.body).unwrap();
        assert_eq!(stopped_json["embeddable"], false);
        assert_eq!(stopped_json["reason"], "stopped");

        // Unreachable Pocket.
        let dead_res = handle_probe_request_with("/_probe/dead", &headers, &snap, mock_fetch).await;
        let dead_json: serde_json::Value = serde_json::from_slice(&dead_res.body).unwrap();
        assert_eq!(dead_json["embeddable"], false);
        assert_eq!(dead_json["reason"], "unreachable");
        assert_eq!(
            dead_json["directUrl"],
            format!("https://{dns}:{dead_port}/")
        );

        // Host & Sec-Fetch-Site guards.
        let bad_host = RequestHeaders {
            host: Some("127.0.0.1:18787".to_owned()),
            ..RequestHeaders::default()
        };
        assert_eq!(
            handle_probe_request_with("/_probe/clean", &bad_host, &snap, mock_fetch)
                .await
                .status,
            "403 Forbidden"
        );
        let cross_site = RequestHeaders {
            host: Some(dns.to_owned()),
            sec_fetch_site: Some("cross-site".to_owned()),
            ..RequestHeaders::default()
        };
        assert_eq!(
            handle_probe_request_with("/_probe/clean", &cross_site, &snap, mock_fetch)
                .await
                .status,
            "403 Forbidden"
        );
        assert_eq!(
            handle_probe_request_with("/_probe/missing", &headers, &snap, mock_fetch)
                .await
                .status,
            "404 Not Found"
        );
    }
}
