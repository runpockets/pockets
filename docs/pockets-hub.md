# Pockets Hub

Pockets Hub is a lightweight GitHub index repository (`runpockets/pockets-hub`)
that lists curated, ready-to-pull Pocket applications shown on the **New pocket**
screen.

## Architecture: index repo + independent app repos

Each Pocket app stays in its **own** GitHub repository (for example,
`runpockets/coinkiwi`), with its own `pocket.yaml`, `Containerfile`, git
history, issues, and releases.

`runpockets/pockets-hub` only stores a single `catalog.json` file referencing
those repositories:

- **Released metadata** comes from the latest published stable GitHub release.
  Pockets reads `pocket.yaml` and the build files at the release tag. The tag
  must match `metadata.version`, with an optional `v` or `pocket-v` prefix
  (for example `v1.0.0` or `pocket-v1.0.0` for `metadata.version: "1.0.0"`).
- **Offline & day-1 resilience:** Pockets caches the Hub catalog for 15 minutes
  and ships a bundled fallback (`crates/pockets-core/src/assets/hub-catalog.json`)
  containing CoinKiwi so new users still see featured Pockets offline.
- Merging a catalog PR makes the Pocket discoverable without shipping a new version of the Pockets dashboard.

## Publishing and tracking releases

Publish the first stable GitHub release before submitting a Pocket. A tag alone,
a draft or a prerelease does not qualify. The Hub validator checks the released
commit, including its manifest, build files and tree, and checks that the
selected branch contains that commit. Before enabling this validator on an
existing catalog, publish a matching release for every listing.

1. Set `metadata.version` in `pocket.yaml`, test the Pocket, then commit and push.
2. On the machine running Pockets, sign in with `gh auth login` using an account
   with permission to publish to the repository.
3. In the linked Pocket's workspace, open **Publish release → Review release**.
   Confirm the repository, branch, commit and tag. Optionally edit the title. Enter release notes or
   leave them blank for GitHub to generate them. Confirm **Publish v… on GitHub**.
   Pockets requires a clean working tree and checks that the branch tip on GitHub
   matches the reviewed commit. It never pushes local changes or moves existing tags.
   You can also publish the release directly on GitHub.
4. For a first listing, open **Submit to Pockets Hub → Verify GitHub repo**.

**Stable releases** is the default for new Hub installs. Pulling an update
uses the released commit. Newer branch commits remain outside the Pocket
until the maintainer releases them. If a stable release cannot be verified,
the user can explicitly select **Latest commits** on the Hub card.

**Latest commits** follows the catalog branch or the repository default branch.
Direct GitHub imports, `pockets add` and previously linked repositories keep
their existing behavior. To change a GitHub checkout's channel, use
**Updates → Update channel**. Switching changes future checks without resetting
the folder or restarting the app. A separate upstream watch or fork remote
continues to take precedence.

For a Git-tracked Pocket, choose **Updates → Upstream branch** to preview
another branch on the active remote. If you use **Stable releases**, switch
to **Latest commits** first. Pockets remembers the choice locally for that
remote. Choose **Automatic** to resume normal Git branch detection.

Selecting a branch fetches its commits for review and leaves the checked-out
branch and files unchanged. **Pull update** fast-forwards the current local
branch when safe. Choose **Update** to deploy the change.

## `catalog.json` format

Create `catalog.json` at the root of `runpockets/pockets-hub` on the `main`
branch:

```json
{
  "version": 1,
  "pockets": [
    {
      "repo": "runpockets/coinkiwi",
      "name": "CoinKiwi",
      "description": "Self-hosted crypto portfolio and price tracker.",
      "verified": true
    }
  ]
}
```

Field notes:

- `repo` _(required)_: Public GitHub repository slug (`owner/repo`).
- `branch` _(optional)_: Specific Git branch containing the Pocket adaptation
  (for example, `"pockets"` on an upstream fork whose `main`/`master` branch
  stays clean to receive upstream changes). Omit to use the repository's
  default branch.
- `name`, `description` _(optional fallback)_: Used only when the repo is
  unreachable or offline; overridden automatically by `metadata.name` and
  `metadata.description` from the repository's `pocket.yaml`.
- `verified` _(optional)_: Displays the `Verified` badge on the Hub card.

## Automated PR validation & submission workflows for `runpockets/pockets-hub`

The canonical Hub repository templates and workflows live under [`hub/`](../hub/):

- **[`hub/scripts/validate-catalog.mjs`](../hub/scripts/validate-catalog.mjs)** (with unit tests in [`hub/scripts/validate-catalog.test.mjs`](../hub/scripts/validate-catalog.test.mjs)): validates `catalog.json` structure (preventing duplicate entries and non-maintainer `verified: true` edits), fetches each repository's `pocket.yaml` and `Containerfile` (or the base Compose file and all declared overrides for `v1alpha2` Compose Pockets), enforces the full manifest schema and security audits (non-root `USER`, no placeholder `Containerfile`, no `curl|sh`, no sockets, no hardcoded `ENV` secrets, and sandbox-safe Compose rules), and audits the repo tree for symlinks, committed secrets, and required `README.md` + `LICENSE`.
- **[`hub/.github/workflows/validate-catalog.yml`](../hub/.github/workflows/validate-catalog.yml)**: runs validator unit tests and validates `catalog.json` on every PR and push using the base branch's trusted copy of `validate-catalog.mjs` and `catalog.json`.
- **[`hub/.github/workflows/submission-ack.yml`](../hub/.github/workflows/submission-ack.yml)**: posts an acknowledgement comment on new submission PRs.
- **[`hub/.github/PULL_REQUEST_TEMPLATE.md`](../hub/.github/PULL_REQUEST_TEMPLATE.md)**: pull request template used when submitting a Pocket via the **Open PR on GitHub** action in the in-app **Submit to Pockets Hub** readiness panel.

