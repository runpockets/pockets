# Pockets Hub

The curated repository index for [Pockets](https://github.com/runpockets/pockets).

Each Pocket lives in its own independent GitHub repository. This repository only maintains `catalog.json`, which Pockets fetches to populate the **Pockets Hub** section on the **New pocket** screen. Each card's title, version, and description are pulled directly from the latest stable release of the listed repository. Users can opt into tracking branch commits instead.

## Submitting a Pocket

1. Make sure your public GitHub repository has:
   - A valid `pocket.yaml` (`pockets.dev/v1alpha1` or `pockets.dev/v1alpha2`) with a real description (not the starter placeholder), declared `previewApis` (if used), and declared `runtimeVariables`.
   - For single-container `v1alpha1` Pockets (or `v1alpha2` services using `build:`): a `Containerfile` ending with a non-root `USER` (no `USER root`, no `curl | sh`, no `ADD http(s)://`, no hardcoded `ENV` secrets).
   - For `v1alpha2` Compose Pockets: a sandbox-safe `compose.yaml` (no `privileged: true`, no host namespace sharing, no raw host bind mounts or `devices`, no container engine sockets, and only allowlisted `cap_add`). No root `Containerfile` is required. Use variable references for passwords and tokens in the base file and all overrides. Empty defaults such as `${API_TOKEN:-}` are allowed. Declare secrets under `runtimeVariables` in `pocket.yaml`.
   - Root `README.md` and `LICENSE` files, no symlinks, and no committed `.env`/credential files.
2. From the Hub checkout, use Node.js 22 or later to install the pinned YAML parser and check your Pocket.
   ```sh
   npm ci --ignore-scripts
   node scripts/validate-catalog.mjs --local /path/to/your-pocket
   ```
3. Publish a stable GitHub release from your Pocket branch. Its tag must match the released `pocket.yaml` version, for example `v1.2.0` (or `pocket-v1.2.0` on upstream forks to avoid upstream tag collisions) for `metadata.version: "1.2.0"`. A tag alone, a draft or a prerelease does not qualify. You can use **Publish release** in the Pocket workspace or create the release on GitHub.
4. Open a Pull Request adding your repository to `catalog.json` with `"verified": false` (Pockets pre-fills this snippet for you under **Manage → Submit to Pockets Hub**):
   ```json
   {
     "repo": "your-username/your-pocket",
     "branch": "pockets",
     "name": "Your Pocket",
     "description": "Short one-line description of what your Pocket does.",
     "verified": false
   }
   ```
   (`branch` is optional — omit it to use your repository's default branch, or set it when adapting an upstream fork on a dedicated branch while keeping `main`/`master` clean for upstream updates. `name` and `description` are optional fallback fields used if the repo is unreachable — Pockets automatically pulls the values from the released `pocket.yaml`.)

Automated CI validates every pull request against the strict validator in `scripts/validate-catalog.mjs` before maintainer review.

### Review queue

Submissions are open and reviewed in batches during early launch while core Pockets stabilizes. While your submission is in the queue, anyone can already install your Pocket directly in Pockets via **New pocket → GitHub** using `owner/repo` (or `owner/repo@branch` / `https://github.com/owner/repo/tree/<branch>`).
