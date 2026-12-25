//! Published Pocket releases. Unlike an upstream watch, Stable never falls
//! through to tags or commits if GitHub has no published release.
use crate::github_install::{read_response_bounded, valid_branch_ref, GitHubRepo};
use crate::{development, git, hub::parse_git_remote_github_repo, AppContext};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::Duration;

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Release {
    #[serde(rename = "tag_name")]
    pub tag: String,
    pub name: Option<String>,
    pub body: Option<String>,
    draft: bool,
    prerelease: bool,
}

pub(crate) fn matches_version_tag(tag: &str, version: &str) -> bool {
    let bare = version.strip_prefix('v').unwrap_or(version);
    tag == version || tag == format!("v{bare}") || tag == format!("pocket-v{bare}")
}

impl Release {
    pub fn check_version(&self, version: &str) -> Result<(), String> {
        if matches_version_tag(&self.tag, version) {
            Ok(())
        } else {
            Err(format!("Release tag '{}' must match metadata.version '{}' in the released pocket.yaml (optional v or pocket-v prefix).", self.tag, version))
        }
    }
}

pub(crate) async fn latest(
    client: &reqwest::Client,
    api: &str,
    repo: &GitHubRepo,
) -> Result<Release, String> {
    let slug = repo.display_slug();
    let response = client
        .get(format!("{api}/repos/{slug}/releases/latest"))
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|err| format!("Could not check releases for {slug}: {err}"))?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(format!("No public stable release found for {slug}. Publish a GitHub release with a tag matching metadata.version. Drafts, prereleases and tags alone do not qualify."));
    }
    if !response.status().is_success() {
        return Err(format!(
            "Could not check releases for {slug} (HTTP {}).",
            response.status()
        ));
    }
    let bytes = read_response_bounded(
        response,
        512 * 1024,
        "GitHub release is too large.",
        "Could not read release",
    )
    .await?;
    let release: Release = serde_json::from_slice(&bytes)
        .map_err(|e| format!("Invalid GitHub release for {slug}: {e}"))?;
    if release.draft
        || release.prerelease
        || !valid_branch_ref(&release.tag)
        || release.tag.contains('/')
    {
        return Err(format!(
            "Expected a published stable release tagged with the Pocket version for {slug}."
        ));
    }
    Ok(release)
}

/// Everything the user reviews before confirming an external write.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleasePlan {
    pub repo: String,
    pub branch: String,
    pub commit: String,
    pub tag: String,
}

fn local_plan(folder: &Path) -> Result<ReleasePlan, String> {
    let bin = git::find_git().ok_or("Git is required to publish a release.")?;
    if git::work_tree_location(&bin, folder) != git::WorkTreeLocation::Root {
        return Err("Publish this Pocket from its own Git repository.".into());
    }
    let run = |args: &[&str]| git::run_text(&bin, folder, args);
    let origin_url = run(&["remote", "get-url", "origin"])?;
    let repo = parse_git_remote_github_repo(&origin_url)
        .ok_or("Set origin to the Pocket's GitHub repository.")?
        .display_slug();
    let branch = run(&["symbolic-ref", "--short", "HEAD"])?;
    if !valid_branch_ref(&branch) {
        return Err("Choose a valid GitHub branch before publishing.".into());
    }
    let commit = run(&["rev-parse", "HEAD"])?;
    if !run(&["status", "--porcelain", "--untracked-files=normal"])?.is_empty() {
        return Err("Commit and push your changes before publishing a release.".into());
    }
    let yaml = run(&["show", &format!("{commit}:pocket.yaml")])?;
    let version = crate::manifest::parse_manifest(&yaml)?.metadata.version;
    let bare = version.strip_prefix('v').unwrap_or(&version);
    let default_tag = format!("v{bare}");
    let default_tag_commit = run(&[
        "rev-parse",
        "--verify",
        &format!("refs/tags/{default_tag}^{{commit}}"),
    ])
    .ok();
    let has_distinct_upstream = run(&["remote", "get-url", "upstream"])
        .ok()
        .is_some_and(|up| match parse_git_remote_github_repo(&up) {
            Some(up_repo) => !up_repo.display_slug().eq_ignore_ascii_case(&repo),
            None => up.trim() != origin_url.trim(),
        });
    let tag = if default_tag_commit.as_deref() == Some(commit.as_str()) {
        default_tag
    } else if has_distinct_upstream || default_tag_commit.is_some() {
        format!("pocket-v{bare}")
    } else {
        default_tag
    };
    if !valid_branch_ref(&tag) || tag.contains('/') {
        return Err("Use a metadata.version that is valid as a GitHub release tag.".into());
    }
    Ok(ReleasePlan {
        repo,
        branch,
        commit,
        tag,
    })
}

