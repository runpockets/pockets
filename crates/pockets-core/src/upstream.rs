//! Upstream update checking for linked Pockets.
//!
//! Supports two modes, evaluated in precedence order:
//!
//! 1. **Watched upstream GitHub repositories** (`mode: Watch`): for wrapped or
//!    pocketized non-Pocket apps (such as a Jellyfin Compose wrapper), Pockets
//!    watches a public `owner/repo` on GitHub for new releases, tags, or commits
//!    via the public GitHub API. An explicit watch takes precedence over a Git
//!    `origin` remote so pushing a wrapper Pocket to your own GitHub repo (for
//!    example to submit it to Pockets Hub) never disables upstream alerts.
//!    Because the Pocket is an adapted wrapper rather than a direct Git clone of
//!    a Pocket repo, Pockets never auto-pulls it — upgrading requires the user's
//!    coding tool (AI) to review and apply changes.
//!
//! 2. **Git-tracked Pocket repositories** (`mode: Git`): any linked Pocket whose
//!    folder is a standalone Git repository with an `upstream` or `origin`
//!    remote (including every Pocket pulled from Pockets Hub or `pockets add`,
//!    as well as upstream forks configured with `git remote add upstream ...`):
//!    - When a remote named `upstream` exists, Pockets tracks it ahead of
//!      `origin` so fork maintainers (with `origin` pointing at their fork and
//!      `upstream` pointing at the original project) get in-app alerts when
//!      upstream changes.
//!    - **Unmodified Pocket clone** (`behind > 0`, `ahead == 0`, clean working
//!      tree, and upstream contains a valid `pocket.yaml`): fast-forwards
//!      cleanly with `git merge --ff-only`, validates the incoming `pocket.yaml`,
//!      `Containerfile`, storage mount path, and full snapshot, and syncs
//!      Pockets' working source without touching the running container.
//!    - **Customized / remixed clone or non-Pocket upstream fork** (`ahead > 0`,
//!      uncommitted local edits, or an `upstream` remote without `pocket.yaml`):
//!      never silently overwrites local work. Reports `UpstreamState::Diverged`
//!      so the user can merge the upstream ref in their coding tool (or, for
//!      Pocket remotes, explicitly choose `PullMode::ReplaceWithUpstream`, which
//!      requires a clean working tree and saves a `pockets-backup-<sha>` branch
//!      before resetting).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::process::Command;

use crate::development;
use crate::git;
use crate::github_install::{self, GitHubRepo};
use crate::hub::parse_git_remote_github_repo;
use crate::manifest::{self, SourceSpec};
use crate::projects::{Project, Store};
use crate::source;
use crate::AppContext;

