//! Safe GitHub repository inspection and pull (`pockets add <owner/repo>`) for
//! standalone Pockets.
//!
//! Pre-flight inspection fetches `pocket.yaml` and verifies `Containerfile`
//! from `https://raw.githubusercontent.com/<owner>/<repo>/HEAD/...`, parsing
//! the manifest through Pockets' canonical [`crate::manifest::parse_manifest`]
//! validator before cloning anything.
//!
//! Pulling clones a public `https://github.com/<owner>/<repo>` repository with
//! `--depth=1` into Pockets' local repos directory, re-validates the full tree
//! through [`crate::development::link`], and registers it as a linked draft
//! without executing any code or building any container until the user
//! explicitly chooses Preview or Build & start.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::process::Command;

use crate::development;
use crate::manifest::{self, Manifest};
use crate::projects::Project;
use crate::{AppContext, APP_VERSION};

const CLONE_TIMEOUT: Duration = Duration::from_secs(60);
const INSPECT_TIMEOUT: Duration = Duration::from_secs(8);
const IMAGE_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_ROOT_FILE_BYTES: usize = 128 * 1024;
pub(crate) const RAW_GITHUB_BASE: &str = "https://raw.githubusercontent.com";
pub(crate) const GITHUB_API_BASE: &str = "https://api.github.com";
const GHCR_BASE: &str = "https://ghcr.io";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubRepo {
    pub owner: String,
    pub repo: String,
    pub branch: Option<String>,
}

fn sanitize_branch_folder_segment(branch: &str) -> String {
    let lower = branch.to_ascii_lowercase();
    let is_plain = !lower.is_empty()
        && lower.len() <= 64
        && lower
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if is_plain {
        return lower;
    }
    let mut sanitized = String::with_capacity(lower.len().min(48));
    let mut prev_dash = false;
    for b in lower.bytes() {
        if b.is_ascii_alphanumeric() || b == b'_' {
            sanitized.push(b as char);
            prev_dash = false;
        } else if !prev_dash && !sanitized.is_empty() {
            sanitized.push('-');
            prev_dash = true;
        }
        if sanitized.len() >= 48 {
            break;
        }
    }
    let trimmed = sanitized.trim_matches('-');
    // FNV-1a 32-bit suffix so distinct normalized names (e.g. `feat/a` vs `feat-a`) never collide.
    let mut hash: u32 = 0x811c9dc5;
    for b in branch.as_bytes() {
        hash ^= u32::from(*b);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    if trimmed.is_empty() {
        format!("branch-{hash:08x}")
    } else {
        format!("{trimmed}-{hash:08x}")
    }
}

impl GitHubRepo {
    pub fn clone_url(&self) -> String {
        format!("https://github.com/{}/{}.git", self.owner, self.repo)
    }

    pub fn html_url(&self) -> String {
        match self.branch.as_deref() {
            Some(branch) => format!(
                "https://github.com/{}/{}/tree/{branch}",
                self.owner, self.repo
            ),
            None => format!("https://github.com/{}/{}", self.owner, self.repo),
        }
    }

    pub fn display_slug(&self) -> String {
        format!("{}/{}", self.owner, self.repo)
    }

    pub fn source_spec(&self) -> String {
        match self.branch.as_deref() {
            Some(branch) => format!("{}/{}@{branch}", self.owner, self.repo),
            None => self.display_slug(),
        }
    }

    pub(crate) fn raw_ref_path(&self) -> String {
        match self.branch.as_deref() {
            Some(branch) => format!("refs/heads/{branch}"),
            None => "HEAD".to_owned(),
        }
    }

    pub fn with_branch(mut self, branch: Option<&str>) -> Result<Self, String> {
        let Some(raw_branch) = branch.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(self);
        };
        let parsed = parse_github_branch(raw_branch)?;
        if let Some(ref existing) = self.branch {
            if existing != &parsed {
                return Err(format!(
                    "Conflicting branch names: '{}' in repository reference vs '{}'.",
                    existing, parsed
                ));
            }
        }
        self.branch = Some(parsed);
        Ok(self)
    }

    pub fn repo_folder_name(&self) -> String {
        match self.branch.as_deref() {
            Some(branch) => format!(
                "{}__{}__{}",
                self.owner.to_lowercase(),
                self.repo.to_lowercase(),
                sanitize_branch_folder_segment(branch)
            ),
            None => format!(
                "{}__{}",
                self.owner.to_lowercase(),
                self.repo.to_lowercase()
            ),
        }
    }
}

/// How Pockets will bring a public GitHub repository onto the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitHubImportMode {
    /// Repository already has a validated `pocket.yaml` at its root.
    ExistingPocket,
    /// Non-Pocket repo with an image-only Compose file: Pockets imports only
    /// the Compose config (no source code) and scaffolds a draft Pocket.
    ComposeConfig,
    /// Non-Pocket repo requiring repo files (`build:`, local configs, or no
    /// Compose file): Pockets downloads a shallow snapshot (no git history)
    /// and scaffolds Pocket files for adaptation.
    SourceSnapshot,
}

/// Verified pre-flight metadata for any public GitHub repository — either a
/// ready-to-run Pocket or a non-Pocket repo eligible for Import & Pocketize.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GitHubRepoInspection {
    pub mode: GitHubImportMode,
    pub owner: String,
    pub repo: String,
    pub slug: String,
    pub repo_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<String>,
    pub suggested_name: String,
    pub suggested_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub existing_project_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest: Option<Manifest>,
    pub host_supported: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compose_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detected_stack: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<String>,
    pub has_dockerfile: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_image: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub adaptation_notes: Vec<String>,
}

/// Verified pre-flight metadata for a public GitHub Pocket repository before
/// cloning it onto the machine.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GitHubPocketPreview {
    pub owner: String,
    pub repo: String,
    pub slug: String,
    pub repo_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub manifest: Manifest,
    pub host_supported: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub existing_project_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_budget_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_count: Option<u32>,
}

#[derive(Deserialize)]
struct GitHubRepoMeta {
    default_branch: Option<String>,
}

fn valid_owner(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 39
        && !s.starts_with('-')
        && !s.ends_with('-')
        && !s.contains("--")
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn valid_segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 100
        && !s.starts_with('-')
        && !s.starts_with('.')
        && !s.ends_with('.')
        && !s.contains("..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub(crate) fn valid_branch_ref(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 200
        && !s.eq_ignore_ascii_case("HEAD")
        && !s.starts_with('/')
        && !s.ends_with('/')
        && !s.contains("//")
        && !s.starts_with("refs/")
        && !s.ends_with(".lock")
        && s.split('/').all(valid_segment)
}

pub(crate) fn parse_github_branch(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if !valid_branch_ref(trimmed) {
        return Err(
            "Enter a valid Git branch name (for example, pockets or feature/pockets).".into(),
        );
    }
    Ok(trimmed.to_owned())
}

/// Parses `owner/repo`, `owner/repo@branch`, `github.com/owner/repo[@branch]`,
/// `https://github.com/owner/repo[.git][@branch]`, or
/// `https://github.com/owner/repo/tree/<branch>`.
/// Rejects non-HTTPS schemes, non-GitHub hosts, flag-like inputs, and traversal.
pub fn parse_github_repo(raw: &str) -> Result<GitHubRepo, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("Enter a GitHub repository (for example, runpockets/coinkiwi).".into());
    }
    if trimmed.starts_with('-') {
        return Err("Invalid GitHub repository reference.".into());
    }

    let lower = trimmed.to_ascii_lowercase();
    let path = if lower.starts_with("https://github.com/") {
        &trimmed["https://github.com/".len()..]
    } else if lower.starts_with("https://www.github.com/") {
        &trimmed["https://www.github.com/".len()..]
    } else if lower.starts_with("github.com/") {
        &trimmed["github.com/".len()..]
    } else if trimmed.contains("://") || trimmed.starts_with("git@") {
        return Err(
            "Only public https://github.com/<owner>/<repo> repositories are supported.".into(),
        );
    } else {
        trimmed
    };

    // Split optional `@<branch>` suffix only when not using `/tree/<branch>`.
    let (repo_path, at_branch) = match path.split_once('@') {
        Some((before, after)) => (before, Some(after)),
        None => (path, None),
    };

    let mut parts = repo_path.splitn(4, '/');
    let owner = parts.next().unwrap_or("");
    let raw_repo = parts.next().unwrap_or("");
    let third = parts.next();
    let fourth = parts.next();

    let branch = match (third, fourth, at_branch) {
        (None, None, None) => None,
        (None, None, Some(b)) => Some(parse_github_branch(b)?),
        (Some("tree"), Some(tree_branch), None) => Some(parse_github_branch(tree_branch)?),
        (Some("tree"), Some(_), Some(_)) => {
            return Err(
                "Specify the branch either via /tree/<branch> or @<branch>, not both.".into(),
            );
        }
        (Some("tree"), None, _) => {
            return Err("Enter a branch name after /tree/.".into());
        }
        _ => {
            return Err(
                "Use owner/repo, owner/repo@branch, or https://github.com/owner/repo/tree/<branch>."
                    .into(),
            );
        }
    };

    let repo = raw_repo.strip_suffix(".git").unwrap_or(raw_repo);
    if !valid_owner(owner) || !valid_segment(repo) {
        return Err(
            "Enter a valid GitHub repository like owner/repo, owner/repo@branch, or https://github.com/owner/repo."
                .into(),
        );
    }

    Ok(GitHubRepo {
        owner: owner.to_owned(),
        repo: repo.to_owned(),
        branch,
    })
}

pub(crate) async fn read_response_bounded(
    mut response: reqwest::Response,
    max_bytes: usize,
    size_error: &str,
    read_error_prefix: &str,
) -> Result<Vec<u8>, String> {
    if let Some(len) = response.content_length() {
        if len as usize > max_bytes {
            return Err(size_error.to_owned());
        }
    }
    let mut out = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| format!("{read_error_prefix}: {err}"))?
    {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(size_error.to_owned());
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn is_safe_remote_redirect(url: &reqwest::Url) -> bool {
    if url.scheme() == "https" {
        return true;
    }
    // Permit loopback HTTP only for isolated local mock HTTP test servers.
    url.scheme() == "http" && matches!(url.host_str(), Some("127.0.0.1" | "localhost"))
}

pub(crate) fn http_client(timeout: Duration) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(timeout)
        .user_agent(format!("pockets/{APP_VERSION}"))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 5 || !is_safe_remote_redirect(attempt.url()) {
                attempt.stop()
            } else {
                attempt.follow()
            }
        }))
        .build()
        .map_err(|err| format!("Could not initialize HTTPS client: {err}"))
}

enum RawFileResult {
    Found(String),
    NotFound,
}

async fn fetch_bounded_raw_file(
    client: &reqwest::Client,
    url: &str,
    label: &str,
) -> Result<RawFileResult, String> {
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|err| format!("Could not reach GitHub while checking {label}: {err}"))?;

    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(RawFileResult::NotFound);
    }
    if !response.status().is_success() {
        return Err(format!(
            "GitHub returned HTTP {} while checking {label}.",
            response.status().as_u16()
        ));
    }
    let bytes = read_response_bounded(
        response,
        MAX_ROOT_FILE_BYTES,
        &format!("{label} exceeds the 128 KiB maximum size allowed for a Pocket."),
        &format!("Could not read {label} from GitHub"),
    )
    .await?;
    let text =
        String::from_utf8(bytes).map_err(|_| format!("{label} must be valid UTF-8 text."))?;
    Ok(RawFileResult::Found(text))
}

async fn probe_github_repo_branch(
    client: &reqwest::Client,
    api_base: &str,
    repo: &GitHubRepo,
) -> Result<Option<String>, String> {
    let url = format!("{api_base}/repos/{}/{}", repo.owner, repo.repo);
    let response = match client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(_) => return Ok(None),
    };

    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(format!(
            "Repository {} was not found on GitHub (or is private).",
            repo.display_slug()
        ));
    }
    if !response.status().is_success() {
        return Ok(None);
    }

    let meta = read_response_bounded(
        response,
        256 * 1024,
        "GitHub repository metadata exceeds maximum size.",
        "Could not read GitHub repository metadata",
    )
    .await
    .ok()
    .and_then(|bytes| serde_json::from_slice::<GitHubRepoMeta>(&bytes).ok());
    Ok(meta.and_then(|m| m.default_branch))
}

const DEFAULT_V1_MEMORY_BYTES: u64 = 512 * 1024 * 1024;

