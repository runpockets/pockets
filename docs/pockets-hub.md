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

## Testing a custom catalog locally

Point the Pockets daemon at any HTTPS or loopback `catalog.json` using
`POCKETS_HUB_URL`:

```sh
POCKETS_HUB_URL=http://127.0.0.1:9000/catalog.json npm run dev:daemon
```
