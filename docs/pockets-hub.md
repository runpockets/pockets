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

- **Live descriptions stay in sync:** When Pockets loads the Hub, it fetches
  each listed repository's root `pocket.yaml` (`raw.githubusercontent.com/<owner>/<repo>/HEAD/pocket.yaml`,
  or `refs/heads/<branch>/pocket.yaml` when an entry specifies `branch`)
  and validates it with Pockets' canonical manifest parser. The card's title,
  version, and description come directly from `pocket.yaml`, the exact same
  metadata shown on the live Pocket card.
- **Offline & day-1 resilience:** Pockets caches the Hub catalog for 15 minutes
  and ships a bundled fallback (`crates/pockets-core/src/assets/hub-catalog.json`)
  containing CoinKiwi so new users still see featured Pockets offline.
- **No app release required to add Pockets:** Merging a PR into `catalog.json`
  makes the Pocket immediately discoverable by existing Pockets users.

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

- **[`hub/scripts/validate-catalog.mjs`](../hub/scripts/validate-catalog.mjs)** (with unit tests in [`hub/scripts/validate-catalog.test.mjs`](../hub/scripts/validate-catalog.test.mjs)): validates `catalog.json` structure (preventing duplicate entries and non-maintainer `verified: true` edits), fetches each repository's `pocket.yaml` and `Containerfile` (or `compose.yaml` for `v1alpha2` Compose Pockets), enforces the full manifest schema and security audits (non-root `USER`, no placeholder `Containerfile`, no `curl|sh`, no sockets, no hardcoded `ENV` secrets, and sandbox-safe Compose rules), and audits the repo tree for symlinks, committed secrets, and required `README.md` + `LICENSE`.
- **[`hub/.github/workflows/validate-catalog.yml`](../hub/.github/workflows/validate-catalog.yml)**: runs validator unit tests and validates `catalog.json` on every PR and push using the base branch's trusted copy of `validate-catalog.mjs` and `catalog.json`.
- **[`hub/.github/workflows/submission-ack.yml`](../hub/.github/workflows/submission-ack.yml)**: posts an acknowledgement comment on new submission PRs.
- **[`hub/.github/PULL_REQUEST_TEMPLATE.md`](../hub/.github/PULL_REQUEST_TEMPLATE.md)**: pull request template used when submitting a Pocket via the **Open PR on GitHub** action in the in-app **Submit to Pockets Hub** readiness panel.

You can validate a local Pocket folder against the same Hub rules before opening a PR:

```sh
pockets validate ./my-pocket
node hub/scripts/validate-catalog.mjs --local ./my-pocket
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
   git checkout -b pockets
   ```

2. **Pocketize in place** with `pockets init` (or **New pocket → Local folder → Adapt this folder in place**). Put Pocket-specific installation docs in `POCKETS_README.md` instead of editing `README.md` so upstream merges stay conflict-free, and preserve upstream's root `LICENSE`.
3. **Validate locally** (`pockets validate .` and `node hub/scripts/validate-catalog.mjs --local .`), then push your branch (`git push -u origin pockets`).
4. **Submit to Pockets Hub** from the dashboard — Pockets auto-detects your fork and non-default `pockets` branch and generates the `catalog.json` entry with `"branch": "pockets"`.
5. **Follow upstream updates:** Because your fork has a Git remote named `upstream`, Pockets automatically checks `upstream` (instead of `origin`), flags incoming commits, and generates a merge prompt for syncing `upstream/<default>` into `pockets`. Keep `main` fast-forwarded (`git fetch upstream && git checkout main && git merge --ff-only upstream/main`), merge into `pockets`, bump `metadata.version` + `POCKETS_CHANGES.md`, and push `origin pockets` so Hub users receive a clean fast-forward update.

### Flow B: Standalone wrapper repository (published container images)

Use this when upstream publishes official container images or Compose files (or when the upstream source tree exceeds Pockets' 10,000-file / 250 MiB snapshot limits):

1. Import the app via **New pocket → GitHub → Create wrapper** (or **Import Compose**) with **Watch upstream repository for updates** checked.
2. Adapt `pocket.yaml` and `compose.yaml` to pin the upstream image tag, and include root `README.md` + `LICENSE`.
3. Initialize Git and push the lightweight wrapper folder to its own GitHub repository (`origin`), then submit it via **Submit to Pockets Hub**.
4. Your explicit **Watch upstream** configuration continues to take precedence over `origin` even after publishing (and can be configured or changed any time under **Updates → Watch upstream repo…**). When upstream ships a new release, upgrade your pinned tag, bump `metadata.version`, and push so Hub users get the update.

## Testing a custom catalog locally

Point the Pockets daemon at any HTTPS or loopback `catalog.json` using
`POCKETS_HUB_URL`:

```sh
POCKETS_HUB_URL=http://127.0.0.1:9000/catalog.json npm run dev:daemon
```