pub(crate) struct RemotePocketAssets {
    pub manifest: Manifest,
    pub containerfile: Option<String>,
    pub memory_budget_bytes: Option<u64>,
    pub service_count: Option<u32>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum AssetReview {
    Metadata,
    HubSubmission,
}

async fn fetch_remote_compose(
    client: &reqwest::Client,
    base: &str,
    path: &str,
    review: AssetReview,
) -> Result<serde_yaml_ng::Value, String> {
    let url = format!("{base}/{path}");
    let RawFileResult::Found(text) = fetch_bounded_raw_file(client, &url, path).await? else {
        return Err(format!(
            "Missing Compose file {path} declared in pocket.yaml."
        ));
    };
    if text.trim().is_empty() {
        return Err(format!("Compose file {path} is empty."));
    }
    let doc = crate::compose::parse_bounded_yaml_str(&text, path)
        .map_err(|_| format!("Invalid or unsupported Compose YAML in {path}."))?;
    if review == AssetReview::HubSubmission {
        crate::compose::check_inline_secrets(&doc).map_err(|err| format!("{path}: {err}"))?;
    }
    Ok(doc)
}

async fn validate_remote_pocket_assets(
    client: &reqwest::Client,
    raw_base: &str,
    repo: &GitHubRepo,
    git_ref: &str,
    yaml: &str,
    review: AssetReview,
) -> Result<RemotePocketAssets, String> {
    let manifest = manifest::parse_manifest(yaml)
        .map_err(|err| format!("{} has an invalid pocket.yaml: {err}", repo.display_slug()))?;

    if !manifest.requires_root_containerfile() {
        if let Some(compose) = manifest.v2.as_ref().and_then(|v2| v2.compose.as_ref()) {
            let base = format!("{raw_base}/{}/{git_ref}", repo.display_slug());
            let doc = fetch_remote_compose(client, &base, &compose.file, review).await?;
            // Audit every published file independently, even if a later
            // override replaces a literal. Catalog browsing needs only the base.
            if review == AssetReview::HubSubmission {
                for path in &compose.override_files {
                    fetch_remote_compose(client, &base, path, review).await?;
                }
            }
            let (total_mem, svc_count) = crate::compose::summarize_compose_memory(&doc);
            return Ok(RemotePocketAssets {
                manifest,
                containerfile: None,
                memory_budget_bytes: Some(total_mem),
                service_count: Some(svc_count),
            });
        }
        let (mem, count) = match crate::app_plan::AppPlan::from_manifest(&manifest) {
            Ok(plan) => (
                Some(plan.total_memory_bytes()),
                u32::try_from(plan.services.len()).ok(),
            ),
            Err(_) => (Some(crate::app_plan::DEFAULT_SERVICE_MEMORY_BYTES), Some(1)),
        };
        return Ok(RemotePocketAssets {
            manifest,
            containerfile: None,
            memory_budget_bytes: mem,
            service_count: count,
        });
    }

    let containerfile_url = format!(
        "{raw_base}/{}/{}/{git_ref}/Containerfile",
        repo.owner, repo.repo
    );
    match fetch_bounded_raw_file(client, &containerfile_url, "Containerfile").await? {
        RawFileResult::Found(text) if crate::pocketize::is_placeholder_containerfile(&text) => {
            Err(format!(
                "{} is not a valid Pocket repository: Containerfile is still the unadapted Pockets placeholder.",
                repo.display_slug()
            ))
        }
        RawFileResult::Found(text) if !text.trim().is_empty() => Ok(RemotePocketAssets {
            manifest,
            containerfile: Some(text),
            memory_budget_bytes: Some(DEFAULT_V1_MEMORY_BYTES),
            service_count: Some(1),
        }),
        RawFileResult::Found(_) => Err(format!(
            "{} is not a valid Pocket repository: Containerfile is empty.",
            repo.display_slug()
        )),
        RawFileResult::NotFound => Err(format!(
            "{} is not a valid Pocket repository: missing Containerfile at the repository root.",
            repo.display_slug()
        )),
    }
}

/// Validates and parses the `pocket.yaml` + `Containerfile` (or `v1alpha2`
/// `compose.file`) of a remote GitHub repository using raw GitHub URLs
/// (avoiding API rate limits in the common case).
pub(crate) async fn fetch_validated_remote_pocket_from_bases(
    client: &reqwest::Client,
    raw_base: &str,
    api_base: &str,
    repo: &GitHubRepo,
) -> Result<RemotePocketAssets, String> {
    let mut git_ref = repo.raw_ref_path();
    let manifest_url = format!(
        "{raw_base}/{}/{}/{git_ref}/pocket.yaml",
        repo.owner, repo.repo
    );

    let yaml = match fetch_bounded_raw_file(client, &manifest_url, "pocket.yaml").await? {
        RawFileResult::Found(text) => text,
        RawFileResult::NotFound => {
            if let Some(ref explicit_branch) = repo.branch {
                // Distinguish missing/private repo from a missing branch or missing pocket.yaml.
                let _ = probe_github_repo_branch(client, api_base, repo).await?;
                return Err(format!(
                    "Could not find pocket.yaml on branch '{explicit_branch}' of {}. Make sure branch '{explicit_branch}' exists, is pushed to GitHub, and has pocket.yaml at its root.",
                    repo.display_slug()
                ));
            }
            // Distinguish missing/private repo from a repo without pocket.yaml,
            // and retry with the explicit default branch if GitHub reports one.
            if let Some(branch) = probe_github_repo_branch(client, api_base, repo).await? {
                if branch != "HEAD" && valid_branch_ref(&branch) {
                    git_ref = branch;
                    let retry_url = format!(
                        "{raw_base}/{}/{}/{git_ref}/pocket.yaml",
                        repo.owner, repo.repo
                    );
                    match fetch_bounded_raw_file(client, &retry_url, "pocket.yaml").await? {
                        RawFileResult::Found(text) => text,
                        RawFileResult::NotFound => {
                            return Err(format!(
                                "{} is not a valid Pocket repository: missing pocket.yaml at the repository root.",
                                repo.display_slug()
                            ));
                        }
                    }
                } else {
                    return Err(format!(
                        "{} is not a valid Pocket repository: missing pocket.yaml at the repository root.",
                        repo.display_slug()
                    ));
                }
            } else {
                return Err(format!(
                    "Could not find pocket.yaml in {}. Make sure the repository exists, is public, and has pocket.yaml at its root.",
                    repo.display_slug()
                ));
            }
        }
    };

    validate_remote_pocket_assets(
        client,
        raw_base,
        repo,
        &git_ref,
        &yaml,
        AssetReview::Metadata,
    )
    .await
}

pub(crate) async fn fetch_validated_remote_pocket(
    client: &reqwest::Client,
    repo: &GitHubRepo,
) -> Result<RemotePocketAssets, String> {
    fetch_validated_remote_pocket_from_bases(client, RAW_GITHUB_BASE, GITHUB_API_BASE, repo).await
}

#[allow(dead_code)]
pub(crate) async fn fetch_validated_manifest_from_bases(
    client: &reqwest::Client,
    raw_base: &str,
    api_base: &str,
    repo: &GitHubRepo,
) -> Result<Manifest, String> {
    fetch_validated_remote_pocket_from_bases(client, raw_base, api_base, repo)
        .await
        .map(|assets| assets.manifest)
}

/// Fetches and validates a public GitHub Pocket's manifest using the default
/// GitHub endpoints. Shared by both repo inspection and the Pockets Hub catalog.
#[allow(dead_code)]
pub(crate) async fn fetch_validated_manifest(
    client: &reqwest::Client,
    repo: &GitHubRepo,
) -> Result<Manifest, String> {
    fetch_validated_manifest_from_bases(client, RAW_GITHUB_BASE, GITHUB_API_BASE, repo).await
}

pub(crate) async fn released_assets(
    client: &reqwest::Client,
    raw: &str,
    api: &str,
    repo: &GitHubRepo,
    review: AssetReview,
) -> Result<RemotePocketAssets, String> {
    let release = crate::releases::latest(client, api, repo).await?;
    let git_ref = format!("refs/tags/{}", release.tag);
    let url = format!("{raw}/{}/{git_ref}/pocket.yaml", repo.display_slug());
    let RawFileResult::Found(yaml) = fetch_bounded_raw_file(client, &url, "pocket.yaml").await?
    else {
        return Err(format!("Release {} is missing pocket.yaml.", release.tag));
    };
    let assets = validate_remote_pocket_assets(client, raw, repo, &git_ref, &yaml, review).await?;
    release.check_version(&assets.manifest.metadata.version)?;
    Ok(assets)
}

fn normalized_slug(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Checks if a GitHub Pocket is already present in Pockets — either cloned into
/// `<data_dir>/repos/<owner>__<repo>` or already linked/imported locally under
/// the same manifest ID, repo slug, or Pocket display name.
pub(crate) fn find_existing_project_for_repo(
    ctx: &AppContext,
    repo: &GitHubRepo,
    manifest_id_hint: Option<&str>,
    name_hint: Option<&str>,
) -> Option<String> {
    let dest = ctx.data_dir().join("repos").join(repo.repo_folder_name());
    let expected = std::fs::canonicalize(&dest).unwrap_or(dest);
    let store = ctx.store();
    let projects = store.list().ok()?;

    for project in &projects {
        if let Ok(Some(folder)) = development::linked_folder(&store, &project.id) {
            if folder == expected {
                return Some(project.id.clone());
            }
        }
    }

    let mut candidate_ids = Vec::new();
    if let Some(id) = manifest_id_hint.map(str::trim).filter(|s| !s.is_empty()) {
        candidate_ids.push(normalized_slug(id));
    }
    let repo_slug = normalized_slug(&repo.repo);
    if !repo_slug.is_empty() && !candidate_ids.contains(&repo_slug) {
        candidate_ids.push(repo_slug);
    }
    let candidate_name = name_hint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(normalized_slug);

    for project in &projects {
        let proj_id_norm = normalized_slug(&project.manifest.metadata.id);
        if !proj_id_norm.is_empty() && candidate_ids.iter().any(|c| c == &proj_id_norm) {
            return Some(project.id.clone());
        }
        if let Some(ref want_name) = candidate_name {
            let proj_name_norm = normalized_slug(&project.manifest.metadata.name);
            if !proj_name_norm.is_empty() && proj_name_norm == *want_name {
                return Some(project.id.clone());
            }
        }
    }

    None
}

/// Inspects a public GitHub repository without cloning it, validating its
/// `pocket.yaml` and `Containerfile` and checking host architecture support.
pub async fn inspect_github_pocket(
    ctx: &AppContext,
    source: &str,
    branch: Option<&str>,
) -> Result<GitHubPocketPreview, String> {
    let repo = parse_github_repo(source)?.with_branch(branch)?;
    let client = http_client(INSPECT_TIMEOUT)?;
    let assets = fetch_validated_remote_pocket(&client, &repo).await?;
    let manifest = assets.manifest;
    let host_error = manifest.validate_host().err();
    let host_supported = host_error.is_none();

    let ctx_clone = ctx.clone();
    let repo_clone = repo.clone();
    let manifest_id = manifest.metadata.id.clone();
    let manifest_name = manifest.metadata.name.clone();
    let existing_project_id = tokio::task::spawn_blocking(move || {
        find_existing_project_for_repo(
            &ctx_clone,
            &repo_clone,
            Some(&manifest_id),
            Some(&manifest_name),
        )
    })
    .await
    .ok()
    .flatten();

    Ok(GitHubPocketPreview {
        owner: repo.owner.clone(),
        repo: repo.repo.clone(),
        slug: repo.display_slug(),
        repo_url: repo.html_url(),
        branch: repo.branch.clone(),
        manifest,
        host_supported,
        host_error,
        existing_project_id,
        memory_budget_bytes: assets.memory_budget_bytes,
        service_count: assets.service_count,
    })
}

fn find_git() -> Result<PathBuf, String> {
    crate::git::find_git().ok_or_else(|| {
        "Git was not found on this computer. Install Git to pull Pockets from GitHub.".into()
    })
}

async fn run_git_clone(
    git: &Path,
    url: &str,
    branch: Option<&str>,
    dest: &Path,
) -> Result<(), String> {
    let dest_str = dest
        .to_str()
        .ok_or("Destination folder path must be valid UTF-8.")?;
    let mut cmd = Command::new(git);
    cmd.args([
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "protocol.ext.allow=never",
        "-c",
        "submodule.recurse=false",
    ]);
    if url.starts_with("https://") {
        cmd.args(["-c", "protocol.file.allow=never"]);
    }
    cmd.args(["clone", "--depth=1", "--single-branch"]);
    if let Some(branch) = branch {
        cmd.args(["--branch", branch]);
    }
    cmd.args(["--", url, dest_str])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    let child = cmd
        .spawn()
        .map_err(|err| format!("Could not start git clone: {err}"))?;
    let output = tokio::time::timeout(CLONE_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| {
            format!(
                "Cloning {url} timed out after {} seconds.",
                CLONE_TIMEOUT.as_secs()
            )
        })?
        .map_err(|err| format!("Could not finish git clone: {err}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let first_line = stderr
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("git clone failed")
            .trim();
        return Err(format!("Could not clone {url}: {first_line}"));
    }
    Ok(())
}

/// Keep the directory open across lifecycle/clone awaits. Even if the path is
/// reused, we must never clean up a different checkout.
pub(crate) struct ManagedCheckout {
    path: PathBuf,
    directory: std::fs::File,
}

impl ManagedCheckout {
    fn open(data_dir: &Path, folder: &Path) -> Option<Self> {
        let root = data_dir.join("repos");
        if !std::fs::symlink_metadata(&root).ok()?.is_dir()
            || !std::fs::symlink_metadata(folder).ok()?.is_dir()
        {
            return None;
        }
        let path = std::fs::canonicalize(folder).ok()?;
        if path.parent()? != std::fs::canonicalize(root).ok()? {
            return None;
        }
        let directory = std::fs::File::open(&path).ok()?;
        Some(Self { path, directory })
    }

    pub(crate) fn for_deletion(ctx: &AppContext, id: &str) -> Option<Self> {
        let store = ctx.store();
        let folder = development::linked_folder(&store, id).ok()??;
        let checkout = Self::open(ctx.data_dir(), &folder)?;
        // Validate the persisted link while its metadata still exists.
        (development::folder(&store, id).ok()? == checkout.path && checkout.matches(&checkout.path))
            .then_some(checkout)
    }

    fn matches(&self, path: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        let (Ok(original), Ok(current)) =
            (self.directory.metadata(), std::fs::symlink_metadata(path))
        else {
            return false;
        };
        current.is_dir() && original.dev() == current.dev() && original.ino() == current.ino()
    }

    fn check_unlinked(&self, store: &crate::projects::Store) -> Result<(), String> {
        development::check_new_destination(store, &self.path)?;
        // check_new_destination covers this folder and its ancestors. An
        // orphaned repo can also contain a separately linked subdirectory.
        for project in store.list()? {
            if development::linked_folder(store, &project.id)?
                .is_some_and(|p| p.starts_with(&self.path))
            {
                return Err(
                    "This checkout contains a linked Pocket. Its files were left untouched.".into(),
                );
            }
        }
        Ok(())
    }

    fn replace(
        &self,
        git: &Path,
        dest: &Path,
        staging: &Path,
        origin: &str,
        release: Option<&str>,
    ) -> Result<(), String> {
        // Older branch clones lack the managedFolder marker. Require the exact
        // origin before replacing an orphan, and never trust a different inode.
        let safe_to_replace = |folder: &Path| {
            self.matches(folder)
                && crate::git::run_text(
                    git,
                    folder,
                    &["config", "--local", "--get", "remote.origin.url"],
                )
                .as_deref()
                    == Ok(origin)
                && is_clean_unmodified_managed_checkout(git, folder, release)
        };
        if !safe_to_replace(dest) {
            return Err(format!("{} has local changes or could not be verified. Back up or move it before installing the release.",
                crate::fs_browser::abbreviate_home_dir(dest)));
        }
        let backup = dest.with_file_name(format!(".pockets-replaced-{}", uuid::Uuid::new_v4()));
        std::fs::rename(dest, &backup)
            .map_err(|e| format!("Could not move the old checkout aside: {e}"))?;
        let result = if safe_to_replace(&backup) {
            std::fs::rename(staging, dest)
                .map_err(|e| format!("Could not place the new checkout: {e}"))
        } else {
            Err("The checkout changed during installation.".to_owned())
        };
        if let Err(message) = result {
            if dest.exists() || std::fs::rename(&backup, dest).is_err() {
                return Err(format!(
                    "{message} The old folder is at '{}'.",
                    crate::fs_browser::abbreviate_home_dir(&backup)
                ));
            }
            return Err(message);
        }
        if self.matches(&backup) {
            let _ = std::fs::remove_dir_all(backup);
        }
        Ok(())
    }

    pub(crate) fn cleanup(self, store: &crate::projects::Store) {
        let Some(git) = crate::git::find_git() else {
            return;
        };
        // A manually linked source under repos/ isn't necessarily ours.
        if self.check_unlinked(store).is_err()
            || !self.matches(&self.path)
            || !crate::git::run_text(
                &git,
                &self.path,
                &["config", "--local", "--get", "pockets.managedFolder"],
            )
            .is_ok_and(|name| Some(name.as_str()) == self.path.file_name().and_then(|n| n.to_str()))
            || !is_clean_unmodified_managed_checkout(&git, &self.path, None)
        {
            return;
        }
        // Move aside before removal so a newly created checkout at the old
        // path can't be swept up by recursive deletion.
        let retired = self
            .path
            .with_file_name(format!(".pockets-retired-{}", uuid::Uuid::new_v4()));
        if std::fs::rename(&self.path, &retired).is_err() {
            return;
        }
        if self.matches(&retired) && is_clean_unmodified_managed_checkout(&git, &retired, None) {
            let _ = std::fs::remove_dir_all(retired);
        } else if !self.path.exists() {
            let _ = std::fs::rename(retired, &self.path);
        }
    }
}

/// Fail closed on every Git error. Only origin-tracking commits and verified
/// release refs are evidence that a commit is recoverable. Local tags, stashes,
/// ignored files and additional worktrees can all contain private work.
fn is_clean_unmodified_managed_checkout(
    git: &Path,
    folder: &Path,
    verified_release: Option<&str>,
) -> bool {
    if !folder.join("pocket.yaml").is_file()
        || !std::fs::symlink_metadata(folder.join(".git")).is_ok_and(|m| m.is_dir())
        || crate::git::work_tree_location(git, folder) != crate::git::WorkTreeLocation::Root
    {
        return false;
    }
    let empty =
        |args: &[&str]| crate::git::run_text(git, folder, args).is_ok_and(|out| out.is_empty());
    let mut commits = vec![
        "rev-list",
        "--max-count=1",
        "HEAD",
        "--all",
        "--not",
        "--remotes=origin",
        "--glob=refs/pockets/releases/*",
    ];
    // A legacy shallow Hub clone may only have a local tag. On reinstall,
    // trust the exact commit verified in the fresh clone, never the old tag.
    if let Some(commit) = verified_release {
        if crate::git::run_text(git, folder, &["rev-parse", "HEAD"]).as_deref() == Ok(commit) {
            commits.push(commit);
        }
    }
    empty(&[
        "status",
        "--porcelain",
        "--untracked-files=all",
        "--ignored=matching",
        "--ignore-submodules=none",
    ]) && empty(&["for-each-ref", "--count=1", "refs/stash"])
        && empty(&commits)
        && crate::git::run_text(git, folder, &["worktree", "list", "--porcelain"]).is_ok_and(
            |out| {
                out.lines()
                    .filter(|line| line.starts_with("worktree "))
                    .count()
                    == 1
            },
        )
}

fn cleanup_failed_import(dest: &Path) -> String {
    match std::fs::remove_dir_all(dest) {
        Ok(()) => "The incomplete import folder was removed.".into(),
        Err(err) => format!(
            "Could not remove the incomplete import at {}. Review it before retrying. {err}",
            crate::fs_browser::abbreviate_home_dir(dest)
        ),
    }
}

struct StagingDirGuard(Option<PathBuf>);

impl StagingDirGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }

    fn cleanup_now(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        self.cleanup_now();
    }
}

/// Clones a public GitHub Pocket repository into `<data_dir>/repos/<owner>__<repo>`
/// (or `<owner>__<repo>__<branch>` when an explicit branch is specified, or a
/// custom destination parent), validates its `pocket.yaml`, and registers it
/// in Pockets without executing any code.
pub async fn add_github_pocket(
    ctx: &AppContext,
    source: &str,
    branch: Option<&str>,
    dest_parent: Option<PathBuf>,
) -> Result<Project, String> {
    let repo = parse_github_repo(source)?.with_branch(branch)?;
    let clone_url = repo.clone_url();
    add_github_pocket_from_url(ctx, &repo, &clone_url, dest_parent).await
}

/// Hub installs always start at a published release. Keep a normal local
/// branch so opting into commit tracking later doesn't require a new clone.
pub async fn add_hub_pocket(
    ctx: &AppContext,
    source: &str,
    branch: Option<&str>,
    dest_parent: Option<PathBuf>,
) -> Result<Project, String> {
    let repo = parse_github_repo(source)?.with_branch(branch)?;
    let client = http_client(INSPECT_TIMEOUT)?;
    let release = crate::releases::latest(&client, GITHUB_API_BASE, &repo).await?;
    let tracking = match repo.branch.clone() {
        Some(branch) => branch,
        None => probe_github_repo_branch(&client, GITHUB_API_BASE, &repo)
            .await?
            .filter(|b| valid_branch_ref(b))
            .ok_or("Could not determine the default GitHub branch.")?,
    };
    clone_pocket(
        ctx,
        &repo,
        &repo.clone_url(),
        dest_parent,
        Some((release, tracking)),
    )
    .await
}

async fn add_github_pocket_from_url(
    ctx: &AppContext,
    repo: &GitHubRepo,
    clone_url: &str,
    dest_parent: Option<PathBuf>,
) -> Result<Project, String> {
    clone_pocket(ctx, repo, clone_url, dest_parent, None).await
}

async fn clone_pocket(
    ctx: &AppContext,
    repo: &GitHubRepo,
    clone_url: &str,
    dest_parent: Option<PathBuf>,
    stable: Option<(crate::releases::Release, String)>,
) -> Result<Project, String> {
    let git = find_git()?;

    let is_managed_repos_dest = dest_parent.is_none();
    let parent = match dest_parent {
        Some(dir) => {
            if let Ok(meta) = std::fs::symlink_metadata(&dir) {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err("Destination parent must be a regular directory.".into());
                }
            }
            development::reject_managed_folder(&ctx.store(), &dir)?;
            dir
        }
        None => ctx.data_dir().join("repos"),
    };
    let folder_name = repo.repo_folder_name();
    let dest = parent.join(&folder_name);

    // Reject symlinks at the final destination path before checking contents.
    if let Ok(meta) = std::fs::symlink_metadata(&dest) {
        if meta.file_type().is_symlink() {
            return Err(format!(
                "Destination '{}' is a symbolic link; refusing to use it.",
                crate::fs_browser::abbreviate_home_dir(&dest)
            ));
        }
    }

    // Never adopt an existing development checkout as a released snapshot.
    // However, if a previous install left an unlinked, unmodified managed clone
    // under `<data_dir>/repos`, allow replacing it cleanly once the new release
    // clone is validated.
    let orphan = if stable.is_some() && dest.exists() {
        if !is_managed_repos_dest {
            return Err(format!(
                "{} already exists. Manage the existing Pocket or choose a clean destination for the release.",
                dest.display()
            ));
        }
        development::check_new_destination(&ctx.store(), &dest)?;
        Some(
            ManagedCheckout::open(ctx.data_dir(), &dest)
                .ok_or("Cannot safely identify the existing checkout.")?,
        )
    } else {
        None
    };

    // If this exact repository was already cloned earlier (branch-tracking), relink it cleanly.
    if stable.is_none() && dest.is_dir() && dest.join("pocket.yaml").is_file() {
        let _lifecycle = ctx.controller.lifecycle_guard().await?;
        if dest.is_dir() && dest.join("pocket.yaml").is_file() {
            let store = ctx.store();
            let canonical = std::fs::canonicalize(&dest).unwrap_or(dest);
            return tokio::task::spawn_blocking(move || {
                development::link(&store, None, &canonical)
            })
            .await
            .map_err(|_| "Registering the GitHub Pocket was interrupted.".to_owned())?;
        }
    }

    if orphan.is_none() && std::fs::symlink_metadata(&dest).is_ok() {
        return Err(format!(
            "Destination '{}' already exists and does not contain a pocket.yaml.",
            crate::fs_browser::abbreviate_home_dir(&dest)
        ));
    }

    development::check_new_destination(&ctx.store(), &dest)?;
    std::fs::create_dir_all(&parent).map_err(|err| {
        format!(
            "Could not create '{}': {err}",
            crate::fs_browser::abbreviate_home_dir(&parent)
        )
    })?;

