# Architecture and Security Boundaries

Pockets lets people own and run small self-hosted web applications locally without managing containers directly.

## Runtime & Daemon Architecture

Pockets ships as a single cross-platform Rust binary (`pockets`, built from `crates/pockets-core` and `crates/pockets-cli`) embedding its React + TypeScript web dashboard (`apps/desktop`):

- **Loopback-only control plane:** The dashboard listener of `pockets serve` binds exclusively to `127.0.0.1:18786` (serving `http://pockets.localhost:18786/`). On remote/headless hosts, the dashboard still binds strictly to `127.0.0.1` and can optionally be reached privately via Tailscale Serve (`--tailscale`) or an explicit trusted reverse-proxy origin (`--public-url` / `POCKETS_PUBLIC_URL`).
- **Authenticated local API:** Every request validates the `Host` header against loopback dashboard hosts (`pockets.localhost`, `localhost`, `127.0.0.1`) plus any explicitly configured Tailscale or `--public-url` origin, redirects browser navigations on `127.0.0.1` or `localhost` to `pockets.localhost` before minting cookies, enforces strict `Origin` checks on state-changing `POST` requests, and protects `/api/*` with a per-machine 256-bit random session key (`session.key`, `0600` permissions) using decoupled domain-separated credentials (an `HttpOnly; SameSite=Strict` cookie on isolated `pockets.localhost`, and an origin-bound Bearer token on multi-port remote hostnames such as Tailscale so session credentials never leak across ports). Browser sign-in uses short-lived single-use `/auth/bootstrap?code=...` codes minted over loopback, and `pockets auth rotate` (or `pockets url --rotate`) rotates `session.key` and immediately revokes all existing sessions and pending codes.
- **No shell interpolation:** Rust owns runtime discovery, fixed argument arrays, container identity, port allocation, readiness probes, Tailscale Serve routing, and secret handling. Never accept arbitrary shell commands, image names, host mounts, or container flags from the frontend.
- **Docker and Podman engines:** Pockets supports both Docker and Podman via fixed argument arrays and pins each installed Pocket to its chosen runtime binding. On Linux, rootless Podman runs natively without a VM. On macOS, `pockets` supports Docker Desktop / OrbStack / Colima or automatically initializes and starts a Podman machine VM (`podman machine init` / `podman machine start`).

## Trust and Container Isolation

