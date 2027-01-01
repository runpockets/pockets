# Contributing to Pockets

Thanks for helping build Pockets! Whether you want to share a community Pocket on Pockets Hub or improve the cross-platform daemon, CLI, and web UI, contributions are very welcome.

## Ways to Contribute

### 1. Build & Share a Pocket

We're looking for practical, clean, local-first Pockets for [Pockets Hub](https://github.com/runpockets/pockets-hub):

- Personal dashboards, trackers, notes, bookmarks, finance/crypto watchlists, weather, or developer utilities.
- Follow the Simplicity Principle: clean, maintainable single-container HTTP web apps with a `/health` endpoint and persistent storage under `/data` (see [templates/basic-pocket](templates/basic-pocket) and [docs/pocket-spec.md](docs/pocket-spec.md)).
- Validate your Pocket locally (manifest, `Containerfile` security, and folder hygiene):
  ```sh
  pockets validate ./my-pocket
  npm ci --ignore-scripts --prefix hub
  node hub/scripts/validate-catalog.mjs --local ./my-pocket
  ```
- Open **Submit to Pockets Hub** on your Pocket card in the Pockets UI (or open a pull request / submission issue at [`runpockets/pockets-hub`](https://github.com/runpockets/pockets-hub)).

### 2. Core Daemon, CLI & Web UI Pull Requests

1. Fork the repo and create a branch from `main`. Install the Node dependencies and enable the push hook once per clone. If you already use custom Git hooks, call `.githooks/pre-push` from your existing hook instead of replacing its configuration.
   ```sh
   npm ci
   git config --local core.hooksPath .githooks
   ```
   The hook checks each outgoing branch tip and release tag with Prettier and rustfmt. It reads the committed files in a temporary directory, so commit any formatting fixes before pushing again.
2. Make focused changes with tests covering new behavior or bug fixes.
3. Run the verification suite before opening a PR:
   ```sh
   npm run format:check
   npm run typecheck
   npm run test:desktop
   npm run test:gateway
   npm run test:schema
   npm run test:starter
   npm test --prefix packages/pocket-tools
   npm test --prefix examples/hello-pocket
   node --test hub/scripts/validate-catalog.test.mjs
   cargo fmt --all -- --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   ```
4. Preserve Pockets' core security invariants (see [SECURITY.md](SECURITY.md) and [docs/architecture.md](docs/architecture.md)):
   - Never expose the Podman socket or arbitrary host paths to Pocket containers.
   - Never interpolate shell strings for Podman, Git, or Tailscale commands (fixed argument arrays only).
   - Keep the daemon loopback-only with strict `Host`, `Origin`, and session-token validation.

## Releasing the Pockets app

The update dialog displays up to six bullets from the GitHub release. Handwritten bullets on an annotated release tag take precedence over generated highlights. Use fewer when there’s less to say. The full changelog links to every commit.

- Lead with new capabilities, important fixes, security changes and any steps users need to take. Combine related changes into one short bullet.
- Include UI changes that make a task possible or remove a real obstacle, such as choosing an upstream branch or fixing a keyboard navigation problem. Skip minor changes to colors, spacing, alignment, labels and icons.
- Automatic highlights come from `feat`, `fix`, `perf`, `security` and `sec` commits. Use `style:` for cosmetic changes or add a `Release-note: none` trailer to skip a commit. For mixed changes, use a trailer such as `Release-note: Choose which branch to follow for updates.` Use `ci` for runner and workflow maintenance.

### Mac mini shortcut

On a maintainer checkout with the local `mini-ci` and `mini-release` Git aliases, start from a clean, reviewed commit on `main`. Choose the command **before pushing** so the controller can route the macOS job to the Mini.

- `git mini-release --check` checks connectivity, storage, worker files and GitHub access without publishing or launching a VM.
- `git mini-ci` pushes `main` and runs CI without publishing.
- `git mini-release vX.Y.Z` pushes `main` if needed, waits for CI or reuses its passing result, tags the release and verifies the published downloads and Homebrew formula. Use `--dry-run` to check a proposed version first.

Keep the controller connected through publication. Each macOS job runs in a fresh VM. One release VM builds both Mac architectures. After an interruption, inspect GitHub Actions and use `git mini-release --resume vX.Y.Z` for the same commit and tag.

### GitHub-hosted builds

Ordinary pushes and pull requests use GitHub-hosted runners by default. The release workflow builds Apple Silicon and Intel packages in separate jobs so they can run in parallel when two runners are available. Both use `macos-26-intel` by default. Set the Actions repository variable `MACOS_RUNNER` to a single hosted label to change the Mac runner type for both CI and releases.

For a trusted local build, set `LOCAL_MACOS_SHA` to the full reviewed commit SHA before pushing to `main`. Only main and version tag pushes for that commit request the label `pockets-mac-<workflow run ID>`. Supply a separate, disposable macOS VM with a single-job runner for each run. Verify the repository, workflow, event, ref, run ID and commit in the VM before accepting work. Keep `MACOS_RUNNER` reserved for hosted runners so pull requests stay on GitHub. Delete `LOCAL_MACOS_SHA` after publication. The usual CI requirement still applies.

### Release notes and manual tagging

For either path, supply handwritten Markdown bullets by setting `POCKETS_RELEASE_NOTES_FILE` on the command that creates the tag, for example `POCKETS_RELEASE_NOTES_FILE="$PWD/.private/highlights.md" git mini-release vX.Y.Z`. The whole file becomes public. The workflow adds upgrade instructions and the changelog link. Omit the variable to generate highlights from commits.

For a manual release, push the release commit to `main` first. Once CI passes, use an authenticated GitHub CLI and run these commands from that commit, replacing the example version.

```sh
npm run hub:check
npm run release:tag -- vX.Y.Z
git push origin refs/tags/vX.Y.Z
```

If any canonical files under `hub/` changed, sync them to `runpockets/pockets-hub` first with `npm run hub:sync` (or `npm run hub:sync -- --push`; `catalog.json` is never touched). The push hook reminds you on `main` pushes touching `hub/`, and both `release:tag` and outgoing `v*` tag pushes block if `runpockets/pockets-hub` is out of sync.

The tag command checks the latest push run of `ci.yml` on `main` for the exact commit before creating an annotated tag. The hook repeats the check for any outgoing `v*` tag, including manually created tags. The Release workflow also checks before building any packages. Missing, pending, cancelled or failed CI runs block the release.

## License

By contributing to Pockets, you agree that your contributions will be licensed under the [Apache License, Version 2.0](LICENSE).
