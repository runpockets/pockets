# `__POCKET_NAME__`

A starter Pocket for [Pockets](https://github.com/runpockets/pockets) built from
the basic template: a dependency-free Node HTTP server with an HTTP health check
and `/data` wired as the Pocket storage volume. It shows the contract Pockets
expects: replace `server.js` with your own app and keep the lifecycle bits.

## Run in Pockets

This app is a Pocket built for [Pockets](https://github.com/runpockets/pockets),
an open-source, local-first platform for running personal web apps.

1. **Install Pockets:** follow the setup instructions at
   [github.com/runpockets/pockets](https://github.com/runpockets/pockets).
2. **Add this Pocket:**
   - **From GitHub:** open **New pocket → GitHub** in Pockets (or run
     `pockets add <owner/repo>`).
   - **From a local clone:** run `pockets link .` in this folder (or choose
     **New pocket → Local folder → Link folder** in Pockets). If this project was created in Pockets, it is
     already registered.
3. **Preview or install:** open **Manage** and click **Start** in **Workspace
   preview** (saved edits in your coding tool refresh automatically), or choose
   **Build & start** / **Update** to install it as a persistent local Pocket,
   then click **Open**.

Open this folder as your coding tool’s workspace. `AGENTS.md` points to the
runtime requirements in `POCKETS.md`. Ask your coding tool to build the app
you want right in this folder.

Preview runs dependency-free Node code (or falls back to cached `Containerfile`
builds for custom stacks). Declare HTTPS services in `previewApis` in
`pocket.yaml` so Pockets can request approval while Preview runs. Configure
variables in **Runtime variables**. Preview Stop discards preview data;
installed-app Stop preserves its data.

Pockets manages images, localhost ports and readiness. Source and build output
are available under **Technical details**. Local development `data/` is not
copied or changed, and external source edits never deploy an update by themselves.

## Endpoints

- `GET /`: starter hello page.
- `GET /health`: `200` with `{"status":"ok"}` for readiness checks.

The server binds `0.0.0.0:8080` (override with `HOST`/`PORT`) and uses `/data`
(override with `DATA_DIR`) for persistent storage. In the container it runs
as the non-root `node` user; `/data` is prepared in the image so a fresh named
volume is writable. Optional dependency-free helpers live in `lib/cache.js`
(two-tier memory + disk JSON cache under `DATA_DIR/cache`) and `lib/http.js`
(Brotli/gzip compression, dynamic `X-Forwarded-*` origin detection, safe
static/SPA serving, and same-origin CSRF checks — see `POCKETS.md`).

## Optional local development (no container needed)

```sh
# Bind loopback only when running directly on the host; the server's
# container default stays 0.0.0.0 so the engine can reach it.
HOST=127.0.0.1 DATA_DIR=./data npm start

# Tests: ephemeral ports + temp data dirs
npm test
```

`npm test` and the server itself have zero dependencies. `npm install` is only
needed for the `format`/`format:check` scripts (Prettier dev dependency).

## Optional developer container build (from this folder)

```sh
podman build -t localhost/pockets-__POCKET_ID__:local .
podman run -d --name pockets-__POCKET_ID__ \
  -p 127.0.0.1:8080:8080 \
  -v pockets-__POCKET_ID__-data:/data \
  --pull=never --cap-drop=ALL --security-opt=no-new-privileges \
  localhost/pockets-__POCKET_ID__:local
```

Open <http://127.0.0.1:8080> to view the running Pocket. `pocket.yaml`
describes this Pocket for the Pockets runtime; `runtime.architectures` lists
the architecture this image was built for.