- A `pocket.yaml` manifest is data, not a deployment script. Supports both single-container `v1alpha1` Pockets and multi-service / Compose `v1alpha2` Pockets.
- No privileged mode, host networking, engine socket exposure, or arbitrary host directory mounts (Compose configs, overrides, and host folder grants are validated against symlinks, sensitive paths, and `--mount` option injection).
- Containers run with dropped Linux capabilities (`--cap-drop=ALL`), `no-new-privileges`, default memory (`2g`, configurable per Pocket/service up to `16g`), process (`--pids-limit=512`), and engine-aware CPU limits, plus `--restart=on-failure:5` / configured Compose restart policies.
- Installed Pockets support an optional `offline` network mode backed by a dedicated Pockets-owned internal bridge (`pockets-offline-<id>`, `--internal --disable-dns`), keeping loopback HTTP and Tailscale Serve working with zero outbound network egress.
- Persistent Pocket data uses 3-tier storage: managed engine volumes (`backupPolicy: auto`/`manual`/`exclude`), optional user-selected external drive paths, and explicit read-only/read-write external folder or SMB/CIFS NAS share grants (with bidirectional path blocklists and Preview/Production isolation). Backup export, upload, and pre-restore rollback archives stage inside an owner-only (`0700`) `tmp/` directory under Pockets' data directory rather than `/tmp`. Before replacing an installed container during **Update**, Pockets stops the container to quiesce writes and captures an automatic pre-update `.tar` snapshot under `<data_dir>/backups/<id>/` (`0700` dir / `0600` files, capped at 4 GiB or the free disk space, retaining the last 2 snapshots). While updates keep failing, the snapshot from before the first failure is kept as one of the two. A failed snapshot stops the update unless the user chooses to go ahead without one. An update journal (`tx.json`) written before the container stops lets the next start undo an interrupted update. Restoring a snapshot first shows what it will change. Every restore saves the data it is about to replace in the same folder and keeps the latest such copy so the restore can be undone; if that copy cannot be saved, nothing is restored.
- An installed Pocket records the engine instance that holds its data and refuses to run on any other. Recovery is the only way past that lock: it rebuilds images from the installed revision's archived source, restores the chosen backup or snapshot, and records the new engine last, so a failed or interrupted recovery leaves the Pocket locked. If an engine loses only a Pocket's images, the next start rebuilds them.
- A whole-Pocket backup is one tar whose first entry is a manifest (schema 3) giving the size and SHA-256 of every record, setting, source file and data archive; contents are stored once per checksum. Reading one back checks every entry against a fixed list of allowed paths, assembles the Pocket in staging, and adds it with an engine record that matches nothing, so the recovery lock above holds until its data is restored. It is not encrypted. Restoring data into an existing Pocket accepts the same file and uses only its data.
- Encrypted backups store that same file in a [restic](https://restic.net) repository, which encrypts it and stores unchanged parts once. restic is a separate program: releases put a pinned, checksummed copy beside `pockets` as `pockets-restic`, and Homebrew installs its own; Pockets refuses versions older than 0.17. The repository's password is a random 160-bit recovery key kept in an owner-only file and passed by file, never as an argument. A location that is missing is reported as disconnected and never created again. restic checks everything it reads back.
- Changes to Pockets happen one at a time, across processes: whichever one is starting, stopping, updating, backing up or restoring holds a lock on `lifecycle.lock` in the data directory, so `pockets start` in a terminal waits for the app and the other way round. The system releases it if that process is killed. A restore or recovery asked for by the dashboard finishes even if its page is closed.
- Before a backup or export stops a Pocket, Pockets measures its data and the free disk space, and refuses one that is over 4 GiB or would not fit.
- The daemon looks once a minute for encrypted backups that are due: daily for each chosen Pocket, retried after 1 hour doubling to 24 when one fails, because an attempt can stop the Pocket, and only daily when its data is over the limit. An attempt is recorded as failed before it starts, so a crash cannot make it repeat. Every 30 days `restic check --read-data` reads everything back, without a lock and giving way to the owner's own backups and restores. About once a week, one clean-up covers all chosen Pockets: it picks which backups tagged `automatic` to remove, reads everything back in the same way, and only then runs `restic forget` on them and prunes. Clean-up stops while the last check found problems. When the daemon closes, it cancels a running backup and starts its Pocket again first.
- Installed container logs (`pockets logs` and the **Logs** drawer) are fetched from Docker/Podman bounded in line count, byte size (64 KiB), and timeout (5 s), with ANSI escape sequences and control characters stripped.
- Installed Pockets left running are marked `desiredRunning` and restored best-effort when the Pockets daemon starts after a host or VM reboot.
- Installed Pockets bind strictly to loopback (`127.0.0.1`) on persistent assigned ports starting at `18788`, reachable via `http://<name>.localhost:<port>`.
- Runtime launch pins the immutable built image ID (`sha256:...`) rather than trusting mutable tags.

## Cross-Platform Runtime Secrets

- Per-Pocket runtime variables and secrets are stored separately for **Preview** and **Installed** environments.
- On macOS and Linux, secrets are stored in an owner-only (`0700` dir / `0600` file, atomic write) local vault inside Pockets' data directory so secrets survive unsigned CLI/Homebrew upgrades and background service restarts cleanly (on macOS, readable legacy Keychain items are transparently migrated into the vault on first read).
- Secrets are injected into Podman via stdin/scoped engine secrets (or an ephemeral `0600` `--env-file` deleted immediately after launch on Docker), never written into snapshots, build contexts, manifests, or container CLI arguments.

## LAN sharing

The local dashboard can opt an installed Pocket into a separate TCP listener on one detected private IPv4 address and port (1024–65535). The daemon accepts peers in that interface’s subnet and forwards bytes to the verified loopback entrypoint. The client cannot choose the destination. Each connection waits for an engine ownership and port check before forwarding. The container port mapping, dashboard, previews and Tailscale settings stay unchanged.

Approvals live in daemon memory. Stopping a Pocket closes the listener and connected streams. Starting it can resume the same approved listener. Detected loss of the selected interface, address or prefix requires fresh approval. Two networks with identical interface and addressing may be indistinguishable. LAN access adds no authentication or transport encryption, and apps see a local proxy as the peer.

## Private Tailnet Access via Tailscale Serve

Installed Pockets can be explicitly opted in per Pocket to private tailnet access via Tailscale Serve (`tailscale serve --bg --yes --https=<port> http://127.0.0.1:<port>`):

- While at least one Pocket is opted in and the Pockets daemon is running, a lightweight loopback portal (`127.0.0.1:18787`, proxied on Tailscale HTTPS port `443` when free) serves an installable mobile PWA Pocket Launcher at `/` (with Pocket switcher, Start/Stop controls gated on strict `Host`, `Origin`, and per-daemon control token checks, and `302 Found` redirects from `/<pocket-slug>`).
- Containers remain bound exclusively to `127.0.0.1`. Neither Docker nor Podman binds `0.0.0.0`, and `tailscale funnel` (public internet) and `tailscale serve reset` are never invoked.
- Before adding or removing any route, Pockets inspects `tailscale serve status --json` and refuses to overwrite or remove unrelated user Serve routes, falling back to direct port URLs if port `443` is occupied.
- Stopping a Pocket pauses its owned Serve route while remembering opt-in; starting restores it; deleting removes both the route and saved preference.

## External Development & Live Preview

- Creation can start in the Pockets Web UI or CLI (`pockets new`, `pockets link .`). Creation writes a standalone starter (`templates/basic-pocket`) and never executes generated code or builds containers automatically.
- Each project keeps its native identity, private linked-folder metadata, filtered working snapshot, and separately pinned installed revision. External edits never deploy automatically.
- Live preview mirrors filtered source into a private read-only mount on an isolated container bridge with a disposable preview data volume and an opt-in per-project HTTPS egress gateway (`previewApis`).
- The preview renders in an isolated `<iframe>` on the preview proxy's separate loopback origin (cross-origin isolated from the `pockets.localhost:18786` control cookie). See [live preview](live-preview.md).

## First-Party Resource Monitoring

Resource Monitor is an on-demand read-only view backed by engine `ps` + `stats --no-stream` restricted strictly to ownership-checked managed Pocket containers across Docker and Podman. Totals exclude the Pockets daemon, host OS, and container VM overhead. See [Resource Monitor](resource-monitor.md).
