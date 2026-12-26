# Pocket manifest: experimental M1 subset

`pocket.yaml` describes a single HTTP container. This is a deliberately narrow `pockets.dev/v1alpha1` development subset, not a stable public installation standard.

```yaml
apiVersion: pockets.dev/v1alpha1
kind: Pocket
metadata:
  id: hello-pocket
  name: Hello Pocket
  version: 0.1.0
  description: A small persistent web app you control.
runtime:
  image: localhost/pockets-hello:0.1.0
  architectures: [arm64, amd64]
web:
  port: 8080
  healthcheck: /health
storage:
  name: data
  path: /data
```

All fields above are required. Unknown fields are rejected. IDs and storage names are lowercase alphanumeric words separated by hyphens, at most 63 characters. Metadata strings must not be empty. Architectures must be a nonempty, unique subset of `arm64` and `amd64`; execution must match the host architecture. Ports are integers from 1 through 65535.

Image references use `[registry[:port]/]repository[:tag][@digest]`. Repository
paths must be lowercase. A SHA-256 pin requires `@sha256:` followed by exactly
64 lowercase hexadecimal characters. SHA-384 and SHA-512 pins require 96 and
128 lowercase hexadecimal characters, respectively.

`pockets validate` checks image syntax in manifests, active Compose services
and literal `FROM` and `COPY --from` references. It checks local `COPY` and
`ADD` sources against each build context in the captured snapshot. Missing
ordinary files and directories fail validation. Hidden or excluded paths
and unmatched patterns produce warnings. The validator skips dynamic paths
and files copied from other stages. It runs offline, so a valid reference
does not guarantee registry availability or architecture support.

The optional `previewApis` array declares up to 16 distinct public HTTPS
hostnames for Pockets preview. Each entry has an exact lowercase `host`, a
single-line `name` up to 80 characters, and a single-line `purpose` up to 240
characters. Declarations are portable. Pockets stores the user’s approvals
locally for the linked source. See [Preview API access](live-preview.md#preview-api-access).

The optional `runtimeVariables` array declares up to 32 distinct environment
variables accepted by the Pocket. Each entry has a `name` (up to 128 ASCII
letters, digits, or underscores starting with a letter or underscore, excluding
`HOST`, `PORT`, `DATA_DIR`, and `POCKETS_*`), a `kind` (`secret` or `plain`), a
single-line `purpose` up to 240 characters, an optional boolean `required`
flag (default `false`), and an optional boolean `autoGenerate` flag (allowed
only when `kind: secret`; when `true`, Pockets generates and persists a 256-bit
random URL-safe secret per environment on first launch if unset). Declarations
carry no values; Pockets stores Preview and Installed values separately in its
local host vault.

The optional `snapshot.include` array (up to 32 unique relative paths, with
optional trailing `/**`) lets a Pocket explicitly opt safe hidden directories or
files (such as `.github/assets/**`) into source snapshots and previews.
Sensitive paths (`.git`, `.env*`, `.ssh`, `.aws`, `credentials.json`, private
keys/certs) and build/local data directories (`node_modules`, `dist`, `target`,
`data`) remain strictly blocked and cannot be included.

The optional `sources` map (up to 16 entries, supported in both `v1alpha1` and
`v1alpha2`) declares external public GitHub repositories tracked alongside the
Pocket (for example, a companion backend or indexer repo). Each entry requires
`repo` (`owner/repo`) and accepts an optional `branch`, a pinned `commit`
(7–40 lowercase hex chars) or `tag` (mutually exclusive), and an optional
`buildArg` (requires a pinned `commit` or `tag`; Pockets automatically passes
`--build-arg <buildArg>=<pinned-ref>` during local container builds). Pockets
polls every declared source alongside the Pocket's own Git remote, surfacing
per-source update counts, commit/release notes, GitHub diff links, and an AI
upgrade prompt without modifying `pocket.yaml` or restarting running containers
automatically.

Health checks are absolute HTTP paths, beginning with a single `/`, with no whitespace, fragments, or query strings. Storage paths are absolute container paths composed of ordinary alphanumeric, underscore, dot, or hyphen segments; `.` and `..` segments are prohibited. The bundled example remains fixed; locally imported source projects use this same manifest subset plus a reviewed, filtered build context. A manifest never supplies a host port, host mount, executable, arbitrary command, environment secret value, or privilege flag.

The runtime allocates a loopback-only port and one engine-managed named volume. Stop preserves the volume. Managed project builds require explicit approval in Pockets; runtime launch pins the resulting immutable image ID instead of trusting the manifest's mutable image tag. The manifest never supplies a build command.

Schema: `packages/pocket-spec/pocket.schema.json`. Example: `examples/hello-pocket/pocket.yaml`. Both native validation and schema validation are required to evolve together.

## Multi-service & Compose extension (`pockets.dev/v1alpha2`)

`pockets.dev/v1alpha2` extends the manifest for multi-container and Compose-backed Pockets while preserving `v1alpha1` verbatim for simple single-container apps.

A `v1alpha2` manifest replaces `runtime`, `web`, and `storage` with:

- `compatibility`: required `architectures` (`arm64` / `amd64`), plus optional soft `runtimePreference` (`docker` or `podman`) and hard `requiredRuntime`. Pockets never installs or starts a second engine automatically.
- Either **native mode** (`entrypoint` + `services` map of 1–16 services, optional `volumes`, `externalFolders`, `networks`), **or Compose mode** (`compose.file` snapshot-relative path, optional `overrideFiles`, `profiles`, `entrypoint`, `volumeBindings`, `externalFolderBindings`).
- Compose image tags can reference plain variables declared in `runtimeVariables`. Build resolves the installed values and records each selected image reference and immutable image ID. After changing a tag, choose **Update** to apply it. Secret variables cannot select images.
- **3-tier storage**:
  - `volumes.<name>.type`: `managed` (engine volume, default) or `user-selected` (host directory chosen locally by the owner, e.g. external SSD).
  - Set `backupPolicy` under `volumes.<name>` in native mode or `compose.volumeBindings.<name>` in Compose mode. Options are `auto` (default), `manual`, `exclude`, and `external`.
  - Exporting a backup briefly stops a running Pocket so its data is copied consistently, then restarts it. Dashboard backups and uploads share a 4 GiB limit for the complete archive. Restore verifies the full bundle, restores managed volumes currently marked `auto` or `manual`, and reports any managed volumes it skipped under the current policy. Unknown or user-selected targets and bundles with no eligible volumes fail before the Pocket stops. Changing external drive sharing on macOS moves all managed volumes, including caches, through a temporary local copy when Podman recreates the VM.
  - `externalFolders.<name>`: abstract declaration (`description`, `access: read-only | read-write`, `required`) for existing user folders such as photo or media libraries.
- **Security parity across Docker and Podman**:
  - Manifests and Hub Compose files never carry raw host paths, local storage grants, secret values, `privileged: true`, host namespace sharing (`network_mode: host`, `pid: host`, `ipc: host`, `uts: host`), raw `devices`, or engine socket mounts (`docker.sock` / `podman.sock`).
  - All containers drop all Linux capabilities by default (`--cap-drop=ALL`, `no-new-privileges`) and may opt in only to the narrow entrypoint allowlist (`CHOWN`, `DAC_OVERRIDE`, `FOWNER`, `SETGID`, `SETUID`) needed by official database/service entrypoints.
  - Per-Pocket engine identity (`engine` + instance ID) and storage grants are stored locally outside the source tree so moving or unavailable runtimes never silently create empty replacement volumes.
