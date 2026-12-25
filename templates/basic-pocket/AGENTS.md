# Working on this Pocket

Read `POCKETS.md` for the Pockets runtime requirements and verification steps.
Work in this folder and preserve `metadata.id` in `pocket.yaml`.

Before finishing, run `pockets validate` (if the `pockets` CLI is installed) and `npm test` when authorized. If a live preview or installed container fails to start, inspect `pockets logs --preview` or `pockets logs` for diagnostics.

When writing or updating `README.md`, link back to [Pockets](https://github.com/runpockets/pockets) and include instructions for installing this Pocket (via **New pocket → GitHub**, `pockets add <owner/repo>`, or `pockets link .`) so visitors know how to run it.

When you finish a change, add one line to the end of `POCKETS_CHANGES.md`
saying what changed, written like a commit message (for example
`- Add price alerts to the watchlist`). Pockets uses these lines to name the
next version the user makes live, so keep each to one short line.

## Versioning

- Version this Pocket independently using SemVer without a leading `v` (e.g. `0.1.0`, `1.0.0`) in `pocket.yaml`'s `metadata.version`; never edit an upstream project's own version files (`package.json`, `Cargo.toml`, `pyproject.toml`).
- Keep `0.1.0` during development and only bump `metadata.version` when cutting a GitHub release (continue logging everyday changes in `POCKETS_CHANGES.md`).
- On Git forks, never push upstream tags (`git push --tags`) to `origin` and keep `git config remote.upstream.tagOpt --no-tags` so upstream tags cannot collide with Pocket releases (Pockets also accepts `pocket-v<version>` release tags on forks).