    // Clone into a unique per-request staging directory so concurrent clones
    // never collide and a failed clone never deletes another request's checkout.
    let staging = parent.join(format!(
        ".{folder_name}-clone-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let mut staging_guard = StagingDirGuard::new(staging.clone());

    let clone_ref = stable
        .as_ref()
        .map(|(r, _)| r.tag.as_str())
        .or(repo.branch.as_deref());
    run_git_clone(&git, clone_url, clone_ref, &staging).await?;
    let is_stable = stable.is_some();

    // Validate the cloned Pocket before claiming `dest` so an invalid repo
    // never lands at the final destination path.
    let staging_check = staging.clone();
    let display_slug = repo.display_slug();
    let git_validate = git.clone();
    let managed_name = is_managed_repos_dest.then(|| folder_name.clone());
    let verified_release = tokio::task::spawn_blocking(move || {
        let (_, manifest, _) =
            crate::source::capture_approved(&staging_check, "the cloned repository")?;
        if let Some(name) = managed_name {
            crate::git::run_text(
                &git_validate,
                &staging_check,
                &["config", "--local", "pockets.managedFolder", &name],
            )?;
        }
        if let Some((release, branch)) = stable {
            use crate::git::run_text;
            release.check_version(&manifest.metadata.version)?;
            let dir = &staging_check;
            let tag = format!("refs/tags/{}^{{commit}}", release.tag);
            let head = run_text(&git_validate, dir, &["rev-parse", "HEAD"])?;
            if run_text(&git_validate, dir, &["rev-parse", "--verify", &tag])? != head {
                return Err("The checkout does not match the published release tag.".to_owned());
            }
            // Store the verified tag object in the same namespace as later
            // stable updates. A user-created refs/tags/* is never proof of publication.
            let verified = format!("refs/pockets/releases/{}", release.tag);
            let source = format!("refs/tags/{}", release.tag);
            run_text(&git_validate, dir, &["update-ref", &verified, &source])?;
            run_text(&git_validate, dir, &["checkout", "-b", &branch])?;
            let spec = format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
            run_text(
                &git_validate,
                dir,
                &[
                    "config",
                    "--local",
                    "--replace-all",
                    "remote.origin.fetch",
                    &spec,
                ],
            )?;
            run_text(
                &git_validate,
                dir,
                &["config", "--local", "pockets.updateChannel", "stable"],
            )?;
            return Ok(Some(head));
        }
        Ok::<_, String>(None)
    })
    .await
    .map_err(|_| "Validating the GitHub Pocket was interrupted.".to_owned())?
    .map_err(|err| format!("Cloned {display_slug} but it is not a valid Pocket: {err}"))?;

    let _lifecycle = ctx.controller.lifecycle_guard().await?;
    let _building = ctx
        .build_jobs
        .try_claim()
        .ok_or("Wait for the current Build/Update to finish before adding a Pocket.")?;

    let claimed_dest = if is_stable && dest.exists() {
        let orphan = orphan
            .ok_or("A new destination appeared while cloning. The folder was left untouched.")?;
        orphan.check_unlinked(&ctx.store())?;
        let origin = clone_url.to_owned();
        let target = dest.clone();
        let staged = staging.clone();
        tokio::task::spawn_blocking(move || {
            orphan.replace(&git, &target, &staged, &origin, verified_release.as_deref())
        })
        .await
        .map_err(|_| "Replacing the previous checkout was interrupted.".to_owned())??;
        staging_guard.disarm();
        true
    } else if dest.exists() {
        // Another request created `dest` concurrently; discard our staging
        // checkout and reuse `dest` if it is a valid Pocket.
        staging_guard.cleanup_now();
        if !(dest.is_dir() && dest.join("pocket.yaml").is_file()) {
            return Err(format!(
                "Destination '{}' already exists and does not contain a pocket.yaml.",
                crate::fs_browser::abbreviate_home_dir(&dest)
            ));
        }
        false
    } else {
        match std::fs::rename(&staging, &dest) {
            Ok(()) => {
                staging_guard.disarm();
                true
            }
            Err(rename_err) => {
                staging_guard.cleanup_now();
                if !is_stable && dest.is_dir() && dest.join("pocket.yaml").is_file() {
                    false
                } else if dest.exists() {
                    return Err(format!(
                        "Destination '{}' already exists and does not contain a pocket.yaml.",
                        crate::fs_browser::abbreviate_home_dir(&dest)
                    ));
                } else {
                    return Err(format!(
                        "Could not move cloned repository into '{}': {rename_err}",
                        crate::fs_browser::abbreviate_home_dir(&dest)
                    ));
                }
            }
        }
    };

    let store = ctx.store();
    let link_dest = std::fs::canonicalize(&dest).unwrap_or_else(|_| dest.clone());
    let linked = tokio::task::spawn_blocking(move || {
        if claimed_dest {
            development::register_new(&store, &link_dest)
        } else {
            development::link(&store, None, &link_dest)
        }
    })
    .await
    .map_err(|_| "Registering the GitHub Pocket was interrupted.".to_owned())?;

    match linked {
        Ok(project) => Ok(project),
        Err(err) => {
            let cleanup = if claimed_dest {
                cleanup_failed_import(&dest)
            } else {
                "The existing folder was left untouched.".into()
            };
            Err(format!(
                "Could not register {}. {err} {cleanup}",
                repo.display_slug()
            ))
        }
    }
}

struct RemoteComposeAnalysis {
    mode: GitHubImportMode,
    services: Vec<String>,
    has_local_build: bool,
    adaptation_notes: Vec<String>,
}

fn push_unique_note(notes: &mut Vec<String>, note: String) {
    if !notes.contains(&note) {
        notes.push(note);
    }
}

fn looks_like_repo_config_mount(source: &str) -> bool {
    if !(source.starts_with("./") || source.starts_with("../")) {
        return false;
    }
    let lower = source.to_ascii_lowercase();
    if lower.contains("entrypoint") || lower.contains("initdb") {
        return true;
    }
    let last_segment = lower.rsplit('/').next().unwrap_or("");
    if last_segment == ".env" || last_segment.ends_with(".env.local") {
        return false;
    }
    let Some((_, ext)) = last_segment.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext,
        "conf"
            | "ini"
            | "json"
            | "yml"
            | "yaml"
            | "toml"
            | "xml"
            | "sh"
            | "sql"
            | "cfg"
            | "env"
            | "js"
            | "cjs"
            | "mjs"
            | "ts"
            | "py"
            | "rb"
            | "pem"
            | "crt"
            | "key"
            | "html"
            | "css"
            | "txt"
            | "properties"
            | "template"
    )
}

fn image_is_unpinned(image: &str) -> bool {
    let trimmed = image.trim();
    if trimmed.is_empty() || trimmed.contains("${") {
        return false;
    }
    if trimmed.contains("@sha256:") {
        return false;
    }
    let after_slash = trimmed.rsplit('/').next().unwrap_or(trimmed);
    match after_slash.rsplit_once(':') {
        None => true,
        Some((_, tag)) => tag.eq_ignore_ascii_case("latest") || tag.is_empty(),
    }
}

/// Returns `true` when an image reference looks like a published registry/org
/// image (e.g. `ghcr.io/open-webui/open-webui:main` or `ollama/ollama:latest`)
/// rather than a bare local build tag (e.g. `myapp:dev` or `localhost/app`).
fn looks_like_published_image(image: &str) -> bool {
    let trimmed = image.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return false;
    }
    let without_digest = trimmed.split('@').next().unwrap_or(trimmed);
    let repo_part = match without_digest.rfind('/') {
        Some(slash_idx) => match without_digest[slash_idx..].find(':') {
            Some(colon_rel) => &without_digest[..slash_idx + colon_rel],
            None => without_digest,
        },
        None => return false,
    };
    if repo_part.starts_with('/') || repo_part.ends_with('/') || !repo_part.contains('/') {
        return false;
    }
    let first_segment = repo_part.split('/').next().unwrap_or("");
    !first_segment.is_empty()
        && !first_segment.eq_ignore_ascii_case("localhost")
        && !first_segment.to_ascii_lowercase().starts_with("localhost:")
}

fn normalize_published_image_ref(raw: &str) -> Option<String> {
    let mut trimmed = raw.trim().trim_matches(|c: char| {
        matches!(
            c,
            '"' | '\''
                | '`'
                | '('
                | ')'
                | '['
                | ']'
                | '<'
                | '>'
                | ','
                | ';'
                | '.'
                | '{'
                | '}'
                | '*'
        )
    });
    if let Some(rest) = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
    {
        trimmed = rest;
    }
    if trimmed.is_empty() || trimmed.contains('?') || trimmed.contains('#') {
        return None;
    }
    let without_digest = trimmed.split('@').next().unwrap_or(trimmed);
    let last_slash = without_digest.rfind('/')?;
    let repo_part = match without_digest[last_slash..].find(':') {
        Some(colon_rel) => &without_digest[..last_slash + colon_rel],
        None => without_digest,
    };
    let normalized = repo_part.trim_end_matches('/').to_ascii_lowercase();
    if !looks_like_published_image(&normalized) {
        return None;
    }
    let segments: Vec<&str> = normalized.split('/').collect();
    let has_registry = segments[0].contains('.');
    let valid_len = if has_registry {
        segments.len() == 3 || segments.len() == 4
    } else {
        segments.len() == 2
    };
    if !valid_len {
        return None;
    }
    for seg in &segments {
        if seg.is_empty()
            || seg.starts_with('.')
            || seg.ends_with('.')
            || seg.starts_with('-')
            || seg.ends_with('-')
            || !seg.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
            })
        {
            return None;
        }
    }
    Some(normalized)
}

fn image_matches_repo(image: &str, owner: &str, repo: &str) -> bool {
    let owner_l = owner.to_ascii_lowercase();
    let repo_l = repo.to_ascii_lowercase();
    let segments: Vec<&str> = image.split('/').collect();
    let (ns, pkg) = if segments.first().is_some_and(|s| s.contains('.')) {
        if segments.len() < 3 {
            return false;
        }
        (segments[1], segments[segments.len() - 1])
    } else if segments.len() == 2 {
        (segments[0], segments[1])
    } else {
        return false;
    };

    const GENERIC_INFRA: &[&str] = &[
        "postgres",
        "postgresql",
        "postgis",
        "redis",
        "valkey",
        "mariadb",
        "mysql",
        "mongo",
        "mongodb",
        "nginx",
        "caddy",
        "traefik",
        "memcached",
        "rabbitmq",
        "minio",
        "elasticsearch",
        "opensearch",
        "busybox",
        "alpine",
        "ubuntu",
        "debian",
        "node",
        "python",
        "golang",
        "rust",
    ];
    if GENERIC_INFRA.contains(&pkg) && repo_l != pkg {
        return false;
    }

    if ns == owner_l || pkg == repo_l {
        return true;
    }
    if repo_l.len() >= 4
        && (ns == repo_l
            || pkg.starts_with(&format!("{repo_l}-"))
            || pkg.starts_with(&format!("{repo_l}_")))
    {
        return true;
    }
    false
}

fn image_match_rank(image: &str, owner: &str, repo: &str) -> u8 {
    let owner_l = owner.to_ascii_lowercase();
    let repo_l = repo.to_ascii_lowercase();
    let segments: Vec<&str> = image.split('/').collect();
    let (ns, pkg) = if segments.first().is_some_and(|s| s.contains('.')) {
        (segments[1], segments[segments.len() - 1])
    } else {
        (segments[0], segments[1])
    };
    if ns == owner_l && pkg == repo_l {
        0
    } else if ns == owner_l {
        1
    } else {
        2
    }
}

/// Scans a repository README for an explicit published container image belonging
/// to this project (e.g. `ghcr.io/mealie-recipes/mealie`, `lscr.io/linuxserver/...`,
/// `hub.docker.com/r/...`, `docker pull ...`, or a Compose `image:` entry).
fn extract_published_image_from_readme(readme: &str, owner: &str, repo: &str) -> Option<String> {
    let mut best: Option<(u8, String)> = None;
    let mut consider = |raw: &str| {
        let Some(norm) = normalize_published_image_ref(raw) else {
            return;
        };
        if !image_matches_repo(&norm, owner, repo) {
            return;
        }
        let rank = image_match_rank(&norm, owner, repo);
        if best.as_ref().is_none_or(|(best_rank, _)| rank < *best_rank) {
            best = Some((rank, norm));
        }
    };

    const REGISTRIES: &[&str] = &[
        "ghcr.io/",
        "lscr.io/",
        "quay.io/",
        "docker.io/",
        "registry.gitlab.com/",
    ];

    for line in readme.lines() {
        let lower = line.to_ascii_lowercase();

        // 1. Direct registry references anywhere in the line.
        for reg in REGISTRIES {
            let mut search_from = 0;
            while let Some(rel) = lower[search_from..].find(reg) {
                let start = search_from + rel;
                let rest = &line[start..];
                let end = rest
                    .find(|c: char| {
                        c.is_whitespace()
                            || matches!(
                                c,
                                '"' | '\'' | '`' | ')' | ']' | '>' | ',' | ';' | '{' | '}'
                            )
                    })
                    .unwrap_or(rest.len());
                consider(&rest[..end]);
                search_from = start + reg.len();
            }
        }

        // 2. Docker Hub repository URLs (`hub.docker.com/r/<ns>/<name>`).
        let mut hub_from = 0;
        while let Some(rel) = lower[hub_from..].find("hub.docker.com/r/") {
            let start = hub_from + rel + "hub.docker.com/r/".len();
            let rest = &line[start..];
            let end = rest
                .find(|c: char| {
                    c.is_whitespace()
                        || matches!(
                            c,
                            '"' | '\'' | '`' | ')' | ']' | '>' | ',' | ';' | '?' | '#'
                        )
                })
                .unwrap_or(rest.len());
            let path = rest[..end].trim_end_matches('/');
            let mut parts = path.split('/');
            if let (Some(ns), Some(pkg)) = (parts.next(), parts.next()) {
                consider(&format!("{ns}/{pkg}"));
            }
            hub_from = start;
        }

        // 3. `docker pull <image>` / `podman pull <image>` / Compose `image: <image>`.
        let trimmed = line.trim();
        let trimmed_lower = trimmed.to_ascii_lowercase();
        for prefix in ["docker pull ", "podman pull "] {
            if let Some(pos) = trimmed_lower.find(prefix) {
                let after = trimmed[pos + prefix.len()..].trim_start();
                for token in after.split_whitespace() {
                    if token.starts_with('-') {
                        continue;
                    }
                    consider(token);
                    break;
                }
            }
        }
        if let Some(rest) = trimmed_lower.strip_prefix("image:") {
            let offset = trimmed.len() - rest.len();
            let val = trimmed[offset..].trim();
            if let Some(token) = val.split_whitespace().next() {
                consider(token);
            }
        }
    }

    best.map(|(_, img)| img)
}

#[derive(Deserialize)]
struct GhcrTokenResponse {
    token: Option<String>,
}

#[derive(Deserialize)]
struct GhcrTagsResponse {
    tags: Option<Vec<String>>,
}

/// Best-effort anonymous OCI check against GHCR (`ghcr.io/<owner>/<repo>`) to
/// detect published container images when a repo's Compose file only builds
/// from source or its README links out to external docs.
async fn probe_ghcr_published_image(ghcr_base: &str, owner: &str, repo: &str) -> Option<String> {
    let client = http_client(IMAGE_PROBE_TIMEOUT).ok()?;
    let owner_l = owner.to_ascii_lowercase();
    let repo_l = repo.to_ascii_lowercase();

    let token_url = format!("{ghcr_base}/token?scope=repository:{owner_l}/{repo_l}:pull");
    let token_resp = client.get(&token_url).send().await.ok()?;
    if !token_resp.status().is_success() {
        return None;
    }
    let token_bytes = read_response_bounded(
        token_resp,
        32 * 1024,
        "GHCR token response too large",
        "Could not read GHCR token",
    )
    .await
    .ok()?;
    let token = serde_json::from_slice::<GhcrTokenResponse>(&token_bytes)
        .ok()?
        .token
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())?;

    let tags_url = format!("{ghcr_base}/v2/{owner_l}/{repo_l}/tags/list?n=1");
    let tags_resp = client
        .get(&tags_url)
        .bearer_auth(&token)
        .send()
        .await
        .ok()?;
    if !tags_resp.status().is_success() {
        return None;
    }
    let tags_bytes = read_response_bounded(
        tags_resp,
        32 * 1024,
        "GHCR tags response too large",
        "Could not read GHCR tags",
    )
    .await
    .ok()?;
    let tags = serde_json::from_slice::<GhcrTagsResponse>(&tags_bytes)
        .ok()?
        .tags?;
    if tags.is_empty() {
        return None;
    }
    Some(format!("ghcr.io/{owner_l}/{repo_l}"))
}

async fn fetch_optional_readme(
    client: &reqwest::Client,
    raw_base: &str,
    repo: &GitHubRepo,
    git_ref: &str,
) -> Option<String> {
    let url = format!(
        "{raw_base}/{}/{}/{git_ref}/README.md",
        repo.owner, repo.repo
    );
    match fetch_bounded_raw_file(client, &url, "README.md").await {
        Ok(RawFileResult::Found(text)) if !text.trim().is_empty() => Some(text),
        _ => None,
    }
}

fn map_lookup<'a>(map: &'a serde_yaml_ng::Mapping, key: &str) -> Option<&'a serde_yaml_ng::Value> {
    map.get(serde_yaml_ng::Value::String(key.to_owned()))
}

fn analyze_remote_compose(compose_path: &str, raw_yaml: &str) -> RemoteComposeAnalysis {
    let Ok(val) = crate::compose::parse_bounded_yaml_str(raw_yaml, compose_path) else {
        return RemoteComposeAnalysis {
            mode: GitHubImportMode::SourceSnapshot,
            services: Vec::new(),
            has_local_build: false,
            adaptation_notes: vec![format!(
                "Could not statically parse {compose_path}; your coding agent will inspect and adapt it."
            )],
        };
    };

    let Some(root) = val.as_mapping() else {
        return RemoteComposeAnalysis {
            mode: GitHubImportMode::SourceSnapshot,
            services: Vec::new(),
            has_local_build: false,
            adaptation_notes: vec![format!("{compose_path} is not a standard Compose mapping.")],
        };
    };

    let mut needs_repo_files = false;
    let mut has_local_build = false;
    let mut services = Vec::new();
    let mut notes = Vec::new();
    let mut raw_host_mounts: Vec<String> = Vec::new();
    let mut unpinned_images: Vec<String> = Vec::new();
    let mut disallowed_directives: Vec<String> = Vec::new();
    let mut has_env_refs = raw_yaml.contains("${");

    for top_key in ["include", "configs", "secrets"] {
        if map_lookup(root, top_key).is_some() {
            needs_repo_files = true;
        }
    }

    if let Some(svc_map) = map_lookup(root, "services").and_then(|v| v.as_mapping()) {
        for (k, v) in svc_map {
            let Some(svc_name) = k.as_str() else {
                continue;
            };
            services.push(svc_name.to_owned());
            let Some(smap) = v.as_mapping() else {
                needs_repo_files = true;
                continue;
            };

            let image_str = map_lookup(smap, "image")
                .and_then(|i| i.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let has_published_image = image_str.is_some_and(looks_like_published_image);

            let has_build = map_lookup(smap, "build").is_some();
            if has_build {
                has_local_build = true;
                if has_published_image {
                    push_unique_note(
                        &mut notes,
                        "Compose file defines both build: and a published image — remove build: to run the prebuilt image without local source files."
                            .to_owned(),
                    );
                } else {
                    needs_repo_files = true;
                    push_unique_note(
                        &mut notes,
                        "Compose file builds from local source (build:) — requires repo files."
                            .to_owned(),
                    );
                }
            }

            if let Some(extends_val) = map_lookup(smap, "extends") {
                let references_external_file = match extends_val.as_mapping() {
                    Some(ext_map) => map_lookup(ext_map, "file").is_some(),
                    None => true,
                };
                if references_external_file {
                    needs_repo_files = true;
                }
            }
            for local_key in ["configs", "secrets"] {
                if map_lookup(smap, local_key).is_some() {
                    needs_repo_files = true;
                }
            }

            if map_lookup(smap, "env_file").is_some() {
                has_env_refs = true;
            }

            match image_str {
                Some(img) => {
                    if (!has_build || has_published_image)
                        && image_is_unpinned(img)
                        && unpinned_images.len() < 3
                    {
                        unpinned_images.push(img.to_owned());
                    }
                }
                None => {
                    needs_repo_files = true;
                }
            }

            if map_lookup(smap, "privileged")
                .and_then(|p| p.as_bool())
                .unwrap_or(false)
            {
                push_unique_note(&mut disallowed_directives, "privileged: true".to_owned());
            }
            for ns_key in ["network_mode", "pid", "ipc", "uts"] {
                if map_lookup(smap, ns_key)
                    .and_then(|n| n.as_str())
                    .is_some_and(|s| s.eq_ignore_ascii_case("host"))
                {
                    push_unique_note(&mut disallowed_directives, format!("{ns_key}: host"));
                }
            }
            if map_lookup(smap, "devices").is_some() {
                push_unique_note(&mut disallowed_directives, "devices".to_owned());
            }

            if let Some(vols) = map_lookup(smap, "volumes").and_then(|v| v.as_sequence()) {
                for entry in vols {
                    let src = if let Some(s) = entry.as_str() {
                        s.split(':').next().unwrap_or("").trim()
                    } else if let Some(m) = entry.as_mapping() {
                        let is_bind = map_lookup(m, "type")
                            .and_then(|t| t.as_str())
                            .is_some_and(|t| t.eq_ignore_ascii_case("bind"));
                        if is_bind {
                            map_lookup(m, "source")
                                .and_then(|s| s.as_str())
                                .unwrap_or("")
                                .trim()
                        } else {
                            ""
                        }
                    } else {
                        ""
                    };
                    if src.is_empty() {
                        continue;
                    }
                    let lower = src.to_ascii_lowercase();
                    if lower.contains("docker.sock") || lower.contains("podman.sock") {
                        push_unique_note(
                            &mut disallowed_directives,
                            "container engine socket mount".to_owned(),
                        );
                        continue;
                    }
                    let is_host_path = src.starts_with('/')
                        || src.starts_with("./")
                        || src.starts_with("../")
                        || src.starts_with('~')
                        || src.starts_with('$');
                    if is_host_path {
                        if looks_like_repo_config_mount(src) {
                            needs_repo_files = true;
                        }
                        if raw_host_mounts.len() < 4 && !raw_host_mounts.iter().any(|m| m == src) {
                            raw_host_mounts.push(src.to_owned());
                        }
                    }
                }
            }
        }
    }

    if !raw_host_mounts.is_empty() {
        push_unique_note(
            &mut notes,
            format!(
                "Host bind mounts ({}) must be mapped to named volumes or externalFolderBindings.",
                raw_host_mounts.join(", ")
            ),
        );
    }
    if !unpinned_images.is_empty() {
        push_unique_note(
            &mut notes,
            format!(
                "Unpinned image tags ({}) should be pinned to an explicit release version.",
                unpinned_images.join(", ")
            ),
        );
    }
    if !disallowed_directives.is_empty() {
        push_unique_note(
            &mut notes,
            format!(
                "Disallowed directives ({}) must be removed for Pockets' sandbox.",
                disallowed_directives.join(", ")
            ),
        );
    }
    let inline_secret_keys = crate::compose::find_inline_secret_keys(&val);
    if !inline_secret_keys.is_empty() {
        let preview = if inline_secret_keys.len() > 4 {
            format!(
                "{} (+{} more)",
                inline_secret_keys[..4].join(", "),
                inline_secret_keys.len() - 4
            )
        } else {
            inline_secret_keys.join(", ")
        };
        push_unique_note(
            &mut notes,
            format!(
                "Inline secret defaults in {preview} will be replaced with variable references on import — declare them as secrets under runtimeVariables."
            ),
        );
    }
    if has_env_refs {
        push_unique_note(
            &mut notes,
            "Environment variables or env_file references detected — declare required settings under runtimeVariables."
                .to_owned(),
        );
    }

    let mode = if !needs_repo_files && !services.is_empty() {
        GitHubImportMode::ComposeConfig
    } else {
        GitHubImportMode::SourceSnapshot
    };

    RemoteComposeAnalysis {
        mode,
        services,
        has_local_build,
        adaptation_notes: notes,
    }
}

/// Pre-flight analysis for a pasted `compose.yaml` snippet (e.g. copied from an
/// upstream app's documentation page).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ComposePasteInspection {
    pub suggested_name: String,
    pub suggested_id: String,
    pub entry_service: String,
    pub entry_port: u16,
    pub services: Vec<String>,
    pub has_local_build: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub adaptation_notes: Vec<String>,
}