const FETCH_TIMEOUT: Duration = Duration::from_secs(20);
const WATCH_FETCH_TIMEOUT: Duration = Duration::from_secs(12);
const FETCH_COOLDOWN: Duration = Duration::from_secs(5 * 60);
const BACKGROUND_FETCH_COOLDOWN: Duration = Duration::from_secs(4 * 60 * 60);
const MAX_CONCURRENT_BACKGROUND_CHECKS: usize = 3;
const MAX_CONCURRENT_SOURCE_CHECKS: usize = 4;
const MAX_ETAG_BYTES: usize = 256;
const MAX_NOTES: usize = 10;
const MAX_NOTE_CHARS: usize = 200;
const MAX_ROOT_FILE_BYTES: usize = 128 * 1024;
const MAX_GITHUB_API_BYTES: usize = 512 * 1024;
const WATCH_FILE: &str = "upstream_watch.json";
const SOURCE_WATCH_FILE: &str = "source_watches.json";
const MAX_WATCH_BYTES: u64 = 64 * 1024;
const MAX_SOURCE_WATCH_BYTES: u64 = 128 * 1024;
const GITHUB_API_BASE: &str = "https://api.github.com";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UpstreamMode {
    /// Linked standalone Git repository with an `upstream` or `origin` remote.
    Git,
    /// Watched public GitHub repository (wrapped / adapted non-Pocket app).
    Watch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WatchedRefKind {
    Release,
    Tag,
    Commit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum UpstreamState {
    /// Not linked to a local folder, or the folder is unavailable.
    Unlinked,
    /// Linked folder is not a git repo, has no `origin` remote, and is not watching an upstream repo.
    NoRemote,
    /// Remote has no updates newer than the local Pocket.
    UpToDate,
    /// Remote has new commits/releases available.
    UpdateAvailable,
    /// Remote has new commits, and the user has uncommitted changes or local commits.
    Diverged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PullMode {
    /// Fast-forward only; refuses if dirty or if local commits exist.
    FastForward,
    /// Saves a `pockets-backup-<sha>` branch and resets to upstream; requires a
    /// clean working tree with no colliding untracked files.
    ReplaceWithUpstream,
}

/// Per-source upstream status for an external GitHub repository declared under
/// `sources` in `pocket.yaml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceUpstreamStatus {
    pub name: String,
    pub repo: String,
    pub repo_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub state: UpstreamState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tracked_kind: Option<WatchedRefKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned_commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_commit: Option<String>,
    pub behind: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compare_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_arg: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fetch_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamStatus {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<UpdateChannel>,
    /// Remote eligible for commit tracking. Absent for releases and watches.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,
    /// Explicit Pocket override, independent of the checked-out branch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update_branch: Option<String>,
    pub state: UpstreamState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<UpstreamMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_url: Option<String>,
    /// The linked folder's own GitHub `origin`, set in Watch mode when it
    /// differs from the watched `repo`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin_repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin_repo_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_commit: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub local_dirty: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watched_ref_kind: Option<WatchedRefKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fetch_error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<SourceUpstreamStatus>,
}

impl UpstreamStatus {
    fn empty(state: UpstreamState) -> Self {
        Self {
            state,
            mode: None,
            channel: None,
            remote: None,
            update_branch: None,
            repo: None,
            repo_url: None,
            origin_repo: None,
            origin_repo_url: None,
            branch: None,
            upstream_ref: None,
            local_commit: None,
            upstream_commit: None,
            ahead: 0,
            behind: 0,
            local_dirty: false,
            current_version: None,
            upstream_version: None,
            watched_ref_kind: None,
            baseline_ref: None,
            latest_ref: None,
            release_name: None,
            release_url: None,
            notes: Vec::new(),
            fetch_error: None,
            sources: Vec::new(),
        }
    }
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamSummary {
    pub state: UpstreamState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<UpstreamMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_ref: Option<String>,
    pub behind: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub source_updates: u32,
}

impl UpstreamSummary {
    fn from_status(status: &UpstreamStatus) -> Self {
        let source_updates = status
            .sources
            .iter()
            .filter(|s| s.state == UpstreamState::UpdateAvailable)
            .count() as u32;
        let primary_has_update = matches!(
            status.state,
            UpstreamState::UpdateAvailable | UpstreamState::Diverged
        );
        let state = if primary_has_update {
            status.state
        } else if source_updates > 0 {
            UpstreamState::UpdateAvailable
        } else if matches!(
            status.state,
            UpstreamState::Unlinked | UpstreamState::NoRemote
        ) && !status.sources.is_empty()
        {
            UpstreamState::UpToDate
        } else {
            status.state
        };
        let behind = if primary_has_update {
            status.behind
        } else {
            status
                .sources
                .iter()
                .filter(|s| s.state == UpstreamState::UpdateAvailable)
                .fold(0u32, |acc, s| acc.saturating_add(s.behind))
        };
        Self {
            state,
            mode: status.mode,
            current_version: status.current_version.clone(),
            upstream_version: status.upstream_version.clone(),
            latest_ref: status.latest_ref.clone(),
            behind,
            source_updates,
        }
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn background_checks_disabled() -> bool {
    std::env::var("POCKETS_DISABLE_UPDATE_CHECKS")
        .ok()
        .is_some_and(|raw| {
            matches!(
                raw.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            )
        })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CachedUpstreamLatest {
    kind: WatchedRefKind,
    ref_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    release_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    release_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    short_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    notes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    etag_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WatchedUpstream {
    version: u8,
    project_id: String,
    owner: String,
    repo: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    baseline_ref: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    seed_on_first_fetch: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cached_latest: Option<CachedUpstreamLatest>,
}

impl WatchedUpstream {
    fn slug(&self) -> String {
        format!("{}/{}", self.owner, self.repo)
    }

    fn html_url(&self) -> String {
        format!("https://github.com/{}/{}", self.owner, self.repo)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamPullResult {
    pub project: Project,
    pub previous_commit: String,
    pub current_commit: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup_branch: Option<String>,
    pub updated: bool,
}

static FETCH_COOLDOWNS: OnceLock<Mutex<HashMap<(PathBuf, &'static str), Instant>>> =
    OnceLock::new();

fn cooldowns() -> &'static Mutex<HashMap<(PathBuf, &'static str), Instant>> {
    FETCH_COOLDOWNS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn should_fetch_with_cooldown(
    folder: &Path,
    remote: &'static str,
    force: bool,
    cooldown: Duration,
) -> bool {
    if force {
        return true;
    }
    let guard = cooldowns().lock().unwrap_or_else(|e| e.into_inner());
    match guard.get(&(folder.to_path_buf(), remote)) {
        Some(at) => at.elapsed() >= cooldown,
        None => true,
    }
}

fn mark_fetched(folder: &Path, remote: &'static str) {
    let mut guard = cooldowns().lock().unwrap_or_else(|e| e.into_inner());
    guard.insert((folder.to_path_buf(), remote), Instant::now());
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdateChannel {
    Stable,
    Commits,
}

fn update_channel(git_bin: &Path, folder: &Path) -> Result<UpdateChannel, String> {
    match git::run_text(
        git_bin,
        folder,
        &[
            "config",
            "--local",
            "--default",
            "commits",
            "--get",
            "pockets.updateChannel",
        ],
    )?
    .as_str()
    {
        "stable" => Ok(UpdateChannel::Stable),
        "commits" => Ok(UpdateChannel::Commits),
        _ => Err("Invalid Pocket update channel.".into()),
    }
}

struct GitTracking {
    remote: &'static str,
    stable: Option<GitHubRepo>,
    branch: Option<String>,
}

impl GitTracking {
    async fn fetch_commits(&self, bin: &Path, folder: &Path) -> Result<(), String> {
        // Hub and GitHub installs use --single-branch. Explicitly fetch the chosen
        // head without rewriting the user's fetch refspec or branch tracking.
        let spec = self
            .branch
            .as_ref()
            .map(|branch| format!("+refs/heads/{branch}:refs/remotes/{}/{branch}", self.remote));
        run_git_fetch(bin, folder, self.remote, spec.as_deref()).await?;
        mark_fetched(folder, self.remote);
        Ok(())
    }

    fn commit_ref(&self, bin: &Path, folder: &Path, local: Option<&str>) -> Option<String> {
        match &self.branch {
            Some(branch) => Some(format!("refs/remotes/{}/{branch}", self.remote)),
            None => resolve_upstream_ref(bin, folder, self.remote, local),
        }
    }
}

fn branch_key(remote: &str) -> String {
    format!("pockets.{remote}.updateBranch")
}

fn selectable_branch(branch: &str) -> bool {
    is_safe_git_ref(branch) && !branch.eq_ignore_ascii_case("HEAD") && !branch.starts_with("refs/")
}

fn validate_update_branch(bin: &Path, folder: &Path, branch: &str) -> Result<(), String> {
    if !selectable_branch(branch)
        || git::run(
            bin,
            folder,
            &["check-ref-format", &format!("refs/heads/{branch}")],
        )
        .is_err()
    {
        return Err("Invalid upstream branch name.".into());
    }
    Ok(())
}

fn git_tracking(
    bin: &Path,
    folder: &Path,
    remote: &'static str,
    url: &str,
) -> Result<GitTracking, String> {
    let stable = if remote == "origin" && update_channel(bin, folder)? == UpdateChannel::Stable {
        Some(parse_git_remote_github_repo(url).ok_or("Stable updates require a GitHub origin.")?)
    } else {
        None
    };
    let branch = if stable.is_none() {
        let value = git::run_text(
            bin,
            folder,
            &[
                "config",
                "--local",
                "--default",
                "",
                "--get",
                &branch_key(remote),
            ],
        )?;
        if value.is_empty() {
            None
        } else {
            validate_update_branch(bin, folder, &value)?;
            Some(value)
        }
    } else {
        None
    };
    Ok(GitTracking {
        remote,
        stable,
        branch,
    })
}

async fn branch_repository(
    ctx: &AppContext,
    id: &str,
    remote: &str,
) -> Result<(PathBuf, PathBuf, &'static str), String> {
    let store = ctx.store();
    let id = id.to_owned();
    let expected = remote.to_owned();
    tokio::task::spawn_blocking(move || {
        let folder = development::folder(&store, &id)?;
        let bin = git::find_git().ok_or("Git is required to select a branch.")?;
        let (remote, _) =
            select_git_remote(&bin, &folder).ok_or("No Git remote for this Pocket.")?;
        if remote != expected
            || read_watch(&store, &id)?.is_some()
            || (remote == "origin" && update_channel(&bin, &folder)? == UpdateChannel::Stable)
        {
            return Err("The update source changed. Check for updates again.".to_owned());
        }
        Ok((bin, folder, remote))
    })
    .await
    .map_err(|_| "Reading the update source was interrupted.".to_owned())?
}

pub async fn list_update_branches(
    ctx: &AppContext,
    id: &str,
    remote: &str,
) -> Result<Vec<String>, String> {
    let (bin, folder, remote) = branch_repository(ctx, id, remote).await?;
    let output = run_remote_git(&bin, &folder, &["ls-remote", "--heads", remote]).await?;
    let mut branches: Vec<_> = output
        .split(|b| *b == b'\n')
        .filter_map(|line| {
            std::str::from_utf8(line)
                .ok()?
                .split_once("\trefs/heads/")
                .map(|(_, name)| name)
        })
        .filter(|name| selectable_branch(name))
        .map(str::to_owned)
        .collect();
    branches.sort();
    Ok(branches)
}

pub async fn set_update_branch(
    ctx: &AppContext,
    id: &str,
    remote: &str,
    branch: Option<String>,
) -> Result<(), String> {
    let _guard = ctx.controller.lifecycle_guard().await?;
    let (bin, folder, remote) = branch_repository(ctx, id, remote).await?;
    if let Some(name) = &branch {
        validate_update_branch(&bin, &folder, name)?;
    }
    let tracking = GitTracking {
        remote,
        stable: None,
        branch,
    };
    // A deleted branch or failed fetch must leave the previous selection intact.
    tracking.fetch_commits(&bin, &folder).await?;
    tokio::task::spawn_blocking(move || {
        git::run(
            &bin,
            &folder,
            &[
                "config",
                "--local",
                &branch_key(remote),
                tracking.branch.as_deref().unwrap_or(""),
            ],
        )?;
        Ok(())
    })
    .await
    .map_err(|_| "Saving the update branch was interrupted.".to_owned())?
}

pub async fn set_update_channel(
    ctx: &AppContext,
    id: &str,
    channel: UpdateChannel,
) -> Result<(), String> {
    let _guard = ctx.controller.lifecycle_guard().await?;
    let store = ctx.store();
    let id = id.to_owned();
    tokio::task::spawn_blocking(move || {
        let folder = development::folder(&store, &id)?;
        let bin = git::find_git().ok_or("Git is required to change update channels.")?;
        let Some(("origin", url)) = select_git_remote(&bin, &folder) else {
            return Err("Choose a standalone Pocket with a GitHub origin.".to_owned());
        };
        if parse_git_remote_github_repo(&url).is_none() || read_watch(&store, &id)?.is_some() {
            return Err(
                "Update channels require a GitHub origin without a separate upstream watch."
                    .to_owned(),
            );
        }
        let value = match channel {
            UpdateChannel::Stable => "stable",
            UpdateChannel::Commits => "commits",
        };
        git::run(
            &bin,
            &folder,
            &["config", "--local", "pockets.updateChannel", value],
        )?;
        Ok(())
    })
    .await
    .map_err(|_| "Changing the update channel was interrupted.".to_owned())?
}

#[derive(Clone)]
struct StableTarget {
    release: crate::releases::Release,
    commit: String,
}

type ReleaseCache = HashMap<(PathBuf, String), (Instant, StableTarget)>;
static RELEASES: OnceLock<Mutex<ReleaseCache>> = OnceLock::new();

async fn stable_target(
    git_bin: &Path,
    folder: &Path,
    repo: &GitHubRepo,
    api: &str,
    allow_remote: bool,
    force: bool,
    cooldown: Duration,
) -> Result<StableTarget, String> {
    let cache = RELEASES.get_or_init(Default::default);
    let key = (folder.to_owned(), repo.display_slug());
    if let Some((at, target)) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        if !allow_remote || (!force && at.elapsed() < cooldown) {
            return Ok(target.clone());
        }
    }
    if !allow_remote {
        return Err("Background release checks are disabled.".into());
    }
    let client = github_install::http_client(WATCH_FETCH_TIMEOUT)?;
    let release = crate::releases::latest(&client, api, repo).await?;
    // Fetch only the tag. Never update a user's tags or merge a moving branch.
    let local_ref = format!("refs/pockets/releases/{}", release.tag);
    let spec = format!("refs/tags/{}:{local_ref}", release.tag);
    run_git_fetch(git_bin, folder, "origin", Some(&spec)).await?;
    let bin = git_bin.to_owned();
    let dir = folder.to_owned();
    let target = tokio::task::spawn_blocking(move || {
        let commit = git::run_text(
            &bin,
            &dir,
            &["rev-parse", "--verify", &format!("{local_ref}^{{commit}}")],
        )?;
        let yaml = git_show_text(&bin, &dir, &format!("{commit}:pocket.yaml"))
            .ok_or("The published release is missing pocket.yaml.")?;
        let manifest = manifest::parse_manifest(&yaml)?;
        release.check_version(&manifest.metadata.version)?;
        Ok::<_, String>(StableTarget { release, commit })
    })
    .await
    .map_err(|_| "Reading the release was interrupted.".to_owned())??;
    cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, (Instant::now(), target.clone()));
    Ok(target)
}

async fn run_git_fetch(
    git_bin: &Path,
    folder: &Path,
    remote: &str,
    spec: Option<&str>,
) -> Result<(), String> {
    let mut args = vec!["fetch", "--no-tags", "--quiet", remote];
    args.extend(spec);
    run_remote_git(git_bin, folder, &args).await.map(|_| ())
}

async fn run_remote_git(git_bin: &Path, folder: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let mut cmd = Command::new(git_bin);
    cmd.arg("-C")
        .arg(folder)
        .args([
            "-c",
            "core.quotepath=off",
            "-c",
            "color.ui=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "protocol.ext.allow=never",
            "-c",
            "submodule.recurse=false",
        ])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat")
        .env("LC_ALL", "C")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    let child = cmd
        .spawn()
        .map_err(|err| format!("Could not start git {}: {err}", args[0]))?;
    let output = tokio::time::timeout(FETCH_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| {
            format!(
                "Checking upstream timed out after {} seconds.",
                FETCH_TIMEOUT.as_secs()
            )
        })?
        .map_err(|err| format!("Could not finish git {}: {err}", args[0]))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let first_line = stderr
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("Could not reach the remote repository.")
            .trim();
        return Err(first_line.to_owned());
    }
    Ok(output.stdout)
}

fn is_standalone_git_root(git_bin: &Path, folder: &Path) -> bool {
    git::work_tree_location(git_bin, folder) == git::WorkTreeLocation::Root
}

fn is_safe_git_ref(reference: &str) -> bool {
    !reference.is_empty()
        && !reference.starts_with('-')
        && !reference.contains("..")
        && !reference.contains(':')
        && !reference
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
}

fn select_git_remote(git_bin: &Path, folder: &Path) -> Option<(&'static str, String)> {
    if !is_standalone_git_root(git_bin, folder) {
        return None;
    }
    for remote in ["upstream", "origin"] {
        if let Ok(url) = git::run_text(git_bin, folder, &["remote", "get-url", remote]) {
            if !url.is_empty() {
                return Some((remote, url));
            }
        }
    }
    None
}

fn git_ref_exists(git_bin: &Path, folder: &Path, full_ref: &str) -> bool {
    git::run(
        git_bin,
        folder,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            full_ref,
        ],
    )
    .is_ok()
}

fn resolve_remote_head_ref(git_bin: &Path, folder: &Path, remote: &str) -> Option<String> {
    let head_ref = format!("refs/remotes/{remote}/HEAD");
    if let Ok(sym) = git::run_text(
        git_bin,
        folder,
        &["symbolic-ref", "--short", "-q", &head_ref],
    ) {
        if is_safe_git_ref(&sym) && git_ref_exists(git_bin, folder, &format!("refs/remotes/{sym}"))
        {
            return Some(sym);
        }
    }
    if git_ref_exists(git_bin, folder, &head_ref) {
        return Some(format!("{remote}/HEAD"));
    }
    None
}

fn resolve_upstream_ref(
    git_bin: &Path,
    folder: &Path,
    remote: &str,
    branch: Option<&str>,
) -> Option<String> {
    if let Ok(upstream) = git::run_text(
        git_bin,
        folder,
        &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
    ) {
        let matches_remote = remote == "origin" || upstream.starts_with(&format!("{remote}/"));
        if matches_remote && is_safe_git_ref(&upstream) {
            let full_ref = format!("refs/remotes/{upstream}");
            if git_ref_exists(git_bin, folder, &full_ref) {
                return Some(upstream);
            }
        }
    }

    if remote == "origin" {
        if let Some(branch) = branch {
            if is_safe_git_ref(branch) {
                let candidate = format!("refs/remotes/origin/{branch}");
                if git_ref_exists(git_bin, folder, &candidate) {
                    return Some(format!("origin/{branch}"));
                }
            }
        }
        return resolve_remote_head_ref(git_bin, folder, "origin");
    }

    // For a secondary `upstream` remote (standard fork workflow), `git remote add`
    // does not create `refs/remotes/upstream/HEAD` automatically. Check `HEAD` if
    // set, then a matching branch, then `origin`'s default branch name, then
    // common defaults (`main`, `master`), and finally a single-branch fallback.
    if let Some(head) = resolve_remote_head_ref(git_bin, folder, remote) {
        return Some(head);
    }
    if let Some(branch) = branch {
        if is_safe_git_ref(branch) {
            let candidate = format!("refs/remotes/{remote}/{branch}");
            if git_ref_exists(git_bin, folder, &candidate) {
                return Some(format!("{remote}/{branch}"));
            }
        }
    }
    if let Ok(origin_head) = git::run_text(
        git_bin,
        folder,
        &["symbolic-ref", "--short", "-q", "refs/remotes/origin/HEAD"],
    ) {
        if let Some(default_branch) = origin_head.strip_prefix("origin/") {
            if is_safe_git_ref(default_branch) {
                let candidate = format!("refs/remotes/{remote}/{default_branch}");
                if git_ref_exists(git_bin, folder, &candidate) {
                    return Some(format!("{remote}/{default_branch}"));
                }
            }
        }
    }
    for default_branch in ["main", "master"] {
        let candidate = format!("refs/remotes/{remote}/{default_branch}");
        if git_ref_exists(git_bin, folder, &candidate) {
            return Some(format!("{remote}/{default_branch}"));
        }
    }
    if let Ok(raw) = git::run(
        git_bin,
        folder,
        &[
            "for-each-ref",
            "--format=%(refname:short)",
            &format!("refs/remotes/{remote}"),
        ],
    ) {
        let head_short = format!("{remote}/HEAD");
        let branches: Vec<String> = String::from_utf8_lossy(&raw)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && *line != head_short && is_safe_git_ref(line))
            .map(str::to_owned)
            .collect();
        if branches.len() == 1 {
            return branches.into_iter().next();
        }
    }
    None
}

fn is_ignored_untracked(path: &str) -> bool {
    let trimmed = path.trim_end_matches('/');
    trimmed == ".DS_Store"
        || trimmed.ends_with("/.DS_Store")
        || trimmed == "data"
        || trimmed.starts_with("data/")
        || trimmed == "node_modules"
        || trimmed.starts_with("node_modules/")
}

/// Returns true if the working tree has modified/staged tracked files or
/// meaningful untracked files (excluding OS junk like `.DS_Store` or local
/// `data/` / `node_modules/` directories).
fn working_tree_is_dirty(git_bin: &Path, folder: &Path) -> Result<bool, String> {
    let tracked = git::run(
        git_bin,
        folder,
        &[
            "status",
            "--porcelain",
            "-z",
            "--untracked-files=no",
            "--",
            ".",
        ],
    )?;
    if !tracked.is_empty() {
        return Ok(true);
    }
    let untracked = git::run(
        git_bin,
        folder,
        &[
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            ".",
        ],
    )?;
    Ok(git::split_nul(&untracked)
        .into_iter()
        .any(|path| !is_ignored_untracked(&path)))
}

fn parse_ahead_behind(
    git_bin: &Path,
    folder: &Path,
    upstream_ref: &str,
) -> Result<(u32, u32), String> {
    let range = format!("HEAD...{upstream_ref}");
    let out = git::run_text(
        git_bin,
        folder,
        &["rev-list", "--left-right", "--count", &range],
    )?;
    let mut parts = out.split_whitespace();
    let ahead = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or_else(|| format!("Unexpected git ahead/behind output: {out:?}"))?;
    let behind = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or_else(|| format!("Unexpected git ahead/behind output: {out:?}"))?;
    Ok((ahead, behind))
}

fn git_show_text(git_bin: &Path, folder: &Path, spec: &str) -> Option<String> {
    let bytes = git::run(git_bin, folder, &["show", spec]).ok()?;
    if bytes.len() > MAX_ROOT_FILE_BYTES || bytes.contains(&0) {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn parse_bullet_notes(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            let item = line
                .strip_prefix("- ")
                .or_else(|| line.strip_prefix("* "))?
                .trim();
            if item.is_empty() {
                return None;
            }
            Some(truncate_note(item))
        })
        .collect()
}

fn truncate_note(text: &str) -> String {
    let Some((limit_byte, next_ch)) = text.char_indices().nth(MAX_NOTE_CHARS - 1) else {
        return text.to_owned();
    };
    if text[limit_byte + next_ch.len_utf8()..].is_empty() {
        return text.to_owned();
    }

    let mut cut = &text[..limit_byte];

    // Prefer a word boundary over slicing mid-word, unless the trailing
    // stretch is a single unbroken token (e.g. a long URL or hash).
    if !next_ch.is_whitespace() {
        if let Some(ws) = cut.rfind(char::is_whitespace) {
            if ws >= limit_byte / 3 {
                cut = &cut[..ws];
            }
        }
    }

    // Avoid leaving an unclosed inline Markdown link, code span, or emphasis
    // delimiter at the cut point.
    cut = trim_unclosed_inline_markdown(cut);

    let trimmed = cut.trim_end_matches(|ch: char| {
        ch.is_whitespace() || matches!(ch, ',' | ';' | ':' | '.' | '-' | '–' | '—' | '(')
    });
    let final_prefix = if trimmed.is_empty() {
        cut.trim_end()
    } else {
        trimmed
    };
    format!("{final_prefix}…")
}

fn trim_unclosed_inline_markdown(mut s: &str) -> &str {
    loop {
        let before = s;

        // Unclosed Markdown link `[label](https://...` without closing `)`.
        if let Some(link_mid) = s.rfind("](") {
            if !s[link_mid + 2..].contains(')') {
                if let Some(open_bracket) = s[..link_mid].rfind('[') {
                    let candidate = s[..open_bracket].trim_end();
                    if !candidate.is_empty() {
                        s = candidate;
                    }
                }
            }
        }

        // Unclosed inline code span.
        if s.bytes().filter(|&b| b == b'`').count() % 2 == 1 {
            if let Some(last_tick) = s.rfind('`') {
                let candidate = s[..last_tick].trim_end();
                if !candidate.is_empty() {
                    s = candidate;
                }
            }
        }

        // Unclosed `**` or `~~` outside inline code spans.
        for marker in ["**", "~~"] {
            if let Some(open_pos) = last_unclosed_double_marker(s, marker) {
                let candidate = s[..open_pos].trim_end();
                if !candidate.is_empty() {
                    s = candidate;
                }
            }
        }

        if s.len() == before.len() {
            break;
        }
    }
    s
}

fn last_unclosed_double_marker(s: &str, marker: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let m = marker.as_bytes();
    debug_assert_eq!(m.len(), 2);
    let mut in_code = false;
    let mut open_pos: Option<usize> = None;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            in_code = !in_code;
            i += 1;
            continue;
        }
        if !in_code && i + 1 < bytes.len() && bytes[i] == m[0] && bytes[i + 1] == m[1] {
            let prev_ws = i > 0 && bytes[i - 1].is_ascii_whitespace();
            let next_ws = i + 2 < bytes.len() && bytes[i + 2].is_ascii_whitespace();
            if !(prev_ws && next_ws) {
                open_pos = if open_pos.is_some() { None } else { Some(i) };
            }
            i += 2;
            continue;
        }
        i += 1;
    }
    open_pos
}

fn incoming_notes(git_bin: &Path, folder: &Path, upstream_ref: &str) -> Vec<String> {
    // Prefer new bullet lines in POCKETS_CHANGES.md when the upstream repo maintains one.
    let changes_file = crate::versions::CHANGES_FILE;
    let base_ref = git::run_text(git_bin, folder, &["merge-base", "HEAD", upstream_ref])
        .unwrap_or_else(|_| "HEAD".to_owned());
    let before = git_show_text(git_bin, folder, &format!("{base_ref}:{changes_file}"));
    let after = git_show_text(git_bin, folder, &format!("{upstream_ref}:{changes_file}"));

    if let Some(after_text) = after {
        let mut seen: HashMap<String, usize> = HashMap::new();
        if let Some(before_text) = before {
            for note in parse_bullet_notes(&before_text) {
                *seen.entry(note).or_default() += 1;
            }
        }
        let mut added = Vec::new();
        for note in parse_bullet_notes(&after_text) {
            match seen.get_mut(&note) {
                Some(count) if *count > 0 => *count -= 1,
                _ => added.push(note),
            }
        }
        if !added.is_empty() {
            if added.len() > MAX_NOTES {
                added.drain(..added.len() - MAX_NOTES);
            }
            return added;
        }
    }

    // Fall back to incoming commit subjects (newest first, up to MAX_NOTES).
    let range = format!("HEAD..{upstream_ref}");
    let limit = format!("--max-count={MAX_NOTES}");
    let raw = git::run(
        git_bin,
        folder,
        &["log", "--no-merges", &limit, "--format=%s", &range],
    )
    .or_else(|_| git::run(git_bin, folder, &["log", &limit, "--format=%s", &range]))
    .unwrap_or_default();

    String::from_utf8_lossy(&raw)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(truncate_note)
        .collect()
}

fn inspect_local_upstream(
    git_bin: &Path,
    folder: &Path,
    project: &Project,
    fetch_error: Option<String>,
    stable: Option<StableTarget>,
    tracking: GitTracking,
) -> Result<UpstreamStatus, String> {
    let Some((remote_name, remote_url)) = select_git_remote(git_bin, folder) else {
        return Ok(UpstreamStatus::empty(UpstreamState::NoRemote));
    };

    if remote_name != tracking.remote {
        return Err("The update remote changed. Check for updates again.".into());
    }
    let remote = stable.is_none().then(|| remote_name.to_owned());
    let gh = parse_git_remote_github_repo(&remote_url);
    let repo = gh.as_ref().map(|r| r.display_slug());
    let repo_url = gh.as_ref().map(|r| r.html_url());

    let branch = git::run_text(git_bin, folder, &["symbolic-ref", "--short", "-q", "HEAD"])
        .ok()
        .filter(|b| !b.is_empty());
    let channel = (remote_name == "origin" && gh.is_some()).then_some(if stable.is_some() {
        UpdateChannel::Stable
    } else {
        UpdateChannel::Commits
    });
    let Some(upstream_ref) = stable
        .as_ref()
        .map(|t| t.commit.clone())
        .or_else(|| tracking.commit_ref(git_bin, folder, branch.as_deref()))
        .filter(|reference| {
            tracking.branch.is_none() || git_ref_exists(git_bin, folder, reference)
        })
    else {
        return Ok(UpstreamStatus {
            state: UpstreamState::UpToDate,
            mode: Some(UpstreamMode::Git),
            remote,
            update_branch: tracking.branch,
            channel,
            repo,
            repo_url,
            branch,
            fetch_error: fetch_error
                .or_else(|| Some("No tracking branch found. Choose an upstream branch.".into())),
            ..UpstreamStatus::empty(UpstreamState::UpToDate)
        });
    };

    let local_commit = git::run_text(git_bin, folder, &["rev-parse", "--short", "HEAD"]).ok();
    let upstream_commit =
        git::run_text(git_bin, folder, &["rev-parse", "--short", &upstream_ref]).ok();
    let (ahead, behind) = parse_ahead_behind(git_bin, folder, &upstream_ref)?;
    let local_dirty = working_tree_is_dirty(git_bin, folder)?;

    let current_version = Some(project.manifest.metadata.version.clone());
    let upstream_version = git_show_text(git_bin, folder, &format!("{upstream_ref}:pocket.yaml"))
        .and_then(|yaml| manifest::parse_manifest(&yaml).ok())
        .map(|m| m.metadata.version);

    // If tracking a fork's `upstream` remote that is not itself a Pocket repo
    // (no `pocket.yaml`), always treat incoming commits as diverged so Pockets
    // guides the maintainer to merge in their coding tool instead of offering a
    // direct pull that would fail manifest validation.
    let upstream_is_pocket = upstream_version.is_some();
    let state = if behind == 0 {
        UpstreamState::UpToDate
    } else if ahead == 0 && !local_dirty && (remote_name != "upstream" || upstream_is_pocket) {
        UpstreamState::UpdateAvailable
    } else {
        UpstreamState::Diverged
    };

    let notes = if behind > 0 {
        match &stable {
            Some(target) => parse_release_notes(target.release.body.as_deref().unwrap_or_default()),
            None => incoming_notes(git_bin, folder, &upstream_ref),
        }
    } else {
        Vec::new()
    };

    Ok(UpstreamStatus {
        state,
        mode: Some(UpstreamMode::Git),
        channel,
        remote,
        update_branch: tracking.branch,
        release_name: stable.as_ref().and_then(|t| t.release.name.clone()),
        release_url: stable.as_ref().and_then(|t| {
            repo_url
                .as_ref()
                .map(|url| format!("{url}/releases/tag/{}", t.release.tag))
        }),
        latest_ref: stable.map(|t| t.release.tag),
        repo,
        repo_url,
        origin_repo: None,
        origin_repo_url: None,
        branch,
        upstream_ref: Some(upstream_ref.trim_start_matches("refs/remotes/").to_owned()),
        local_commit,
        upstream_commit,
        ahead,
        behind,
        local_dirty,
        current_version,
        upstream_version,
        watched_ref_kind: None,
        baseline_ref: None,
        notes,
        fetch_error,
        sources: Vec::new(),
    })
}

static WATCH_COOLDOWNS: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();

fn watch_cooldowns() -> &'static Mutex<HashMap<String, Instant>> {
    WATCH_COOLDOWNS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn watch_cooldown_key(project_id: &str, slug: &str) -> String {
    format!("{project_id}::{slug}")
}

fn should_fetch_watch_with_cooldown(key: &str, force: bool, cooldown: Duration) -> bool {
    if force {
        return true;
    }
    let guard = watch_cooldowns().lock().unwrap_or_else(|e| e.into_inner());
    match guard.get(key) {
        Some(at) => at.elapsed() >= cooldown,
        None => true,
    }
}

fn mark_watch_fetched(key: &str) {
    let mut guard = watch_cooldowns().lock().unwrap_or_else(|e| e.into_inner());
    guard.insert(key.to_owned(), Instant::now());
}

fn clear_watch_cooldown(project_id: &str) {
    let mut guard = watch_cooldowns().lock().unwrap_or_else(|e| e.into_inner());
    let prefix = format!("{project_id}::");
    guard.retain(|k, _| !k.starts_with(&prefix));
}

fn watch_metadata_path(store: &Store, id: &str) -> Result<PathBuf, String> {
    store.load(id)?;
    Ok(store.source_path(id)?.with_file_name(WATCH_FILE))
}

fn read_watch(store: &Store, id: &str) -> Result<Option<WatchedUpstream>, String> {
    let path = watch_metadata_path(store, id)?;
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "The upstream watch record could not be read: {error}"
            ));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() > MAX_WATCH_BYTES
    {
        return Err("The upstream watch record must be a bounded regular file.".into());
    }
    let mut bytes = Vec::new();
    std::fs::File::open(&path)
        .and_then(|file| file.take(MAX_WATCH_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|error| format!("The upstream watch record could not be read: {error}"))?;
    if bytes.len() as u64 > MAX_WATCH_BYTES {
        return Err("The upstream watch record is too large.".into());
    }
    let watch: WatchedUpstream = serde_json::from_slice(&bytes)
        .map_err(|error| format!("The upstream watch record is invalid: {error}"))?;
    if watch.version != 1 || watch.project_id != id {
        return Err("The upstream watch record has an unsupported version or project.".into());
    }
    github_install::parse_github_repo(&watch.slug())
        .map_err(|_| "The upstream watch record contains an invalid repository.".to_owned())?;
    Ok(Some(watch))
}

fn write_watch(store: &Store, watch: &WatchedUpstream) -> Result<(), String> {
    // Refuse corrupt/symlinked metadata rather than overwriting it.
    let _ = read_watch(store, &watch.project_id)?;
    let path = watch_metadata_path(store, &watch.project_id)?;
    let staging = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
    let bytes = serde_json::to_vec_pretty(watch).map_err(|error| error.to_string())?;
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&staging)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&staging, &path)
    })();
    if let Err(error) = result {
        let _ = std::fs::remove_file(staging);
        return Err(format!(
            "The upstream watch record could not be saved: {error}"
        ));
    }
    Ok(())
}