From the app checkout, run `npm ci` once to install the pinned YAML parser. Then check your local folder before opening a PR.

```sh
pockets validate ./my-pocket
node hub/scripts/validate-catalog.mjs --local ./my-pocket
```

When maintainers update the canonical templates, docs, workflows, or validator under `hub/`, keep `runpockets/pockets-hub` in sync without touching its live `catalog.json`:

```sh
npm run hub:check            # compare hub/ against ../pockets-hub or live main
npm run hub:sync             # copy canonical files into ../pockets-hub & run tests
npm run hub:sync -- --push   # same, then commit and push to pockets-hub main
```

## Maintaining an upstream repository for Pockets Hub

When adapting an existing open-source project for Pockets Hub, keep `pocket.yaml` at the **repository root** (nested `pocket/` subfolders are not accepted by the Hub) and pick one of two standard layouts depending on how upstream ships:

### Flow A: Fork + `pockets` branch (building from source)

Use this when you build the app from source or adapt its files directly:

1. **Fork** the upstream repository on GitHub, clone your fork (`origin`), add the original repo as `upstream`, and work on a dedicated `pockets` branch so `main`/`master` stays clean:

   ```sh
   git clone https://github.com/<you>/<repo>.git
   cd <repo>
   git remote add upstream https://github.com/<upstream-owner>/<repo>.git
   git config remote.upstream.tagOpt --no-tags
   git checkout -b pockets
   ```

2. **Pocketize in place** with `pockets init` (or **New pocket → Local folder → Adapt this folder in place**). Put Pocket-specific installation docs in `POCKETS_README.md` instead of editing `README.md` so upstream merges stay conflict-free, preserve upstream's root `LICENSE`, and never edit upstream's own version files (`package.json`, `Cargo.toml`, `pyproject.toml`).
3. **Validate locally** (`pockets validate .` and `node hub/scripts/validate-catalog.mjs --local .`), then push your branch (`git push -u origin pockets` — never `git push --tags`) and publish a stable release from it. When an `upstream` remote is configured (or `v<version>` already points to an upstream commit), **Publish release** automatically uses a fork-safe `pocket-v<version>` tag so Pocket releases never collide with inherited upstream tags. Mention the synced upstream version in the release title/notes (for example `v1.0.0 · Upstream <ver>`).
4. **Submit to Pockets Hub** from the dashboard — Pockets auto-detects your fork and non-default `pockets` branch and generates the `catalog.json` entry with `"branch": "pockets"`.
5. **Follow upstream updates:** Because your fork has a Git remote named `upstream`, Pockets automatically checks `upstream` (instead of `origin`), flags incoming commits, and generates a merge prompt for syncing `upstream/<default>` into `pockets`. Keep `main` fast-forwarded (`git fetch upstream && git checkout main && git merge --ff-only upstream/main`), merge into `pockets`, bump `metadata.version` + `POCKETS_CHANGES.md`, push to `origin pockets` and publish a new stable release.

### Flow B: Standalone wrapper repository (published container images)

Give the Pocket its own version. For example, a release titled **Jellyfin Pocket
v1.0.0 · Jellyfin 12.4** uses tag `v1.0.0`, `metadata.version: "1.0.0"` and
the Jellyfin 12.4 image. A packaging fix can ship as `v1.0.1` with that same
image. For a Compose entrypoint image matching the watched GitHub repository,
the upstream watch compares the image tag with the upstream release.

Use this when upstream publishes official container images or Compose files (or when the upstream source tree exceeds Pockets' 10,000-file / 250 MiB snapshot limits):

1. Import the app via **New pocket → GitHub → Create wrapper** (or **Import Compose**) with **Watch upstream repository for updates** checked.
2. Adapt `pocket.yaml` and `compose.yaml` to pin the upstream image tag, and include root `README.md` + `LICENSE`.
3. Initialize Git and push the lightweight wrapper folder to its own GitHub repository (`origin`), publish a stable release, then submit it via **Submit to Pockets Hub**.
4. Your explicit **Watch upstream** configuration continues to take precedence over `origin` even after publishing (and can be configured or changed any time under **Updates → Watch upstream repo…**). **Updates** links to both: **Pocket repo** (`origin`) and **Watching** (upstream). When upstream ships a new release, upgrade your pinned tag, bump `metadata.version`, push and publish a new stable release.

## Testing a custom catalog locally

Point the Pockets daemon at any HTTPS or loopback `catalog.json` using
`POCKETS_HUB_URL`:

```sh
POCKETS_HUB_URL=http://127.0.0.1:9000/catalog.json npm run dev:daemon
```