/// Validates and analyzes a pasted Docker Compose YAML string before creating
/// any files on disk.
pub fn inspect_pasted_compose(raw_yaml: &str) -> Result<ComposePasteInspection, String> {
    if raw_yaml.trim().is_empty() {
        return Err("Paste a Docker Compose YAML snippet to inspect.".into());
    }
    if raw_yaml.len() > MAX_ROOT_FILE_BYTES {
        return Err("Pasted Compose YAML exceeds the 128 KiB maximum size.".into());
    }

    let val = crate::compose::parse_bounded_yaml_str(raw_yaml, "compose.yaml")?;
    let root = val
        .as_mapping()
        .ok_or("Pasted YAML must be a Docker Compose mapping with a top-level `services:` key.")?;
    map_lookup(root, "services")
        .and_then(|v| v.as_mapping())
        .filter(|m| !m.is_empty())
        .ok_or("Pasted YAML must include a non-empty `services:` section.")?;
    crate::compose::check_inline_secrets(&val)?;

    let analysis = analyze_remote_compose("compose.yaml", raw_yaml);
    let (entry_service, entry_port) =
        crate::pocketize::infer_compose_entrypoint_from_str(raw_yaml, "compose.yaml");
    let seed_name = if entry_service != "app" {
        entry_service.as_str()
    } else {
        analysis
            .services
            .first()
            .map(String::as_str)
            .unwrap_or("my-pocket")
    };
    let suggested_name = crate::pocketize::title_case_name(seed_name);
    let suggested_id = crate::pocketize::slugify_folder_name(seed_name);

    Ok(ComposePasteInspection {
        suggested_name,
        suggested_id,
        entry_service,
        entry_port,
        services: analysis.services,
        has_local_build: analysis.has_local_build,
        adaptation_notes: analysis.adaptation_notes,
    })
}

