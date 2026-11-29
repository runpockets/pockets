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
  node hub/scripts/validate-catalog.mjs --local ./my-pocket
  ```
- Open **Submit to Pockets Hub** on your Pocket card in the Pockets UI (or open a pull request / submission issue at [`runpockets/pockets-hub`](https://github.com/runpockets/pockets-hub)).

### 2. Core Daemon, CLI & Web UI Pull Requests

1. Fork the repo and create a branch from `main`.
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

## License

By contributing to Pockets, you agree that your contributions will be licensed under the [Apache License, Version 2.0](LICENSE).