/// The followed repository, for a whole-Pocket backup. An unreadable record is
/// left out: it can be set again, so it must not block saving the rest.
pub(crate) fn export_watch(store: &Store, id: &str) -> Option<Vec<u8>> {
    serde_json::to_vec(&read_watch(store, id).ok()??).ok()
}

pub(crate) fn import_watch(store: &Store, id: &str, bytes: &[u8]) -> Result<(), String> {
    let watch: WatchedUpstream = serde_json::from_slice(bytes)
        .map_err(|error| format!("The upstream watch record is invalid: {error}"))?;
    if watch.project_id != id {
        return Err("The upstream watch record belongs to another Pocket.".into());
    }
    write_watch(store, &watch)?;
    read_watch(store, id).map(|_| ())
}

fn delete_watch(store: &Store, id: &str) -> Result<(), String> {
    let path = watch_metadata_path(store, id)?;
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "The upstream watch record could not be checked: {error}"
            ));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err("The upstream watch record is not a regular file.".into());
    }
    std::fs::remove_file(&path)
        .map_err(|error| format!("Could not remove the upstream watch record: {error}"))
}

fn normalize_version_str(raw: &str) -> String {
    let trimmed = raw.trim();
    let stripped = trimmed.trim_start_matches(['v', 'V']);
    if stripped.is_empty() {
        trimmed.to_ascii_lowercase()
    } else {
        stripped.to_ascii_lowercase()
    }
}

fn short_sha(sha: &str) -> String {
    sha.chars().take(7).collect()
}

fn sanitize_github_html_url(raw: Option<String>) -> Option<String> {
    raw.map(|u| u.trim().to_owned()).filter(|u| {
        u.starts_with("https://github.com/")
            && !u.chars().any(|c| c.is_control() || c.is_whitespace())
    })
}

fn encode_url_path_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn parse_release_notes(body: &str) -> Vec<String> {
    let mut notes = Vec::new();
    let mut in_fence = false;
    for raw_line in body.lines() {
        let line = raw_line.trim();
        if line.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || line.is_empty() {
            continue;
        }
        if line.starts_with('#')
            || line.starts_with("---")
            || line.starts_with("***")
            || line.starts_with("<!--")
            || line.starts_with("http://")
            || line.starts_with("https://")
        {
            continue;
        }
        let cleaned = line
            .strip_prefix("- ")
            .or_else(|| line.strip_prefix("* "))
            .or_else(|| line.strip_prefix("+ "))
            .unwrap_or(line)
            .trim();
        if cleaned.is_empty() || cleaned.starts_with("http://") || cleaned.starts_with("https://") {
            continue;
        }
        notes.push(truncate_note(cleaned));
        if notes.len() >= MAX_NOTES {
            break;
        }
    }
    notes
}

#[derive(Deserialize)]
struct GitHubReleaseResp {
    tag_name: Option<String>,
    name: Option<String>,
    html_url: Option<String>,
    body: Option<String>,
}

#[derive(Deserialize)]
struct GitHubTagCommit {
    sha: Option<String>,
}

#[derive(Deserialize)]
struct GitHubTagResp {
    name: Option<String>,
    commit: Option<GitHubTagCommit>,
}

#[derive(Deserialize)]
struct GitHubCommitDetail {
    message: Option<String>,
}

#[derive(Deserialize)]
struct GitHubCommitResp {
    sha: Option<String>,
    html_url: Option<String>,
    commit: Option<GitHubCommitDetail>,
}

fn extract_etag(resp: &reqwest::Response) -> Option<String> {
    resp.headers()
        .get(reqwest::header::ETAG)
        .and_then(|val| val.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= MAX_ETAG_BYTES)
        .map(str::to_owned)
}

fn matching_etag<'a>(prev: Option<&'a CachedUpstreamLatest>, url: &str) -> Option<&'a str> {
    let prev = prev?;
    if prev.etag_url.as_deref() == Some(url) {
        prev.etag.as_deref().filter(|s| !s.is_empty())
    } else {
        None
    }
}

async fn fetch_github_upstream_latest(
    api_base: &str,
    owner: &str,
    repo: &str,
    prev: Option<&CachedUpstreamLatest>,
) -> Result<CachedUpstreamLatest, String> {
    let client = github_install::http_client(WATCH_FETCH_TIMEOUT)?;
    let slug = format!("{owner}/{repo}");

    // 1. Try latest GitHub Release first (most upstream apps publish releases).
    let release_url = format!("{api_base}/repos/{owner}/{repo}/releases/latest");
    let mut rel_req = client
        .get(&release_url)
        .header("Accept", "application/vnd.github+json");
    if let Some(etag) = matching_etag(prev, &release_url) {
        rel_req = rel_req.header(reqwest::header::IF_NONE_MATCH, etag);
    }
    let rel_resp = rel_req
        .send()
        .await
        .map_err(|err| format!("Could not reach GitHub while checking {slug}: {err}"))?;

    if rel_resp.status() == reqwest::StatusCode::NOT_MODIFIED {
        if let Some(cached) = prev {
            return Ok(cached.clone());
        }
    }

    if rel_resp.status().is_success() {
        let etag = extract_etag(&rel_resp);
        let bytes = github_install::read_response_bounded(
            rel_resp,
            MAX_GITHUB_API_BYTES,
            "GitHub release response exceeds maximum size.",
            "Could not read GitHub release response",
        )
        .await?;
        let release: GitHubReleaseResp = serde_json::from_slice(&bytes)
            .map_err(|err| format!("Could not parse GitHub release metadata: {err}"))?;
        if let Some(tag) = release
            .tag_name
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
        {
            let release_name = release
                .name
                .map(|n| n.trim().to_owned())
                .filter(|n| !n.is_empty() && n != &tag);
            let encoded_tag = encode_url_path_segment(&tag);
            let html_url = sanitize_github_html_url(release.html_url).or_else(|| {
                Some(format!(
                    "https://github.com/{owner}/{repo}/releases/tag/{encoded_tag}"
                ))
            });
            let notes = release
                .body
                .as_deref()
                .map(parse_release_notes)
                .unwrap_or_default();
            return Ok(CachedUpstreamLatest {
                kind: WatchedRefKind::Release,
                ref_id: tag,
                release_name,
                release_url: html_url,
                short_commit: None,
                notes,
                etag_url: etag.as_ref().map(|_| release_url.clone()),
                etag,
            });
        }
    } else if rel_resp.status() == reqwest::StatusCode::FORBIDDEN
        || rel_resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS
    {
        return Err(
            "GitHub API rate limit reached while checking upstream; try again later.".into(),
        );
    } else if rel_resp.status() != reqwest::StatusCode::NOT_FOUND {
        return Err(format!(
            "GitHub returned HTTP {} while checking {slug}.",
            rel_resp.status().as_u16()
        ));
    }

    // 2. Fallback to most recent Git tag for repos that tag releases without GitHub Releases.
    let tags_url = format!("{api_base}/repos/{owner}/{repo}/tags?per_page=1");
    let mut tags_req = client
        .get(&tags_url)
        .header("Accept", "application/vnd.github+json");
    if let Some(etag) = matching_etag(prev, &tags_url) {
        tags_req = tags_req.header(reqwest::header::IF_NONE_MATCH, etag);
    }
    let tags_resp = tags_req
        .send()
        .await
        .map_err(|err| format!("Could not reach GitHub while checking tags for {slug}: {err}"))?;

    if tags_resp.status() == reqwest::StatusCode::NOT_MODIFIED {
        if let Some(cached) = prev {
            return Ok(cached.clone());
        }
    }

    if tags_resp.status().is_success() {
        let etag = extract_etag(&tags_resp);
        let bytes = github_install::read_response_bounded(
            tags_resp,
            MAX_GITHUB_API_BYTES,
            "GitHub tags response exceeds maximum size.",
            "Could not read GitHub tags response",
        )
        .await?;
        if let Ok(tags) = serde_json::from_slice::<Vec<GitHubTagResp>>(&bytes) {
            if let Some(first) = tags.into_iter().next() {
                if let Some(tag) = first
                    .name
                    .map(|t| t.trim().to_owned())
                    .filter(|t| !t.is_empty())
                {
                    let short_commit = first
                        .commit
                        .and_then(|c| c.sha)
                        .map(|s| short_sha(s.trim()))
                        .filter(|s| !s.is_empty());
                    let encoded_tag = encode_url_path_segment(&tag);
                    return Ok(CachedUpstreamLatest {
                        kind: WatchedRefKind::Tag,
                        ref_id: tag.clone(),
                        release_name: None,
                        release_url: Some(format!(
                            "https://github.com/{owner}/{repo}/releases/tag/{encoded_tag}"
                        )),
                        short_commit,
                        notes: Vec::new(),
                        etag_url: etag.as_ref().map(|_| tags_url.clone()),
                        etag,
                    });
                }
            }
        }
    } else if tags_resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(format!(
            "Repository {slug} was not found on GitHub (or is private)."
        ));
    } else if tags_resp.status() == reqwest::StatusCode::FORBIDDEN
        || tags_resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS
    {
        return Err(
            "GitHub API rate limit reached while checking upstream; try again later.".into(),
        );
    }

    // 3. Fallback to latest commits on the default branch.
    let commits_url = format!("{api_base}/repos/{owner}/{repo}/commits?per_page={MAX_NOTES}");
    let mut commits_req = client
        .get(&commits_url)
        .header("Accept", "application/vnd.github+json");
    if let Some(etag) = matching_etag(prev, &commits_url) {
        commits_req = commits_req.header(reqwest::header::IF_NONE_MATCH, etag);
    }
    let commits_resp = commits_req.send().await.map_err(|err| {
        format!("Could not reach GitHub while checking commits for {slug}: {err}")
    })?;

    if commits_resp.status() == reqwest::StatusCode::NOT_MODIFIED {
        if let Some(cached) = prev {
            return Ok(cached.clone());
        }
    }

    if commits_resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(format!(
            "Repository {slug} was not found on GitHub (or is private)."
        ));
    }
    if commits_resp.status() == reqwest::StatusCode::FORBIDDEN
        || commits_resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS
    {
        return Err(
            "GitHub API rate limit reached while checking upstream; try again later.".into(),
        );
    }
    if !commits_resp.status().is_success() {
        return Err(format!(
            "GitHub returned HTTP {} while checking commits for {slug}.",
            commits_resp.status().as_u16()
        ));
    }

    let etag = extract_etag(&commits_resp);
    let bytes = github_install::read_response_bounded(
        commits_resp,
        MAX_GITHUB_API_BYTES,
        "GitHub commits response exceeds maximum size.",
        "Could not read GitHub commits response",
    )
    .await?;
    let commits: Vec<GitHubCommitResp> = serde_json::from_slice(&bytes)
        .map_err(|err| format!("Could not parse GitHub commit metadata: {err}"))?;
    let Some(head) = commits.first() else {
        return Err(format!(
            "Repository {slug} has no releases, tags, or commits."
        ));
    };
    let sha = head
        .sha
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("Repository {slug} returned an empty commit SHA."))?
        .to_owned();
    let short = short_sha(&sha);
    let release_url = sanitize_github_html_url(head.html_url.clone())
        .or_else(|| Some(format!("https://github.com/{owner}/{repo}/commits")));
    let notes: Vec<String> = commits
        .iter()
        .filter_map(|c| {
            c.commit
                .as_ref()
                .and_then(|d| d.message.as_deref())
                .and_then(|m| m.lines().next())
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(truncate_note)
        })
        .take(MAX_NOTES)
        .collect();

    Ok(CachedUpstreamLatest {
        kind: WatchedRefKind::Commit,
        ref_id: sha,
        release_name: None,
        release_url,
        short_commit: Some(short),
        notes,
        etag_url: etag.as_ref().map(|_| commits_url),
        etag,
    })
}

/// A Compose wrapper may have its own release cadence. Only use the
/// entrypoint image when the repository matches the explicit upstream watch.
fn watched_image_version(store: &Store, project: &Project, slug: &str) -> Option<String> {
    if !project.manifest.is_compose() {
        return None;
    }
    let plan = crate::compose::compile_app_plan(
        &project.manifest,
        &store.source_path(&project.id).ok()?,
        &Default::default(),
        crate::compose::CompileMode::StaticValidation,
    )
    .ok()?;
    let images = crate::compose::image_sources(&plan);
    let image = images.get(&plan.entrypoint.service)?;
    let (path, tag) = image.split('@').next()?.rsplit_once(':')?;
    let repo = path
        .strip_prefix("ghcr.io/")
        .or_else(|| path.strip_prefix("docker.io/"))
        .unwrap_or(path);
    (repo.eq_ignore_ascii_case(slug)
        && tag.bytes().any(|b| b.is_ascii_digit())
        && !tag.contains('$'))
    .then(|| tag.to_owned())
}

/// GitHub `origin` of the project's linked folder, unless it is the watched
/// repository itself. Best-effort: a missing folder, Git or remote is `None`.
fn own_origin_repo(store: &Store, project: &Project, watched_slug: &str) -> Option<GitHubRepo> {
    let folder = development::linked_folder(store, &project.id)
        .ok()
        .flatten()
        .filter(|dir| dir.is_dir())?;
    let git_bin = git::find_git()?;
    if !is_standalone_git_root(&git_bin, &folder) {
        return None;
    }
    let url = git::run_text(&git_bin, &folder, &["remote", "get-url", "origin"]).ok()?;
    parse_git_remote_github_repo(&url)
        .filter(|repo| !repo.display_slug().eq_ignore_ascii_case(watched_slug))
}

fn evaluate_watched_status(
    store: &Store,
    project: &Project,
    watch: &mut WatchedUpstream,
    fetch_error: Option<String>,
    persist_if_changed: bool,
) -> Result<UpstreamStatus, String> {
    let mut dirty = false;
    let current_version = Some(project.manifest.metadata.version.clone());
    let origin = own_origin_repo(store, project, &watch.slug());
    let origin_repo = origin.as_ref().map(GitHubRepo::display_slug);
    let origin_repo_url = origin.as_ref().map(GitHubRepo::html_url);

    let Some(latest) = watch.cached_latest.clone() else {
        return Ok(UpstreamStatus {
            state: UpstreamState::UpToDate,
            mode: Some(UpstreamMode::Watch),
            repo: Some(watch.slug()),
            repo_url: Some(watch.html_url()),
            origin_repo,
            origin_repo_url,
            current_version,
            baseline_ref: watch.baseline_ref.clone(),
            fetch_error,
            ..UpstreamStatus::empty(UpstreamState::UpToDate)
        });
    };

    if watch.seed_on_first_fetch && watch.baseline_ref.is_none() {
        watch.baseline_ref = Some(latest.ref_id.clone());
        watch.seed_on_first_fetch = false;
        dirty = true;
    }

    let image_version = if matches!(latest.kind, WatchedRefKind::Release | WatchedRefKind::Tag) {
        watched_image_version(store, project, &watch.slug())
    } else {
        None
    };
    let version_matches = matches!(latest.kind, WatchedRefKind::Release | WatchedRefKind::Tag)
        && image_version
            .as_deref()
            .is_some_and(|v| normalize_version_str(v) == normalize_version_str(&latest.ref_id));

    let baseline_matches = watch.baseline_ref.as_deref() == Some(latest.ref_id.as_str());

    if !baseline_matches && version_matches {
        watch.baseline_ref = Some(latest.ref_id.clone());
        dirty = true;
    }

    if persist_if_changed && dirty {
        let _ = write_watch(store, watch);
    }

    let up_to_date = baseline_matches || version_matches;
    let state = if up_to_date {
        UpstreamState::UpToDate
    } else {
        UpstreamState::UpdateAvailable
    };

    let (upstream_version, upstream_commit, latest_ref) = match latest.kind {
        WatchedRefKind::Release | WatchedRefKind::Tag => (
            Some(latest.ref_id.clone()),
            latest.short_commit.clone(),
            Some(latest.ref_id.clone()),
        ),
        WatchedRefKind::Commit => {
            let short = latest
                .short_commit
                .clone()
                .unwrap_or_else(|| short_sha(&latest.ref_id));
            (None, Some(short.clone()), Some(short))
        }
    };

    let baseline_display = watch
        .baseline_ref
        .as_deref()
        .or(image_version.as_deref())
        .map(|b| {
            if latest.kind == WatchedRefKind::Commit && b.len() > 7 {
                short_sha(b)
            } else {
                b.to_owned()
            }
        });

    Ok(UpstreamStatus {
        state,
        channel: None,
        remote: None,
        update_branch: None,
        mode: Some(UpstreamMode::Watch),
        repo: Some(watch.slug()),
        repo_url: Some(watch.html_url()),
        origin_repo,
        origin_repo_url,
        branch: None,
        upstream_ref: None,
        local_commit: if latest.kind == WatchedRefKind::Commit {
            baseline_display.clone()
        } else {
            None
        },
        upstream_commit,
        ahead: 0,
        behind: if state == UpstreamState::UpdateAvailable {
            1
        } else {
            0
        },
        local_dirty: false,
        current_version,
        upstream_version,
        watched_ref_kind: Some(latest.kind),
        baseline_ref: baseline_display,
        latest_ref,
        release_name: latest.release_name,
        release_url: latest.release_url,
        notes: if state == UpstreamState::UpdateAvailable {
            latest.notes
        } else {
            Vec::new()
        },
        fetch_error,
        sources: Vec::new(),
    })
}

async fn check_watched_upstream_from_api_base(
    ctx: &AppContext,
    project: Project,
    mut watch: WatchedUpstream,
    force: bool,
    cooldown: Duration,
    allow_remote: bool,
    api_base: &str,
) -> Result<UpstreamStatus, String> {
    let key = watch_cooldown_key(&project.id, &watch.slug());
    let mut updated_cache = false;
    let should_remote = allow_remote
        && (should_fetch_watch_with_cooldown(&key, force, cooldown)
            || watch.cached_latest.is_none());
    let fetch_error = if should_remote {
        match fetch_github_upstream_latest(
            api_base,
            &watch.owner,
            &watch.repo,
            watch.cached_latest.as_ref(),
        )
        .await
        {
            Ok(latest) => {
                mark_watch_fetched(&key);
                if watch.cached_latest.as_ref() != Some(&latest) {
                    watch.cached_latest = Some(latest);
                    updated_cache = true;
                }
                None
            }
            Err(err) => Some(err),
        }
    } else {
        None
    };

    let store = ctx.store();
    tokio::task::spawn_blocking(move || {
        if updated_cache {
            let _ = write_watch(&store, &watch);
        }
        evaluate_watched_status(&store, &project, &mut watch, fetch_error, true)
    })
    .await
    .map_err(|_| "Reading watched upstream status was interrupted.".to_owned())?
}

/// Best-effort helper invoked during `import_github_repo` when the user opts
/// into watching the upstream GitHub repository.
pub(crate) async fn seed_watch_from_api_base(
    ctx: &AppContext,
    project_id: &str,
    repo: &GitHubRepo,
    api_base: &str,
) -> Result<UpstreamStatus, String> {
    watch_project_upstream_from_api_base(ctx, project_id, &repo.display_slug(), true, api_base)
        .await
}