pub async fn prepare_release(ctx: &AppContext, id: &str) -> Result<ReleasePlan, String> {
    let store = ctx.store();
    let id = id.to_owned();
    tokio::task::spawn_blocking(move || local_plan(&development::folder(&store, &id)?))
        .await
        .map_err(|_| "Preparing a release was interrupted.".to_owned())?
}

fn gh_path() -> &'static str {
    ["/opt/homebrew/bin/gh", "/usr/local/bin/gh", "/usr/bin/gh"]
        .into_iter()
        .find(|p| Path::new(p).is_file())
        .unwrap_or("gh")
}

async fn gh(bin: &str, args: &[&str]) -> Result<String, String> {
    let mut command = tokio::process::Command::new(bin);
    command
        .args(args)
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_HOST", "github.com")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(30), command.output())
        .await
        .map_err(|_| "GitHub timed out. Check the repository's releases before retrying.")?
        .map_err(|_| "Install GitHub CLI (gh) on the Pockets host and run gh auth login.")?;
    if !out.status.success() {
        let detail = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "GitHub CLI failed. Check gh auth login and repository permissions. {}",
            detail.lines().next().unwrap_or_default()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

pub async fn publish_release(
    ctx: &AppContext,
    id: &str,
    confirmed: ReleasePlan,
    title: String,
    notes: String,
) -> Result<String, String> {
    let plan = prepare_release(ctx, id).await?;
    if plan != confirmed {
        return Err("The repository changed. Review the release again.".into());
    }
    if title.chars().count() > 200 || title.chars().any(char::is_control) {
        return Err("Use a single-line release title of up to 200 characters.".into());
    }
    if notes.len() > 16000 {
        return Err("Keep release notes under 16,000 bytes.".into());
    }
    publish_with_gh(gh_path(), &plan, &title, &notes).await
}

async fn publish_with_gh(
    bin: &str,
    plan: &ReleasePlan,
    title: &str,
    notes: &str,
) -> Result<String, String> {
    let slug = &plan.repo;
    let tag = &plan.tag;
    let branch = format!("repos/{slug}/git/ref/heads/{}", plan.branch);
    if gh(bin, &["api", &branch, "--jq", ".object.sha"]).await? != plan.commit {
        return Err(format!(
            "Push {} to {slug} and verify the remote branch matches your local commit.",
            plan.branch
        ));
    }
    // GitHub ignores --target for an existing tag. Never publish another commit.
    let tags = format!("repos/{slug}/git/matching-refs/tags/{tag}");
    let refs = gh(bin, &["api", &tags, "--jq", ".[].ref"]).await?;
    if refs.lines().any(|r| r == format!("refs/tags/{tag}")) {
        let path = format!("repos/{slug}/commits/refs/tags/{tag}");
        if gh(bin, &["api", &path, "--jq", ".sha"]).await? != plan.commit {
            let hint = if tag.starts_with("pocket-") {
                "Bump metadata.version and push again.".to_owned()
            } else {
                format!(
                    "Bump metadata.version and push again, or on an upstream fork add the 'upstream' remote (or publish a pocket-{tag} release) to avoid colliding with upstream tags."
                )
            };
            return Err(format!(
                "Tag {tag} already points to a different commit. {hint}"
            ));
        }
    }
    let mut args = vec![
        "release",
        "create",
        tag,
        "--repo",
        slug,
        "--target",
        &plan.commit,
        "--title",
        if title.trim().is_empty() {
            tag
        } else {
            title.trim()
        },
        "--latest",
    ];
    if notes.trim().is_empty() {
        args.push("--generate-notes");
    } else {
        args.extend(["--notes", notes.trim()]);
    }
    gh(bin, &args).await?;
    Ok(format!("https://github.com/{slug}/releases/tag/{tag}"))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[tokio::test]
    async fn publisher_checks_branch_and_existing_tag_before_creating_release() {
        let temp = tempfile::tempdir().unwrap();
        let executable = temp.path().join("mock-gh");
        std::fs::write(
            &executable,
            r#"#!/bin/sh
set -eu
case "$2" in
  repos/alice/demo/git/ref/heads/main) echo abc ;;
  repos/alice/demo/git/matching-refs/tags/v1) echo refs/tags/v1 ;;
  repos/alice/demo/commits/refs/tags/v1) echo def ;;
  repos/alice/demo/git/matching-refs/tags/v2) ;;
  create) printf '%s\n' "$@" > "$0.args" ;;
  *) exit 1 ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let bin = executable.to_str().unwrap();
        let mut plan = ReleasePlan {
            repo: "alice/demo".into(),
            branch: "main".into(),
            commit: "unpublished".into(),
            tag: "v1".into(),
        };
        assert!(publish_with_gh(bin, &plan, "", "")
            .await
            .unwrap_err()
            .contains("Push"));
        plan.commit = "abc".into();
        assert!(publish_with_gh(bin, &plan, "", "")
            .await
            .unwrap_err()
            .contains("different commit"));
        let args = executable.with_extension("args");
        assert!(!args.exists());
        plan.tag = "v2".into();
        assert_eq!(
            publish_with_gh(bin, &plan, "", "").await.unwrap(),
            "https://github.com/alice/demo/releases/tag/v2"
        );
        assert_eq!(
            std::fs::read_to_string(&args)
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            [
                "release",
                "create",
                "v2",
                "--repo",
                "alice/demo",
                "--target",
                "abc",
                "--title",
                "v2",
                "--latest",
                "--generate-notes"
            ]
        );
        publish_with_gh(bin, &plan, "Demo v2", "Fixed sync")
            .await
            .unwrap();
        assert!(std::fs::read_to_string(args)
            .unwrap()
            .ends_with("--title\nDemo v2\n--latest\n--notes\nFixed sync\n"));
    }

    #[test]
    fn release_version_matching_accepts_plain_v_and_fork_safe_pocket_v_tags() {
        assert!(matches_version_tag("1.0.0", "1.0.0"));
        assert!(matches_version_tag("v1.0.0", "1.0.0"));
        assert!(matches_version_tag("pocket-v1.0.0", "1.0.0"));
        assert!(matches_version_tag("v1.0.0", "v1.0.0"));
        assert!(matches_version_tag("pocket-v1.0.0", "v1.0.0"));
        assert!(!matches_version_tag("v1.0.1", "1.0.0"));
        assert!(!matches_version_tag("pocket-v1.0.1", "1.0.0"));
    }

    #[test]
    fn local_plan_uses_pocket_v_tag_for_forks_and_colliding_tags() {
        let Some(git_bin) = git::find_git() else {
            return;
        };
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let run = |args: &[&str]| git::run_text(&git_bin, dir, args).unwrap();

        run(&["init", "-b", "main"]);
        run(&["config", "user.name", "Test"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&[
            "remote",
            "add",
            "origin",
            "https://github.com/alice/demo.git",
        ]);

        let manifest = r#"apiVersion: pockets.dev/v1alpha1
kind: Pocket
metadata:
  id: demo
  name: Demo
  version: "1.0.0"
  description: Demo pocket
runtime:
  image: localhost/pockets-demo:0.1.0
  architectures: [arm64, amd64]
web:
  port: 8080
  healthcheck: /health
storage:
  name: data
  path: /data
"#;
        std::fs::write(dir.join("README.md"), "# Demo\n").unwrap();
        run(&["add", "README.md"]);
        run(&["commit", "-m", "upstream initial"]);
        run(&["tag", "v1.0.0"]);

        std::fs::write(dir.join("pocket.yaml"), manifest).unwrap();
        run(&["add", "pocket.yaml"]);
        run(&["commit", "-m", "pocketize"]);

        // Inherited v1.0.0 tag points to an earlier commit -> fork-safe pocket-v1.0.0.
        let collided = local_plan(dir).unwrap();
        assert_eq!(collided.tag, "pocket-v1.0.0");

        // Remove the colliding tag -> standalone repo uses standard v1.0.0.
        run(&["tag", "-d", "v1.0.0"]);
        let standalone = local_plan(dir).unwrap();
        assert_eq!(standalone.tag, "v1.0.0");

        // Adding a distinct upstream remote (fork layout) switches to pocket-v1.0.0.
        run(&[
            "remote",
            "add",
            "upstream",
            "https://github.com/upstream-org/demo.git",
        ]);
        let fork_plan = local_plan(dir).unwrap();
        assert_eq!(fork_plan.tag, "pocket-v1.0.0");

        // If the user explicitly tagged HEAD as v1.0.0 already, honor it.
        run(&["tag", "v1.0.0"]);
        let explicit_head = local_plan(dir).unwrap();
        assert_eq!(explicit_head.tag, "v1.0.0");
    }
}