/// Creates a new local Pocket folder from a pasted Docker Compose YAML snippet,
/// runs `pocketize` to scaffold a `v1alpha2` `pocket.yaml` and agent docs, and
/// returns the linked project plus tailored AI adaptation prompt.
pub async fn import_pasted_compose(
    ctx: &AppContext,
    raw_yaml: &str,
    dest_parent: PathBuf,
    name: Option<String>,
    id: Option<String>,
    folder_name: Option<String>,
) -> Result<crate::pocketize::PocketizeResult, String> {
    let inspection = inspect_pasted_compose(raw_yaml)?;

    let final_name = name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| inspection.suggested_name.clone());
    let final_id = id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| inspection.suggested_id.clone());
    let final_folder = folder_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| final_id.clone());

    crate::scaffold::inputs(&final_name, &final_id)?;
    crate::scaffold::inputs(&final_name, &final_folder)?;

    if let Ok(meta) = std::fs::symlink_metadata(&dest_parent) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err("Destination parent must be a regular directory.".into());
        }
    }
    development::reject_managed_folder(&ctx.store(), &dest_parent)?;

    let dest = dest_parent.join(&final_folder);
    if std::fs::symlink_metadata(&dest).is_ok() {
        return Err(format!(
            "Destination '{}' already exists. Choose another folder or name.",
            crate::fs_browser::abbreviate_home_dir(&dest)
        ));
    }

    development::check_new_destination(&ctx.store(), &dest)?;
    std::fs::create_dir_all(&dest_parent).map_err(|err| {
        format!(
            "Could not create '{}': {err}",
            crate::fs_browser::abbreviate_home_dir(&dest_parent)
        )
    })?;

    let staging = dest_parent.join(format!(
        ".{final_folder}-compose-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let mut staging_guard = StagingDirGuard::new(staging.clone());
    std::fs::create_dir_all(&staging)
        .map_err(|err| format!("Could not prepare staging folder: {err}"))?;

    let normalized_yaml = if raw_yaml.ends_with('\n') {
        raw_yaml.to_owned()
    } else {
        format!("{raw_yaml}\n")
    };
    std::fs::write(staging.join("compose.yaml"), normalized_yaml.as_bytes())
        .map_err(|err| format!("Could not write compose.yaml: {err}"))?;

    let _lifecycle = ctx.controller.lifecycle_guard().await?;
    let _building = ctx
        .build_jobs
        .try_claim()
        .ok_or("Wait for the current Build/Update to finish before creating a Pocket.")?;

    if std::fs::symlink_metadata(&dest).is_ok() {
        return Err(format!(
            "Destination '{}' already exists. Choose another folder or name.",
            crate::fs_browser::abbreviate_home_dir(&dest)
        ));
    }

    std::fs::rename(&staging, &dest).map_err(|err| {
        format!(
            "Could not move Pocket files into '{}': {err}",
            crate::fs_browser::abbreviate_home_dir(&dest)
        )
    })?;
    staging_guard.disarm();

    let store = ctx.store();
    let canonical_dest = std::fs::canonicalize(&dest).unwrap_or_else(|_| dest.clone());
    let name_for_pocketize = final_name.clone();
    let id_for_pocketize = final_id.clone();
    let pocketized = tokio::task::spawn_blocking(move || {
        crate::pocketize::pocketize(
            &store,
            &canonical_dest,
            &name_for_pocketize,
            &id_for_pocketize,
        )
    })
    .await
    .map_err(|_| "Pocketizing the pasted Compose file was interrupted.".to_owned())?;

    match pocketized {
        Ok(result) => Ok(result),
        Err(err) => Err(format!(
            "Could not create the Compose Pocket. {err} {}",
            cleanup_failed_import(&dest)
        )),
    }
}

async fn probe_remote_stack(
    client: &reqwest::Client,
    raw_base: &str,
    repo: &GitHubRepo,
    git_ref: &str,
) -> Result<(bool, Option<String>), String> {
    let df_url = format!(
        "{raw_base}/{}/{}/{git_ref}/Dockerfile",
        repo.owner, repo.repo
    );
    let has_dockerfile = matches!(
        fetch_bounded_raw_file(client, &df_url, "Dockerfile").await?,
        RawFileResult::Found(_)
    );

    const MARKERS: &[(&str, &str)] = &[
        ("package.json", "Node.js"),
        ("pyproject.toml", "Python"),
        ("requirements.txt", "Python"),
        ("go.mod", "Go"),
        ("Cargo.toml", "Rust"),
        ("Gemfile", "Ruby"),
        ("composer.json", "PHP"),
        ("index.html", "Static Web"),
    ];
    for (file, stack) in MARKERS {
        let url = format!("{raw_base}/{}/{}/{git_ref}/{file}", repo.owner, repo.repo);
        if matches!(
            fetch_bounded_raw_file(client, &url, file).await?,
            RawFileResult::Found(_)
        ) {
            return Ok((has_dockerfile, Some((*stack).to_owned())));
        }
    }
    Ok((
        has_dockerfile,
        if has_dockerfile {
            Some("Docker".to_owned())
        } else {
            None
        },
    ))
}

#[cfg_attr(not(test), allow(dead_code))]
async fn inspect_github_repo_from_bases(
    ctx: &AppContext,
    raw_base: &str,
    api_base: &str,
    source: &str,
) -> Result<(GitHubRepoInspection, Option<(String, String)>), String> {
    let repo = parse_github_repo(source)?;
    inspect_github_repo_for_ref(ctx, raw_base, api_base, None, &repo).await
}

async fn inspect_github_repo_for_ref(
    ctx: &AppContext,
    raw_base: &str,
    api_base: &str,
    ghcr_base: Option<&str>,
    repo: &GitHubRepo,
) -> Result<(GitHubRepoInspection, Option<(String, String)>), String> {
    let client = http_client(INSPECT_TIMEOUT)?;
    let suggested_name = crate::pocketize::title_case_name(&repo.repo);
    let suggested_id = crate::pocketize::slugify_folder_name(&repo.repo);

    let mut git_ref = repo.raw_ref_path();
    let mut default_branch: Option<String> = None;

    let manifest_url = format!(
        "{raw_base}/{}/{}/{git_ref}/pocket.yaml",
        repo.owner, repo.repo
    );
    let pocket_yaml = match fetch_bounded_raw_file(&client, &manifest_url, "pocket.yaml").await? {
        RawFileResult::Found(text) => Some(text),
        RawFileResult::NotFound => {
            // Confirm the repository exists and is public, and pick up its default branch.
            let branch = probe_github_repo_branch(&client, api_base, repo).await?;
            if let Some(ref b) = branch {
                if b != "HEAD" && valid_branch_ref(b) {
                    default_branch = Some(b.clone());
                    if repo.branch.is_none() {
                        git_ref = b.clone();
                        let retry_url = format!(
                            "{raw_base}/{}/{}/{git_ref}/pocket.yaml",
                            repo.owner, repo.repo
                        );
                        match fetch_bounded_raw_file(&client, &retry_url, "pocket.yaml").await? {
                            RawFileResult::Found(text) => Some(text),
                            RawFileResult::NotFound => None,
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        }
    };

    if let Some(yaml) = pocket_yaml {
        let assets = validate_remote_pocket_assets(
            &client,
            raw_base,
            repo,
            &git_ref,
            &yaml,
            AssetReview::Metadata,
        )
        .await?;
        let manifest = assets.manifest;
        let host_error = manifest.validate_host().err();
        let host_supported = host_error.is_none();

        let ctx_clone = ctx.clone();
        let repo_clone = repo.clone();
        let manifest_id = manifest.metadata.id.clone();
        let manifest_name = manifest.metadata.name.clone();
        let existing_project_id = tokio::task::spawn_blocking(move || {
            find_existing_project_for_repo(
                &ctx_clone,
                &repo_clone,
                Some(&manifest_id),
                Some(&manifest_name),
            )
        })
        .await
        .ok()
        .flatten();

        return Ok((
            GitHubRepoInspection {
                mode: GitHubImportMode::ExistingPocket,
                owner: repo.owner.clone(),
                repo: repo.repo.clone(),
                slug: repo.display_slug(),
                repo_url: repo.html_url(),
                branch: repo.branch.clone(),
                default_branch,
                suggested_name: manifest.metadata.name.clone(),
                suggested_id: manifest.metadata.id.clone(),
                existing_project_id,
                manifest: Some(manifest),
                host_supported,
                host_error,
                compose_file: None,
                detected_stack: None,
                services: Vec::new(),
                has_dockerfile: false,
                published_image: None,
                adaptation_notes: Vec::new(),
            },
            None,
        ));
    }

    // Non-Pocket repository: probe root and `docker/` Compose paths.
    // Prefer an image-only `ComposeConfig` candidate over a dev `build:` file
    // when a repository ships both.
    let mut selected_compose: Option<(String, String, RemoteComposeAnalysis)> = None;
    for candidate in crate::pocketize::COMPOSE_CANDIDATE_PATHS {
        let url = format!(
            "{raw_base}/{}/{}/{git_ref}/{candidate}",
            repo.owner, repo.repo
        );
        if let RawFileResult::Found(text) = fetch_bounded_raw_file(&client, &url, candidate).await?
        {
            if !text.trim().is_empty() {
                let analysis = analyze_remote_compose(candidate, &text);
                let is_image_only = analysis.mode == GitHubImportMode::ComposeConfig;
                if is_image_only || selected_compose.is_none() {
                    selected_compose = Some(((*candidate).to_owned(), text, analysis));
                }
                if is_image_only {
                    break;
                }
            }
        }
    }

    let mut fetched_readme: Option<Option<String>> = None;
    let (
        mode,
        compose_file,
        detected_stack,
        services,
        has_dockerfile,
        adaptation_notes,
        found_compose,
    ) = if let Some((cf, raw_yaml, analysis)) = selected_compose {
        let df_url = format!(
            "{raw_base}/{}/{}/{git_ref}/Dockerfile",
            repo.owner, repo.repo
        );
        let has_df = matches!(
            fetch_bounded_raw_file(&client, &df_url, "Dockerfile").await?,
            RawFileResult::Found(_)
        );
        (
            analysis.mode,
            Some(cf.clone()),
            Some("Compose".to_owned()),
            analysis.services,
            has_df,
            analysis.adaptation_notes,
            Some((cf, raw_yaml)),
        )
    } else {
        let (has_df, stack) = probe_remote_stack(&client, raw_base, repo, &git_ref).await?;
        // If we got neither default_branch nor any recognizable repo files (or an explicit branch had no recognizable files), verify the branch/repo exists.
        if (default_branch.is_none() || repo.branch.is_some()) && !has_df && stack.is_none() {
            let readme_url = format!(
                "{raw_base}/{}/{}/{git_ref}/README.md",
                repo.owner, repo.repo
            );
            let readme_res = fetch_bounded_raw_file(&client, &readme_url, "README.md").await?;
            match readme_res {
                RawFileResult::Found(text) => {
                    fetched_readme = Some((!text.trim().is_empty()).then_some(text));
                }
                RawFileResult::NotFound => {
                    if let Some(ref b) = repo.branch {
                        return Err(format!(
                            "Could not inspect branch '{b}' of {}. Make sure the branch exists and is public.",
                            repo.display_slug()
                        ));
                    }
                    return Err(format!(
                        "Could not inspect {}. Make sure the repository exists and is public.",
                        repo.display_slug()
                    ));
                }
            }
        }
        let mut notes = Vec::new();
        if has_df {
            notes.push(
                "Found Dockerfile — your coding agent will adapt it into a non-root Containerfile."
                    .to_owned(),
            );
        } else {
            notes.push(
                "No pocket.yaml or Compose file found — your coding agent will configure Containerfile and pocket.yaml."
                    .to_owned(),
            );
        }
        (
            GitHubImportMode::SourceSnapshot,
            None,
            stack,
            Vec::new(),
            has_df,
            notes,
            None,
        )
    };

    // For SourceSnapshot repos (e.g. a dev `build:` Compose file or no Compose
    // file at all), detect whether upstream publishes an official container
    // image so the UI recommends Create wrapper instead of Download source.
    let published_image = if mode == GitHubImportMode::SourceSnapshot {
        let readme = match fetched_readme {
            Some(existing) => existing,
            None => fetch_optional_readme(&client, raw_base, repo, &git_ref).await,
        };
        let from_readme = readme
            .as_deref()
            .and_then(|text| extract_published_image_from_readme(text, &repo.owner, &repo.repo));
        match from_readme {
            Some(img) => Some(img),
            None => match ghcr_base {
                Some(base) => probe_ghcr_published_image(base, &repo.owner, &repo.repo).await,
                None => None,
            },
        }
    } else {
        None
    };

    let ctx_clone = ctx.clone();
    let repo_clone = repo.clone();
    let id_hint = suggested_id.clone();
    let name_hint = suggested_name.clone();
    let existing_project_id = tokio::task::spawn_blocking(move || {
        find_existing_project_for_repo(&ctx_clone, &repo_clone, Some(&id_hint), Some(&name_hint))
    })
    .await
    .ok()
    .flatten();

    Ok((
        GitHubRepoInspection {
            mode,
            owner: repo.owner.clone(),
            repo: repo.repo.clone(),
            slug: repo.display_slug(),
            repo_url: repo.html_url(),
            branch: repo.branch.clone(),
            default_branch,
            suggested_name,
            suggested_id,
            existing_project_id,
            manifest: None,
            host_supported: true,
            host_error: None,
            compose_file,
            detected_stack,
            services,
            has_dockerfile,
            published_image,
            adaptation_notes,
        },
        found_compose,
    ))
}

/// Inspects any public GitHub repository before downloading anything, classifying
/// it as an existing Pocket, an image-only Compose import, or a shallow source
/// snapshot eligible for Import & Pocketize.
pub async fn inspect_github_repo(
    ctx: &AppContext,
    source: &str,
    branch: Option<&str>,
) -> Result<GitHubRepoInspection, String> {
    let repo = parse_github_repo(source)?.with_branch(branch)?;
    inspect_github_repo_for_ref(
        ctx,
        RAW_GITHUB_BASE,
        GITHUB_API_BASE,
        Some(GHCR_BASE),
        &repo,
    )
    .await
    .map(|(inspection, _)| inspection)
}

/// How the user chooses to import a non-Pocket GitHub repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitHubImportStrategy {
    /// Follow the inspection classification (`compose_config` or `source_snapshot`).
    #[default]
    Auto,
    /// Do not download source code: create a lightweight `v1alpha2` Compose
    /// wrapper stub (+ optional `README.md`) and hand off to the user's AI
    /// coding tool to configure the official published container image.
    ComposeWrapper,
    /// Download a shallow `--depth=1` source snapshot (stripping `.git`) and
    /// pocketize it for building or customizing from source.
    SourceSnapshot,
}

fn build_ai_wrapper_prompt(name: &str, repo_url: &str, published_image: Option<&str>) -> String {
    let step_one = match published_image {
        Some(img) => format!(
            "use the official published container image `{img}` (look up its latest pinned release \
             tag and recommended Docker Compose configuration in README.md here or the project's docs)"
        ),
        None => "look up its official published container image and recommended Docker \
                 Compose configuration (check README.md here or the project's docs)"
            .to_owned(),
    };
    format!(
        "Read AGENTS.md and POCKETS.md first, then set up {name} ({repo_url}) as a pockets.dev/v1alpha2 Compose Pocket \
         in this folder: (1) {step_one}; (2) replace the \
         placeholder compose.yaml (removing the # POCKETS-WRAPPER-PLACEHOLDER header) with a \
         pinned release image tag, non-root user where supported (or \
         `cap_add: [CHOWN, DAC_OVERRIDE, FOWNER, SETGID, SETUID]` on official database/cache \
         services like Postgres, Redis/Valkey, MariaDB, MySQL, or Mongo since Pockets runs with \
         `--cap-drop=ALL`), healthcheck-gated `depends_on` (`condition: service_healthy`), and a \
         realistic `mem_limit` \
         sized to the workload (e.g. 512m-1g for light apps, 2g-4g for media servers/databases, \
         4g-8g for ML/indexing; range 16m-16g); (3) configure \
         compose.entrypoint (service, port, healthcheck), compose.volumeBindings (small config/DB \
         as type: managed + backupPolicy: auto; caches as backupPolicy: exclude), \
         compose.externalFolderBindings for any user media or library folders (defaulting to \
         access: read-only, never hardcoding host paths), and runtimeVariables for required \
         settings/secrets; (4) keep metadata.version in pocket.yaml independent of upstream \
         (leave at 0.1.0 until ready for a Pocket release; never edit upstream version files) \
         and keep metadata.id unchanged, verify with `pockets validate`, and \
         record a one-line summary in POCKETS_CHANGES.md when done."
    )
}

/// Imports a non-Pocket GitHub repository into a user-chosen local folder and
/// immediately pocketizes it (returning the linked project and tailored AI
/// adaptation prompt).
///
/// - For `ComposeWrapper`: creates a lightweight stub `compose.yaml` (+ optional
///   `README.md`) with zero source code downloaded, handing off to the user's AI.
/// - For `ComposeConfig` repos: downloads only the Compose file (+ optional
///   `README.md` / `.env.example`) with zero source code.
/// - For `SourceSnapshot` repos: downloads a shallow `--depth=1` snapshot and
///   strips `.git` so it is a clean local Pocket workspace.
#[allow(clippy::too_many_arguments)]
pub async fn import_github_repo(
    ctx: &AppContext,
    source: &str,
    branch: Option<&str>,
    dest_parent: PathBuf,
    name: Option<String>,
    id: Option<String>,
    folder_name: Option<String>,
    strategy: GitHubImportStrategy,
    watch_upstream: bool,
) -> Result<crate::pocketize::PocketizeResult, String> {
    let repo = parse_github_repo(source)?.with_branch(branch)?;
    let clone_url = repo.clone_url();
    let canonical_source = repo.source_spec();
    import_github_repo_from_bases_with_ghcr(
        ctx,
        RAW_GITHUB_BASE,
        GITHUB_API_BASE,
        Some(GHCR_BASE),
        &canonical_source,
        &clone_url,
        dest_parent,
        name,
        id,
        folder_name,
        strategy,
        watch_upstream,
    )
    .await
}

const MAX_MATERIALIZED_SYMLINK_BYTES: u64 = 1024 * 1024;
const MAX_MATERIALIZED_SYMLINKS: usize = 256;
const MAX_MATERIALIZED_SYMLINK_TOTAL_BYTES: u64 = 10 * 1024 * 1024;

/// Removes or safely materializes symlinks inside an imported `SourceSnapshot`
/// staging directory so upstream repo symlinks (such as `CLAUDE.md -> AGENTS.md`)
/// never trip Pockets' strict no-symlink source rules or escape the folder.
fn sanitize_imported_snapshot_symlinks(root: &Path) -> Result<(), String> {
    let canonical_root = std::fs::canonicalize(root)
        .map_err(|err| format!("Could not resolve staging root: {err}"))?;
    let mut stack = vec![canonical_root.clone()];
    let mut materialized_count = 0usize;
    let mut materialized_bytes = 0u64;

    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir)
            .map_err(|err| format!("Could not read staged directory: {err}"))?;
        for entry in entries {
            let entry = entry.map_err(|err| format!("Could not read staged entry: {err}"))?;
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path)
                .map_err(|err| format!("Could not inspect staged entry: {err}"))?;
            let ft = meta.file_type();
            if ft.is_symlink() {
                let in_tree_file = std::fs::canonicalize(&path).ok().and_then(|target| {
                    if !target.starts_with(&canonical_root) {
                        return None;
                    }
                    let tmeta = std::fs::metadata(&target).ok()?;
                    if !tmeta.is_file() || tmeta.len() > MAX_MATERIALIZED_SYMLINK_BYTES {
                        return None;
                    }
                    if materialized_count >= MAX_MATERIALIZED_SYMLINKS
                        || materialized_bytes.saturating_add(tmeta.len())
                            > MAX_MATERIALIZED_SYMLINK_TOTAL_BYTES
                    {
                        return None;
                    }
                    Some((target, tmeta.len()))
                });
                if let Some((target, len)) = in_tree_file {
                    let bytes = std::fs::read(&target)
                        .map_err(|err| format!("Could not read in-tree symlink target: {err}"))?;
                    std::fs::remove_file(&path)
                        .map_err(|err| format!("Could not remove staged symlink: {err}"))?;
                    std::fs::write(&path, bytes)
                        .map_err(|err| format!("Could not materialize staged symlink: {err}"))?;
                    materialized_count += 1;
                    materialized_bytes = materialized_bytes.saturating_add(len);
                } else {
                    std::fs::remove_file(&path)
                        .map_err(|err| format!("Could not remove staged symlink: {err}"))?;
                }
            } else if ft.is_dir() {
                stack.push(path);
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
#[cfg_attr(not(test), allow(dead_code))]
async fn import_github_repo_from_bases(
    ctx: &AppContext,
    raw_base: &str,
    api_base: &str,
    source: &str,
    clone_url: &str,
    dest_parent: PathBuf,
    name: Option<String>,
    id: Option<String>,
    folder_name: Option<String>,
    strategy: GitHubImportStrategy,
    watch_upstream: bool,
) -> Result<crate::pocketize::PocketizeResult, String> {
    import_github_repo_from_bases_with_ghcr(
        ctx,
        raw_base,
        api_base,
        None,
        source,
        clone_url,
        dest_parent,
        name,
        id,
        folder_name,
        strategy,
        watch_upstream,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn import_github_repo_from_bases_with_ghcr(
    ctx: &AppContext,
    raw_base: &str,
    api_base: &str,
    ghcr_base: Option<&str>,
    source: &str,
    clone_url: &str,
    dest_parent: PathBuf,
    name: Option<String>,
    id: Option<String>,
    folder_name: Option<String>,
    strategy: GitHubImportStrategy,
    watch_upstream: bool,
) -> Result<crate::pocketize::PocketizeResult, String> {
    let repo = parse_github_repo(source)?;
    let (inspection, found_compose) =
        inspect_github_repo_for_ref(ctx, raw_base, api_base, ghcr_base, &repo).await?;

    if inspection.mode == GitHubImportMode::ExistingPocket {
        return Err(format!(
            "{} is already a valid Pocket repository. Use Pull Pocket instead.",
            inspection.slug
        ));
    }

    let final_name = name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| inspection.suggested_name.clone());
    let final_id = id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| inspection.suggested_id.clone());
    let final_folder = folder_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| final_id.clone());

    crate::scaffold::inputs(&final_name, &final_id)?;
    crate::scaffold::inputs(&final_name, &final_folder)?;

    if let Ok(meta) = std::fs::symlink_metadata(&dest_parent) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err("Destination parent must be a regular directory.".into());
        }
    }
    development::reject_managed_folder(&ctx.store(), &dest_parent)?;

    let dest = dest_parent.join(&final_folder);
    if std::fs::symlink_metadata(&dest).is_ok() {
        return Err(format!(
            "Destination '{}' already exists. Choose another folder or name.",
            crate::fs_browser::abbreviate_home_dir(&dest)
        ));
    }

    development::check_new_destination(&ctx.store(), &dest)?;
    std::fs::create_dir_all(&dest_parent).map_err(|err| {
        format!(
            "Could not create '{}': {err}",
            crate::fs_browser::abbreviate_home_dir(&dest_parent)
        )
    })?;

    let staging = dest_parent.join(format!(
        ".{final_folder}-import-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let mut staging_guard = StagingDirGuard::new(staging.clone());

    let use_wrapper = strategy == GitHubImportStrategy::ComposeWrapper;
    let effective_mode = match strategy {
        GitHubImportStrategy::ComposeWrapper => GitHubImportMode::ComposeConfig,
        GitHubImportStrategy::SourceSnapshot => GitHubImportMode::SourceSnapshot,
        GitHubImportStrategy::Auto => inspection.mode,
    };
    let mut sanitized_secret_keys: Vec<String> = Vec::new();

    if use_wrapper {
        std::fs::create_dir_all(&staging)
            .map_err(|err| format!("Could not prepare staging folder: {err}"))?;
        let image_hint_comment = inspection
            .published_image
            .as_deref()
            .map(|img| format!("# Detected upstream container image: {img}\n"))
            .unwrap_or_default();
        let stub = format!(
            "{}\n\
             # Ask your coding tool (using the Pockets AI prompt) to replace this stub\n\
             # with the official pinned Docker Compose configuration for {}.\n\
             {}\
             services:\n\
             \x20\x20app:\n\
             \x20\x20\x20\x20image: placeholder/replace-me:0.0.0\n",
            crate::compose::PLACEHOLDER_COMPOSE_MARKER,
            inspection.slug,
            image_hint_comment
        );
        std::fs::write(staging.join("compose.yaml"), stub.as_bytes())
            .map_err(|err| format!("Could not write placeholder compose.yaml: {err}"))?;

        let client = http_client(INSPECT_TIMEOUT)?;
        let git_ref = inspection
            .branch
            .as_deref()
            .map(|b| format!("refs/heads/{b}"))
            .or_else(|| inspection.default_branch.clone())
            .unwrap_or_else(|| "HEAD".to_owned());
        for readme_name in ["POCKETS_README.md", "README.md", "readme.md"] {
            let url = format!(
                "{raw_base}/{}/{}/{git_ref}/{readme_name}",
                inspection.owner, inspection.repo
            );
            if let Ok(RawFileResult::Found(text)) =
                fetch_bounded_raw_file(&client, &url, readme_name).await
            {
                if !text.trim().is_empty() {
                    let target = if readme_name == "POCKETS_README.md" {
                        "POCKETS_README.md"
                    } else {
                        "README.md"
                    };
                    let _ = std::fs::write(staging.join(target), text.as_bytes());
                    break;
                }
            }
        }
    } else {
        match effective_mode {
            GitHubImportMode::ComposeConfig => {
                std::fs::create_dir_all(&staging)
                    .map_err(|err| format!("Could not prepare staging folder: {err}"))?;
                let (compose_path, compose_yaml) = found_compose.ok_or_else(|| {
                    format!(
                        "Compose file disappeared while importing {}.",
                        inspection.slug
                    )
                })?;
                let target_filename = Path::new(&compose_path)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("compose.yaml");
                let (sanitized_yaml, sanitized_keys) =
                    crate::compose::sanitize_inline_secrets_yaml(&compose_yaml, &compose_path)?;
                sanitized_secret_keys = sanitized_keys;
                std::fs::write(staging.join(target_filename), sanitized_yaml.as_bytes())
                    .map_err(|err| format!("Could not write {target_filename}: {err}"))?;

                // Best-effort fetch README and .env.example/.env.sample to give the coding agent context.
                let client = http_client(INSPECT_TIMEOUT)?;
                let git_ref = inspection
                    .branch
                    .as_deref()
                    .map(|b| format!("refs/heads/{b}"))
                    .or_else(|| inspection.default_branch.clone())
                    .unwrap_or_else(|| "HEAD".to_owned());
                for readme_name in ["POCKETS_README.md", "README.md", "readme.md"] {
                    let url = format!(
                        "{raw_base}/{}/{}/{git_ref}/{readme_name}",
                        inspection.owner, inspection.repo
                    );
                    if let Ok(RawFileResult::Found(text)) =
                        fetch_bounded_raw_file(&client, &url, readme_name).await
                    {
                        if !text.trim().is_empty() {
                            let target = if readme_name == "POCKETS_README.md" {
                                "POCKETS_README.md"
                            } else {
                                "README.md"
                            };
                            let _ = std::fs::write(staging.join(target), text.as_bytes());
                            break;
                        }
                    }
                }
                let compose_parent = Path::new(&compose_path)
                    .parent()
                    .and_then(|p| p.to_str())
                    .filter(|p| !p.is_empty());
                let mut env_candidates: Vec<(String, &str)> = Vec::new();
                if let Some(dir) = compose_parent {
                    for (remote_name, local_name) in [
                        (".env.example", ".env.example"),
                        ("example.env", ".env.example"),
                        (".env.sample", ".env.example"),
                        (".env.defaults", ".env.defaults"),
                    ] {
                        env_candidates.push((format!("{dir}/{remote_name}"), local_name));
                    }
                }
                for (remote_name, local_name) in [
                    (".env.example", ".env.example"),
                    ("example.env", ".env.example"),
                    (".env.sample", ".env.example"),
                    (".env.defaults", ".env.defaults"),
                ] {
                    env_candidates.push((remote_name.to_owned(), local_name));
                }
                for (remote_rel, local_name) in env_candidates {
                    let env_url = format!(
                        "{raw_base}/{}/{}/{git_ref}/{remote_rel}",
                        inspection.owner, inspection.repo
                    );
                    if let Ok(RawFileResult::Found(text)) =
                        fetch_bounded_raw_file(&client, &env_url, &remote_rel).await
                    {
                        if !text.trim().is_empty() {
                            let _ = std::fs::write(staging.join(local_name), text.as_bytes());
                            break;
                        }
                    }
                }
            }
            GitHubImportMode::SourceSnapshot => {
                let git = find_git()?;
                run_git_clone(&git, clone_url, inspection.branch.as_deref(), &staging).await?;
                let dot_git = staging.join(".git");
                if std::fs::symlink_metadata(&dot_git).is_ok() {
                    std::fs::remove_dir_all(&dot_git).map_err(|err| {
                        format!("Could not remove .git metadata from imported snapshot: {err}")
                    })?;
                }
                sanitize_imported_snapshot_symlinks(&staging)?;
                if let Some(cf) = crate::pocketize::detect_compose_file(&staging) {
                    let cf_path = staging.join(cf);
                    if let Ok(raw) = std::fs::read_to_string(&cf_path) {
                        if let Ok((sanitized_yaml, sanitized_keys)) =
                            crate::compose::sanitize_inline_secrets_yaml(&raw, cf)
                        {
                            if !sanitized_keys.is_empty() {
                                std::fs::write(&cf_path, sanitized_yaml.as_bytes()).map_err(
                                    |err| format!("Could not write sanitized {cf}: {err}"),
                                )?;
                                sanitized_secret_keys = sanitized_keys;
                            }
                        }
                    }
                }
            }
            GitHubImportMode::ExistingPocket => unreachable!(),
        }
    }

    let _lifecycle = ctx.controller.lifecycle_guard().await?;
    let _building = ctx
        .build_jobs
        .try_claim()
        .ok_or("Wait for the current Build/Update to finish before importing a repository.")?;

    if std::fs::symlink_metadata(&dest).is_ok() {
        return Err(format!(
            "Destination '{}' already exists. Choose another folder or name.",
            crate::fs_browser::abbreviate_home_dir(&dest)
        ));
    }

    std::fs::rename(&staging, &dest).map_err(|err| {
        format!(
            "Could not move imported files into '{}': {err}",
            crate::fs_browser::abbreviate_home_dir(&dest)
        )
    })?;
    staging_guard.disarm();

    let store = ctx.store();
    let canonical_dest = std::fs::canonicalize(&dest).unwrap_or_else(|_| dest.clone());
    let name_for_pocketize = final_name.clone();
    let id_for_pocketize = final_id.clone();
    let pocketized = tokio::task::spawn_blocking(move || {
        crate::pocketize::pocketize(
            &store,
            &canonical_dest,
            &name_for_pocketize,
            &id_for_pocketize,
        )
    })
    .await
    .map_err(|_| "Pocketizing the imported repository was interrupted.".to_owned())?;

    match pocketized {
        Ok(mut result) => {
            if use_wrapper {
                result.ai_prompt = build_ai_wrapper_prompt(
                    &final_name,
                    &inspection.repo_url,
                    inspection.published_image.as_deref(),
                );
            } else if !sanitized_secret_keys.is_empty() {
                result.ai_prompt.push_str(&format!(
                    " Note: inline secret placeholders in {} were replaced with variable references during import; declare the corresponding variables as secrets under runtimeVariables in pocket.yaml (sharing one variable where services expect the same credential).",
                    sanitized_secret_keys.join(", ")
                ));
            }
            if watch_upstream {
                let repo_ref = GitHubRepo {
                    owner: inspection.owner.clone(),
                    repo: inspection.repo.clone(),
                    branch: inspection.branch.clone(),
                };
                if let Err(err) = crate::upstream::seed_watch_from_api_base(
                    ctx,
                    &result.project.id,
                    &repo_ref,
                    api_base,
                )
                .await
                {
                    eprintln!(
                        "pockets: could not initialize upstream watch for {}: {err}",
                        result.project.id
                    );
                }
            }
            Ok(result)
        }
        Err(err) => {
            let cleanup = cleanup_failed_import(&dest);
            let wrapper_hint = if effective_mode == GitHubImportMode::SourceSnapshot
                && (err.contains("holds more than")
                    || err.contains(&format!("exceeds {} MiB", crate::source::MAX_TOTAL_MIB))
                    || err.contains(&format!(
                        "is larger than {} MiB",
                        crate::source::MAX_FILE_MIB
                    ))
                    || err.contains("directory limits"))
            {
                " Try Create wrapper instead to run its published container image without downloading the full repository."
            } else {
                ""
            };
            Err(format!(
                "Imported {} but could not pocketize it: {err} {cleanup}{wrapper_hint}",
                inspection.slug
            ))
        }
    }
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
                    let reason = match status {
                        200 => "OK",
                        404 => "Not Found",
                        _ => "Error",
                    };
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

    const VALID_MANIFEST: &str = "\
apiVersion: pockets.dev/v1alpha1
kind: Pocket
metadata:
  id: coinkiwi
  name: CoinKiwi
  version: 0.2.0
  description: Track crypto portfolios and NZD prices locally.
runtime:
  image: localhost/pockets-coinkiwi:0.2.0
  architectures: [arm64, amd64]
web:
  port: 8080
  healthcheck: /health
storage:
  name: coinkiwi-data
  path: /data
";

    #[test]
    fn parses_shorthand_and_https_github_urls() {
        assert_eq!(
            parse_github_repo("runpockets/coinkiwi").unwrap(),
            GitHubRepo {
                owner: "runpockets".into(),
                repo: "coinkiwi".into(),
                branch: None,
            }
        );
        assert_eq!(
            parse_github_repo("github.com/runpockets/coinkiwi").unwrap(),
            GitHubRepo {
                owner: "runpockets".into(),
                repo: "coinkiwi".into(),
                branch: None,
            }
        );
        assert_eq!(
            parse_github_repo("https://github.com/runpockets/coinkiwi/").unwrap(),
            GitHubRepo {
                owner: "runpockets".into(),
                repo: "coinkiwi".into(),
                branch: None,
            }
        );
        assert_eq!(
            parse_github_repo("https://github.com/runpockets/coinkiwi.git").unwrap(),
            GitHubRepo {
                owner: "runpockets".into(),
                repo: "coinkiwi".into(),
                branch: None,
            }
        );
        assert_eq!(
            parse_github_repo("runpockets/coinkiwi@pockets").unwrap(),
            GitHubRepo {
                owner: "runpockets".into(),
                repo: "coinkiwi".into(),
                branch: Some("pockets".into()),
            }
        );
        assert_eq!(
            parse_github_repo("runpockets/coinkiwi@feat/pockets-v2").unwrap(),
            GitHubRepo {
                owner: "runpockets".into(),
                repo: "coinkiwi".into(),
                branch: Some("feat/pockets-v2".into()),
            }
        );
        assert_eq!(
            parse_github_repo("https://github.com/runpockets/coinkiwi/tree/pockets/").unwrap(),
            GitHubRepo {
                owner: "runpockets".into(),
                repo: "coinkiwi".into(),
                branch: Some("pockets".into()),
            }
        );
        assert_eq!(
            parse_github_repo("https://www.github.com/runpockets/coinkiwi/tree/feat/pockets")
                .unwrap(),
            GitHubRepo {
                owner: "runpockets".into(),
                repo: "coinkiwi".into(),
                branch: Some("feat/pockets".into()),
            }
        );
    }

    #[test]
    fn rejects_non_github_schemes_flags_and_traversal() {
        for bad in [
            "",
            "-u=evil/repo",
            "file:///etc/passwd",
            "ssh://github.com/runpockets/pockets",
            "git@github.com:runpockets/pockets.git",
            "http://github.com/runpockets/pockets",
            "https://evil.example/runpockets/pockets",
            "runpockets/../other",
            "runpockets/repo/extra",
            "runpockets/",
            "runpockets/repo@",
            "runpockets/repo@HEAD",
            "runpockets/repo@-flag",
            "runpockets/repo@../escape",
            "runpockets/repo@refs/heads/pockets",
            "https://github.com/runpockets/repo/tree/",
            "https://github.com/runpockets/repo/blob/main/pocket.yaml",
            "https://github.com/runpockets/repo/tree/pockets@other",
        ] {
            assert!(
                parse_github_repo(bad).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn repo_folder_name_and_html_url_reflect_optional_branch() {
        let default_repo = parse_github_repo("RunPockets/CoinKiwi").unwrap();
        assert_eq!(default_repo.repo_folder_name(), "runpockets__coinkiwi");
        assert_eq!(
            default_repo.html_url(),
            "https://github.com/RunPockets/CoinKiwi"
        );
        assert_eq!(default_repo.source_spec(), "RunPockets/CoinKiwi");

        let branch_repo = parse_github_repo("RunPockets/CoinKiwi@pockets").unwrap();
        assert_eq!(
            branch_repo.repo_folder_name(),
            "runpockets__coinkiwi__pockets"
        );
        assert_eq!(
            branch_repo.html_url(),
            "https://github.com/RunPockets/CoinKiwi/tree/pockets"
        );
        assert_eq!(branch_repo.source_spec(), "RunPockets/CoinKiwi@pockets");

        let slash_a = parse_github_repo("runpockets/fork@feat/pockets").unwrap();
        let slash_b = parse_github_repo("runpockets/fork@feat-pockets").unwrap();
        assert_ne!(slash_a.repo_folder_name(), slash_b.repo_folder_name());
        assert!(!slash_a.repo_folder_name().contains('/'));

        assert!(branch_repo.clone().with_branch(Some("pockets")).is_ok());
        assert!(branch_repo.with_branch(Some("other")).is_err());
    }

    #[tokio::test]
    async fn validates_remote_pocket_manifest_and_containerfile() {
        let base = spawn_mock_http(vec![
            ("/runpockets/coinkiwi/HEAD/pocket.yaml", 200, VALID_MANIFEST),
            (
                "/runpockets/coinkiwi/HEAD/Containerfile",
                200,
                "FROM node:22-alpine\n",
            ),
        ])
        .await;

        let client = http_client(Duration::from_secs(5)).unwrap();
        let repo = parse_github_repo("runpockets/coinkiwi").unwrap();
        let manifest = fetch_validated_manifest_from_bases(&client, &base, &base, &repo)
            .await
            .expect("valid repo must pass");
        assert_eq!(manifest.metadata.id, "coinkiwi");
        assert_eq!(manifest.metadata.name, "CoinKiwi");
        assert_eq!(
            manifest.metadata.description,
            "Track crypto portfolios and NZD prices locally."
        );
    }

    #[tokio::test]
    async fn rejects_repo_missing_containerfile_or_manifest() {
        let base = spawn_mock_http(vec![
            (
                "/runpockets/no-container/HEAD/pocket.yaml",
                200,
                VALID_MANIFEST,
            ),
            (
                "/repos/runpockets/not-a-pocket",
                200,
                r#"{"default_branch":"main"}"#,
            ),
        ])
        .await;

        let client = http_client(Duration::from_secs(5)).unwrap();

        let no_cf = parse_github_repo("runpockets/no-container").unwrap();
        let err = fetch_validated_manifest_from_bases(&client, &base, &base, &no_cf)
            .await
            .expect_err("missing Containerfile must fail");
        assert!(err.contains("Containerfile"), "unexpected error: {err}");

        let placeholder_base = spawn_mock_http(vec![
            (
                "/runpockets/placeholder-cf/HEAD/pocket.yaml",
                200,
                VALID_MANIFEST,
            ),
            (
                "/runpockets/placeholder-cf/HEAD/Containerfile",
                200,
                "# POCKETS-PLACEHOLDER-CONTAINERFILE\nFROM node:24-alpine\nUSER node\n",
            ),
        ])
        .await;
        let placeholder_repo = parse_github_repo("runpockets/placeholder-cf").unwrap();
        let err = fetch_validated_manifest_from_bases(
            &client,
            &placeholder_base,
            &placeholder_base,
            &placeholder_repo,
        )
        .await
        .expect_err("placeholder Containerfile must fail");
        assert!(err.contains("placeholder"), "unexpected error: {err}");

        let not_pocket = parse_github_repo("runpockets/not-a-pocket").unwrap();
        let err = fetch_validated_manifest_from_bases(&client, &base, &base, &not_pocket)
            .await
            .expect_err("missing pocket.yaml must fail");
        assert!(
            err.contains("missing pocket.yaml"),
            "unexpected error: {err}"
        );

        let missing = parse_github_repo("runpockets/does-not-exist").unwrap();
        let err = fetch_validated_manifest_from_bases(&client, &base, &base, &missing)
            .await
            .expect_err("404 repo must fail");
        assert!(
            err.contains("not found on GitHub"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn detects_existing_locally_developed_pocket_by_id_or_name() {
        let temp = tempfile::tempdir().unwrap();
        let data_dir = temp.path().join("app-data");
        let work_parent = temp.path().join("my-dev-projects");
        std::fs::create_dir_all(&work_parent).unwrap();
        let ctx = AppContext::new(data_dir);
        let store = ctx.store();

        let local = crate::scaffold::create(&store, &work_parent, "CoinKiwi", "coin-kiwi")
            .expect("scaffold local coinkiwi");
        let repo = parse_github_repo("runpockets/coinkiwi").unwrap();

        assert_eq!(
            find_existing_project_for_repo(&ctx, &repo, None, Some("CoinKiwi")).as_deref(),
            Some(local.id.as_str())
        );

        let other_repo = parse_github_repo("runpockets/unrelated-app").unwrap();
        assert_eq!(
            find_existing_project_for_repo(&ctx, &other_repo, None, Some("Unrelated")),
            None
        );
    }

    fn init_local_pocket_repo(dir: &Path) -> String {
        let git = find_git().expect("git binary must be available for clone test");
        let work = dir.join("seed-repo");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("pocket.yaml"), VALID_MANIFEST).unwrap();
        std::fs::write(work.join("Containerfile"), "FROM scratch\n").unwrap();

        let run = |args: &[&str], cwd: &Path| {
            let status = std::process::Command::new(&git)
                .args(args)
                .current_dir(cwd)
                .env("GIT_AUTHOR_NAME", "Pockets Test")
                .env("GIT_AUTHOR_EMAIL", "test@pockets.local")
                .env("GIT_COMMITTER_NAME", "Pockets Test")
                .env("GIT_COMMITTER_EMAIL", "test@pockets.local")
                .status()
                .expect("run git");
            assert!(status.success(), "git {:?} failed", args);
        };

        run(&["init", "-b", "main"], &work);
        run(&["add", "pocket.yaml", "Containerfile"], &work);
        run(&["commit", "-m", "initial"], &work);
        format!("file://{}", work.display())
    }

    #[tokio::test]
    async fn hub_clone_uses_annotated_release_and_can_follow_branch_later() {
        let temp = tempfile::tempdir().unwrap();
        let seed_url = init_local_pocket_repo(temp.path());
        let seed = temp.path().join("seed-repo");
        let ctx = AppContext::new(temp.path().join("data"));
        let repo = parse_github_repo("runpockets/coinkiwi").unwrap();
        let git = find_git().unwrap();
        let run = |dir: &Path, args: &[&str]| crate::git::run_text(&git, dir, args).unwrap();
        run(&seed, &["config", "user.name", "Pockets Test"]);
        run(&seed, &["config", "user.email", "test@example.org"]);
        run(&seed, &["tag", "-a", "v0.2.0", "-m", "stable"]);
        let sha = run(&seed, &["rev-parse", "HEAD"]);
        std::fs::write(seed.join("Containerfile"), "FROM scratch\n# unreleased\n").unwrap();
        run(&seed, &["commit", "-am", "Work in progress"]);
        let release: crate::releases::Release =
            serde_json::from_str(r#"{"tag_name":"v0.2.0","draft":false,"prerelease":false}"#)
                .unwrap();
        let project = clone_pocket(&ctx, &repo, &seed_url, None, Some((release, "main".into())))
            .await
            .unwrap();
        let folder = development::folder(&ctx.store(), &project.id).unwrap();
        assert_eq!(run(&folder, &["rev-parse", "HEAD"]), sha);
        assert_eq!(
            run(&folder, &["config", "--local", "pockets.updateChannel"]),
            "stable"
        );
        assert_eq!(run(&folder, &["branch", "--show-current"]), "main");
        run(&folder, &["fetch", "--no-tags", "origin"]);
        assert_eq!(
            run(&folder, &["rev-parse", "origin/main"]),
            run(&seed, &["rev-parse", "HEAD"])
        );
        run(
            &folder,
            &[
                "remote",
                "set-url",
                "origin",
                "https://github.com/runpockets/coinkiwi.git",
            ],
        );
        let plan = crate::releases::prepare_release(&ctx, &project.id)
            .await
            .unwrap();
        assert_eq!(plan.tag, "v0.2.0");
        assert_eq!(plan.commit, sha);
        assert_eq!(plan.repo, "runpockets/coinkiwi");
        std::fs::write(folder.join("untracked"), "draft").unwrap();
        assert!(crate::releases::prepare_release(&ctx, &project.id)
            .await
            .unwrap_err()
            .contains("Commit and push"));
    }

    async fn managed_stable_fixture() -> (tempfile::TempDir, AppContext, Project, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let seed_url = init_local_pocket_repo(temp.path());
        let seed = temp.path().join("seed-repo");
        let ctx = AppContext::new(temp.path().join("data"));
        let repo = parse_github_repo("runpockets/coinkiwi").unwrap();
        let git = find_git().unwrap();
        let run = |dir: &Path, args: &[&str]| crate::git::run_text(&git, dir, args).unwrap();
        run(&seed, &["config", "user.name", "Pockets Test"]);
        run(&seed, &["config", "user.email", "test@example.org"]);
        run(&seed, &["tag", "-a", "v0.2.0", "-m", "stable"]);

        let release: crate::releases::Release =
            serde_json::from_str(r#"{"tag_name":"v0.2.0","draft":false,"prerelease":false}"#)
                .unwrap();
        let project = clone_pocket(
            &ctx,
            &repo,
            &seed_url,
            None,
            Some((release.clone(), "main".into())),
        )
        .await
        .expect("initial stable install");
        let managed_dir = ctx.data_dir().join("repos").join(repo.repo_folder_name());
        assert!(managed_dir.is_dir());

        (temp, ctx, project, managed_dir)
    }

    #[tokio::test]
    async fn deleting_pocket_preserves_ignored_file() {
        let (temp, ctx, project, managed_dir) = managed_stable_fixture().await;
        std::fs::write(managed_dir.join(".git/info/exclude"), ".env\n").unwrap();
        std::fs::write(managed_dir.join(".env"), "test-only").unwrap();
        crate::project_lifecycle::delete_project(&ctx, project.id.clone())
            .await
            .expect("delete project");
        assert!(reinstall_stable(&temp, &ctx).await.is_err());
        assert!(managed_dir.join(".env").exists());
    }

    #[tokio::test]
    async fn deleting_pocket_preserves_unpushed_tagged_commit() {
        let (temp, ctx, project, managed_dir) = managed_stable_fixture().await;
        let git = find_git().unwrap();
        let run = |args: &[&str]| crate::git::run_text(&git, &managed_dir, args).unwrap();
        run(&["config", "user.name", "Test"]);
        run(&["config", "user.email", "test@example.org"]);
        std::fs::write(
            managed_dir.join("Containerfile"),
            "FROM scratch\n# local edit\n",
        )
        .unwrap();
        run(&["commit", "-am", "Local changes"]);
        run(&["tag", "local-only"]);
        crate::project_lifecycle::delete_project(&ctx, project.id.clone())
            .await
            .expect("delete project");
        assert!(reinstall_stable(&temp, &ctx).await.is_err());
        assert!(managed_dir.join(".git").exists());
    }

    #[tokio::test]
    async fn deleting_pocket_preserves_replacement_checkout() {
        let (tmp, ctx, project, managed_dir) = managed_stable_fixture().await;
        let git = find_git().unwrap();
        let seed_url = format!("file://{}", tmp.path().join("seed-repo").display());
        std::fs::rename(&managed_dir, tmp.path().join("moved")).unwrap();
        run_git_clone(&git, &seed_url, None, &managed_dir)
            .await
            .unwrap();
        // Even a replacement with matching Git metadata is a different directory.
        crate::git::run_text(
            &git,
            &managed_dir,
            &[
                "config",
                "--local",
                "pockets.managedFolder",
                "runpockets__coinkiwi",
            ],
        )
        .unwrap();
        assert!(
            !development::status(&ctx.store(), &project.id)
                .unwrap()
                .available
        );
        crate::project_lifecycle::delete_project(&ctx, project.id.clone())
            .await
            .expect("delete project");
        assert!(managed_dir.exists());
    }

    #[tokio::test]
    async fn deleting_pocket_cleans_up_after_stable_update() {
        let (tmp, ctx, project, managed_dir) = managed_stable_fixture().await;
        let git = find_git().unwrap();
        let seed = tmp.path().join("seed-repo");
        let run = |dir: &Path, args: &[&str]| crate::git::run_text(&git, dir, args).unwrap();
        std::fs::write(
            seed.join("pocket.yaml"),
            VALID_MANIFEST.replace("0.2.0", "0.3.0"),
        )
        .unwrap();
        run(&seed, &["commit", "-am", "New stable release"]);
        run(&seed, &["tag", "-a", "v0.3.0", "-m", "stable"]);
        // Match upstream::stable_target's refspec.
        run(
            &managed_dir,
            &[
                "fetch",
                "--no-tags",
                "origin",
                "refs/tags/v0.3.0:refs/pockets/releases/v0.3.0",
            ],
        );
        run(
            &managed_dir,
            &["merge", "--ff-only", "refs/pockets/releases/v0.3.0"],
        );
        assert!(run(&managed_dir, &["status", "--porcelain"]).is_empty());
        crate::project_lifecycle::delete_project(&ctx, project.id.clone())
            .await
            .expect("delete project");
        assert!(!managed_dir.exists());
    }

    async fn reinstall_stable(
        temp: &tempfile::TempDir,
        ctx: &AppContext,
    ) -> Result<Project, String> {
        let seed_url = format!("file://{}", temp.path().join("seed-repo").display());
        let repo = parse_github_repo("runpockets/coinkiwi").unwrap();
        let release =
            serde_json::from_str(r#"{"tag_name":"v0.2.0","draft":false,"prerelease":false}"#)
                .unwrap();
        clone_pocket(ctx, &repo, &seed_url, None, Some((release, "main".into()))).await
    }

    #[tokio::test]
    async fn deleting_hub_pocket_removes_clean_managed_clone_and_allows_reinstall() {
        let (temp, ctx, project, managed_dir) = managed_stable_fixture().await;
        crate::project_lifecycle::delete_project(&ctx, project.id.clone())
            .await
            .unwrap();
        assert!(!managed_dir.exists());
        let reinstalled = reinstall_stable(&temp, &ctx).await.unwrap();
        assert!(managed_dir.is_dir());
        assert_eq!(
            reinstalled.manifest.metadata.id,
            project.manifest.metadata.id
        );
    }

    #[tokio::test]
    async fn reinstall_verifies_legacy_stable_checkout_against_fresh_release() {
        let (temp, ctx, project, dir) = managed_stable_fixture().await;
        let git = find_git().unwrap();
        crate::git::run_text(&git, &dir, &["config", "--unset", "pockets.managedFolder"]).unwrap();
        crate::git::run_text(
            &git,
            &dir,
            &["update-ref", "-d", "refs/pockets/releases/v0.2.0"],
        )
        .unwrap();
        crate::project_lifecycle::delete_project(&ctx, project.id)
            .await
            .unwrap();
        assert!(dir.is_dir());
        assert!(!is_clean_unmodified_managed_checkout(&git, &dir, None));
        reinstall_stable(&temp, &ctx).await.unwrap();
    }

    #[tokio::test]
    async fn deletion_and_reinstall_preserve_stashes() {
        let (temp, ctx, project, dir) = managed_stable_fixture().await;
        let git = find_git().unwrap();
        std::fs::write(dir.join("Containerfile"), "FROM scratch\n# local edit\n").unwrap();
        crate::git::run_text(
            &git,
            &dir,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.org",
                "stash",
            ],
        )
        .unwrap();
        crate::project_lifecycle::delete_project(&ctx, project.id)
            .await
            .unwrap();
        assert!(reinstall_stable(&temp, &ctx).await.is_err());
        assert!(crate::git::run_text(&git, &dir, &["rev-parse", "--verify", "refs/stash"]).is_ok());
    }

    #[tokio::test]
    async fn stable_install_replaces_clean_orphaned_managed_clone_but_protects_dirty_or_linked() {
        let temp = tempfile::tempdir().unwrap();
        let seed_url = init_local_pocket_repo(temp.path());
        let seed = temp.path().join("seed-repo");
        let ctx = AppContext::new(temp.path().join("data"));
        let repo = parse_github_repo("runpockets/coinkiwi").unwrap();
        let git = find_git().unwrap();
        let run = |dir: &Path, args: &[&str]| crate::git::run_text(&git, dir, args).unwrap();
        run(&seed, &["config", "user.name", "Pockets Test"]);
        run(&seed, &["config", "user.email", "test@example.org"]);
        run(&seed, &["tag", "-a", "v0.2.0", "-m", "stable"]);
        let release_sha = run(&seed, &["rev-parse", "HEAD"]);
        // Advance branch past the stable release tag.
        std::fs::write(seed.join("Containerfile"), "FROM scratch\n# branch-tip\n").unwrap();
        run(&seed, &["commit", "-am", "Branch tip commit"]);

        let release: crate::releases::Release =
            serde_json::from_str(r#"{"tag_name":"v0.2.0","draft":false,"prerelease":false}"#)
                .unwrap();

        // Simulate an orphaned clean clone left in `<data_dir>/repos` from an older Pockets
        // version (e.g. a branch checkout whose project record was deleted).
        let repos_dir = ctx.data_dir().join("repos");
        std::fs::create_dir_all(&repos_dir).unwrap();
        let orphan = repos_dir.join(repo.repo_folder_name());
        run_git_clone(&git, &seed_url, None, &orphan)
            .await
            .expect("seed orphan clone");
        assert_ne!(run(&orphan, &["rev-parse", "HEAD"]), release_sha);

        // Installing the Stable release replaces the clean orphan atomically and pins to the tag.
        let project = clone_pocket(
            &ctx,
            &repo,
            &seed_url,
            None,
            Some((release.clone(), "main".into())),
        )
        .await
        .expect("stable install should replace clean orphan");
        assert_eq!(run(&orphan, &["rev-parse", "HEAD"]), release_sha);
        assert_eq!(
            run(&orphan, &["config", "--local", "pockets.updateChannel"]),
            "stable"
        );
        // Zero leftover temporary staging/backup directories under repos/.
        let leftovers: Vec<_> = std::fs::read_dir(&repos_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with('.'))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp dirs: {leftovers:?}");

        // While the Pocket is actively linked, a second Stable install must refuse and keep it.
        let linked_err = clone_pocket(
            &ctx,
            &repo,
            &seed_url,
            None,
            Some((release.clone(), "main".into())),
        )
        .await
        .expect_err("linked pocket must not be overwritten");
        assert!(linked_err.contains("already linked"), "got: {linked_err}");

        // Adding a local untracked file prevents both delete cleanup and orphan replacement.
        std::fs::write(orphan.join("local-notes.txt"), "keep me").unwrap();
        crate::project_lifecycle::delete_project(&ctx, project.id.clone())
            .await
            .expect("delete project with dirty managed checkout");
        assert!(
            orphan.join("local-notes.txt").is_file(),
            "dirty managed checkout must be preserved on delete"
        );
        let dirty_err = clone_pocket(
            &ctx,
            &repo,
            &seed_url,
            None,
            Some((release.clone(), "main".into())),
        )
        .await
        .expect_err("dirty orphan must not be overwritten");
        assert!(
            dirty_err.contains("local changes"),
            "expected local changes guidance, got: {dirty_err}"
        );
        assert!(orphan.join("local-notes.txt").is_file());

        // An unpushed local commit must also be preserved rather than deleted or replaced.
        std::fs::remove_file(orphan.join("local-notes.txt")).unwrap();
        run(&orphan, &["config", "user.name", "Pockets Test"]);
        run(&orphan, &["config", "user.email", "test@example.org"]);
        std::fs::write(orphan.join("Containerfile"), "FROM scratch\n# local edit\n").unwrap();
        run(&orphan, &["commit", "-am", "Local unpushed commit"]);
        let local_commit_err = clone_pocket(
            &ctx,
            &repo,
            &seed_url,
            None,
            Some((release.clone(), "main".into())),
        )
        .await
        .expect_err("unpushed local commit must not be overwritten");
        assert!(
            local_commit_err.contains("local changes"),
            "expected local changes guidance for unpushed commit, got: {local_commit_err}"
        );

        // A custom destination outside `<data_dir>/repos` is never deleted on delete or install.
        let custom_parent = temp.path().join("custom");
        let custom_project = clone_pocket(
            &ctx,
            &repo,
            &seed_url,
            Some(custom_parent.clone()),
            Some((release.clone(), "main".into())),
        )
        .await
        .expect("install into custom destination");
        let custom_dir = custom_parent.join(repo.repo_folder_name());
        assert!(custom_dir.is_dir());
        crate::project_lifecycle::delete_project(&ctx, custom_project.id)
            .await
            .expect("delete custom-dest project");
        assert!(
            custom_dir.is_dir(),
            "external user folder must never be deleted on project deletion"
        );
        let custom_exists_err = clone_pocket(
            &ctx,
            &repo,
            &seed_url,
            Some(custom_parent),
            Some((release, "main".into())),
        )
        .await
        .expect_err("existing custom destination must not be replaced");
        assert!(
            custom_exists_err.contains("already exists"),
            "got: {custom_exists_err}"
        );
    }

    #[tokio::test]
    async fn repo_import_wont_reclaim_a_moved_checkout() {
        let temp = tempfile::tempdir().unwrap();
        let seed_url = init_local_pocket_repo(temp.path());
        let ctx = AppContext::new(temp.path().join("data"));
        let repo = parse_github_repo("runpockets/coinkiwi").unwrap();
        let project = add_github_pocket_from_url(&ctx, &repo, &seed_url, None)
            .await
            .unwrap();
        let dir = ctx.data_dir().join("repos").join(repo.repo_folder_name());
        std::fs::rename(&dir, temp.path().join("moved")).unwrap();
        let error = add_github_pocket_from_url(&ctx, &repo, &seed_url, None)
            .await
            .unwrap_err();
        assert!(error.contains("already linked"));
        assert!(!dir.exists());
        assert_eq!(ctx.store().list().unwrap(), vec![project]);
    }

    #[test]
    fn cleanup_message_reports_whether_the_import_remains() {
        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().join("incomplete");
        std::fs::create_dir(&dest).unwrap();
        assert!(cleanup_failed_import(&dest).contains("was removed"));
        std::fs::write(&dest, "unexpected file").unwrap();
        assert!(cleanup_failed_import(&dest).contains("Could not remove"));
        assert!(dest.is_file());
    }

    #[tokio::test]
    async fn concurrent_clones_of_same_repo_are_race_safe_and_preserve_checkout() {
        let temp = tempfile::tempdir().unwrap();
        let seed_url = init_local_pocket_repo(temp.path());
        let data_dir = temp.path().join("app-data");
        let repos_dir = temp.path().join("repos");
        let ctx = AppContext::new(data_dir);
        let repo = parse_github_repo("runpockets/coinkiwi").unwrap();

        // Fire three concurrent clones for the exact same repo & destination.
        let (r1, r2, r3) = tokio::join!(
            add_github_pocket_from_url(&ctx, &repo, &seed_url, Some(repos_dir.clone())),
            add_github_pocket_from_url(&ctx, &repo, &seed_url, Some(repos_dir.clone())),
            add_github_pocket_from_url(&ctx, &repo, &seed_url, Some(repos_dir.clone())),
        );
        let p1 = r1.expect("first concurrent clone should succeed");
        let p2 = r2.expect("second concurrent clone should succeed");
        let p3 = r3.expect("third concurrent clone should succeed");

        // All three resolve to the same registered Pocket without duplicating or deleting it.
        assert_eq!(p1.id, p2.id);
        assert_eq!(p2.id, p3.id);

        let dest = repos_dir.join(repo.repo_folder_name());
        assert!(dest.join("pocket.yaml").is_file());
        assert!(dest.join("Containerfile").is_file());

        // No leftover per-request staging directories remain.
        let staging_leftovers: Vec<_> = std::fs::read_dir(&repos_dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().contains("-clone-"))
            .collect();
        assert!(
            staging_leftovers.is_empty(),
            "staging directories must be cleaned up: {staging_leftovers:?}"
        );

        // A failing clone for an invalid repo URL targeting an existing non-pocket path
        // or a new path must never leave staging dirs or delete unrelated files.
        let bad_repo = parse_github_repo("runpockets/failing-clone").unwrap();
        let bad_url = format!("file://{}/does-not-exist", temp.path().display());
        assert!(
            add_github_pocket_from_url(&ctx, &bad_repo, &bad_url, Some(repos_dir.clone()))
                .await
                .is_err()
        );
        assert!(dest.join("pocket.yaml").is_file());
        let staging_after_fail: Vec<_> = std::fs::read_dir(&repos_dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().contains("-clone-"))
            .collect();
        assert!(staging_after_fail.is_empty());
    }

    #[tokio::test]
    async fn accepts_v1alpha2_compose_pocket_without_root_containerfile() {
        const V2_MANIFEST: &str = "\
apiVersion: pockets.dev/v1alpha2
kind: Pocket
metadata:
  id: audiobookshelf
  name: Audiobookshelf
  version: \"2.20.0\"
  description: Self-hosted audiobook server.
compatibility:
  architectures: [arm64, amd64]
  runtimePreference: docker
compose:
  file: compose.yaml
  entrypoint:
    service: audiobookshelf
    port: 13378
    healthcheck: /healthcheck
";
        const V2_COMPOSE: &str = "\
services:
  audiobookshelf:
    image: ghcr.io/advplyr/audiobookshelf:2.20.0
    ports:
      - \"13378:13378\"
";
        let base = spawn_mock_http(vec![
            ("/runpockets/abs/HEAD/pocket.yaml", 200, V2_MANIFEST),
            ("/runpockets/abs/HEAD/compose.yaml", 200, V2_COMPOSE),
        ])
        .await;

        let temp = tempfile::tempdir().unwrap();
        let ctx = AppContext::new(temp.path().join("app-data"));
        let (inspection, _) = inspect_github_repo_from_bases(&ctx, &base, &base, "runpockets/abs")
            .await
            .expect("v1alpha2 compose pocket must validate without Containerfile");
        assert_eq!(inspection.mode, GitHubImportMode::ExistingPocket);
        let manifest = inspection.manifest.expect("manifest must be populated");
        assert!(manifest.is_v2());
        assert!(manifest.is_compose());
    }

    #[tokio::test]
    async fn inspects_and_imports_image_only_compose_repo_without_cloning_source() {
        const UPSTREAM_COMPOSE: &str = "\
services:
  audiobookshelf:
    image: ghcr.io/advplyr/audiobookshelf:latest
    ports:
      - \"13378:80\"
    volumes:
      - ./config:/config
      - ./audiobooks:/audiobooks
";
        let base = spawn_mock_http(vec![
            (
                "/repos/advplyr/audiobookshelf",
                200,
                r#"{"default_branch":"master"}"#,
            ),
            (
                "/advplyr/audiobookshelf/master/docker/docker-compose.yml",
                200,
                UPSTREAM_COMPOSE,
            ),
            (
                "/advplyr/audiobookshelf/master/README.md",
                200,
                "# Audiobookshelf\n",
            ),
        ])
        .await;

        let temp = tempfile::tempdir().unwrap();
        let ctx = AppContext::new(temp.path().join("app-data"));
        let dest_parent = temp.path().join("workspace");

        let (inspection, _) =
            inspect_github_repo_from_bases(&ctx, &base, &base, "advplyr/audiobookshelf")
                .await
                .expect("compose repo must inspect cleanly");
        assert_eq!(inspection.mode, GitHubImportMode::ComposeConfig);
        assert_eq!(
            inspection.compose_file.as_deref(),
            Some("docker/docker-compose.yml")
        );
        assert_eq!(inspection.services, vec!["audiobookshelf"]);
        assert!(inspection
            .adaptation_notes
            .iter()
            .any(|n| n.contains("./config") && n.contains("externalFolderBindings")));
        assert!(inspection
            .adaptation_notes
            .iter()
            .any(|n| n.contains("Unpinned image tags")));

        let result = import_github_repo_from_bases(
            &ctx,
            &base,
            &base,
            "advplyr/audiobookshelf",
            "file:///unused-for-compose-config",
            dest_parent.clone(),
            None,
            None,
            None,
            GitHubImportStrategy::Auto,
            false,
        )
        .await
        .expect("compose-config import must succeed without running git");

        let imported_dir = dest_parent.join("audiobookshelf");
        assert!(imported_dir.join("docker-compose.yml").is_file());
        assert!(imported_dir.join("README.md").is_file());
        assert!(imported_dir.join("pocket.yaml").is_file());
        assert!(imported_dir.join("POCKETS.md").is_file());
        assert!(!imported_dir.join(".git").exists());
        assert_eq!(result.project.manifest.api_version, "pockets.dev/v1alpha2");
        assert!(result.ai_prompt.contains("v1alpha2"));
    }

    #[tokio::test]
    async fn inspects_and_imports_source_snapshot_repo_and_strips_git_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let git = find_git().expect("git binary must be available");
        let seed = temp.path().join("upstream-src");
        std::fs::create_dir_all(&seed).unwrap();
        std::fs::write(
            seed.join("docker-compose.yml"),
            "services:\n  web:\n    build: .\n    ports:\n      - \"8080:8080\"\n",
        )
        .unwrap();
        std::fs::write(seed.join("Dockerfile"), "FROM node:22-alpine\n").unwrap();
        std::fs::write(seed.join("server.js"), "console.log('hi');\n").unwrap();

        for args in [
            vec!["init", "-b", "main"],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "user.name", "Test User"],
            vec!["add", "."],
            vec!["commit", "-m", "initial"],
        ] {
            let status = std::process::Command::new(&git)
                .current_dir(&seed)
                .args(&args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        }

        let base = spawn_mock_http(vec![
            (
                "/repos/example/custom-app",
                200,
                r#"{"default_branch":"main"}"#,
            ),
            (
                "/example/custom-app/main/docker-compose.yml",
                200,
                "services:\n  web:\n    build: .\n    ports:\n      - \"8080:8080\"\n",
            ),
            (
                "/example/custom-app/main/Dockerfile",
                200,
                "FROM node:22-alpine\n",
            ),
        ])
        .await;

        let ctx = AppContext::new(temp.path().join("app-data"));
        let dest_parent = temp.path().join("workspace");
        let (inspection, _) =
            inspect_github_repo_from_bases(&ctx, &base, &base, "example/custom-app")
                .await
                .expect("build compose repo must inspect");
        assert_eq!(inspection.mode, GitHubImportMode::SourceSnapshot);
        assert!(inspection
            .adaptation_notes
            .iter()
            .any(|n| n.contains("build:")));

        let clone_url = format!("file://{}", seed.display());
        let result = import_github_repo_from_bases(
            &ctx,
            &base,
            &base,
            "example/custom-app",
            &clone_url,
            dest_parent.clone(),
            None,
            None,
            None,
            GitHubImportStrategy::Auto,
            false,
        )
        .await
        .expect("source-snapshot import must succeed");

        let imported_dir = dest_parent.join("custom-app");
        assert!(imported_dir.join("server.js").is_file());
        assert!(imported_dir.join("docker-compose.yml").is_file());
        assert!(imported_dir.join("pocket.yaml").is_file());
        assert!(
            !imported_dir.join(".git").exists(),
            ".git must be stripped from imported source snapshots"
        );
        assert_eq!(result.project.manifest.api_version, "pockets.dev/v1alpha2");
    }

    #[cfg(unix)]
    #[test]
    fn sanitize_imported_snapshot_symlinks_materializes_in_tree_and_removes_unsafe() {
        let temp = tempfile::tempdir().unwrap();
        let outside = temp.path().join("outside.txt");
        std::fs::write(&outside, "secret").unwrap();

        let root = temp.path().join("staged");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("AGENTS.md"), "# Agent instructions\n").unwrap();
        std::os::unix::fs::symlink("AGENTS.md", root.join("CLAUDE.md")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("escape.txt")).unwrap();
        std::os::unix::fs::symlink("missing.txt", root.join("dangling.txt")).unwrap();

        sanitize_imported_snapshot_symlinks(&root).unwrap();

        let claude_meta = std::fs::symlink_metadata(root.join("CLAUDE.md")).unwrap();
        assert!(!claude_meta.file_type().is_symlink());
        assert_eq!(
            std::fs::read_to_string(root.join("CLAUDE.md")).unwrap(),
            "# Agent instructions\n"
        );
        assert!(std::fs::symlink_metadata(root.join("escape.txt")).is_err());
        assert!(std::fs::symlink_metadata(root.join("dangling.txt")).is_err());
    }

    #[tokio::test]
    async fn pasted_secrets_are_rejected_before_writes_and_never_echoed() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = AppContext::new(temp.path().join("app-data"));
        let dest = temp.path().join("workspace");
        for env in [
            "{DB_PASSWORD: dummy-audit-marker}",
            "[API_TOKEN=dummy-audit-marker]",
            "{API_KEY: '${API_KEY:-dummy-audit-marker}'}",
        ] {
            let yaml =
                format!("services:\n  web:\n    image: nginx:1.28\n    environment: {env}\n");
            let err = inspect_pasted_compose(&yaml).unwrap_err();
            assert!(
                err.contains("inline secrets") && !err.contains("dummy-audit-marker"),
                "{err}"
            );
            assert!(
                import_pasted_compose(&ctx, &yaml, dest.clone(), None, None, None)
                    .await
                    .is_err()
            );
            assert!(!dest.exists());
        }
        let corrected = "services:\n  web:\n    image: nginx:1.28\n    environment: ['DB_PASSWORD=${DB_PASSWORD}', 'API_TOKEN=${API_TOKEN:?required}', COLOR=red]\n";
        let result = import_pasted_compose(
            &ctx,
            corrected,
            dest.clone(),
            None,
            Some("001".into()),
            None,
        )
        .await
        .unwrap();
        assert_eq!(result.project.manifest.metadata.id, "001");
        for file in ["project.json", "source/compose.yaml"] {
            let contents =
                std::fs::read_to_string(ctx.store().root().join(&result.project.id).join(file))
                    .unwrap();
            assert!(!contents.contains("dummy-audit-marker"));
        }
    }

    #[tokio::test]
    async fn inspects_and_imports_pasted_compose_snippet_into_v1alpha2_pocket() {
        const JELLYFIN_DOCS_COMPOSE: &str = "\
services:
  jellyfin:
    image: jellyfin/jellyfin:latest
    ports:
      - 8096:8096
    volumes:
      - /path/to/config:/config
      - /path/to/media:/media:ro
    restart: unless-stopped
";
        assert!(inspect_pasted_compose("").is_err());
        assert!(inspect_pasted_compose("version: '3'\n").is_err());

        let inspection = inspect_pasted_compose(JELLYFIN_DOCS_COMPOSE)
            .expect("valid jellyfin compose snippet must pass");
        assert_eq!(inspection.suggested_name, "Jellyfin");
        assert_eq!(inspection.suggested_id, "jellyfin");
        assert_eq!(inspection.entry_service, "jellyfin");
        assert_eq!(inspection.entry_port, 8096);
        assert_eq!(inspection.services, vec!["jellyfin"]);
        assert!(!inspection.has_local_build);
        assert!(inspection
            .adaptation_notes
            .iter()
            .any(|n| n.contains("/path/to/config")));
        assert!(inspection
            .adaptation_notes
            .iter()
            .any(|n| n.contains("Unpinned image tags")));

        let temp = tempfile::tempdir().unwrap();
        let ctx = AppContext::new(temp.path().join("app-data"));
        let dest_parent = temp.path().join("workspace");
        let result = import_pasted_compose(
            &ctx,
            JELLYFIN_DOCS_COMPOSE,
            dest_parent.clone(),
            Some("My Jellyfin".to_owned()),
            Some("my-jellyfin".to_owned()),
            Some("my-jellyfin".to_owned()),
        )
        .await
        .expect("import_pasted_compose must succeed");

        let imported = dest_parent.join("my-jellyfin");
        assert!(imported.join("compose.yaml").is_file());
        assert!(imported.join("pocket.yaml").is_file());
        assert!(imported.join("POCKETS.md").is_file());
        assert!(!imported.join("pockets-brand").exists());
        assert_eq!(result.project.manifest.api_version, "pockets.dev/v1alpha2");
        assert_eq!(result.project.manifest.metadata.id, "my-jellyfin");
        assert_eq!(result.project.manifest.web.port, 8096);
        assert!(result.ai_prompt.contains("v1alpha2"));
    }

    #[tokio::test]
    async fn sets_up_ai_compose_wrapper_without_downloading_source_code() {
        let base = spawn_mock_http(vec![
            (
                "/repos/jellyfin/jellyfin",
                200,
                r#"{"default_branch":"master"}"#,
            ),
            (
                "/jellyfin/jellyfin/master/README.md",
                200,
                "# Jellyfin\nOfficial docs at https://jellyfin.org/docs\n",
            ),
            (
                "/repos/jellyfin/jellyfin/releases/latest",
                200,
                r#"{"tag_name":"v10.10.7","name":"Jellyfin 10.10.7","html_url":"https://github.com/jellyfin/jellyfin/releases/tag/v10.10.7","body":"- Bug fixes"}"#,
            ),
        ])
        .await;

        let temp = tempfile::tempdir().unwrap();
        let ctx = AppContext::new(temp.path().join("app-data"));
        let dest_parent = temp.path().join("workspace");

        let result = import_github_repo_from_bases(
            &ctx,
            &base,
            &base,
            "jellyfin/jellyfin",
            "file:///must-not-be-cloned",
            dest_parent.clone(),
            None,
            None,
            None,
            GitHubImportStrategy::ComposeWrapper,
            true,
        )
        .await
        .expect("compose wrapper setup must succeed without running git");

        let imported = dest_parent.join("jellyfin");
        assert!(imported.join("compose.yaml").is_file());
        assert!(imported.join("pocket.yaml").is_file());
        assert!(imported.join("README.md").is_file());
        assert!(!imported.join(".git").exists());
        assert!(!imported.join("pockets-brand").exists());
        assert!(!result.ai_prompt.contains("pockets-brand/"));
        assert_eq!(result.project.manifest.api_version, "pockets.dev/v1alpha2");
        assert!(result.ai_prompt.contains("AGENTS.md"));
        assert!(result.ai_prompt.contains("POCKETS.md"));
        assert!(result
            .ai_prompt
            .contains("https://github.com/jellyfin/jellyfin"));
        assert!(result.ai_prompt.contains("POCKETS-WRAPPER-PLACEHOLDER"));
        assert!(result.ai_prompt.contains("pockets validate"));

        // Opting into upstream watch seeds the watch record at the current upstream release.
        let watch_status = crate::upstream::check_project_upstream(&ctx, &result.project.id, false)
            .await
            .expect("watched upstream status");
        assert_eq!(watch_status.state, crate::upstream::UpstreamState::UpToDate);
        assert_eq!(
            watch_status.mode,
            Some(crate::upstream::UpstreamMode::Watch)
        );
        assert_eq!(watch_status.repo.as_deref(), Some("jellyfin/jellyfin"));
        assert_eq!(watch_status.latest_ref.as_deref(), Some("v10.10.7"));

        // Building/compiling an unadapted wrapper placeholder must fail with clear guidance.
        let err = crate::compose::compile_compose_app_plan(
            &result.project.manifest,
            &imported,
            &std::collections::BTreeMap::new(),
            crate::compose::CompileMode::StaticValidation,
        )
        .expect_err("unadapted wrapper placeholder compose.yaml must be rejected");
        assert!(err.contains("POCKETS-WRAPPER-PLACEHOLDER"), "got: {err}");
    }

    #[tokio::test]
    async fn treats_compose_service_with_build_and_published_image_as_compose_config() {
        const OPEN_WEBUI_COMPOSE: &str = "\
services:
  ollama:
    image: ollama/ollama:${OLLAMA_DOCKER_TAG-latest}
    volumes:
      - ollama:/root/.ollama
  open-webui:
    build:
      context: .
      args:
        OLLAMA_BASE_URL: '/ollama'
      dockerfile: Dockerfile
    image: ghcr.io/open-webui/open-webui:${WEBUI_DOCKER_TAG-main}
    ports:
      - ${OPEN_WEBUI_PORT-3000}:8080
    volumes:
      - open-webui:/app/backend/data
    environment:
      - OLLAMA_BASE_URL=http://ollama:11434
volumes:
  ollama: {}
  open-webui: {}
";
        let base = spawn_mock_http(vec![
            (
                "/repos/open-webui/open-webui",
                200,
                r#"{"default_branch":"main"}"#,
            ),
            (
                "/open-webui/open-webui/main/docker-compose.yaml",
                200,
                OPEN_WEBUI_COMPOSE,
            ),
            (
                "/open-webui/open-webui/main/README.md",
                200,
                "# Open WebUI\n",
            ),
        ])
        .await;

        let temp = tempfile::tempdir().unwrap();
        let ctx = AppContext::new(temp.path().join("app-data"));
        let dest_parent = temp.path().join("workspace");

        let (inspection, _) =
            inspect_github_repo_from_bases(&ctx, &base, &base, "open-webui/open-webui")
                .await
                .expect("open-webui compose repo must inspect cleanly");
        assert_eq!(inspection.mode, GitHubImportMode::ComposeConfig);
        assert_eq!(
            inspection.compose_file.as_deref(),
            Some("docker-compose.yaml")
        );
        assert_eq!(inspection.services, vec!["ollama", "open-webui"]);
        assert!(inspection
            .adaptation_notes
            .iter()
            .any(|n| n.contains("remove build:")));

        let result = import_github_repo_from_bases(
            &ctx,
            &base,
            &base,
            "open-webui/open-webui",
            "file:///must-not-clone-open-webui",
            dest_parent.clone(),
            None,
            None,
            None,
            GitHubImportStrategy::Auto,
            false,
        )
        .await
        .expect("compose-config import must succeed without git clone");

        let imported_dir = dest_parent.join("open-webui");
        assert!(imported_dir.join("docker-compose.yaml").is_file());
        assert!(imported_dir.join("pocket.yaml").is_file());
        assert!(!imported_dir.join(".git").exists());
        assert_eq!(result.project.manifest.api_version, "pockets.dev/v1alpha2");
        assert_eq!(result.project.manifest.web.port, 8080);
    }

    #[tokio::test]
    async fn treats_image_only_compose_with_env_file_as_compose_config_and_fetches_sibling_example_env(
    ) {
        const IMMICH_COMPOSE: &str = "\
name: immich
services:
  immich-server:
    image: ghcr.io/immich-app/immich-server:${IMMICH_VERSION:-release}
    volumes:
      - ${UPLOAD_LOCATION}:/data
      - /etc/localtime:/etc/localtime:ro
    env_file:
      - .env
    ports:
      - '2283:2283'
    depends_on:
      - redis
      - database
  immich-machine-learning:
    image: ghcr.io/immich-app/immich-machine-learning:${IMMICH_VERSION:-release}
    volumes:
      - model-cache:/cache
    env_file:
      - .env
  redis:
    image: docker.io/valkey/valkey:9@sha256:3add1a336a920ea54770a001ab6feb3da5fceea96a40373a3a2cd469b815f0b7
  database:
    image: ghcr.io/immich-app/postgres:14-vectorchord0.4.3-pgvectors0.2.0@sha256:bcf63357191b76a916ae5eb93464d65c07511da41e3bf7a8416db519b40b1c23
    volumes:
      - ${DB_DATA_LOCATION}:/var/lib/postgresql/data
volumes:
  model-cache:
";
        let base = spawn_mock_http(vec![
            (
                "/repos/immich-app/immich",
                200,
                r#"{"default_branch":"main"}"#,
            ),
            (
                "/immich-app/immich/main/docker/docker-compose.yml",
                200,
                IMMICH_COMPOSE,
            ),
            (
                "/immich-app/immich/main/docker/example.env",
                200,
                "UPLOAD_LOCATION=./library\nDB_DATA_LOCATION=./postgres\nDB_PASSWORD=postgres\n",
            ),
            ("/immich-app/immich/main/README.md", 200, "# Immich\n"),
        ])
        .await;

        let temp = tempfile::tempdir().unwrap();
        let ctx = AppContext::new(temp.path().join("app-data"));
        let dest_parent = temp.path().join("workspace");

        let (inspection, _) =
            inspect_github_repo_from_bases(&ctx, &base, &base, "immich-app/immich")
                .await
                .expect("immich compose repo must inspect cleanly");
        assert_eq!(inspection.mode, GitHubImportMode::ComposeConfig);
        assert_eq!(
            inspection.compose_file.as_deref(),
            Some("docker/docker-compose.yml")
        );
        assert_eq!(
            inspection.services,
            vec![
                "immich-server",
                "immich-machine-learning",
                "redis",
                "database"
            ]
        );
        assert!(inspection
            .adaptation_notes
            .iter()
            .any(|n| n.contains("runtimeVariables")));

        let result = import_github_repo_from_bases(
            &ctx,
            &base,
            &base,
            "immich-app/immich",
            "file:///must-not-clone-immich",
            dest_parent.clone(),
            None,
            None,
            None,
            GitHubImportStrategy::Auto,
            false,
        )
        .await
        .expect("compose-config import must succeed without git clone");

        let imported_dir = dest_parent.join("immich");
        assert!(imported_dir.join("docker-compose.yml").is_file());
        assert!(imported_dir.join(".env.example").is_file());
        assert!(std::fs::read_to_string(imported_dir.join(".env.example"))
            .unwrap()
            .contains("UPLOAD_LOCATION=./library"));
        assert!(!imported_dir.join(".git").exists());
        assert_eq!(result.project.manifest.api_version, "pockets.dev/v1alpha2");
        assert_eq!(result.project.manifest.web.port, 2283);
    }

    #[test]
    fn analyze_remote_compose_distinguishes_same_file_and_external_extends_and_dotenv_mounts() {
        let same_file_extends = "\
services:
  base:
    image: ghcr.io/example/app:1.0.0
  web:
    extends:
      service: base
    image: ghcr.io/example/app:1.0.0
    volumes:
      - ./.env:/app/.env:ro
";
        assert_eq!(
            analyze_remote_compose("compose.yaml", same_file_extends).mode,
            GitHubImportMode::ComposeConfig
        );

        let external_extends = "\
services:
  web:
    extends:
      file: hwaccel.yml
      service: gpu
    image: ghcr.io/example/app:1.0.0
";
        assert_eq!(
            analyze_remote_compose("compose.yaml", external_extends).mode,
            GitHubImportMode::SourceSnapshot
        );

        let config_mount = "\
services:
  web:
    image: docker.io/library/nginx:1.27
    volumes:
      - ./nginx.conf:/etc/nginx/nginx.conf:ro
";
        assert_eq!(
            analyze_remote_compose("compose.yaml", config_mount).mode,
            GitHubImportMode::SourceSnapshot
        );
    }

    #[test]
    fn looks_like_published_image_distinguishes_registry_and_local_tags() {
        assert!(looks_like_published_image(
            "ghcr.io/open-webui/open-webui:${WEBUI_DOCKER_TAG-main}"
        ));
        assert!(looks_like_published_image("ollama/ollama:latest"));
        assert!(looks_like_published_image(
            "docker.io/library/postgres:16-alpine"
        ));
        assert!(!looks_like_published_image("my-local-app"));
        assert!(!looks_like_published_image("my-local-app:dev"));
        assert!(!looks_like_published_image("localhost/my-app:1.0"));
        assert!(!looks_like_published_image("localhost:5000/my-app:1.0"));
        assert!(!looks_like_published_image(""));
    }

    #[tokio::test]
    async fn validates_and_inspects_explicit_branch_without_falling_back_to_default_branch() {
        let base = spawn_mock_http(vec![
            (
                "/repos/alice/upstream-fork",
                200,
                r#"{"default_branch":"master"}"#,
            ),
            (
                "/alice/upstream-fork/refs/heads/pockets/pocket.yaml",
                200,
                VALID_MANIFEST,
            ),
            (
                "/alice/upstream-fork/refs/heads/pockets/Containerfile",
                200,
                "FROM node:22-alpine\nUSER node\n",
            ),
            // Default branch does NOT have pocket.yaml, proving explicit branch is used.
            (
                "/alice/upstream-fork/master/README.md",
                200,
                "# Upstream Fork\n",
            ),
        ])
        .await;

        let client = http_client(Duration::from_secs(5)).unwrap();
        let pockets_repo = parse_github_repo("alice/upstream-fork@pockets").unwrap();
        let manifest = fetch_validated_manifest_from_bases(&client, &base, &base, &pockets_repo)
            .await
            .expect("explicit branch with pocket.yaml must pass");
        assert_eq!(manifest.metadata.id, "coinkiwi");

        let temp = tempfile::tempdir().unwrap();
        let ctx = AppContext::new(temp.path().join("app-data"));
        let (inspection, _) =
            inspect_github_repo_from_bases(&ctx, &base, &base, "alice/upstream-fork@pockets")
                .await
                .expect("branch inspection must find existing Pocket");
        assert_eq!(inspection.mode, GitHubImportMode::ExistingPocket);
        assert_eq!(inspection.branch.as_deref(), Some("pockets"));
        assert_eq!(
            inspection.repo_url,
            "https://github.com/alice/upstream-fork/tree/pockets"
        );

        let missing_branch = parse_github_repo("alice/upstream-fork@missing").unwrap();
        let err = fetch_validated_manifest_from_bases(&client, &base, &base, &missing_branch)
            .await
            .expect_err("missing branch must fail without falling back");
        assert!(err.contains("branch 'missing'"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn clones_explicit_non_default_branch_into_branch_suffixed_folder() {
        let Some(git_bin) = crate::git::find_git() else {
            return;
        };
        let temp = tempfile::tempdir().unwrap();
        let origin = temp.path().join("origin-fork");
        std::fs::create_dir_all(&origin).unwrap();

        let run_git = |dir: &Path, args: &[&str]| {
            let status = std::process::Command::new(&git_bin)
                .current_dir(dir)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .status()
                .expect("run git");
            assert!(status.success(), "git {:?} failed", args);
        };

        run_git(&origin, &["init", "-b", "master"]);
        std::fs::write(origin.join("README.md"), "# Upstream\n").unwrap();
        run_git(&origin, &["add", "."]);
        run_git(&origin, &["commit", "-m", "upstream master"]);

        run_git(&origin, &["checkout", "-b", "pockets"]);
        std::fs::write(origin.join("pocket.yaml"), VALID_MANIFEST).unwrap();
        std::fs::write(
            origin.join("Containerfile"),
            "FROM node:22-alpine\nUSER node\nCMD [\"node\", \"server.js\"]\n",
        )
        .unwrap();
        std::fs::write(origin.join("LICENSE"), "MIT\n").unwrap();
        run_git(&origin, &["add", "."]);
        run_git(&origin, &["commit", "-m", "add pockets adaptation"]);
        // Leave origin HEAD on master to mirror an upstream-tracking GitHub fork!
        run_git(&origin, &["checkout", "master"]);

        let ctx = AppContext::new(temp.path().join("pockets-data"));
        let repo = parse_github_repo("alice/fork-app@pockets").unwrap();
        let project = add_github_pocket_from_url(&ctx, &repo, origin.to_str().unwrap(), None)
            .await
            .expect("branch clone must succeed");

        assert_eq!(project.manifest.metadata.id, "coinkiwi");
        let cloned_dir = ctx
            .data_dir()
            .join("repos")
            .join("alice__fork-app__pockets");
        assert!(cloned_dir.join("pocket.yaml").is_file());
        let checked_out =
            crate::git::run_text(&git_bin, &cloned_dir, &["symbolic-ref", "--short", "HEAD"])
                .unwrap();
        assert_eq!(checked_out, "pockets");
    }

    #[tokio::test]
    async fn github_compose_import_sanitizes_inline_secrets_and_notes_in_preview() {
        let compose = r#"services:
  dawarich_db:
    image: postgis/postgis:17-3.5-alpine
    environment:
      POSTGRES_USER: postgres
      POSTGRES_PASSWORD: ${POSTGRES_PASSWORD:-dawarich-default-pass}
  dawarich_app:
    image: freikin/dawarich:latest
    ports:
      - "3000:3000"
    environment:
      DATABASE_PASSWORD: dawarich-inline-pass
"#;
        let base = spawn_mock_http(vec![
            (
                "/repos/Freika/dawarich",
                200,
                r#"{"default_branch":"master"}"#,
            ),
            (
                "/Freika/dawarich/master/docker/docker-compose.yml",
                200,
                compose,
            ),
            ("/Freika/dawarich/master/README.md", 200, "# Dawarich\n"),
        ])
        .await;

        let temp = tempfile::tempdir().unwrap();
        let ctx = AppContext::new(temp.path().join("app-data"));

        let (inspection, _) = inspect_github_repo_from_bases(&ctx, &base, &base, "Freika/dawarich")
            .await
            .expect("inspect must succeed");
        assert_eq!(inspection.mode, GitHubImportMode::ComposeConfig);
        assert!(
            inspection.adaptation_notes.iter().any(|n| {
                n.contains("DATABASE_PASSWORD")
                    && n.contains("POSTGRES_PASSWORD")
                    && n.contains("replaced with variable references on import")
                    && !n.contains("dawarich-default-pass")
                    && !n.contains("dawarich-inline-pass")
            }),
            "expected inline secret adaptation note, got: {:?}",
            inspection.adaptation_notes
        );

        let dest_parent = temp.path().join("workspace");
        let result = import_github_repo_from_bases(
            &ctx,
            &base,
            &base,
            "Freika/dawarich",
            "https://github.com/Freika/dawarich.git",
            dest_parent.clone(),
            None,
            None,
            None,
            GitHubImportStrategy::Auto,
            false,
        )
        .await
        .expect("compose import must sanitize inline secrets and succeed");

        let imported_compose =
            std::fs::read_to_string(dest_parent.join("dawarich").join("docker-compose.yml"))
                .unwrap();
        assert!(imported_compose.contains("POSTGRES_PASSWORD: ${POSTGRES_PASSWORD}"));
        assert!(imported_compose.contains("DATABASE_PASSWORD: ${DATABASE_PASSWORD}"));
        assert!(!imported_compose.contains("dawarich-default-pass"));
        assert!(!imported_compose.contains("dawarich-inline-pass"));

        let snapshot_compose = std::fs::read_to_string(
            ctx.store()
                .source_path(&result.project.id)
                .unwrap()
                .join("docker-compose.yml"),
        )
        .unwrap();
        assert!(!snapshot_compose.contains("dawarich-default-pass"));
        assert!(!snapshot_compose.contains("dawarich-inline-pass"));

        assert!(result.ai_prompt.contains("DATABASE_PASSWORD"));
        assert!(result.ai_prompt.contains("POSTGRES_PASSWORD"));
    }

    #[tokio::test]
    async fn github_source_snapshot_import_sanitizes_compose_inline_secrets() {
        let Some(git_bin) = crate::git::find_git() else {
            return;
        };
        let temp = tempfile::tempdir().unwrap();
        let origin = temp.path().join("origin-compose-app");
        std::fs::create_dir_all(&origin).unwrap();

        let compose = r#"services:
  app:
    build: .
    ports:
      - "8080:8080"
    environment:
      POSTGRES_PASSWORD: local-dev-only-secret
"#;
        std::fs::write(origin.join("docker-compose.yml"), compose).unwrap();
        std::fs::write(origin.join("Dockerfile"), "FROM alpine:3.21\n").unwrap();

        let run_git = |dir: &Path, args: &[&str]| {
            let status = std::process::Command::new(&git_bin)
                .current_dir(dir)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .status()
                .expect("run git");
            assert!(status.success(), "git {:?} failed", args);
        };
        run_git(&origin, &["init", "-b", "main"]);
        run_git(&origin, &["add", "."]);
        run_git(&origin, &["commit", "-m", "init"]);

        let base = spawn_mock_http(vec![
            ("/repos/acme/snap-app", 200, r#"{"default_branch":"main"}"#),
            ("/acme/snap-app/main/docker-compose.yml", 200, compose),
        ])
        .await;

        let ctx = AppContext::new(temp.path().join("app-data"));
        let dest_parent = temp.path().join("workspace");
        let result = import_github_repo_from_bases(
            &ctx,
            &base,
            &base,
            "acme/snap-app",
            origin.to_str().unwrap(),
            dest_parent.clone(),
            None,
            None,
            None,
            GitHubImportStrategy::Auto,
            false,
        )
        .await
        .expect("source snapshot import must sanitize compose inline secrets and succeed");

        let imported_compose =
            std::fs::read_to_string(dest_parent.join("snap-app").join("docker-compose.yml"))
                .unwrap();
        assert!(imported_compose.contains("POSTGRES_PASSWORD: ${POSTGRES_PASSWORD}"));
        assert!(!imported_compose.contains("local-dev-only-secret"));
        assert!(result.ai_prompt.contains("POSTGRES_PASSWORD"));
    }

    #[test]
    fn extract_published_image_from_readme_finds_matching_images_and_ignores_infra() {
        assert_eq!(
            extract_published_image_from_readme(
                "Run with `docker pull ghcr.io/mealie-recipes/mealie:v3.33.0`",
                "mealie-recipes",
                "mealie"
            )
            .as_deref(),
            Some("ghcr.io/mealie-recipes/mealie")
        );
        assert_eq!(
            extract_published_image_from_readme(
                "Docker Hub: https://hub.docker.com/r/freikin/dawarich",
                "Freika",
                "dawarich"
            )
            .as_deref(),
            Some("freikin/dawarich")
        );
        // Prefers official org image over third-party linuxserver mirror.
        assert_eq!(
            extract_published_image_from_readme(
                "Third-party: lscr.io/linuxserver/mealie:latest\nOfficial: ghcr.io/mealie-recipes/mealie:v3.33.0",
                "mealie-recipes",
                "mealie"
            )
            .as_deref(),
            Some("ghcr.io/mealie-recipes/mealie")
        );
        // Ignores unrelated infrastructure images.
        assert_eq!(
            extract_published_image_from_readme(
                "services:\n  db:\n    image: docker.io/library/postgres:16\n  cache:\n    image: redis:7\n",
                "example",
                "custom-app"
            ),
            None
        );
        // Ignores unrelated third-party org images.
        assert_eq!(
            extract_published_image_from_readme(
                "Uses ghcr.io/other-org/unrelated-tool:1.0 in CI",
                "example",
                "custom-app"
            ),
            None
        );
    }

    #[tokio::test]
    async fn detects_ghcr_published_image_for_build_compose_repo_and_passes_hint_to_wrapper() {
        let base = spawn_mock_http(vec![
            (
                "/repos/mealie-recipes/mealie",
                200,
                r#"{"default_branch":"mealie-next"}"#,
            ),
            (
                "/mealie-recipes/mealie/mealie-next/docker/docker-compose.yml",
                200,
                "services:\n  mealie:\n    build: .\n    ports:\n      - \"9000:9000\"\n",
            ),
            (
                "/mealie-recipes/mealie/mealie-next/README.md",
                200,
                "# Mealie\nSee https://docs.mealie.io for installation.\n",
            ),
            (
                "/token?scope=repository:mealie-recipes/mealie:pull",
                200,
                r#"{"token":"anon-test-token"}"#,
            ),
            (
                "/v2/mealie-recipes/mealie/tags/list?n=1",
                200,
                r#"{"name":"mealie-recipes/mealie","tags":["v3.33.0"]}"#,
            ),
        ])
        .await;

        let temp = tempfile::tempdir().unwrap();
        let ctx = AppContext::new(temp.path().join("app-data"));
        let repo = parse_github_repo("mealie-recipes/mealie").unwrap();
        let (inspection, _) = inspect_github_repo_for_ref(&ctx, &base, &base, Some(&base), &repo)
            .await
            .expect("mealie repo must inspect");
        assert_eq!(inspection.mode, GitHubImportMode::SourceSnapshot);
        assert_eq!(
            inspection.compose_file.as_deref(),
            Some("docker/docker-compose.yml")
        );
        assert_eq!(
            inspection.published_image.as_deref(),
            Some("ghcr.io/mealie-recipes/mealie")
        );

        let dest_parent = temp.path().join("workspace");
        let result = import_github_repo_from_bases_with_ghcr(
            &ctx,
            &base,
            &base,
            Some(&base),
            "mealie-recipes/mealie",
            "file:///must-not-clone",
            dest_parent.clone(),
            None,
            None,
            None,
            GitHubImportStrategy::ComposeWrapper,
            false,
        )
        .await
        .expect("compose wrapper setup must succeed");

        let stub = std::fs::read_to_string(dest_parent.join("mealie").join("compose.yaml"))
            .expect("wrapper compose.yaml");
        assert!(stub.contains("ghcr.io/mealie-recipes/mealie"));
        assert!(result.ai_prompt.contains("ghcr.io/mealie-recipes/mealie"));
    }

    #[tokio::test]
    async fn prefers_image_only_compose_candidate_over_earlier_build_compose_file() {
        let base = spawn_mock_http(vec![
            ("/repos/acme/dual-compose", 200, r#"{"default_branch":"main"}"#),
            (
                "/acme/dual-compose/main/docker-compose.yml",
                200,
                "services:\n  app:\n    build: .\n    ports:\n      - \"8080:8080\"\n",
            ),
            (
                "/acme/dual-compose/main/docker/docker-compose.yml",
                200,
                "services:\n  app:\n    image: ghcr.io/acme/dual-compose:v1.2.3\n    ports:\n      - \"8080:8080\"\n",
            ),
        ])
        .await;

        let temp = tempfile::tempdir().unwrap();
        let ctx = AppContext::new(temp.path().join("app-data"));
        let (inspection, _) =
            inspect_github_repo_from_bases(&ctx, &base, &base, "acme/dual-compose")
                .await
                .expect("dual compose repo must inspect");
        assert_eq!(inspection.mode, GitHubImportMode::ComposeConfig);
        assert_eq!(
            inspection.compose_file.as_deref(),
            Some("docker/docker-compose.yml")
        );
    }
}