/// Configures a Pocket to watch a public GitHub repository for upstream
/// releases, tags, or commits.
pub async fn watch_project_upstream(
    ctx: &AppContext,
    project_id: &str,
    source: &str,
) -> Result<UpstreamStatus, String> {
    watch_project_upstream_from_api_base(ctx, project_id, source, false, GITHUB_API_BASE).await
}

async fn watch_project_upstream_from_api_base(
    ctx: &AppContext,
    project_id: &str,
    source: &str,
    seed_current: bool,
    api_base: &str,
) -> Result<UpstreamStatus, String> {
    let repo = github_install::parse_github_repo(source)?;
    let store = ctx.store();
    let pid = project_id.to_owned();
    let slug = repo.display_slug();
    let (project, image_version) = tokio::task::spawn_blocking(move || {
        let project = store.load(&pid)?;
        let version = watched_image_version(&store, &project, &slug);
        Ok::<_, String>((project, version))
    })
    .await
    .map_err(|_| "Loading the Pocket was interrupted.".to_owned())??;

    let fetched = fetch_github_upstream_latest(api_base, &repo.owner, &repo.repo, None).await;
    let (latest, fetch_error) = match fetched {
        Ok(latest) => {
            mark_watch_fetched(&watch_cooldown_key(&project.id, &repo.display_slug()));
            (Some(latest), None)
        }
        Err(err) if !seed_current => return Err(err),
        Err(err) => (None, Some(err)),
    };

    let (baseline_ref, seed_on_first_fetch) = match (&latest, seed_current) {
        (Some(latest), true) => (Some(latest.ref_id.clone()), false),
        (None, true) => (None, true),
        (Some(latest), false) => {
            let is_versioned_ref =
                matches!(latest.kind, WatchedRefKind::Release | WatchedRefKind::Tag);
            let image_differs = is_versioned_ref
                && image_version.as_deref().is_some_and(|v| {
                    normalize_version_str(v) != normalize_version_str(&latest.ref_id)
                });
            if image_differs {
                (None, false)
            } else {
                (Some(latest.ref_id.clone()), false)
            }
        }
        (None, false) => (None, false),
    };

    let mut watch = WatchedUpstream {
        version: 1,
        project_id: project.id.clone(),
        owner: repo.owner.clone(),
        repo: repo.repo.clone(),
        baseline_ref,
        seed_on_first_fetch,
        cached_latest: latest,
    };

    let store = ctx.store();
    tokio::task::spawn_blocking(move || {
        write_watch(&store, &watch)?;
        let mut status = evaluate_watched_status(&store, &project, &mut watch, fetch_error, false)?;
        hydrate_cached_sources(&store, &project, &mut status);
        Ok(status)
    })
    .await
    .map_err(|_| "Saving the upstream watch was interrupted.".to_owned())?
}

/// Removes any watched upstream GitHub repository from a Pocket.
pub fn unwatch_project_upstream(ctx: &AppContext, project_id: &str) -> Result<(), String> {
    clear_watch_cooldown(project_id);
    delete_watch(&ctx.store(), project_id)
}

/// Marks the currently cached upstream release/tag/commit as applied so the
/// Pocket returns to `UpToDate` (useful when the user upgraded via their coding
/// tool without changing `metadata.version` in `pocket.yaml`).
pub fn acknowledge_project_upstream(
    ctx: &AppContext,
    project_id: &str,
) -> Result<UpstreamStatus, String> {
    let store = ctx.store();
    let project = store.load(project_id)?;
    let mut watch = read_watch(&store, &project.id)?
        .ok_or("This Pocket is not watching an upstream repository.")?;
    if let Some(latest) = &watch.cached_latest {
        watch.baseline_ref = Some(latest.ref_id.clone());
        watch.seed_on_first_fetch = false;
        write_watch(&store, &watch)?;
    }
    let mut status = evaluate_watched_status(&store, &project, &mut watch, None, false)?;
    hydrate_cached_sources(&store, &project, &mut status);
    Ok(status)
}

fn hydrate_cached_sources(store: &Store, project: &Project, status: &mut UpstreamStatus) {
    let folder = development::linked_folder(store, &project.id)
        .ok()
        .flatten()
        .filter(|d| d.is_dir());
    let live_sources = read_live_sources(folder.as_deref(), &project.manifest.sources);
    if !live_sources.is_empty() {
        let cache = read_source_cache(store, &project.id).unwrap_or_else(|_| SourceWatchCache {
            version: 1,
            project_id: project.id.clone(),
            entries: BTreeMap::new(),
        });
        status.sources = live_sources
            .iter()
            .map(|(name, spec)| {
                let cached = cache.entries.get(name).filter(|c| c.matches_spec(spec));
                evaluate_source_status(name, spec, cached, None)
            })
            .collect();
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CachedSourceCheck {
    repo: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pinned_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pinned_tag: Option<String>,
    kind: WatchedRefKind,
    latest_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    latest_commit: Option<String>,
    #[serde(default)]
    behind: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compare_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    release_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    release_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    notes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unpinned_baseline: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    etag_url: Option<String>,
}

impl CachedSourceCheck {
    fn matches_spec(&self, spec: &SourceSpec) -> bool {
        self.repo == spec.repo
            && self.branch == spec.branch
            && self.pinned_commit == spec.commit
            && self.pinned_tag == spec.tag
    }

    fn as_watched_latest(&self) -> CachedUpstreamLatest {
        CachedUpstreamLatest {
            kind: self.kind,
            ref_id: self
                .latest_commit
                .clone()
                .unwrap_or_else(|| self.latest_ref.clone()),
            release_name: self.release_name.clone(),
            release_url: self.release_url.clone(),
            short_commit: self.latest_commit.as_deref().map(short_sha),
            notes: self.notes.clone(),
            etag: self.etag.clone(),
            etag_url: self.etag_url.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SourceWatchCache {
    version: u8,
    project_id: String,
    #[serde(default)]
    entries: BTreeMap<String, CachedSourceCheck>,
}

#[derive(Deserialize)]
struct GitHubCompareResp {
    #[serde(default)]
    ahead_by: Option<u32>,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    commits: Vec<GitHubCommitResp>,
    #[serde(default)]
    base_commit: Option<GitHubCommitResp>,
}

fn source_cache_path(store: &Store, id: &str) -> Result<PathBuf, String> {
    store.load(id)?;
    Ok(store.source_path(id)?.with_file_name(SOURCE_WATCH_FILE))
}

fn read_source_cache(store: &Store, id: &str) -> Result<SourceWatchCache, String> {
    let path = source_cache_path(store, id)?;
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SourceWatchCache {
                version: 1,
                project_id: id.to_owned(),
                entries: BTreeMap::new(),
            });
        }
        Err(error) => {
            return Err(format!("The source watch cache could not be read: {error}"));
        }
    };
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || metadata.len() > MAX_SOURCE_WATCH_BYTES
    {
        return Err("The source watch cache must be a bounded regular file.".into());
    }
    let mut bytes = Vec::new();
    std::fs::File::open(&path)
        .and_then(|file| {
            file.take(MAX_SOURCE_WATCH_BYTES + 1)
                .read_to_end(&mut bytes)
        })
        .map_err(|error| format!("The source watch cache could not be read: {error}"))?;
    if bytes.len() as u64 > MAX_SOURCE_WATCH_BYTES {
        return Err("The source watch cache is too large.".into());
    }
    let cache: SourceWatchCache = serde_json::from_slice(&bytes)
        .map_err(|error| format!("The source watch cache is invalid: {error}"))?;
    if cache.version != 1 || cache.project_id != id {
        return Err("The source watch cache has an unsupported version or project.".into());
    }
    Ok(cache)
}

fn write_source_cache(store: &Store, cache: &SourceWatchCache) -> Result<(), String> {
    let path = source_cache_path(store, &cache.project_id)?;
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err("The source watch cache must be a regular file.".into());
        }
    }
    let staging = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
    let bytes = serde_json::to_vec_pretty(cache).map_err(|error| error.to_string())?;
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&staging)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&staging, &path)
    })();
    if let Err(error) = result {
        let _ = std::fs::remove_file(staging);
        return Err(format!(
            "The source watch cache could not be saved: {error}"
        ));
    }
    Ok(())
}

/// Reads `sources` from the linked folder's `pocket.yaml` when available so
/// edits in the user's coding tool are picked up immediately without waiting
/// for a snapshot sync.
fn read_live_sources(
    folder: Option<&Path>,
    fallback: &BTreeMap<String, SourceSpec>,
) -> BTreeMap<String, SourceSpec> {
    let Some(dir) = folder else {
        return fallback.clone();
    };
    let manifest_path = dir.join("pocket.yaml");
    let Ok(meta) = std::fs::symlink_metadata(&manifest_path) else {
        return fallback.clone();
    };
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_ROOT_FILE_BYTES as u64 {
        return fallback.clone();
    }
    let mut bytes = Vec::new();
    let Ok(_) = std::fs::File::open(&manifest_path).and_then(|file| {
        file.take((MAX_ROOT_FILE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
    }) else {
        return fallback.clone();
    };
    if bytes.len() > MAX_ROOT_FILE_BYTES {
        return fallback.clone();
    }
    let Ok(yaml) = String::from_utf8(bytes) else {
        return fallback.clone();
    };
    match manifest::parse_manifest(&yaml) {
        Ok(parsed) => parsed.sources,
        Err(_) => fallback.clone(),
    }
}

fn encode_branch_path(branch: &str) -> String {
    branch
        .split('/')
        .map(encode_url_path_segment)
        .collect::<Vec<_>>()
        .join("/")
}

fn source_cooldown_key(project_id: &str, name: &str, spec: &SourceSpec) -> String {
    format!(
        "{project_id}::source::{name}::{}::{}::{}::{}",
        spec.repo,
        spec.branch.as_deref().unwrap_or(""),
        spec.commit.as_deref().unwrap_or(""),
        spec.tag.as_deref().unwrap_or(""),
    )
}

fn commit_subject_line(commit: &GitHubCommitResp) -> Option<String> {
    commit
        .commit
        .as_ref()
        .and_then(|d| d.message.as_deref())
        .and_then(|m| m.lines().next())
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(truncate_note)
}

async fn fetch_source_upstream(
    api_base: &str,
    spec: &SourceSpec,
    prev: Option<&CachedSourceCheck>,
) -> Result<CachedSourceCheck, String> {
    let parsed_repo = github_install::parse_github_repo(&spec.repo)?;
    let owner = parsed_repo.owner.as_str();
    let repo = parsed_repo.repo.as_str();
    let slug = format!("{owner}/{repo}");

    // 1. Pinned commit: compare pinned_commit...<branch-or-HEAD>.
    if let Some(pinned_commit) = spec.commit.as_deref() {
        let client = github_install::http_client(WATCH_FETCH_TIMEOUT)?;
        let target_head = spec.branch.as_deref().unwrap_or("HEAD");
        let encoded_base = encode_url_path_segment(pinned_commit);
        let encoded_head = encode_branch_path(target_head);
        let compare_api_url =
            format!("{api_base}/repos/{owner}/{repo}/compare/{encoded_base}...{encoded_head}");
        let mut req = client
            .get(&compare_api_url)
            .header("Accept", "application/vnd.github+json");
        if let Some(prev_entry) = prev {
            if prev_entry.etag_url.as_deref() == Some(compare_api_url.as_str()) {
                if let Some(etag) = prev_entry.etag.as_deref().filter(|s| !s.is_empty()) {
                    req = req.header(reqwest::header::IF_NONE_MATCH, etag);
                }
            }
        }
        let resp = req
            .send()
            .await
            .map_err(|err| format!("Could not reach GitHub while checking {slug}: {err}"))?;
        if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
            if let Some(cached) = prev {
                return Ok(cached.clone());
            }
        }
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(format!(
                "Pinned commit {} or ref {target_head} was not found in {slug} (or repository is private).",
                short_sha(pinned_commit)
            ));
        }
        if resp.status() == reqwest::StatusCode::FORBIDDEN
            || resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS
        {
            return Err(format!(
                "GitHub API rate limit reached while checking {slug}; try again later."
            ));
        }
        if !resp.status().is_success() {
            return Err(format!(
                "GitHub returned HTTP {} while checking {slug}.",
                resp.status().as_u16()
            ));
        }

        let etag = extract_etag(&resp);
        let bytes = github_install::read_response_bounded(
            resp,
            MAX_GITHUB_API_BYTES,
            "GitHub compare response exceeds maximum size.",
            "Could not read GitHub compare response",
        )
        .await?;
        let compare: GitHubCompareResp = serde_json::from_slice(&bytes)
            .map_err(|err| format!("Could not parse GitHub compare metadata: {err}"))?;

        let behind = compare.ahead_by.unwrap_or(0);
        let latest_commit = if behind > 0 {
            compare
                .commits
                .last()
                .and_then(|c| c.sha.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        } else {
            compare
                .base_commit
                .as_ref()
                .and_then(|c| c.sha.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| Some(pinned_commit.to_owned()))
        };
        let latest_ref = latest_commit
            .as_deref()
            .map(short_sha)
            .unwrap_or_else(|| short_sha(pinned_commit));
        let notes: Vec<String> = if behind > 0 {
            compare
                .commits
                .iter()
                .rev()
                .filter_map(commit_subject_line)
                .take(MAX_NOTES)
                .collect()
        } else {
            Vec::new()
        };
        let compare_url = if behind > 0 {
            sanitize_github_html_url(compare.html_url).or_else(|| {
                Some(format!(
                    "https://github.com/{owner}/{repo}/compare/{encoded_base}...{encoded_head}"
                ))
            })
        } else {
            None
        };

        return Ok(CachedSourceCheck {
            repo: spec.repo.clone(),
            branch: spec.branch.clone(),
            pinned_commit: spec.commit.clone(),
            pinned_tag: None,
            kind: WatchedRefKind::Commit,
            latest_ref,
            latest_commit,
            behind,
            compare_url,
            release_name: None,
            release_url: None,
            notes,
            unpinned_baseline: None,
            etag_url: etag.as_ref().map(|_| compare_api_url),
            etag,
        });
    }

    // 2. Pinned tag: track latest GitHub Release (falling back to latest Git tag).
    if let Some(pinned_tag) = spec.tag.as_deref() {
        let prev_latest = prev.map(CachedSourceCheck::as_watched_latest);
        let latest =
            fetch_github_upstream_latest(api_base, owner, repo, prev_latest.as_ref()).await?;
        let matches = normalize_version_str(pinned_tag) == normalize_version_str(&latest.ref_id);
        let behind = if matches { 0 } else { 1 };
        let compare_url = if matches {
            None
        } else {
            Some(format!(
                "https://github.com/{owner}/{repo}/compare/{}...{}",
                encode_url_path_segment(pinned_tag),
                encode_url_path_segment(&latest.ref_id)
            ))
        };
        return Ok(CachedSourceCheck {
            repo: spec.repo.clone(),
            branch: spec.branch.clone(),
            pinned_commit: None,
            pinned_tag: spec.tag.clone(),
            kind: latest.kind,
            latest_ref: latest.ref_id.clone(),
            latest_commit: latest.short_commit,
            behind,
            compare_url,
            release_name: latest.release_name,
            release_url: latest.release_url,
            notes: if matches { Vec::new() } else { latest.notes },
            unpinned_baseline: None,
            etag: latest.etag,
            etag_url: latest.etag_url,
        });
    }

    // 3. Unpinned with explicit branch: poll latest commits on that branch.
    if let Some(branch) = spec.branch.as_deref() {
        let client = github_install::http_client(WATCH_FETCH_TIMEOUT)?;
        let encoded_branch = encode_url_path_segment(branch);
        let commits_url = format!(
            "{api_base}/repos/{owner}/{repo}/commits?sha={encoded_branch}&per_page={MAX_NOTES}"
        );
        let mut req = client
            .get(&commits_url)
            .header("Accept", "application/vnd.github+json");
        if let Some(prev_entry) = prev {
            if prev_entry.etag_url.as_deref() == Some(commits_url.as_str()) {
                if let Some(etag) = prev_entry.etag.as_deref().filter(|s| !s.is_empty()) {
                    req = req.header(reqwest::header::IF_NONE_MATCH, etag);
                }
            }
        }
        let resp = req
            .send()
            .await
            .map_err(|err| format!("Could not reach GitHub while checking {slug}: {err}"))?;
        if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
            if let Some(cached) = prev {
                return Ok(cached.clone());
            }
        }
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(format!(
                "Branch {branch} was not found in {slug} (or repository is private)."
            ));
        }
        if resp.status() == reqwest::StatusCode::FORBIDDEN
            || resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS
        {
            return Err(format!(
                "GitHub API rate limit reached while checking {slug}; try again later."
            ));
        }
        if !resp.status().is_success() {
            return Err(format!(
                "GitHub returned HTTP {} while checking {slug}.",
                resp.status().as_u16()
            ));
        }

        let etag = extract_etag(&resp);
        let bytes = github_install::read_response_bounded(
            resp,
            MAX_GITHUB_API_BYTES,
            "GitHub commits response exceeds maximum size.",
            "Could not read GitHub commits response",
        )
        .await?;
        let commits: Vec<GitHubCommitResp> = serde_json::from_slice(&bytes)
            .map_err(|err| format!("Could not parse GitHub commit metadata: {err}"))?;
        let Some(head) = commits.first() else {
            return Err(format!("Repository {slug} branch {branch} has no commits."));
        };
        let head_sha = head
            .sha
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("Repository {slug} returned an empty commit SHA."))?
            .to_owned();
        let baseline = prev
            .and_then(|p| p.unpinned_baseline.clone())
            .unwrap_or_else(|| head_sha.clone());
        let (behind, notes, compare_url) = if baseline == head_sha {
            (0, Vec::new(), None)
        } else {
            let mut new_notes = Vec::new();
            let mut count: u32 = 0;
            for c in &commits {
                if c.sha.as_deref().map(str::trim) == Some(baseline.as_str()) {
                    break;
                }
                count = count.saturating_add(1);
                if let Some(line) = commit_subject_line(c) {
                    new_notes.push(line);
                }
            }
            let diff_url = format!(
                "https://github.com/{owner}/{repo}/compare/{}...{}",
                short_sha(&baseline),
                short_sha(&head_sha)
            );
            (count.max(1), new_notes, Some(diff_url))
        };
        return Ok(CachedSourceCheck {
            repo: spec.repo.clone(),
            branch: spec.branch.clone(),
            pinned_commit: None,
            pinned_tag: None,
            kind: WatchedRefKind::Commit,
            latest_ref: short_sha(&head_sha),
            latest_commit: Some(head_sha),
            behind,
            compare_url,
            release_name: None,
            release_url: sanitize_github_html_url(head.html_url.clone()),
            notes,
            unpinned_baseline: Some(baseline),
            etag_url: etag.as_ref().map(|_| commits_url),
            etag,
        });
    }

    // 4. Unpinned without branch: poll releases -> tags -> default branch commits.
    let prev_latest = prev.map(CachedSourceCheck::as_watched_latest);
    let latest = fetch_github_upstream_latest(api_base, owner, repo, prev_latest.as_ref()).await?;
    let baseline = prev
        .and_then(|p| p.unpinned_baseline.clone())
        .unwrap_or_else(|| latest.ref_id.clone());
    let matches = baseline == latest.ref_id;
    let latest_display = if latest.kind == WatchedRefKind::Commit {
        latest
            .short_commit
            .clone()
            .unwrap_or_else(|| short_sha(&latest.ref_id))
    } else {
        latest.ref_id.clone()
    };
    let compare_url = if matches {
        None
    } else {
        Some(format!(
            "https://github.com/{owner}/{repo}/compare/{}...{}",
            encode_url_path_segment(&baseline),
            encode_url_path_segment(&latest.ref_id)
        ))
    };
    Ok(CachedSourceCheck {
        repo: spec.repo.clone(),
        branch: None,
        pinned_commit: None,
        pinned_tag: None,
        kind: latest.kind,
        latest_ref: latest_display,
        latest_commit: if latest.kind == WatchedRefKind::Commit {
            Some(latest.ref_id)
        } else {
            latest.short_commit
        },
        behind: if matches { 0 } else { 1 },
        compare_url,
        release_name: latest.release_name,
        release_url: latest.release_url,
        notes: if matches { Vec::new() } else { latest.notes },
        unpinned_baseline: Some(baseline),
        etag: latest.etag,
        etag_url: latest.etag_url,
    })
}

