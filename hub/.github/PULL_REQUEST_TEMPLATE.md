## Submit a Pocket to Pockets Hub

> **Note:** Submissions are reviewed and merged in batches during early launch while core Pockets stabilizes. While your PR is in the queue, anyone can already pull your Pocket directly in Pockets via **New pocket → GitHub**.

- **Repository (`owner/repo`):** `owner/repo`
- **What does this Pocket do?** (1–2 sentences)
- **Screenshot(s):** (optional, helpful for review)

### Submission checklist

- [ ] Published a stable GitHub release with a tag matching `metadata.version` in the released `pocket.yaml`
- [ ] Added my repo to `catalog.json` with `"verified": false` (only maintainers grant `Verified`)
- [ ] Repository is public with root `pocket.yaml`, a README, a license and the required build or Compose files
- [ ] The Containerfile or Compose configuration passes the Hub safety checks
- [ ] All external API hosts are declared under `previewApis` and all configurable keys/secrets under `runtimeVariables`
- [ ] Tested locally in Pockets (both Live Preview and Build & start)