fn evaluate_source_status(
    name: &str,
    spec: &SourceSpec,
    cached: Option<&CachedSourceCheck>,
    fetch_error: Option<String>,
) -> SourceUpstreamStatus {
    let repo_url = format!("https://github.com/{}", spec.repo);
    let pinned_ref = spec
        .commit
        .as_deref()
        .map(short_sha)
        .or_else(|| spec.tag.clone())
        .or_else(|| {
            cached
                .and_then(|c| c.unpinned_baseline.as_deref())
                .map(|b| {
                    if cached.is_some_and(|c| c.kind == WatchedRefKind::Commit) && b.len() > 7 {
                        short_sha(b)
                    } else {
                        b.to_owned()
                    }
                })
        });
    let Some(c) = cached else {
        return SourceUpstreamStatus {
            name: name.to_owned(),
            repo: spec.repo.clone(),
            repo_url,
            branch: spec.branch.clone(),
            state: UpstreamState::UpToDate,
            tracked_kind: spec
                .commit
                .as_ref()
                .map(|_| WatchedRefKind::Commit)
                .or_else(|| spec.tag.as_ref().map(|_| WatchedRefKind::Tag)),
            pinned_ref,
            pinned_commit: spec.commit.clone(),
            latest_ref: None,
            latest_commit: None,
            behind: 0,
            compare_url: None,
            release_name: None,
            release_url: None,
            build_arg: spec.build_arg.clone(),
            notes: Vec::new(),
            fetch_error,
        };
    };

    let state = if c.behind > 0 {
        UpstreamState::UpdateAvailable
    } else {
        UpstreamState::UpToDate
    };
    SourceUpstreamStatus {
        name: name.to_owned(),
        repo: spec.repo.clone(),
        repo_url,
        branch: spec.branch.clone(),
        state,
        tracked_kind: Some(c.kind),
        pinned_ref,
        pinned_commit: spec.commit.clone(),
        latest_ref: Some(c.latest_ref.clone()),
        latest_commit: c.latest_commit.clone(),
        behind: c.behind,
        compare_url: if state == UpstreamState::UpdateAvailable {
            c.compare_url.clone()
        } else {
            None
        },
        release_name: c.release_name.clone(),
        release_url: c.release_url.clone(),
        build_arg: spec.build_arg.clone(),
        notes: if state == UpstreamState::UpdateAvailable {
            c.notes.clone()
        } else {
            Vec::new()
        },
        fetch_error,
    }
}

async fn check_manifest_sources(
    ctx: &AppContext,
    project_id: &str,
    sources: &BTreeMap<String, SourceSpec>,
    force: bool,
    cooldown: Duration,
    allow_remote: bool,
    api_base: &str,
) -> Vec<SourceUpstreamStatus> {
    if sources.is_empty() {
        return Vec::new();
    }

    let store = ctx.store();
    let pid = project_id.to_owned();
    let mut cache = tokio::task::spawn_blocking(move || read_source_cache(&store, &pid))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_else(|| SourceWatchCache {
            version: 1,
            project_id: project_id.to_owned(),
            entries: BTreeMap::new(),
        });

    let mut cache_dirty = false;
    let initial_len = cache.entries.len();
    cache.entries.retain(|k, _| sources.contains_key(k));
    if cache.entries.len() != initial_len {
        cache_dirty = true;
    }

    let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_SOURCE_CHECKS));
    let mut join_set = tokio::task::JoinSet::new();

    for (name, spec) in sources {
        let name = name.clone();
        let spec = spec.clone();
        let pid = project_id.to_owned();
        let api_base = api_base.to_owned();
        let prev = cache
            .entries
            .get(&name)
            .filter(|c| c.matches_spec(&spec))
            .cloned();
        let key = source_cooldown_key(&pid, &name, &spec);
        let should_remote = allow_remote
            && (should_fetch_watch_with_cooldown(&key, force, cooldown) || prev.is_none());
        let sem = semaphore.clone();

        join_set.spawn(async move {
            if !should_remote {
                return (name, spec, prev, false, None);
            }
            let Ok(_permit) = sem.acquire_owned().await else {
                return (name, spec, prev, false, None);
            };
            match fetch_source_upstream(&api_base, &spec, prev.as_ref()).await {
                Ok(fresh) => {
                    mark_watch_fetched(&key);
                    let changed = prev.as_ref() != Some(&fresh);
                    (name, spec, Some(fresh), changed, None)
                }
                Err(err) => (name, spec, prev, false, Some(err)),
            }
        });
    }

    let mut statuses: BTreeMap<String, SourceUpstreamStatus> = BTreeMap::new();
    while let Some(joined) = join_set.join_next().await {
        if let Ok((name, spec, cached_opt, changed, fetch_error)) = joined {
            let status = evaluate_source_status(&name, &spec, cached_opt.as_ref(), fetch_error);
            if let Some(entry) = cached_opt {
                if changed || !cache.entries.contains_key(&name) {
                    cache.entries.insert(name.clone(), entry);
                    cache_dirty = true;
                }
            }
            statuses.insert(name, status);
        }
    }

    if cache_dirty {
        let store = ctx.store();
        let _ = tokio::task::spawn_blocking(move || write_source_cache(&store, &cache)).await;
    }

    statuses.into_values().collect()
}

/// Checks whether a Pocket's upstream Git remote, watched GitHub repository, or
/// declared `pocket.yaml` `sources` have newer updates.
///
/// Uses a 5-minute cooldown for remote checks unless `force` is true, while
/// always inspecting local state fresh so edits in the user's coding tool show
/// up immediately.
pub async fn check_project_upstream(
    ctx: &AppContext,
    project_id: &str,
    force: bool,
) -> Result<UpstreamStatus, String> {
    check_project_upstream_from_api_base(ctx, project_id, force, GITHUB_API_BASE).await
}

async fn check_project_upstream_from_api_base(
    ctx: &AppContext,
    project_id: &str,
    force: bool,
    api_base: &str,
) -> Result<UpstreamStatus, String> {
    check_project_upstream_inner(ctx, project_id, force, FETCH_COOLDOWN, true, api_base).await
}

async fn check_project_upstream_inner(
    ctx: &AppContext,
    project_id: &str,
    force: bool,
    cooldown: Duration,
    allow_remote: bool,
    api_base: &str,
) -> Result<UpstreamStatus, String> {
    let store = ctx.store();
    let pid = project_id.to_owned();
    let (project, folder, git_bin, git_remote, watched, live_sources) =
        tokio::task::spawn_blocking(move || {
            let project = store.load(&pid)?;
            let watched = read_watch(&store, &project.id)?;
            let folder =
                development::linked_folder(&store, &project.id)?.filter(|dir| dir.is_dir());
            let live_sources = read_live_sources(folder.as_deref(), &project.manifest.sources);
            let Some(folder) = folder else {
                return Ok::<_, String>((project, None, None, None, watched, live_sources));
            };
            let Some(git_bin) = git::find_git() else {
                return Ok((project, Some(folder), None, None, watched, live_sources));
            };
            let git_remote = select_git_remote(&git_bin, &folder)
                .filter(|_| watched.is_none())
                .map(|(name, url)| git_tracking(&git_bin, &folder, name, &url))
                .transpose()?;
            Ok((
                project,
                Some(folder),
                Some(git_bin),
                git_remote,
                watched,
                live_sources,
            ))
        })
        .await
        .map_err(|_| "Checking upstream updates was interrupted.".to_owned())??;

    let is_linked = folder.is_some();
    let pid = project.id.clone();

    let primary_future = async {
        // Explicit watched upstream repo takes precedence over Git remotes so
        // publishing a wrapper Pocket to your own GitHub repo (`origin`) never
        // disables upstream release notifications.
        if let Some(watch) = watched {
            return check_watched_upstream_from_api_base(
                ctx,
                project,
                watch,
                force,
                cooldown,
                allow_remote,
                api_base,
            )
            .await;
        }

        if let (Some(tracking), Some(folder), Some(git_bin)) = (git_remote, folder, git_bin) {
            let remote_name = tracking.remote;
            if let Some(repo) = &tracking.stable {
                let target = match stable_target(
                    &git_bin,
                    &folder,
                    repo,
                    api_base,
                    allow_remote,
                    force,
                    cooldown,
                )
                .await
                {
                    Ok(target) => target,
                    Err(err) => {
                        return Ok(UpstreamStatus {
                            mode: Some(UpstreamMode::Git),
                            channel: Some(UpdateChannel::Stable),
                            repo: Some(repo.display_slug()),
                            repo_url: Some(repo.html_url()),
                            current_version: Some(project.manifest.metadata.version.clone()),
                            fetch_error: Some(err),
                            ..UpstreamStatus::empty(UpstreamState::UpToDate)
                        })
                    }
                };
                return tokio::task::spawn_blocking(move || {
                    inspect_local_upstream(
                        &git_bin,
                        &folder,
                        &project,
                        None,
                        Some(target),
                        tracking,
                    )
                })
                .await
                .map_err(|_| "Reading the stable release was interrupted.".to_owned())?;
            }
            let fetch_error = if allow_remote
                && should_fetch_with_cooldown(&folder, remote_name, force, cooldown)
            {
                tracking.fetch_commits(&git_bin, &folder).await.err()
            } else {
                None
            };

            return tokio::task::spawn_blocking(move || {
                inspect_local_upstream(&git_bin, &folder, &project, fetch_error, None, tracking)
            })
            .await
            .map_err(|_| "Reading upstream status was interrupted.".to_owned())?;
        }

        if !is_linked {
            return Ok(UpstreamStatus::empty(UpstreamState::Unlinked));
        }

        Ok(UpstreamStatus::empty(UpstreamState::NoRemote))
    };

    let sources_future = check_manifest_sources(
        ctx,
        &pid,
        &live_sources,
        force,
        cooldown,
        allow_remote,
        api_base,
    );

    let (primary_res, source_statuses) = tokio::join!(primary_future, sources_future);
    let mut status = primary_res?;
    status.sources = source_statuses;
    Ok(status)
}

/// Checks all linked Pockets (and any Pocket declaring `sources` in
/// `pocket.yaml`) and returns a compact status map keyed by project ID.
///
/// Designed for quiet background polling: enforces a 4-hour remote cooldown
/// unless `force` is true, bounds concurrency, respects
/// `POCKETS_DISABLE_UPDATE_CHECKS`, and never fails the whole batch when a
/// single project is offline.
pub async fn check_all_projects_upstream(
    ctx: &AppContext,
    force: bool,
) -> Result<HashMap<String, UpstreamSummary>, String> {
    check_all_projects_upstream_from_api_base(
        ctx,
        force,
        !background_checks_disabled(),
        GITHUB_API_BASE,
    )
    .await
}

async fn check_all_projects_upstream_from_api_base(
    ctx: &AppContext,
    force: bool,
    allow_remote: bool,
    api_base: &str,
) -> Result<HashMap<String, UpstreamSummary>, String> {
    let store = ctx.store();
    let project_ids: Vec<String> = tokio::task::spawn_blocking(move || {
        let projects = store.list()?;
        let mut ids = Vec::new();
        for project in projects {
            let is_linked = development::linked_folder(&store, &project.id)
                .ok()
                .flatten()
                .is_some_and(|dir| dir.is_dir());
            if is_linked || !project.manifest.sources.is_empty() {
                ids.push(project.id);
            }
        }
        Ok::<_, String>(ids)
    })
    .await
    .map_err(|_| "Listing Pockets for upstream checks was interrupted.".to_owned())??;

    let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(
        MAX_CONCURRENT_BACKGROUND_CHECKS,
    ));
    let mut join_set = tokio::task::JoinSet::new();
    for pid in project_ids {
        let ctx = ctx.clone();
        let api_base = api_base.to_owned();
        let sem = semaphore.clone();
        join_set.spawn(async move {
            let Ok(_permit) = sem.acquire_owned().await else {
                return (pid, None);
            };
            let result = check_project_upstream_inner(
                &ctx,
                &pid,
                force,
                BACKGROUND_FETCH_COOLDOWN,
                allow_remote,
                &api_base,
            )
            .await
            .ok();
            (pid, result)
        });
    }

    let mut summaries = HashMap::new();
    while let Some(joined) = join_set.join_next().await {
        if let Ok((pid, Some(status))) = joined {
            if !matches!(
                status.state,
                UpstreamState::Unlinked | UpstreamState::NoRemote
            ) || !status.sources.is_empty()
            {
                summaries.insert(pid, UpstreamSummary::from_status(&status));
            }
        }
    }
    Ok(summaries)
}

fn validate_upstream_tree(
    git_bin: &Path,
    folder: &Path,
    project: &Project,
    upstream_ref: &str,
) -> Result<(), String> {
    let yaml = git_show_text(git_bin, folder, &format!("{upstream_ref}:pocket.yaml"))
        .ok_or("The upstream update is missing a valid UTF-8 pocket.yaml at the root.")?;
    let upstream_manifest = manifest::parse_manifest(&yaml)
        .map_err(|err| format!("The upstream pocket.yaml is invalid: {err}"))?;
    upstream_manifest.validate_host().map_err(|err| {
        format!("The upstream update does not support this computer's architecture: {err}")
    })?;
    source::enforce_storage_pinned(project, &upstream_manifest)?;

    if !upstream_manifest.requires_root_containerfile() {
        if let Some(compose) = upstream_manifest
            .v2
            .as_ref()
            .and_then(|v2| v2.compose.as_ref())
        {
            let compose_text =
                git_show_text(git_bin, folder, &format!("{upstream_ref}:{}", compose.file))
                    .ok_or_else(|| {
                        format!(
                            "The upstream update is missing {} declared in pocket.yaml.",
                            compose.file
                        )
                    })?;
            if compose_text.trim().is_empty() {
                return Err(format!(
                    "The upstream update has an empty {}.",
                    compose.file
                ));
            }
            crate::compose::parse_bounded_yaml_str(&compose_text, &compose.file)
                .map_err(|err| format!("The upstream {} is invalid: {err}", compose.file))?;
        }
        return Ok(());
    }

    let containerfile = git_show_text(git_bin, folder, &format!("{upstream_ref}:Containerfile"))
        .ok_or("The upstream update is missing Containerfile at the root.")?;
    if containerfile.trim().is_empty() {
        return Err("The upstream update has an empty Containerfile.".into());
    }
    if crate::pocketize::is_placeholder_containerfile(&containerfile) {
        return Err(
            "The upstream update still contains the unadapted Pockets placeholder Containerfile."
                .into(),
        );
    }
    Ok(())
}

fn allocate_backup_branch(
    git_bin: &Path,
    folder: &Path,
    short_sha: &str,
) -> Result<String, String> {
    let base = format!("pockets-backup-{short_sha}");
    if git::run(
        git_bin,
        folder,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{base}"),
        ],
    )
    .is_err()
    {
        return Ok(base);
    }
    for n in 2..=100 {
        let candidate = format!("{base}-{n}");
        if git::run(
            git_bin,
            folder,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{candidate}"),
            ],
        )
        .is_err()
        {
            return Ok(candidate);
        }
    }
    Ok(format!(
        "{base}-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    ))
}

/// Pulls upstream commits into a linked Pocket's folder and syncs Pockets'
/// managed working snapshot. Never builds, restarts, or modifies the running
/// installed app until the user explicitly chooses Update.
pub async fn pull_project_upstream(
    ctx: &AppContext,
    project_id: &str,
    mode: PullMode,
) -> Result<UpstreamPullResult, String> {
    pull_project_upstream_checked(ctx, project_id, mode, None).await
}

pub async fn pull_project_upstream_checked(
    ctx: &AppContext,
    project_id: &str,
    mode: PullMode,
    expected_ref: Option<String>,
) -> Result<UpstreamPullResult, String> {
    pull_from_api_base(ctx, project_id, mode, GITHUB_API_BASE, expected_ref).await
}

async fn pull_from_api_base(
    ctx: &AppContext,
    project_id: &str,
    mode: PullMode,
    api: &str,
    expected_ref: Option<String>,
) -> Result<UpstreamPullResult, String> {
    let _lifecycle = ctx.controller.lifecycle_guard().await?;
    let _building = ctx
        .build_jobs
        .try_claim()
        .ok_or("Wait for the current Build/Update to finish before pulling upstream updates.")?;

    let store = ctx.store();
    let pid = project_id.to_owned();
    let (project, folder, git_bin, tracking) = tokio::task::spawn_blocking(move || {
        let project = store.load(&pid)?;
        if read_watch(&store, &project.id)?.is_some() {
            return Err(
                "Watched upstream repositories cannot be pulled automatically. Upgrade this Pocket in your coding tool, then click Update."
                    .into(),
            );
        }
        let folder = development::folder(&store, &project.id)?;
        let git_bin = git::find_git()
            .ok_or("Git was not found on this computer. Install Git, then try again.")?;
        match git::work_tree_location(&git_bin, &folder) {
            git::WorkTreeLocation::Root => {}
            git::WorkTreeLocation::Nested { prefix } => {
                return Err(format!(
                    "This Pocket lives in subfolder '{prefix}/' of a parent Git repository, not its own standalone Pocket repository."
                ));
            }
            git::WorkTreeLocation::NotGit => {
                return Err("This Pocket's folder is not a Git repository.".into());
            }
        }
        let Some((remote_name, url)) = select_git_remote(&git_bin, &folder) else {
            return Err("This Pocket does not have an 'upstream' or 'origin' Git remote.".into());
        };
        let tracking = git_tracking(&git_bin, &folder, remote_name, &url)?;
        Ok::<_, String>((project, folder, git_bin, tracking))
    })
    .await
    .map_err(|_| "Preparing the upstream pull was interrupted.".to_owned())??;

    let stable_commit = if let Some(repo) = &tracking.stable {
        Some(
            stable_target(&git_bin, &folder, repo, api, true, true, FETCH_COOLDOWN)
                .await?
                .commit,
        )
    } else {
        tracking.fetch_commits(&git_bin, &folder).await?;
        None
    };

    let store = ctx.store();
    tokio::task::spawn_blocking(move || {
        let branch = git::run_text(&git_bin, &folder, &["symbolic-ref", "--short", "-q", "HEAD"])
            .ok()
            .filter(|b| !b.is_empty());
        let upstream_ref = stable_commit.or_else(|| tracking.commit_ref(&git_bin, &folder, branch.as_deref()))
            .ok_or("Could not determine the upstream tracking branch for this Pocket.")?;

        if expected_ref.as_deref().is_some_and(|expected| expected != upstream_ref.trim_start_matches("refs/remotes/")) {
            return Err("The update source changed. Check for updates before pulling.".into());
        }
        let prev_full = git::run_text(&git_bin, &folder, &["rev-parse", "HEAD"])?;
        let prev_short = git::run_text(&git_bin, &folder, &["rev-parse", "--short", "HEAD"])?;
        let (ahead, behind) = parse_ahead_behind(&git_bin, &folder, &upstream_ref)?;

        if behind == 0 {
            let synced = development::sync(&store, &project.id)?;
            return Ok(UpstreamPullResult {
                project: synced,
                previous_commit: prev_short.clone(),
                current_commit: prev_short,
                backup_branch: None,
                updated: false,
            });
        }

        if working_tree_is_dirty(&git_bin, &folder)? {
            return Err(
                "Your folder has uncommitted changes. Commit or stash them in your coding tool first, \
                 or ask your coding agent to merge the upstream update."
                    .into(),
            );
        }

        // Pre-flight validate the upstream manifest and Containerfile before touching disk.
        validate_upstream_tree(&git_bin, &folder, &project, &upstream_ref)?;

        let backup_branch = match mode {
            PullMode::FastForward => {
                if ahead > 0 {
                    return Err(format!(
                        "This Pocket has {} local {} not in {}. Merge {} in your coding tool to keep \
                         your changes, or choose Replace with upstream.",
                        ahead,
                        if ahead == 1 { "commit" } else { "commits" },
                        upstream_ref,
                        upstream_ref
                    ));
                }
                git::run(&git_bin, &folder, &["merge", "--ff-only", &upstream_ref]).map_err(
                    |err| {
                        format!(
                            "Could not fast-forward to {upstream_ref}: {err}. \
                             Open the folder in your coding tool to merge manually."
                        )
                    },
                )?;
                None
            }
            PullMode::ReplaceWithUpstream => {
                // Ensure no untracked files collide with paths in the upstream tree.
                let untracked = git::split_nul(&git::run(
                    &git_bin,
                    &folder,
                    &["ls-files", "--others", "--exclude-standard", "-z", "--", "."],
                )?);
                if !untracked.is_empty() {
                    let target_files: HashSet<String> = git::split_nul(&git::run(
                        &git_bin,
                        &folder,
                        &["ls-tree", "-r", "-z", "--name-only", &upstream_ref],
                    )?)
                    .into_iter()
                    .collect();
                    if let Some(collision) = untracked.iter().find(|p| target_files.contains(*p)) {
                        return Err(format!(
                            "{collision} is untracked and would be overwritten by upstream. \
                             Commit or move it aside first."
                        ));
                    }
                }

                let backup = if ahead > 0 {
                    let name = allocate_backup_branch(&git_bin, &folder, &prev_short)?;
                    git::run(&git_bin, &folder, &["branch", &name, &prev_full])?;
                    Some(name)
                } else {
                    None
                };

                git::run(&git_bin, &folder, &["reset", "--hard", &upstream_ref]).map_err(|err| {
                    format!("Could not reset to {upstream_ref}: {err}")
                })?;
                backup
            }
        };

        // Sync into Pockets' managed snapshot; roll back if Pockets rejects the pulled tree
        // (for example, if upstream introduced symlinks or oversized files).
        let synced = match development::sync(&store, &project.id) {
            Ok(synced) => synced,
            Err(sync_err) => {
                let _ = git::run(&git_bin, &folder, &["reset", "--hard", &prev_full]);
                return Err(format!(
                    "The upstream update was rolled back because Pockets rejected its files: {sync_err}"
                ));
            }
        };

        let curr_short = git::run_text(&git_bin, &folder, &["rev-parse", "--short", "HEAD"])?;
        Ok(UpstreamPullResult {
            project: synced,
            previous_commit: prev_short,
            current_commit: curr_short,
            backup_branch,
            updated: true,
        })
    })
    .await
    .map_err(|_| "Pulling upstream updates was interrupted.".to_owned())?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git_cmd(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    fn manifest_yaml(version: &str, storage_path: &str) -> String {
        [
            "apiVersion: pockets.dev/v1alpha1",
            "kind: Pocket",
            "metadata:",
            "  id: sample-pocket",
            "  name: Sample Pocket",
            &format!("  version: {version}"),
            "  description: A sample pocket.",
            "runtime:",
            "  image: localhost/pockets-sample-pocket:local",
            "  architectures: [arm64, amd64]",
            "web:",
            "  port: 8080",
            "  healthcheck: /health",
            "storage:",
            "  name: data",
            &format!("  path: {storage_path}"),
            "",
        ]
        .join("\n")
    }

    struct RepoFixture {
        _tmp: tempfile::TempDir,
        ctx: AppContext,
        author: PathBuf,
        user_dir: PathBuf,
        project: Project,
    }

    fn setup_shallow_clone_fixture() -> RepoFixture {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let bare = tmp.path().join("remote.git");
        let author = tmp.path().join("author");
        let user_dir = tmp.path().join("user");
        let data_dir = tmp.path().join("pockets-data");
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::create_dir_all(&author).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();

        git_cmd(&bare, &["init", "-q", "--bare"]);
        git_cmd(&author, &["init", "-q"]);
        git_cmd(&author, &["config", "user.name", "Author"]);
        git_cmd(&author, &["config", "user.email", "author@example.com"]);
        std::fs::write(author.join("pocket.yaml"), manifest_yaml("0.1.0", "/data")).unwrap();
        std::fs::write(author.join("Containerfile"), "FROM scratch\n").unwrap();
        std::fs::write(author.join("server.js"), "console.log('v1');\n").unwrap();
        std::fs::write(
            author.join("POCKETS_CHANGES.md"),
            "# Changes\n\n- Initial release\n",
        )
        .unwrap();
        git_cmd(&author, &["add", "-A"]);
        git_cmd(&author, &["commit", "-q", "-m", "Initial commit"]);
        git_cmd(
            &author,
            &["remote", "add", "origin", bare.to_str().unwrap()],
        );
        git_cmd(&author, &["push", "-q", "origin", "HEAD:main"]);
        git_cmd(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);

        // Clone with --depth=1 --single-branch, matching add_github_pocket.
        let clone_out = std::process::Command::new("git")
            .args([
                "clone",
                "-q",
                "--depth=1",
                "--single-branch",
                &format!("file://{}", bare.display()),
                user_dir.to_str().unwrap(),
            ])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("git clone");
        assert!(
            clone_out.status.success(),
            "clone failed: {}",
            String::from_utf8_lossy(&clone_out.stderr)
        );
        git_cmd(&user_dir, &["config", "user.name", "User"]);
        git_cmd(&user_dir, &["config", "user.email", "user@example.com"]);

        let ctx = AppContext::new(data_dir);
        let project = development::link(&ctx.store(), None, &user_dir).expect("link");
        RepoFixture {
            _tmp: tmp,
            ctx,
            author,
            user_dir,
            project,
        }
    }

    #[tokio::test]
    async fn branch_picker_fetches_and_pulls_a_non_default_head_in_a_single_branch_clone() {
        let fx = setup_shallow_clone_fixture();
        let id = &fx.project.id;
        let dir = &fx.user_dir;
        let head = git_cmd(dir, &["rev-parse", "HEAD"]);
        let fetch = git_cmd(dir, &["config", "remote.origin.fetch"]);
        std::fs::write(fx.author.join("server.js"), "preview").unwrap();
        git_cmd(&fx.author, &["commit", "-am", "Preview changes"]);
        git_cmd(&fx.author, &["push", "origin", "HEAD:feature/preview"]);
        assert_eq!(
            list_update_branches(&fx.ctx, id, "origin").await.unwrap(),
            ["feature/preview", "main"]
        );
        set_update_branch(&fx.ctx, id, "origin", Some("feature/preview".into()))
            .await
            .unwrap();
        assert_eq!(git_cmd(dir, &["rev-parse", "HEAD"]), head);
        assert_eq!(git_cmd(dir, &["config", "remote.origin.fetch"]), fetch);
        let preview = check_project_upstream(&fx.ctx, id, false).await.unwrap();
        assert_eq!(preview.branch.as_deref(), Some("main"));
        assert_eq!(preview.update_branch.as_deref(), Some("feature/preview"));
        assert_eq!(
            preview.upstream_ref.as_deref(),
            Some("origin/feature/preview")
        );
        assert_eq!(preview.behind, 1);
        assert!(pull_project_upstream_checked(
            &fx.ctx,
            id,
            PullMode::ReplaceWithUpstream,
            Some("origin/main".into())
        )
        .await
        .unwrap_err()
        .contains("source changed"));
        assert_eq!(git_cmd(dir, &["rev-parse", "HEAD"]), head);

        std::fs::write(fx.author.join("server.js"), "newer preview").unwrap();
        git_cmd(&fx.author, &["commit", "-am", "Second preview"]);
        git_cmd(&fx.author, &["push", "origin", "HEAD:feature/preview"]);
        assert_eq!(
            check_project_upstream(&fx.ctx, id, true)
                .await
                .unwrap()
                .behind,
            2
        );
        let pulled =
            pull_project_upstream_checked(&fx.ctx, id, PullMode::FastForward, preview.upstream_ref)
                .await
                .unwrap();
        assert!(pulled.updated);
        assert_eq!(
            git_cmd(dir, &["rev-parse", "HEAD"]),
            git_cmd(&fx.author, &["rev-parse", "HEAD"])
        );
        assert_eq!(
            git_cmd(dir, &["rev-parse", "--abbrev-ref", "@{u}"]),
            "origin/main"
        );
        set_update_branch(&fx.ctx, id, "origin", None)
            .await
            .unwrap();
        let auto = check_project_upstream(&fx.ctx, id, false).await.unwrap();
        assert_eq!(auto.update_branch, None);
        assert_eq!(auto.upstream_ref.as_deref(), Some("origin/main"));
    }

    #[tokio::test]
    async fn fork_selection_rejects_invalid_and_deleted_branches_without_falling_back() {
        let fx = setup_shallow_clone_fixture();
        let id = &fx.project.id;
        let dir = &fx.user_dir;
        let url = git_cmd(dir, &["remote", "get-url", "origin"]);
        git_cmd(dir, &["remote", "add", "upstream", &url]);
        git_cmd(&fx.author, &["push", "origin", "HEAD:beta"]);
        assert!(list_update_branches(&fx.ctx, id, "origin").await.is_err());
        set_update_branch(&fx.ctx, id, "upstream", Some("beta".into()))
            .await
            .unwrap();
        for name in ["HEAD", "a:b", "*", "main..beta", "--all", "missing"] {
            assert!(
                set_update_branch(&fx.ctx, id, "upstream", Some(name.into()))
                    .await
                    .is_err()
            );
        }
        git_cmd(&fx.author, &["push", "origin", "--delete", "beta"]);
        let status = check_project_upstream(&fx.ctx, id, true).await.unwrap();
        assert_eq!(status.remote.as_deref(), Some("upstream"));
        assert_eq!(status.upstream_ref.as_deref(), Some("upstream/beta"));
        assert!(status.fetch_error.is_some());
        assert!(pull_project_upstream(&fx.ctx, id, PullMode::FastForward)
            .await
            .is_err());
        set_update_branch(&fx.ctx, id, "upstream", None)
            .await
            .unwrap();
        let auto = check_project_upstream(&fx.ctx, id, false).await.unwrap();
        assert_eq!(auto.upstream_ref.as_deref(), Some("upstream/main"));
    }

    #[tokio::test]
    async fn clean_clone_detects_and_fast_forwards_upstream_update() {
        let fx = setup_shallow_clone_fixture();

        let status = check_project_upstream(&fx.ctx, &fx.project.id, true)
            .await
            .expect("check");
        assert_eq!(status.state, UpstreamState::UpToDate);
        assert_eq!(status.ahead, 0);
        assert_eq!(status.behind, 0);

        // Author pushes a new version with POCKETS_CHANGES.md notes.
        std::fs::write(
            fx.author.join("pocket.yaml"),
            manifest_yaml("0.2.0", "/data"),
        )
        .unwrap();
        std::fs::write(fx.author.join("server.js"), "console.log('v2');\n").unwrap();
        std::fs::write(
            fx.author.join("POCKETS_CHANGES.md"),
            "# Changes\n\n- Initial release\n- Add dark mode\n",
        )
        .unwrap();
        git_cmd(&fx.author, &["add", "-A"]);
        git_cmd(&fx.author, &["commit", "-q", "-m", "Add dark mode"]);
        git_cmd(&fx.author, &["push", "-q", "origin", "HEAD:main"]);

        let status = check_project_upstream(&fx.ctx, &fx.project.id, true)
            .await
            .expect("check after push");
        assert_eq!(status.state, UpstreamState::UpdateAvailable);
        assert_eq!(status.behind, 1);
        assert_eq!(status.ahead, 0);
        assert_eq!(status.current_version.as_deref(), Some("0.1.0"));
        assert_eq!(status.upstream_version.as_deref(), Some("0.2.0"));
        assert_eq!(status.notes, vec!["Add dark mode".to_owned()]);

        let pulled = pull_project_upstream(&fx.ctx, &fx.project.id, PullMode::FastForward)
            .await
            .expect("fast-forward pull");
        assert!(pulled.updated);
        assert!(pulled.backup_branch.is_none());
        assert_eq!(pulled.project.manifest.metadata.version, "0.2.0");
        assert_eq!(
            std::fs::read_to_string(fx.user_dir.join("server.js")).unwrap(),
            "console.log('v2');\n"
        );

        let after = check_project_upstream(&fx.ctx, &fx.project.id, true)
            .await
            .expect("check after pull");
        assert_eq!(after.state, UpstreamState::UpToDate);
    }

    #[tokio::test]
    async fn diverged_clone_protects_local_work_and_backs_up_on_replace() {
        let fx = setup_shallow_clone_fixture();

        // User makes a local customization and commits it.
        std::fs::write(fx.user_dir.join("custom.js"), "// user tweak\n").unwrap();
        git_cmd(&fx.user_dir, &["add", "custom.js"]);
        git_cmd(&fx.user_dir, &["commit", "-q", "-m", "My custom tweak"]);

        // Before author pushes anything, local commits must NOT look like an upstream update.
        let before_push = check_project_upstream(&fx.ctx, &fx.project.id, true)
            .await
            .expect("check");
        assert_eq!(before_push.state, UpstreamState::UpToDate);
        assert_eq!(before_push.ahead, 1);
        assert_eq!(before_push.behind, 0);

        // Now author pushes an upstream change.
        std::fs::write(fx.author.join("server.js"), "console.log('upstream v2');\n").unwrap();
        git_cmd(&fx.author, &["add", "-A"]);
        git_cmd(&fx.author, &["commit", "-q", "-m", "Fix startup crash"]);
        git_cmd(&fx.author, &["push", "-q", "origin", "HEAD:main"]);

        let diverged = check_project_upstream(&fx.ctx, &fx.project.id, true)
            .await
            .expect("check diverged");
        assert_eq!(diverged.state, UpstreamState::Diverged);
        assert_eq!(diverged.ahead, 1);
        assert_eq!(diverged.behind, 1);
        assert!(!diverged.local_dirty);
        assert_eq!(diverged.notes, vec!["Fix startup crash".to_owned()]);

        // Fast-forward refuses and leaves the user's file untouched.
        let err = pull_project_upstream(&fx.ctx, &fx.project.id, PullMode::FastForward)
            .await
            .unwrap_err();
        assert!(err.contains("local commit"), "{err}");
        assert!(fx.user_dir.join("custom.js").is_file());

        // ReplaceWithUpstream creates a backup branch and resets cleanly.
        let replaced =
            pull_project_upstream(&fx.ctx, &fx.project.id, PullMode::ReplaceWithUpstream)
                .await
                .expect("replace");
        assert!(replaced.updated);
        let backup = replaced.backup_branch.expect("backup branch created");
        assert!(backup.starts_with("pockets-backup-"), "{backup}");
        assert_eq!(
            git_cmd(&fx.user_dir, &["show", &format!("{backup}:custom.js")]),
            "// user tweak"
        );
        assert!(!fx.user_dir.join("custom.js").exists());
        assert_eq!(
            std::fs::read_to_string(fx.user_dir.join("server.js")).unwrap(),
            "console.log('upstream v2');\n"
        );
    }

    #[tokio::test]
    async fn dirty_working_tree_refuses_both_pull_modes() {
        let fx = setup_shallow_clone_fixture();

        std::fs::write(fx.author.join("server.js"), "console.log('v2');\n").unwrap();
        git_cmd(&fx.author, &["add", "-A"]);
        git_cmd(&fx.author, &["commit", "-q", "-m", "Upstream change"]);
        git_cmd(&fx.author, &["push", "-q", "origin", "HEAD:main"]);

        // User makes an uncommitted edit.
        std::fs::write(fx.user_dir.join("server.js"), "console.log('wip');\n").unwrap();

        let status = check_project_upstream(&fx.ctx, &fx.project.id, true)
            .await
            .expect("check");
        assert_eq!(status.state, UpstreamState::Diverged);
        assert!(status.local_dirty);

        for mode in [PullMode::FastForward, PullMode::ReplaceWithUpstream] {
            let err = pull_project_upstream(&fx.ctx, &fx.project.id, mode)
                .await
                .unwrap_err();
            assert!(err.contains("uncommitted changes"), "{err}");
        }
        assert_eq!(
            std::fs::read_to_string(fx.user_dir.join("server.js")).unwrap(),
            "console.log('wip');\n"
        );
    }

    #[tokio::test]
    async fn invalid_upstream_manifest_is_rejected_without_touching_folder() {
        let fx = setup_shallow_clone_fixture();

        std::fs::write(fx.author.join("pocket.yaml"), "not: valid: yaml: [").unwrap();
        git_cmd(&fx.author, &["add", "-A"]);
        git_cmd(&fx.author, &["commit", "-q", "-m", "Broken manifest"]);
        git_cmd(&fx.author, &["push", "-q", "origin", "HEAD:main"]);

        let err = pull_project_upstream(&fx.ctx, &fx.project.id, PullMode::FastForward)
            .await
            .unwrap_err();
        assert!(err.contains("invalid"), "{err}");
        assert_eq!(
            std::fs::read_to_string(fx.user_dir.join("server.js")).unwrap(),
            "console.log('v1');\n"
        );
    }

    #[tokio::test]
    async fn local_project_without_remote_reports_no_remote() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let dir = tmp.path().join("personal");
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::write(dir.join("pocket.yaml"), manifest_yaml("0.1.0", "/data")).unwrap();
        std::fs::write(dir.join("Containerfile"), "FROM scratch\n").unwrap();
        std::fs::write(dir.join("server.js"), "console.log('hi');\n").unwrap();

        let ctx = AppContext::new(data_dir);
        let project = development::link(&ctx.store(), None, &dir).expect("link");
        let status = check_project_upstream(&ctx, &project.id, true)
            .await
            .expect("check");
        assert_eq!(status.state, UpstreamState::NoRemote);
    }

    #[tokio::test]
    async fn nested_pocket_subfolder_does_not_inherit_parent_git_remote() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let bare = tmp.path().join("parent-remote.git");
        let parent = tmp.path().join("original-project");
        let pocket_dir = parent.join("pocket");
        let data_dir = tmp.path().join("pockets-data");
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::create_dir_all(&pocket_dir).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();

        git_cmd(&bare, &["init", "-q", "--bare"]);
        git_cmd(&parent, &["init", "-q"]);
        git_cmd(&parent, &["config", "user.name", "Author"]);
        git_cmd(&parent, &["config", "user.email", "author@example.com"]);
        std::fs::write(parent.join("README.md"), "# Original Project\n").unwrap();
        std::fs::write(
            pocket_dir.join("pocket.yaml"),
            manifest_yaml("0.1.0", "/data"),
        )
        .unwrap();
        std::fs::write(pocket_dir.join("Containerfile"), "FROM scratch\n").unwrap();
        std::fs::write(pocket_dir.join("server.js"), "console.log('pocket');\n").unwrap();
        git_cmd(&parent, &["add", "-A"]);
        git_cmd(&parent, &["commit", "-q", "-m", "Initial parent commit"]);
        git_cmd(
            &parent,
            &["remote", "add", "origin", bare.to_str().unwrap()],
        );
        git_cmd(&parent, &["push", "-q", "origin", "HEAD:main"]);

        let ctx = AppContext::new(data_dir);
        let project = development::link(&ctx.store(), None, &pocket_dir).expect("link nested");

        let status = check_project_upstream(&ctx, &project.id, true)
            .await
            .expect("check");
        assert_eq!(status.state, UpstreamState::NoRemote);
        assert!(status.repo.is_none());

        let err = pull_project_upstream(&ctx, &project.id, PullMode::FastForward)
            .await
            .unwrap_err();
        assert!(err.contains("subfolder 'pocket/'"), "{err}");
    }

    async fn spawn_mock_github_api(
        routes: std::sync::Arc<std::sync::Mutex<Vec<(String, u16, String)>>>,
    ) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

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
                        .unwrap_or("/")
                        .to_owned();
                    let (status, body) = {
                        let guard = routes.lock().unwrap();
                        guard
                            .iter()
                            .find(|(route, _, _)| *route == path)
                            .map(|(_, s, b)| (*s, b.clone()))
                            .unwrap_or((404, "{\"message\":\"Not Found\"}".to_owned()))
                    };
                    let reason = match status {
                        200 => "OK",
                        403 => "Forbidden",
                        404 => "Not Found",
                        _ => "Error",
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}")
    }

    fn setup_local_wrapper_project(
        version: &str,
    ) -> (tempfile::TempDir, AppContext, PathBuf, Project) {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let dir = tmp.path().join("jellyfin");
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::write(dir.join("pocket.yaml"), manifest_yaml(version, "/data")).unwrap();
        std::fs::write(dir.join("Containerfile"), "FROM scratch\n").unwrap();
        std::fs::write(dir.join("server.js"), "console.log('hi');\n").unwrap();
        let ctx = AppContext::new(data_dir);
        let project = development::link(&ctx.store(), None, &dir).expect("link");
        (tmp, ctx, dir, project)
    }

    #[tokio::test]
    async fn stable_tracks_only_releases_and_switching_channels_preserves_head() {
        let fx = setup_shallow_clone_fixture();
        let id = &fx.project.id;
        let dir = &fx.user_dir;
        // A relative local Git URL that is also a valid owner/repo for the mocked API.
        std::fs::create_dir(dir.join("target")).unwrap();
        std::fs::write(dir.join(".git/info/exclude"), "target/\n").unwrap();
        let bare = dir.join("target/remote");
        std::fs::rename(fx._tmp.path().join("remote.git"), &bare).unwrap();
        git_cmd(dir, &["remote", "set-url", "origin", "target/remote"]);
        git_cmd(
            &fx.author,
            &["remote", "set-url", "origin", bare.to_str().unwrap()],
        );
        git_cmd(&fx.author, &["tag", "v0.1.0"]);
        std::fs::write(
            fx.author.join("pocket.yaml"),
            manifest_yaml("0.2.0", "/data"),
        )
        .unwrap();
        git_cmd(&fx.author, &["commit", "-am", "release"]);
        git_cmd(&fx.author, &["tag", "v0.2.0"]);
        let sha = git_cmd(&fx.author, &["rev-parse", "HEAD"]);
        std::fs::write(fx.author.join("server.js"), "unreleased").unwrap();
        git_cmd(&fx.author, &["commit", "-am", "unreleased work"]);
        git_cmd(&fx.author, &["push", "origin", "HEAD:main", "--tags"]);
        let routes = std::sync::Arc::new(Mutex::new(vec![(
            "/repos/target/remote/releases/latest".to_owned(),
            200,
            r#"{"tag_name":"v0.1.0","draft":false,"prerelease":false}"#.to_owned(),
        )]));
        let api = spawn_mock_github_api(routes.clone()).await;
        let check = || check_project_upstream_from_api_base(&fx.ctx, id, true, &api);
        set_update_channel(&fx.ctx, id, UpdateChannel::Stable)
            .await
            .unwrap();
        let initial = check().await.unwrap();
        assert_eq!(initial.remote, None);
        assert!(
            set_update_branch(&fx.ctx, id, "origin", Some("main".into()))
                .await
                .is_err()
        );
        assert_eq!(initial.fetch_error, None);
        assert_eq!(initial.state, UpstreamState::UpToDate);
        routes.lock().unwrap()[0].2 =
            r#"{"tag_name":"v0.2.0","body":"- Published fix","draft":false,"prerelease":false}"#
                .to_owned();
        let update = check().await.unwrap();
        assert_eq!(update.state, UpstreamState::UpdateAvailable, "{update:?}");
        assert_eq!(update.behind, 1);
        assert_eq!(update.notes, vec!["Published fix"]);
        let pulled = pull_from_api_base(&fx.ctx, id, PullMode::FastForward, &api, None)
            .await
            .unwrap();
        assert!(pulled.updated);
        assert_eq!(git_cmd(dir, &["rev-parse", "HEAD"]), sha);
        assert_eq!(check().await.unwrap().state, UpstreamState::UpToDate);
        routes.lock().unwrap()[0].1 = 404;
        let missing = check().await.unwrap();
        assert!(missing.fetch_error.is_some());
        assert_eq!(missing.behind, 0);
        assert!(
            pull_from_api_base(&fx.ctx, id, PullMode::FastForward, &api, None)
                .await
                .is_err()
        );
        set_update_channel(&fx.ctx, id, UpdateChannel::Commits)
            .await
            .unwrap();
        assert_eq!(check().await.unwrap().behind, 1);
        pull_from_api_base(&fx.ctx, id, PullMode::FastForward, &api, None)
            .await
            .unwrap();
        routes.lock().unwrap()[0].1 = 200;
        set_update_channel(&fx.ctx, id, UpdateChannel::Stable)
            .await
            .unwrap();
        let ahead = check().await.unwrap();
        assert_eq!((ahead.ahead, ahead.behind), (1, 0));
        assert_eq!(
            git_cmd(dir, &["rev-parse", "HEAD"]),
            git_cmd(&fx.author, &["rev-parse", "HEAD"])
        );
    }

    #[test]
    fn compose_watch_compares_pinned_image_independently_of_pocket_release() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("jellyfin");
        std::fs::create_dir(&dir).unwrap();
        let yaml = include_str!("../tests/fixtures/compose/jellyfin/pocket.yaml")
            .replace("10.10.6", "1.0.0");
        let compose = include_str!("../tests/fixtures/compose/jellyfin/compose.yaml").replace(
            "docker.io/jellyfin/jellyfin:10.10.6",
            &format!("ghcr.io/jellyfin/jellyfin:12.4@sha256:{}", "a".repeat(64)),
        );
        std::fs::write(dir.join("pocket.yaml"), yaml).unwrap();
        std::fs::write(dir.join("compose.yaml"), compose).unwrap();
        let ctx = AppContext::new(temp.path().join("data"));
        let store = ctx.store();
        let project = development::link(&store, None, &dir).unwrap();
        assert_eq!(
            watched_image_version(&store, &project, "jellyfin/jellyfin").as_deref(),
            Some("12.4")
        );
        assert_eq!(
            watched_image_version(&store, &project, "other/jellyfin"),
            None
        );
        let mut watch: WatchedUpstream = serde_json::from_value(serde_json::json!({
            "version":1,"projectId":project.id,"owner":"jellyfin","repo":"jellyfin",
            "cachedLatest":{"kind":"release","refId":"v12.4"}
        }))
        .unwrap();
        let status = evaluate_watched_status(&store, &project, &mut watch, None, false).unwrap();
        assert_eq!(status.state, UpstreamState::UpToDate);
        assert_eq!(status.current_version.as_deref(), Some("1.0.0"));
        watch.cached_latest.as_mut().unwrap().ref_id = "v12.5".into();
        let status = evaluate_watched_status(&store, &project, &mut watch, None, false).unwrap();
        assert_eq!(status.state, UpstreamState::UpdateAvailable);
        assert_eq!(status.baseline_ref.as_deref(), Some("v12.4"));
    }

    #[tokio::test]
    async fn watched_upstream_tracks_releases_independently_of_pocket_version_and_acknowledges() {
        let (_tmp, ctx, _dir, project) = setup_local_wrapper_project("1.0.0");
        let routes = std::sync::Arc::new(std::sync::Mutex::new(vec![(
            "/repos/jellyfin/jellyfin/releases/latest".to_owned(),
            200,
            r###"{"tag_name":"v10.10.7","name":"Jellyfin 10.10.7","html_url":"https://github.com/jellyfin/jellyfin/releases/tag/v10.10.7","body":"## Highlights\n- Fix HLS transcoding\n- Security patch"}"###.to_owned(),
        )]));
        let api_base = spawn_mock_github_api(routes.clone()).await;

        // Attaching watch to a non-Compose Pocket with an independent Pocket version (1.0.0)
        // must NOT falsely compare metadata.version against upstream's v10.10.7.
        // Instead it seeds the baseline at the current upstream release.
        let status = watch_project_upstream_from_api_base(
            &ctx,
            &project.id,
            "https://github.com/jellyfin/jellyfin",
            false,
            &api_base,
        )
        .await
        .expect("watch");
        assert_eq!(status.state, UpstreamState::UpToDate);
        assert_eq!(status.mode, Some(UpstreamMode::Watch));
        assert_eq!(status.repo.as_deref(), Some("jellyfin/jellyfin"));
        assert_eq!(status.upstream_version.as_deref(), Some("v10.10.7"));
        assert_eq!(status.baseline_ref.as_deref(), Some("v10.10.7"));
        assert_eq!(status.watched_ref_kind, Some(WatchedRefKind::Release));
        assert_eq!(status.release_name.as_deref(), Some("Jellyfin 10.10.7"));

        // Pulling automatically must refuse with a clear coding-tool message.
        let pull_err = pull_project_upstream(&ctx, &project.id, PullMode::FastForward)
            .await
            .unwrap_err();
        assert!(pull_err.contains("coding tool"), "{pull_err}");

        // When upstream ships v10.10.8, a forced check surfaces UpdateAvailable with notes.
        routes.lock().unwrap()[0].2 =
            r###"{"tag_name":"v10.10.8","name":"Jellyfin 10.10.8","html_url":"https://github.com/jellyfin/jellyfin/releases/tag/v10.10.8","body":"## Highlights\n- Better subtitles\n- Security patch"}"###
                .to_owned();
        let next_status = check_project_upstream_from_api_base(&ctx, &project.id, true, &api_base)
            .await
            .expect("check v10.10.8");
        assert_eq!(next_status.state, UpstreamState::UpdateAvailable);
        assert_eq!(next_status.baseline_ref.as_deref(), Some("v10.10.7"));
        assert_eq!(next_status.upstream_version.as_deref(), Some("v10.10.8"));
        assert_eq!(
            next_status.notes,
            vec!["Better subtitles".to_owned(), "Security patch".to_owned()]
        );

        // User marks the upstream release as applied without tying metadata.version to upstream.
        let acked = acknowledge_project_upstream(&ctx, &project.id).expect("ack");
        assert_eq!(acked.state, UpstreamState::UpToDate);
        assert_eq!(acked.baseline_ref.as_deref(), Some("v10.10.8"));

        // Unwatching returns the Pocket to NoRemote.
        unwatch_project_upstream(&ctx, &project.id).expect("unwatch");
        let after_unwatch =
            check_project_upstream_from_api_base(&ctx, &project.id, true, &api_base)
                .await
                .expect("check after unwatch");
        assert_eq!(after_unwatch.state, UpstreamState::NoRemote);
    }

    #[tokio::test]
    async fn watched_upstream_seeds_on_import_and_falls_back_to_commits() {
        let (_tmp, ctx, _dir, project) = setup_local_wrapper_project("0.1.0");
        let routes = std::sync::Arc::new(std::sync::Mutex::new(vec![
            (
                "/repos/acme/media-app/tags?per_page=1".to_owned(),
                200,
                "[]".to_owned(),
            ),
            (
                "/repos/acme/media-app/commits?per_page=10".to_owned(),
                200,
                r#"[{"sha":"1111111aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","html_url":"https://github.com/acme/media-app/commit/1111111","commit":{"message":"Initial commit\n\nDetails"}}]"#.to_owned(),
            ),
        ]));
        let api_base = spawn_mock_github_api(routes.clone()).await;

        let seeded = watch_project_upstream_from_api_base(
            &ctx,
            &project.id,
            "acme/media-app",
            true,
            &api_base,
        )
        .await
        .expect("seed watch");
        assert_eq!(seeded.state, UpstreamState::UpToDate);
        assert_eq!(seeded.watched_ref_kind, Some(WatchedRefKind::Commit));
        assert_eq!(seeded.latest_ref.as_deref(), Some("1111111"));

        // New commit pushed upstream.
        routes.lock().unwrap()[1].2 =
            r#"[{"sha":"2222222bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","html_url":"https://github.com/acme/media-app/commit/2222222","commit":{"message":"Fix memory leak"}}]"#.to_owned();
        let updated = check_project_upstream_from_api_base(&ctx, &project.id, true, &api_base)
            .await
            .expect("check commit update");
        assert_eq!(updated.state, UpstreamState::UpdateAvailable);
        assert_eq!(updated.latest_ref.as_deref(), Some("2222222"));
        assert_eq!(updated.baseline_ref.as_deref(), Some("1111111"));
        assert_eq!(updated.notes, vec!["Fix memory leak".to_owned()]);
    }

    #[tokio::test]
    async fn watched_upstream_sends_etag_and_reuses_cache_on_304_and_batch_check_summarizes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let (_tmp, ctx, _dir, project) = setup_local_wrapper_project("1.0.0");

        let serve_v110 = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let serve_v110_clone = serve_v110.clone();
        let seen_if_none_match = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_clone = seen_if_none_match.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let seen = seen_clone.clone();
                let serve_next = serve_v110_clone.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let if_none_match = req.lines().find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("if-none-match")
                            .then(|| v.trim().to_owned())
                    });
                    if let Some(val) = if_none_match {
                        seen.lock().unwrap().push(val.clone());
                        if val == "\"etag-v1-1-0\"" {
                            let resp = "HTTP/1.1 304 Not Modified\r\nETag: \"etag-v1-1-0\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                            let _ = stream.write_all(resp.as_bytes()).await;
                            return;
                        }
                    }
                    let (etag, body) = if serve_next.load(std::sync::atomic::Ordering::SeqCst) {
                        (
                            "\"etag-v1-1-0\"",
                            r#"{"tag_name":"v1.1.0","name":"Release 1.1.0","html_url":"https://github.com/acme/demo/releases/tag/v1.1.0","body":"- Fast background checks"}"#,
                        )
                    } else {
                        (
                            "\"etag-v1-0-0\"",
                            r#"{"tag_name":"v1.0.0","name":"Release 1.0.0","html_url":"https://github.com/acme/demo/releases/tag/v1.0.0","body":"- Initial"}"#,
                        )
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag: {etag}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });
        let api_base = format!("http://{addr}");

        let initial =
            watch_project_upstream_from_api_base(&ctx, &project.id, "acme/demo", false, &api_base)
                .await
                .expect("initial watch");
        assert_eq!(initial.state, UpstreamState::UpToDate);
        assert_eq!(initial.baseline_ref.as_deref(), Some("v1.0.0"));

        // Upstream ships v1.1.0; forced check detects it and stores the new ETag.
        serve_v110.store(true, std::sync::atomic::Ordering::SeqCst);
        let first = check_project_upstream_from_api_base(&ctx, &project.id, true, &api_base)
            .await
            .expect("check v1.1.0");
        assert_eq!(first.state, UpstreamState::UpdateAvailable);
        assert_eq!(first.upstream_version.as_deref(), Some("v1.1.0"));

        // Forced re-check sends the stored ETag and cleanly accepts 304 Not Modified.
        let second = check_project_upstream_from_api_base(&ctx, &project.id, true, &api_base)
            .await
            .expect("304 recheck");
        assert_eq!(second.state, UpstreamState::UpdateAvailable);
        assert_eq!(second.upstream_version.as_deref(), Some("v1.1.0"));
        assert_eq!(second.fetch_error, None);
        assert_eq!(
            seen_if_none_match.lock().unwrap().as_slice(),
            &["\"etag-v1-0-0\"".to_owned(), "\"etag-v1-1-0\"".to_owned()]
        );

        // Batch check summarizes the watched project (even with allow_remote=false using cache).
        let batch = check_all_projects_upstream_from_api_base(&ctx, false, false, &api_base)
            .await
            .expect("batch check");
        let summary = batch.get(&project.id).expect("watched project in summary");
        assert_eq!(summary.state, UpstreamState::UpdateAvailable);
        assert_eq!(summary.upstream_version.as_deref(), Some("v1.1.0"));
    }

    #[tokio::test]
    async fn watched_status_reports_own_github_origin_unless_it_is_the_watched_repo() {
        let fx = setup_shallow_clone_fixture();
        let routes = std::sync::Arc::new(std::sync::Mutex::new(vec![(
            "/repos/mealie-recipes/mealie/releases/latest".to_owned(),
            200,
            r#"{"tag_name":"v3.0.0","name":"v3.0.0","html_url":"https://github.com/mealie-recipes/mealie/releases/tag/v3.0.0","body":"- Release"}"#
                .to_owned(),
        )]));
        let api_base = spawn_mock_github_api(routes).await;

        // The fixture's origin is a local path, not a GitHub repository.
        let watched = watch_project_upstream_from_api_base(
            &fx.ctx,
            &fx.project.id,
            "mealie-recipes/mealie",
            false,
            &api_base,
        )
        .await
        .expect("watch");
        assert_eq!(watched.origin_repo, None);

        for (origin, slug) in [
            (
                "https://github.com/someone/mealie-pocket.git",
                Some("someone/mealie-pocket"),
            ),
            (
                "git@github.com:someone/mealie-pocket.git",
                Some("someone/mealie-pocket"),
            ),
            ("https://github.com/Mealie-Recipes/mealie.git", None),
        ] {
            git_cmd(&fx.user_dir, &["remote", "set-url", "origin", origin]);
            let checked =
                check_project_upstream_from_api_base(&fx.ctx, &fx.project.id, false, &api_base)
                    .await
                    .expect("check");
            assert_eq!(checked.repo.as_deref(), Some("mealie-recipes/mealie"));
            assert_eq!(checked.origin_repo.as_deref(), slug, "{origin}");
            assert_eq!(
                checked.origin_repo_url,
                slug.map(|s| format!("https://github.com/{s}"))
            );
            let acknowledged =
                acknowledge_project_upstream(&fx.ctx, &fx.project.id).expect("acknowledge");
            assert_eq!(acknowledged.origin_repo, checked.origin_repo);
        }
    }

    #[tokio::test]
    async fn explicit_watch_takes_precedence_over_git_origin_and_unwatch_restores_git_tracking() {
        let fx = setup_shallow_clone_fixture();

        let routes = std::sync::Arc::new(std::sync::Mutex::new(vec![(
            "/repos/ethstaker/staker-console/releases/latest".to_owned(),
            200,
            r#"{"tag_name":"v2.0.0","name":"v2.0.0","html_url":"https://github.com/ethstaker/staker-console/releases/tag/v2.0.0","body":"- Initial release"}"#
                .to_owned(),
        )]));
        let api_base = spawn_mock_github_api(routes.clone()).await;

        // Even though the wrapper repo has a Git `origin` remote (for example,
        // published to GitHub for Pockets Hub), explicitly watching an upstream
        // GitHub repository stays active.
        let watched = watch_project_upstream_from_api_base(
            &fx.ctx,
            &fx.project.id,
            "ethstaker/staker-console",
            false,
            &api_base,
        )
        .await
        .expect("watch over origin");
        assert_eq!(watched.mode, Some(UpstreamMode::Watch));
        assert_eq!(watched.state, UpstreamState::UpToDate);
        assert_eq!(watched.repo.as_deref(), Some("ethstaker/staker-console"));

        // When upstream ships a new release, check_project_upstream reports Watch update
        // instead of being shadowed by the Git `origin` remote.
        routes.lock().unwrap()[0].2 = r#"{"tag_name":"v2.1.0","name":"v2.1.0","html_url":"https://github.com/ethstaker/staker-console/releases/tag/v2.1.0","body":"- Support Pectra consolidation"}"#.to_owned();
        let checked =
            check_project_upstream_from_api_base(&fx.ctx, &fx.project.id, true, &api_base)
                .await
                .expect("check watched over origin");
        assert_eq!(checked.mode, Some(UpstreamMode::Watch));
        assert_eq!(checked.state, UpstreamState::UpdateAvailable);
        assert_eq!(checked.repo.as_deref(), Some("ethstaker/staker-console"));
        assert_eq!(checked.latest_ref.as_deref(), Some("v2.1.0"));

        // Pull refuses cleanly while Watch mode is active, even in a Git repo.
        let err = pull_project_upstream(&fx.ctx, &fx.project.id, PullMode::FastForward)
            .await
            .unwrap_err();
        assert!(err.contains("Watched upstream repositories"), "{err}");

        // Stopping the watch returns seamlessly to tracking Git `origin`.
        unwatch_project_upstream(&fx.ctx, &fx.project.id).expect("unwatch");
        let after_unwatch = check_project_upstream(&fx.ctx, &fx.project.id, true)
            .await
            .expect("check git origin after unwatch");
        assert_eq!(after_unwatch.mode, Some(UpstreamMode::Git));
        assert_eq!(after_unwatch.state, UpstreamState::UpToDate);
    }

    #[tokio::test]
    async fn fork_with_upstream_remote_and_pockets_branch_tracks_upstream_commits() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let upstream_bare = tmp.path().join("upstream.git");
        let fork_bare = tmp.path().join("fork.git");
        let upstream_author = tmp.path().join("upstream-author");
        let local_fork = tmp.path().join("local-fork");
        let data_dir = tmp.path().join("data");
        for p in [&upstream_bare, &fork_bare, &upstream_author, &data_dir] {
            std::fs::create_dir_all(p).unwrap();
        }

        // Upstream is a non-Pocket app repo (no pocket.yaml) on `main`.
        git_cmd(&upstream_bare, &["init", "-q", "--bare", "-b", "main"]);
        git_cmd(&fork_bare, &["init", "-q", "--bare", "-b", "main"]);

        git_cmd(&upstream_author, &["init", "-q", "-b", "main"]);
        git_cmd(&upstream_author, &["config", "user.name", "Upstream"]);
        git_cmd(
            &upstream_author,
            &["config", "user.email", "up@example.com"],
        );
        std::fs::write(upstream_author.join("app.js"), "console.log('v1');\n").unwrap();
        git_cmd(&upstream_author, &["add", "-A"]);
        git_cmd(&upstream_author, &["commit", "-q", "-m", "Initial app"]);
        git_cmd(
            &upstream_author,
            &["remote", "add", "origin", upstream_bare.to_str().unwrap()],
        );
        git_cmd(&upstream_author, &["push", "-q", "origin", "main"]);
        // Mirror initial `main` into the user's fork bare repo.
        git_cmd(
            &upstream_author,
            &["push", "-q", fork_bare.to_str().unwrap(), "main"],
        );

        // Maintainer clones their fork (`origin`), adds `upstream`, and pocketizes on `pockets`.
        git_cmd(
            tmp.path(),
            &[
                "clone",
                "-q",
                fork_bare.to_str().unwrap(),
                local_fork.to_str().unwrap(),
            ],
        );
        git_cmd(&local_fork, &["config", "user.name", "Maintainer"]);
        git_cmd(&local_fork, &["config", "user.email", "m@example.com"]);
        git_cmd(
            &local_fork,
            &["remote", "add", "upstream", upstream_bare.to_str().unwrap()],
        );
        git_cmd(&local_fork, &["checkout", "-q", "-b", "pockets"]);
        std::fs::write(
            local_fork.join("pocket.yaml"),
            manifest_yaml("0.1.0", "/data"),
        )
        .unwrap();
        std::fs::write(local_fork.join("Containerfile"), "FROM scratch\n").unwrap();
        git_cmd(&local_fork, &["add", "-A"]);
        git_cmd(&local_fork, &["commit", "-q", "-m", "Pocketize app"]);
        // Pushing `pockets` sets `@{u}` to `origin/pockets`; upstream tracking must still pick `upstream/main`.
        git_cmd(&local_fork, &["push", "-q", "-u", "origin", "pockets"]);

        let ctx = AppContext::new(data_dir);
        let project = development::link(&ctx.store(), None, &local_fork).expect("link fork");

        // Initially up to date with `upstream/main` (1 local pocket commit ahead, 0 behind).
        let initial = check_project_upstream(&ctx, &project.id, true)
            .await
            .expect("initial fork check");
        assert_eq!(initial.mode, Some(UpstreamMode::Git));
        assert_eq!(initial.state, UpstreamState::UpToDate);
        assert_eq!(initial.branch.as_deref(), Some("pockets"));
        assert_eq!(initial.upstream_ref.as_deref(), Some("upstream/main"));
        assert_eq!(initial.ahead, 1);
        assert_eq!(initial.behind, 0);
        assert_eq!(initial.upstream_version, None);

        // Upstream ships a new commit on `main`.
        std::fs::write(upstream_author.join("app.js"), "console.log('v2');\n").unwrap();
        git_cmd(&upstream_author, &["add", "-A"]);
        git_cmd(
            &upstream_author,
            &["commit", "-q", "-m", "Add batch consolidation"],
        );
        git_cmd(&upstream_author, &["push", "-q", "origin", "main"]);

        // Pockets fetches `upstream` and reports Diverged with incoming commit notes.
        let updated = check_project_upstream(&ctx, &project.id, true)
            .await
            .expect("check fork after upstream commit");
        assert_eq!(updated.mode, Some(UpstreamMode::Git));
        assert_eq!(updated.state, UpstreamState::Diverged);
        assert_eq!(updated.upstream_ref.as_deref(), Some("upstream/main"));
        assert_eq!(updated.ahead, 1);
        assert_eq!(updated.behind, 1);
        assert_eq!(updated.upstream_version, None);
        assert_eq!(updated.notes, vec!["Add batch consolidation".to_owned()]);

        // ReplaceWithUpstream refuses because upstream/main has no pocket.yaml.
        let err = pull_project_upstream(&ctx, &project.id, PullMode::ReplaceWithUpstream)
            .await
            .unwrap_err();
        assert!(err.contains("pocket.yaml"), "{err}");

        // After maintainer merges `upstream/main` into `pockets`, status returns to UpToDate.
        git_cmd(&local_fork, &["merge", "-q", "--no-edit", "upstream/main"]);
        let merged = check_project_upstream(&ctx, &project.id, true)
            .await
            .expect("check fork after merge");
        assert_eq!(merged.state, UpstreamState::UpToDate);
        assert_eq!(merged.behind, 0);
        assert!(merged.ahead >= 2);
    }

    #[test]
    fn truncate_note_cuts_on_word_boundary_and_avoids_broken_markdown() {
        // Short notes pass through unchanged.
        let short = "**Saved artifacts.** Keep previews in `Library`.";
        assert_eq!(truncate_note(short), short);

        // Exact boundary (MAX_NOTE_CHARS) passes through unchanged.
        let exact: String = "a".repeat(MAX_NOTE_CHARS);
        assert_eq!(truncate_note(&exact), exact);

        // Prose longer than MAX_NOTE_CHARS cuts at a word boundary without trailing punctuation noise.
        let prose = "**Saved artifacts.** Ask the assistant to build an interactive page, or choose 'Save' on an HTML preview to keep it in Library > Artifacts. You can attach it to another chat or restore an earlier version later.";
        let cut = truncate_note(prose);
        assert!(cut.ends_with('…'), "{cut}");
        assert!(!cut.ends_with("ver…"), "should not slice mid-word: {cut}");
        assert!(
            cut.ends_with("earlier…"),
            "expected clean word boundary: {cut}"
        );
        assert!(cut.chars().count() <= MAX_NOTE_CHARS);

        // Unclosed inline code span at the cutoff is trimmed back cleanly.
        let with_code = format!(
            "**Config.** {} `VERY_LONG_ENVIRONMENT_VARIABLE_NAME` for extra control.",
            "word ".repeat(35).trim_end()
        );
        let cut_code = truncate_note(&with_code);
        assert_eq!(cut_code.matches('`').count() % 2, 0, "{cut_code}");
        assert!(cut_code.ends_with('…'), "{cut_code}");

        // Unclosed Markdown link at the cutoff is trimmed back cleanly.
        let with_link = format!(
            "**Docs.** {} [migration guide](https://example.com/very/long/migration/guide/path/that/exceeds/the/limit).",
            "word ".repeat(34).trim_end()
        );
        let cut_link = truncate_note(&with_link);
        assert!(!cut_link.contains("]("), "{cut_link}");
        assert!(cut_link.ends_with('…'), "{cut_link}");

        // Unclosed `**` at the cutoff is trimmed back cleanly.
        let with_bold = format!(
            "**Feature.** {} **Important breaking change that wraps past the character budget**.",
            "word ".repeat(34).trim_end()
        );
        let cut_bold = truncate_note(&with_bold);
        assert_eq!(cut_bold.matches("**").count() % 2, 0, "{cut_bold}");
        assert!(cut_bold.ends_with('…'), "{cut_bold}");
    }

    #[tokio::test]
    async fn manifest_sources_track_pinned_commits_and_tags_alongside_git_remote() {
        let fx = setup_shallow_clone_fixture();
        let pinned = "0462928a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e";
        let newer = "99887766554433221100aabbccddeeff00112233";

        let with_sources = format!(
            "{}\nsources:\n  deposit-backend:\n    repo: ethstaker/deposit-backend\n    branch: master\n    commit: {pinned}\n    buildArg: DEPOSIT_BACKEND_COMMIT\n  ui-kit:\n    repo: ethstaker/ui-kit\n    tag: v1.0.0\n",
            manifest_yaml("0.1.0", "/data")
        );
        std::fs::write(fx.user_dir.join("pocket.yaml"), &with_sources).unwrap();

        let compare_body = format!(
            r#"{{
              "status": "ahead",
              "ahead_by": 2,
              "html_url": "https://github.com/ethstaker/deposit-backend/compare/{pinned}...master",
              "commits": [
                {{"sha": "1111111111111111111111111111111111111111", "commit": {{"message": "Fix deposit validation"}}}},
                {{"sha": "{newer}", "commit": {{"message": "Add Pectra support\n\nDetailed body"}}}}
              ]
            }}"#
        );
        let release_body = r#"{
            "tag_name": "v1.2.0",
            "name": "v1.2.0 Release",
            "html_url": "https://github.com/ethstaker/ui-kit/releases/tag/v1.2.0",
            "body": "- Improved dark mode\n- Fixed table sorting"
        }"#
        .to_owned();

        let routes = std::sync::Arc::new(std::sync::Mutex::new(vec![
            (
                format!("/repos/ethstaker/deposit-backend/compare/{pinned}...master"),
                200,
                compare_body,
            ),
            (
                "/repos/ethstaker/ui-kit/releases/latest".to_owned(),
                200,
                release_body,
            ),
        ]));
        let api_base = spawn_mock_github_api(routes.clone()).await;

        let status = check_project_upstream_from_api_base(&fx.ctx, &fx.project.id, true, &api_base)
            .await
            .expect("check with sources");
        // Main Git remote stays UpToDate while both declared sources report UpdateAvailable.
        assert_eq!(status.mode, Some(UpstreamMode::Git));
        assert_eq!(status.state, UpstreamState::UpToDate);
        assert_eq!(status.sources.len(), 2);

        let backend = &status.sources[0];
        assert_eq!(backend.name, "deposit-backend");
        assert_eq!(backend.repo, "ethstaker/deposit-backend");
        assert_eq!(backend.branch.as_deref(), Some("master"));
        assert_eq!(backend.state, UpstreamState::UpdateAvailable);
        assert_eq!(backend.tracked_kind, Some(WatchedRefKind::Commit));
        assert_eq!(backend.pinned_ref.as_deref(), Some("0462928"));
        assert_eq!(backend.latest_ref.as_deref(), Some("9988776"));
        assert_eq!(backend.latest_commit.as_deref(), Some(newer));
        assert_eq!(backend.behind, 2);
        assert_eq!(backend.build_arg.as_deref(), Some("DEPOSIT_BACKEND_COMMIT"));
        assert_eq!(
            backend.compare_url.as_deref(),
            Some(
                format!("https://github.com/ethstaker/deposit-backend/compare/{pinned}...master")
                    .as_str()
            )
        );
        // Newest commit appears first.
        assert_eq!(
            backend.notes,
            vec![
                "Add Pectra support".to_owned(),
                "Fix deposit validation".to_owned(),
            ]
        );

        let ui = &status.sources[1];
        assert_eq!(ui.name, "ui-kit");
        assert_eq!(ui.state, UpstreamState::UpdateAvailable);
        assert_eq!(ui.tracked_kind, Some(WatchedRefKind::Release));
        assert_eq!(ui.pinned_ref.as_deref(), Some("v1.0.0"));
        assert_eq!(ui.latest_ref.as_deref(), Some("v1.2.0"));
        assert_eq!(ui.behind, 1);
        assert_eq!(
            ui.compare_url.as_deref(),
            Some("https://github.com/ethstaker/ui-kit/compare/v1.0.0...v1.2.0")
        );
        assert_eq!(
            ui.notes,
            vec![
                "Improved dark mode".to_owned(),
                "Fixed table sorting".to_owned(),
            ]
        );

        // Background batch summary rolls up source updates so the sidebar cue triggers.
        let summary_map =
            check_all_projects_upstream_from_api_base(&fx.ctx, false, false, &api_base)
                .await
                .expect("batch summary");
        let summary = summary_map.get(&fx.project.id).expect("summary present");
        assert_eq!(summary.state, UpstreamState::UpdateAvailable);
        assert_eq!(summary.source_updates, 2);
        assert_eq!(summary.behind, 3);

        // Editing pocket.yaml locally to bump `deposit-backend` to `newer` invalidates
        // its cache immediately and marks it UpToDate on the next check.
        routes.lock().unwrap().push((
            format!("/repos/ethstaker/deposit-backend/compare/{newer}...master"),
            200,
            format!(
                r#"{{"status": "identical", "ahead_by": 0, "commits": [], "base_commit": {{"sha": "{newer}"}}}}"#
            ),
        ));
        let bumped = with_sources.replace(pinned, newer);
        std::fs::write(fx.user_dir.join("pocket.yaml"), &bumped).unwrap();

        let after_bump =
            check_project_upstream_from_api_base(&fx.ctx, &fx.project.id, false, &api_base)
                .await
                .expect("check after bump");
        let backend_after = &after_bump.sources[0];
        assert_eq!(backend_after.state, UpstreamState::UpToDate);
        assert_eq!(backend_after.behind, 0);
        assert!(backend_after.notes.is_empty());
        assert!(backend_after.compare_url.is_none());
    }

    #[tokio::test]
    async fn manifest_sources_isolate_errors_per_source() {
        let (_tmp, ctx, dir, project) = setup_local_wrapper_project("0.1.0");
        let pinned = "abcdef1234567890abcdef1234567890abcdef12";
        let yaml = format!(
            "{}\nsources:\n  broken:\n    repo: ethstaker/missing-repo\n    branch: main\n    commit: {pinned}\n  healthy:\n    repo: ethstaker/healthy-repo\n    tag: v2.0.0\n",
            manifest_yaml("0.1.0", "/data")
        );
        std::fs::write(dir.join("pocket.yaml"), &yaml).unwrap();

        let routes = std::sync::Arc::new(std::sync::Mutex::new(vec![(
            "/repos/ethstaker/healthy-repo/releases/latest".to_owned(),
            200,
            r#"{"tag_name": "v2.0.0", "html_url": "https://github.com/ethstaker/healthy-repo/releases/tag/v2.0.0", "body": ""}"#.to_owned(),
        )]));
        let api_base = spawn_mock_github_api(routes).await;

        let status = check_project_upstream_from_api_base(&ctx, &project.id, true, &api_base)
            .await
            .expect("check succeeds despite one failing source");
        assert_eq!(status.state, UpstreamState::NoRemote);
        assert_eq!(status.sources.len(), 2);
        assert_eq!(status.sources[0].name, "broken");
        assert!(status.sources[0].fetch_error.is_some());
        assert_eq!(status.sources[1].name, "healthy");
        assert_eq!(status.sources[1].state, UpstreamState::UpToDate);
        assert!(status.sources[1].fetch_error.is_none());
    }
}
