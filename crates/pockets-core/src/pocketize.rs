//! Non-destructive in-place "Pocketize" for existing local project folders.
//!
//! Adds only the missing Pocket contract files (`pocket.yaml`, `Containerfile`,
//! `POCKETS.md`, `POCKETS_CHANGES.md`, `.containerignore`, `.gitignore`, `pockets-brand/`
//! Pockets Edition badge SVGs, and `AGENTS.md` — appending a Pocket section if
//! `AGENTS.md` already exists without referencing `POCKETS.md`), never
//! overwrites existing source code, executes no code, and rolls back every file
//! change if linking fails.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::manifest::Architecture;
use crate::projects::{Project, Store};
use crate::{development, fs_browser, scaffold, source};

/// Marker comment placed at the top of a generated placeholder `Containerfile`.
/// Cleared once the user or their coding tool adapts `Containerfile` for the
/// repository's actual stack.
pub const PLACEHOLDER_CONTAINERFILE_MARKER: &str = "# POCKETS-PLACEHOLDER-CONTAINERFILE";

/// Relative directory and SVG paths copied into adapted repositories for the
/// canonical Pockets Edition header badge.
pub(crate) const EDITION_BRAND_DIR: &str = "pockets-brand";
pub(crate) const EDITION_BADGE_DARK_REL: &str = "pockets-brand/pockets-edition-dark.svg";
pub(crate) const EDITION_BADGE_LIGHT_REL: &str = "pockets-brand/pockets-edition-light.svg";
pub(crate) const EDITION_BADGE_DARK_SVG: &str =
    include_str!("../../../brand/pockets-edition-dark.svg");
pub(crate) const EDITION_BADGE_LIGHT_SVG: &str =
    include_str!("../../../brand/pockets-edition-light.svg");

pub(crate) const EDITION_AGENTS_NOTE: &str = "When adapting an existing repository with customizable UI, display the **Pockets Edition** badge from `pockets-brand/` (`pockets-edition-dark.svg` / `pockets-edition-light.svg`) next to the app title (see `POCKETS.md`).\n";

pub(crate) const POCKETS_EDITION_BRANDING_SECTION: &str = "\n\
## Pockets Edition branding (adapted repositories)\n\
\n\
This Pocket was adapted from an existing repository. Whenever this Pocket builds\n\
or customizes the application's UI/frontend from source, display the **Pockets\n\
Edition** badge next to the application's main title in the header (and\n\
optionally in the footer or about section):\n\
\n\
- **Bundled SVG assets:** `pockets-brand/pockets-edition-dark.svg` (for dark\n\
  headers/themes: `#181818` rounded tile with subtle border framing the\n\
  `#ECECEC` / `#6BCB8B` / `#7A7A76` mark) and\n\
  `pockets-brand/pockets-edition-light.svg` (for light headers/themes: matching\n\
  `#FFFFFF` rounded tile with `#DDDAD2` border framing a softer `#3D3C38` /\n\
  `#35A866` / `#B8B5AC` mark). Adjacent text uses `Pockets` in semibold\n\
  monospace (`#ECECEC` dark / `#1A1A18` light) and `Edition` in medium\n\
  (`#6BCB8B` dark / `#2A7D47` light).\n\
- **Usage:** Copy the SVG asset(s) into the app's public/static directory (and\n\
  make sure `Containerfile` copies them into the final image), or render the\n\
  same theme-aware mark + adaptive text inline so it responds cleanly to\n\
  light/dark theme toggles. Link the badge to this Pocket's repository (or\n\
  `https://github.com/runpockets/pockets`) with `target=\"_blank\"\n\
  rel=\"noopener noreferrer\"` and accessible label `\"Pockets Edition\"`.\n\
- **Prebuilt container images:** If this Pocket wraps an unmodified prebuilt\n\
  upstream image (for example via `compose.yaml`), only apply header branding\n\
  when the upstream app offers a clean built-in customization/CSS hook; do not\n\
  add a fragile reverse proxy solely to inject a badge.\n";

const MAX_AGENTS_BYTES: u64 = 512 * 1024;
const MAX_GITIGNORE_BYTES: u64 = 512 * 1024;

/// `.gitignore` for adapted projects that have none. Narrower than the
/// starter's: `/data/` is root-only so a nested source folder named `data` is
/// still committed, and shared `.claude/` or `.agents/` settings stay visible.
const ADAPTED_GITIGNORE: &str = "\
# Dependencies and caches
node_modules/
venv/
__pycache__/

# Local DATA_DIR for development
/data/

# Local environment files and credentials (never commit or publish)
.env
.env.*
!.env.example
!.env.defaults
credentials.json
*.pem
*.key
*.p12
*.pfx

# Personal AI tool settings
.claude/settings.local.json
CLAUDE.local.md

# macOS
.DS_Store
";

const AGENTS_APPEND_SECTION_BASE: &str = "## Working on this Pocket\n\
\n\
Read `POCKETS.md` for the Pockets runtime requirements and verification steps.\n\
Work in this folder and preserve `metadata.id` in `pocket.yaml`.\n\
\n\
When documenting this Pocket, write `POCKETS_README.md` (preferred for forks of\n\
upstream repos so `README.md` stays merge-conflict-free) or update `README.md`,\n\
linking back to [Pockets](https://github.com/runpockets/pockets) and including\n\
instructions for installing this Pocket (via **New pocket → GitHub**,\n\
`pockets add <owner/repo>`, or `pockets link .`) so visitors know how to run it.\n\
\n\
Version this Pocket independently in `pocket.yaml`'s `metadata.version` (SemVer\n\
without a leading `v`, keeping `0.1.0` until ready for a GitHub release); never\n\
edit upstream's own version files (`package.json`, `Cargo.toml`, `pyproject.toml`),\n\
and on Git forks never push upstream tags (`git push --tags`) to `origin`.\n\
\n\
When you finish a change, add one line to the end of `POCKETS_CHANGES.md`\n\
saying what changed, written like a commit message (for example\n\
`- Add price alerts to the watchlist`). Pockets uses these lines to name the\n\
next version the user makes live, so keep each to one short line.\n";

const AGENTS_APPEND_SECTION_WITH_EDITION: &str = "## Working on this Pocket\n\
\n\
Read `POCKETS.md` for the Pockets runtime requirements and verification steps.\n\
Work in this folder and preserve `metadata.id` in `pocket.yaml`.\n\
\n\
When adapting an existing repository with customizable UI, display the **Pockets Edition**\n\
badge from `pockets-brand/` (`pockets-edition-dark.svg` / `pockets-edition-light.svg`)\n\
next to the app title (see `POCKETS.md`).\n\
\n\
When documenting this Pocket, write `POCKETS_README.md` (preferred for forks of\n\
upstream repos so `README.md` stays merge-conflict-free) or update `README.md`,\n\
linking back to [Pockets](https://github.com/runpockets/pockets) and including\n\
instructions for installing this Pocket (via **New pocket → GitHub**,\n\
`pockets add <owner/repo>`, or `pockets link .`) so visitors know how to run it.\n\
\n\
Version this Pocket independently in `pocket.yaml`'s `metadata.version` (SemVer\n\
without a leading `v`, keeping `0.1.0` until ready for a GitHub release); never\n\
edit upstream's own version files (`package.json`, `Cargo.toml`, `pyproject.toml`),\n\
and on Git forks never push upstream tags (`git push --tags`) to `origin`.\n\
\n\
When you finish a change, add one line to the end of `POCKETS_CHANGES.md`\n\
saying what changed, written like a commit message (for example\n\
`- Add price alerts to the watchlist`). Pockets uses these lines to name the\n\
next version the user makes live, so keep each to one short line.\n";

const POCKETIZE_GUIDE_SECTION: &str = "\n\
## Adapting an existing project\n\
\n\
This folder was pocketized from an existing project. Complete these steps so\n\
Pockets can build and run it cleanly:\n\
\n\
1. **Replace the placeholder `Containerfile`** (or verify an existing one):\n\
   build and run this repository's stack inside a single container as a\n\
   non-root user, preparing a writable `/data` directory for the persistent\n\
   volume. If a `Dockerfile` is present, adapt its steps into `Containerfile`.\n\
2. **Bind `0.0.0.0` on `PORT`** (matching `web.port` in `pocket.yaml`) and\n\
   serve `GET /health` returning HTTP `200` when the app is ready.\n\
3. **Move persistent state to `DATA_DIR`** (defaults to `/data`), including\n\
   databases, JSON files, uploads, or caches.\n\
4. **Declare environment variables and APIs** under `runtimeVariables` and\n\
   `previewApis` in `pocket.yaml` (never commit `.env` values; `.env*` files\n\
   are excluded from snapshots).\n\
5. **Check Plain HTTP Compatibility** (non-secure origins such as opt-in LAN\n\
   sharing over HTTP have `window.isSecureContext === false`).\n\
   Guard Secure-Context-only browser\n\
   APIs (such as `crypto.randomUUID()`, `crypto.subtle`, `navigator.clipboard`,\n\
   `navigator.serviceWorker`, `window.caches`, `navigator.locks`,\n\
   `navigator.storage`, `window.cookieStore`) with fallbacks like\n\
   `crypto.getRandomValues()` and `document.cookie` (`path=/; SameSite=Lax`),\n\
   only set `Secure` on cookies when the request / `X-Forwarded-Proto` is\n\
   HTTPS, and keep a root error boundary / fallback UI so startup errors never\n\
   render a silent white screen.\n\
6. **Allow Live Preview & Tailscale launcher embedding:** Live Preview and the\n\
   Tailscale mobile launcher (`https://<host>.ts.net` -> `:<port>`) embed\n\
   Pockets cross-origin. Remove or relax `X-Frame-Options: DENY`/`SAMEORIGIN`\n\
   and restrictive `Content-Security-Policy: frame-ancestors 'none'`/`'self'`\n\
   (e.g. `helmet({ frameguard: false })` or allowing `https://*.ts.net` and\n\
   `http://pockets.localhost:*`), and keep `3xx` redirects relative instead of\n\
   pointing to `http://localhost:...`.\n\
7. **Remove `# POCKETS-PLACEHOLDER-CONTAINERFILE`** from `Containerfile` once\n\
   adapted, verify with `pockets validate` (and tests if applicable), and\n\
   record a one-line summary in `POCKETS_CHANGES.md`.\n\
\n\
> Note: Dependency-free root `server.js` apps get instant Live Preview reload.\n\
> For frameworks, npm dependencies, or other languages (Python, Go, Rust,\n\
> etc.), Live Preview builds and runs your adapted `Containerfile` in the\n\
> isolated preview sandbox (and **Build & start** installs it permanently).\n";

const DEFAULT_CHANGES_MD: &str = "# Changes\n\
\n\
- Pocketize existing project\n";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PocketizeInspection {
    pub folder_name: String,
    pub folder_path: String,
    pub already_pocket: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub existing_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub existing_id: Option<String>,
    pub suggested_name: String,
    pub suggested_id: String,
    pub suggested_subfolder: String,
    pub detected_stack: Option<String>,
    pub has_server_js: bool,
    pub has_dockerfile: bool,
    pub has_containerfile: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compose_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    pub git_is_root: bool,
    pub git_is_non_default_branch: bool,
    /// Set when the folder cannot be adapted in place (for example, it exceeds
    /// Pockets' 10,000-file / 250 MiB snapshot limits or contains symlinks), while
    /// creating a separate Pocket folder remains possible.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub in_place_blocker: Option<String>,
    pub files_to_add: Vec<String>,
    pub files_to_update: Vec<String>,
    pub existing_files_kept: Vec<String>,
    /// Set when an existing `.gitignore` would let `.env` be committed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gitignore_warning: Option<String>,
    pub warnings: Vec<String>,
    pub blockers: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PocketizeResult {
    pub project: Project,
    pub files_added: Vec<String>,
    pub files_updated: Vec<String>,
    pub existing_files_kept: Vec<String>,
    pub ai_prompt: String,
}

/// Returns `true` when `containerfile` is still Pockets' unadapted placeholder.
pub fn is_placeholder_containerfile(containerfile: &str) -> bool {
    containerfile.contains(PLACEHOLDER_CONTAINERFILE_MARKER)
}

/// Refuses to build a Pocket whose `Containerfile` is still the placeholder.
pub fn ensure_containerfile_adapted(containerfile: &str) -> Result<(), String> {
    if is_placeholder_containerfile(containerfile) {
        return Err(
            "This Pocket still has a placeholder Containerfile. Adapt it in your coding tool \
             (see POCKETS.md) and remove the placeholder header, then click Build & start again."
                .into(),
        );
    }
    Ok(())
}

/// Turns an arbitrary folder name into a valid Pocket ID slug (`[a-z0-9-]+`).
pub fn slugify_folder_name(raw: &str) -> String {
    let mut slug = String::new();
    let mut prev_hyphen = true;
    for ch in icu_normalizer::DecomposingNormalizer::new_nfkd()
        .normalize_iter(raw.chars())
        .filter(|ch| !matches!(ch, '\u{0300}'..='\u{036f}'))
    {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_hyphen = false;
        } else if !prev_hyphen {
            slug.push('-');
            prev_hyphen = true;
        }
    }
    let trimmed = slug.trim_matches('-');
    let mut bounded: String = trimmed.chars().take(63).collect();
    while bounded.ends_with('-') {
        bounded.pop();
    }
    if bounded.is_empty() {
        "my-pocket".to_owned()
    } else {
        bounded
    }
}

/// Turns a folder name into a clean display name (1–80 chars, single line).
pub fn title_case_name(raw: &str) -> String {
    let words: Vec<String> = raw
        .split(|c: char| !c.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => {
                    let mut word = first.to_uppercase().to_string();
                    word.push_str(chars.as_str());
                    word
                }
                None => String::new(),
            }
        })
        .collect();
    let joined = words.join(" ");
    let bounded: String = joined.chars().take(80).collect();
    let trimmed = bounded.trim();
    if trimmed.is_empty() {
        "My Pocket".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Candidate Compose file paths checked at the project root and under `docker/`.
pub(crate) const COMPOSE_CANDIDATE_PATHS: &[&str] = &[
    "compose.yaml",
    "compose.yml",
    "docker-compose.yml",
    "docker-compose.yaml",
    "docker/compose.yaml",
    "docker/compose.yml",
    "docker/docker-compose.yml",
    "docker/docker-compose.yaml",
];

/// Detects an upstream Compose file at the project root or under `docker/`.
pub(crate) fn detect_compose_file(dir: &Path) -> Option<&'static str> {
    for rel in COMPOSE_CANDIDATE_PATHS {
        if let Some((parent, _)) = rel.split_once('/') {
            let parent_path = dir.join(parent);
            if !std::fs::symlink_metadata(&parent_path)
                .is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
            {
                continue;
            }
        }
        let p = dir.join(rel);
        if std::fs::symlink_metadata(&p).is_ok_and(|m| !m.file_type().is_symlink() && m.is_file()) {
            return Some(rel);
        }
    }
    None
}

/// Inspects an upstream Compose YAML string (best effort) to guess the primary
/// HTTP service name and container port for `pocket.yaml` scaffolding.
pub(crate) fn infer_compose_entrypoint_from_str(raw: &str, label: &str) -> (String, u16) {
    let fallback = ("app".to_owned(), 8080);
    let Ok(val) = crate::compose::parse_bounded_yaml_str(raw, label) else {
        return fallback;
    };
    let Some(services) = val
        .as_mapping()
        .and_then(|m| m.get(serde_yaml_ng::Value::String("services".into())))
        .and_then(|v| v.as_mapping())
    else {
        return fallback;
    };
    let mut best_service: Option<String> = None;
    let mut best_port: u16 = 8080;
    for (k, v) in services {
        let Some(name) = k.as_str() else { continue };
        let Some(smap) = v.as_mapping() else { continue };
        let port = smap
            .get(serde_yaml_ng::Value::String("ports".into()))
            .and_then(|p| p.as_sequence())
            .and_then(|seq| seq.first())
            .and_then(|first| {
                if let Some(s) = first.as_str() {
                    let clean = s.split('/').next().unwrap_or(s);
                    clean.rsplit(':').next()?.parse::<u16>().ok()
                } else {
                    first.as_u64().and_then(|u| u16::try_from(u).ok())
                }
            })
            .filter(|&p| p > 0);
        if let Some(p) = port {
            return (name.to_owned(), p);
        }
        if best_service.is_none()
            || matches!(name, "app" | "web" | "webserver" | "server" | "frontend")
        {
            best_service = Some(name.to_owned());
            best_port = 8080;
        }
    }
    (best_service.unwrap_or_else(|| "app".to_owned()), best_port)
}

fn inspect_local_compose(dir: &Path, file: &str) -> Result<String, String> {
    let raw = std::fs::read_to_string(dir.join(file))
        .map_err(|err| format!("Could not read {file}. {err}"))?;
    let document = crate::compose::parse_bounded_yaml_str(&raw, file)?;
    crate::compose::check_inline_secrets(&document)?;
    Ok(raw)
}

fn render_compose_pocket_yaml(
    name: &str,
    id: &str,
    compose_file: &str,
    entry_service: &str,
    entry_port: u16,
) -> Result<String, String> {
    let yaml_name = serde_json::to_string(name.trim()).map_err(|e| e.to_string())?;
    let yaml_service = serde_json::to_string(entry_service).map_err(|e| e.to_string())?;
    let rendered = format!(
        "apiVersion: pockets.dev/v1alpha2\n\
         kind: Pocket\n\
         metadata:\n\
         \x20\x20id: \"{id}\"\n\
         \x20\x20name: {yaml_name}\n\
         \x20\x20version: \"0.1.0\"\n\
         \x20\x20description: Personal application powered by {compose_file}.\n\
         compatibility:\n\
         \x20\x20architectures: [arm64, amd64]\n\
         \x20\x20runtimePreference: docker\n\
         compose:\n\
         \x20\x20file: {compose_file}\n\
         \x20\x20entrypoint:\n\
         \x20\x20\x20\x20service: {yaml_service}\n\
         \x20\x20\x20\x20port: {entry_port}\n\
         \x20\x20\x20\x20healthcheck: /\n"
    );
    let manifest = crate::manifest::parse_manifest(&rendered)?;
    manifest.validate_host()?;
    Ok(rendered)
}

/// Lightweight, read-only stack hint derived from root marker files.
fn detect_stack(dir: &Path) -> Option<&'static str> {
    if detect_compose_file(dir).is_some() {
        Some("Compose")
    } else if dir.join("package.json").is_file() {
        Some("Node.js")
    } else if dir.join("pyproject.toml").is_file()
        || dir.join("requirements.txt").is_file()
        || dir.join("Pipfile").is_file()
    {
        Some("Python")
    } else if dir.join("go.mod").is_file() {
        Some("Go")
    } else if dir.join("Cargo.toml").is_file() {
        Some("Rust")
    } else if dir.join("Gemfile").is_file() {
        Some("Ruby")
    } else if dir.join("composer.json").is_file() {
        Some("PHP")
    } else if dir.join("Dockerfile").is_file() {
        Some("Docker")
    } else if dir.join("index.html").is_file() {
        Some("Static Web")
    } else {
        None
    }
}

/// Returns `true` when an adapted folder contains customizable source code
/// (rather than an image-only Compose wrapper) and should receive the
/// `pockets-brand/` Pockets Edition badge SVGs and branding instructions.
fn should_include_edition_brand(dir: &Path, compose_file: Option<&str>) -> bool {
    let Some(cf) = compose_file else {
        return true;
    };
    if let Ok(raw) = std::fs::read_to_string(dir.join(cf)) {
        if let Ok(doc) = crate::compose::parse_bounded_yaml_str(&raw, cf) {
            if let Some(services) = doc
                .as_mapping()
                .and_then(|m| m.get(serde_yaml_ng::Value::String("services".into())))
                .and_then(|v| v.as_mapping())
            {
                let has_build = services.values().any(|svc| {
                    svc.as_mapping().is_some_and(|s| {
                        s.contains_key(serde_yaml_ng::Value::String("build".into()))
                    })
                });
                if has_build {
                    return true;
                }
            }
        }
    }
    const SOURCE_FILE_MARKERS: &[&str] = &[
        "Dockerfile",
        "Containerfile",
        "package.json",
        "pyproject.toml",
        "requirements.txt",
        "Pipfile",
        "go.mod",
        "Cargo.toml",
        "Gemfile",
        "composer.json",
        "index.html",
    ];
    const SOURCE_DIR_MARKERS: &[&str] = &["src", "frontend", "apps", "web", "client"];
    SOURCE_FILE_MARKERS
        .iter()
        .any(|name| dir.join(name).is_file())
        || SOURCE_DIR_MARKERS
            .iter()
            .any(|name| dir.join(name).is_dir())
}

/// Builds a concise, tailored handoff prompt for the user's coding tool.
pub fn build_ai_prompt(
    name: &str,
    has_dockerfile: bool,
    has_existing_containerfile: bool,
    detected_stack: Option<&str>,
    include_edition_brand: bool,
) -> String {
    if detected_stack == Some("Compose") {
        let edition_step = if include_edition_brand {
            "(6) if this Pocket builds or customizes the app's UI, add the Pockets Edition badge \
             from `pockets-brand/` (`pockets-edition-dark.svg` / `pockets-edition-light.svg`) \
             next to the app title; (7) "
        } else {
            "(6) "
        };
        return format!(
            "Read AGENTS.md and POCKETS.md first, then walk me through adapting this existing {name} (Compose) project \
             as a pockets.dev/v1alpha2 Pocket: (1) inspect the Compose file and pocket.yaml and \
             confirm which service, port, and healthcheck path should be compose.entrypoint; \
             (2) review each volume with me and configure compose.volumeBindings (small DB/config \
             as type: managed + backupPolicy: auto; large media/uploads as type: user-selected + \
             backupPolicy: manual or exclude; caches as backupPolicy: exclude); (3) replace any \
             raw host bind mounts with abstract compose.externalFolderBindings (defaulting to \
             access: read-only, never hardcoding local host paths); (4) set an appropriate \
             `mem_limit` per service in the Compose file for its workload (e.g. 512m-1g for light \
             web apps, 2g-4g for media servers/databases, 4g-8g for ML/indexing; range 16m-16g); \
             (5) declare required settings and secrets under runtimeVariables (never committing \
             .env values), add `cap_add: [CHOWN, DAC_OVERRIDE, FOWNER, SETGID, SETUID]` on \
             official database/cache services (Postgres, Redis/Valkey, MariaDB, MySQL, Mongo) \
             since Pockets drops all capabilities by default (`--cap-drop=ALL`), use \
             `depends_on` with `condition: service_healthy` where supported, remove any unused \
             build: blocks when running published images, and remove any disallowed directives \
             (privileged, network_mode: host, engine sockets); \
             {edition_step}keep metadata.id in pocket.yaml unchanged, verify with `pockets validate`, and \
             record a one-line summary in POCKETS_CHANGES.md when done."
        );
    }
    let stack_clause = match detected_stack {
        Some(stack) => format!(" ({stack})"),
        None => String::new(),
    };
    let container_step = if has_existing_containerfile {
        "verify the existing Containerfile runs as a non-root user with a writable /data directory"
    } else if has_dockerfile {
        "replace the placeholder Containerfile by adapting the existing Dockerfile into a non-root container with a writable /data directory (removing the # POCKETS-PLACEHOLDER-CONTAINERFILE header)"
    } else {
        "replace the placeholder Containerfile with a clean non-root container for this app and a writable /data directory (removing the # POCKETS-PLACEHOLDER-CONTAINERFILE header)"
    };
    format!(
        "Read AGENTS.md and POCKETS.md first, then adapt this existing {name}{stack_clause} project to run as a Pocket: \
         ensure the HTTP server binds 0.0.0.0 on PORT (matching web.port in pocket.yaml), \
         serves GET /health returning 200, persists app state under DATA_DIR (/data), \
         declares any required environment variables under runtimeVariables and any external \
         read-only HTTPS hosts under previewApis in pocket.yaml, {container_step}, and display \
         the Pockets Edition badge from `pockets-brand/` (`pockets-edition-dark.svg` / \
         `pockets-edition-light.svg`) next to the app \
         title in the header. \
         Keep metadata.id in pocket.yaml unchanged, verify with `pockets validate` and tests \
         when done, and record a one-line summary in POCKETS_CHANGES.md."
    )
}

fn placeholder_containerfile(
    name: &str,
    has_dockerfile: bool,
    detected_stack: Option<&str>,
) -> String {
    let stack_note = match detected_stack {
        Some(stack) => format!("# Detected stack: {stack}\n"),
        None => String::new(),
    };
    let dockerfile_note = if has_dockerfile {
        "# An existing Dockerfile was detected in this folder — adapt its steps here.\n"
    } else {
        ""
    };
    format!(
        "{PLACEHOLDER_CONTAINERFILE_MARKER}\n\
         # {name}: placeholder Containerfile created by `pockets init` / Pocketize.\n\
         {stack_note}{dockerfile_note}\
         # Ask your coding tool to read POCKETS.md, replace this file with a real\n\
         # non-root Containerfile for your project (preparing a writable /data\n\
         # directory), and remove the marker line above before clicking Build & start.\n\
         FROM docker.io/library/node:24-alpine\n\
         \n\
         ENV HOST=0.0.0.0 \\\n\
             PORT=8080 \\\n\
             DATA_DIR=/data\n\
         \n\
         WORKDIR /app\n\
         RUN mkdir -p /data && chown node:node /data\n\
         USER node\n\
         EXPOSE 8080\n\
         CMD [\"node\", \"-e\", \"console.error('Adapt Containerfile for your app before building.'); process.exit(1)\"]\n"
    )
}

fn render_pocket_yaml(name: &str, id: &str) -> Result<String, String> {
    let arch = Architecture::from_host()?;
    let template =
        scaffold::template_file("pocket.yaml").ok_or("Bundled starter pocket.yaml is missing.")?;
    let yaml_name = serde_json::to_string(name.trim()).map_err(|e| e.to_string())?;
    let rendered = template
        .replace("__POCKET_ID__", id)
        .replace("__POCKET_NAME__", &yaml_name)
        .replace("__POCKET_ARCH__", arch.as_str());
    if rendered.contains("__POCKET_") {
        return Err(
            "The manifest has an unresolved template value. Choose a different name.".into(),
        );
    }
    let manifest = crate::manifest::parse_manifest(&rendered)?;
    manifest.validate_host()?;
    Ok(rendered)
}

fn render_pockets_md(include_edition_brand: bool) -> Result<String, String> {
    let base =
        scaffold::template_file("POCKETS.md").ok_or("Bundled starter POCKETS.md is missing.")?;
    if include_edition_brand {
        Ok(format!(
            "{base}{POCKETIZE_GUIDE_SECTION}{POCKETS_EDITION_BRANDING_SECTION}"
        ))
    } else {
        Ok(format!("{base}{POCKETIZE_GUIDE_SECTION}"))
    }
}

pub(crate) fn render_adapted_agents_md(include_edition_brand: bool) -> Result<String, String> {
    let starter =
        scaffold::template_file("AGENTS.md").ok_or("Bundled starter AGENTS.md is missing.")?;
    if !include_edition_brand {
        return Ok(starter.to_owned());
    }
    let sep = if starter.ends_with("\n\n") {
        ""
    } else if starter.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    Ok(format!("{starter}{sep}{EDITION_AGENTS_NOTE}"))
}

fn render_containerignore() -> String {
    let base = scaffold::template_file(".containerignore").unwrap_or(
        ".git\n.env\n.env.*\ncredentials.json\n*.pem\n*.key\n*.p12\n*.pfx\ndata\nnode_modules\n",
    );
    let mut out = base.to_owned();
    if !out.ends_with('\n') {
        out.push('\n');
    }
    if !out.lines().any(|line| line.trim() == "venv") {
        out.push_str("venv\n");
    }
    if !out.lines().any(|line| line.trim() == "__pycache__") {
        out.push_str("__pycache__\n");
    }
    out
}

/// Whether root `.gitignore` text ignores a root `.env` file. Handles the
/// patterns projects commonly use; the last matching line wins, as in Git.
fn gitignore_covers_env(text: &str) -> bool {
    let mut covered = false;
    for line in text.trim_start_matches('\u{feff}').lines() {
        let line = line.trim_end();
        let (pattern, ignored) = match line.strip_prefix('!') {
            Some(rest) => (rest, false),
            None => (line, true),
        };
        let pattern = pattern
            .strip_prefix("**/")
            .or_else(|| pattern.strip_prefix('/'))
            .unwrap_or(pattern);
        if matches!(pattern, ".env" | ".env*" | "*.env" | "*.env*" | ".*" | "*") {
            covered = ignored;
        }
    }
    covered
}

/// Existing `.gitignore` files are never edited, so point out when one would
/// let `.env` be committed. Unreadable or irregular files are left alone.
fn gitignore_warning(dir: &Path) -> Option<String> {
    let path = dir.join(".gitignore");
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_GITIGNORE_BYTES {
        return None;
    }
    let text = std::fs::read_to_string(&path).ok()?;
    (!gitignore_covers_env(&text)).then(|| {
        "Your .gitignore doesn't ignore .env, so secrets in it could be committed. Pockets won't change the file — add .env to it."
            .to_owned()
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgentsPlan {
    Create,
    Append,
    Keep,
}

fn classify_agents_md(dir: &Path) -> AgentsPlan {
    let path = dir.join("AGENTS.md");
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        return AgentsPlan::Create;
    };
    if !meta.is_file() || meta.len() > MAX_AGENTS_BYTES {
        return AgentsPlan::Keep;
    }
    let Ok(text) = std::fs::read_to_string(&path) else {
        return AgentsPlan::Keep;
    };
    if text.contains("POCKETS.md") {
        AgentsPlan::Keep
    } else {
        AgentsPlan::Append
    }
}

fn path_exists_any(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// Read-only preflight inspection of an existing local folder before pocketizing.
pub fn inspect(store: &Store, folder: &Path) -> Result<PocketizeInspection, String> {
    let mut blockers = Vec::new();
    let mut warnings = Vec::new();

    let meta = std::fs::symlink_metadata(folder)
        .map_err(|err| format!("Could not read '{}': {err}", folder.display()))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(format!(
            "'{}' is not a folder. Choose a real project directory.",
            folder.display()
        ));
    }

    let canonical = std::fs::canonicalize(folder)
        .map_err(|err| format!("Could not resolve '{}': {err}", folder.display()))?;
    if let Err(err) = development::reject_managed_folder(store, &canonical) {
        blockers.push(err);
    }
    let pocket_yaml_path = canonical.join("pocket.yaml");
    let nested_pocket_dir = canonical.join("pocket");
    let nested_pocket_yaml = nested_pocket_dir.join("pocket.yaml");

    let mut effective_dir = canonical.clone();
    let mut is_nested_pocket = false;
    let already_pocket = match std::fs::symlink_metadata(&pocket_yaml_path) {
        Ok(m) if m.is_file() => true,
        Ok(_) => {
            blockers.push(
                "Root pocket.yaml exists but is not a regular file. Remove or fix it before continuing."
                    .into(),
            );
            false
        }
        Err(_) => {
            let nested_dir_is_real = std::fs::symlink_metadata(&nested_pocket_dir)
                .is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir());
            if nested_dir_is_real {
                match std::fs::symlink_metadata(&nested_pocket_yaml) {
                    Ok(m) if !m.file_type().is_symlink() && m.is_file() => {
                        effective_dir = nested_pocket_dir;
                        is_nested_pocket = true;
                        true
                    }
                    _ => false,
                }
            } else {
                false
            }
        }
    };

    let folder_path = fs_browser::abbreviate_home_dir(&effective_dir);

    let raw_name = canonical
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("my-pocket");
    let folder_name = if is_nested_pocket {
        format!("{raw_name}/pocket")
    } else {
        raw_name.to_owned()
    };
    let suggested_name = title_case_name(raw_name);
    let suggested_id = slugify_folder_name(raw_name);
    let suggested_subfolder = if !path_exists_any(&canonical.join("pocket")) {
        "pocket".to_owned()
    } else {
        let fallback = slugify_folder_name(&format!("{suggested_id}-pocket"));
        if !path_exists_any(&canonical.join(&fallback)) {
            fallback
        } else {
            "pocket-app".to_owned()
        }
    };

    let detected_stack = detect_stack(&canonical).map(str::to_owned);
    let compose_file = detect_compose_file(&canonical).map(str::to_owned);
    let has_server_js = effective_dir.join("server.js").is_file();
    let has_dockerfile = canonical.join("Dockerfile").is_file();
    let has_containerfile = effective_dir.join("Containerfile").is_file();

    let mut existing_name = None;
    let mut existing_id = None;

    if already_pocket {
        let manifest_path = effective_dir.join("pocket.yaml");
        match std::fs::read_to_string(&manifest_path) {
            Ok(yaml) => match crate::manifest::parse_manifest(&yaml) {
                Ok(manifest) => {
                    existing_name = Some(manifest.metadata.name.clone());
                    existing_id = Some(manifest.metadata.id.clone());
                    if let Err(err) = manifest.validate_host() {
                        blockers.push(err);
                    }
                }
                Err(err) => blockers.push(err),
            },
            Err(err) => blockers.push(format!("Could not read pocket.yaml: {err}")),
        }
    }

    let mut files_to_add = Vec::new();
    let mut files_to_update = Vec::new();
    let mut existing_files_kept = Vec::new();

    if !already_pocket {
        if let Ok(cf_meta) = std::fs::symlink_metadata(canonical.join("Containerfile")) {
            if cf_meta.file_type().is_symlink() || !cf_meta.is_file() {
                blockers.push(
                    "Root Containerfile exists but is not a regular file. Remove or fix it before continuing."
                        .into(),
                );
            }
        }
        let candidate_files: Vec<&str> = if compose_file.is_some() {
            vec![
                "pocket.yaml",
                ".containerignore",
                ".gitignore",
                "POCKETS.md",
                "POCKETS_CHANGES.md",
            ]
        } else {
            vec![
                "pocket.yaml",
                "Containerfile",
                ".containerignore",
                ".gitignore",
                "POCKETS.md",
                "POCKETS_CHANGES.md",
            ]
        };
        for filename in candidate_files {
            if path_exists_any(&canonical.join(filename)) {
                existing_files_kept.push(filename.to_owned());
            } else {
                files_to_add.push(filename.to_owned());
            }
        }

        if should_include_edition_brand(&canonical, compose_file.as_deref()) {
            let brand_dir = canonical.join(EDITION_BRAND_DIR);
            let can_add_brand_files = match std::fs::symlink_metadata(&brand_dir) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
                Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => true,
                _ => false,
            };
            if can_add_brand_files {
                for rel in [EDITION_BADGE_DARK_REL, EDITION_BADGE_LIGHT_REL] {
                    if path_exists_any(&canonical.join(rel)) {
                        existing_files_kept.push(rel.to_owned());
                    } else {
                        files_to_add.push(rel.to_owned());
                    }
                }
            }
        }

        match classify_agents_md(&canonical) {
            AgentsPlan::Create => files_to_add.push("AGENTS.md".to_owned()),
            AgentsPlan::Append => files_to_update.push("AGENTS.md".to_owned()),
            AgentsPlan::Keep => existing_files_kept.push("AGENTS.md".to_owned()),
        }

        if let Some(cf) = &compose_file {
            warnings.push(format!(
                "Existing Compose file `{cf}` detected — Pockets will scaffold a thin v1alpha2 pocket.yaml referencing it (defaulting runtimePreference: docker while staying Podman-compatible)."
            ));
        } else if !has_containerfile && has_dockerfile {
            warnings.push(
                "Existing Dockerfile detected — your coding tool can adapt it into Containerfile."
                    .into(),
            );
        }

        if !has_server_js && compose_file.is_none() {
            warnings.push(
                "No root server.js found — Live Preview will build and run your adapted Containerfile (dependency-free root server.js gets instant reload)."
                    .into(),
            );
        }
    }

    let (git_branch, git_is_root, git_is_non_default_branch) = inspect_folder_git(&effective_dir);
    let in_place_blocker = if !already_pocket && blockers.is_empty() {
        development::check_new_destination(store, &canonical)
            .and_then(|_| source::source_signature(&canonical).map(|_| ()))
            .and_then(|_| match compose_file.as_deref() {
                Some(file) => inspect_local_compose(&canonical, file).map(|_| ()),
                None => Ok(()),
            })
            .err()
    } else {
        None
    };

    Ok(PocketizeInspection {
        folder_name,
        folder_path,
        already_pocket,
        existing_name,
        existing_id,
        suggested_name,
        suggested_id,
        suggested_subfolder,
        detected_stack,
        has_server_js,
        has_dockerfile,
        has_containerfile,
        compose_file,
        git_branch,
        git_is_root,
        git_is_non_default_branch,
        in_place_blocker,
        files_to_add,
        files_to_update,
        existing_files_kept,
        gitignore_warning: if already_pocket {
            None
        } else {
            gitignore_warning(&canonical)
        },
        warnings,
        blockers,
    })
}

fn inspect_folder_git(folder: &Path) -> (Option<String>, bool, bool) {
    let Some(git_bin) = crate::git::find_git() else {
        return (None, false, false);
    };
    let is_root = match crate::git::work_tree_location(&git_bin, folder) {
        crate::git::WorkTreeLocation::Root => true,
        crate::git::WorkTreeLocation::Nested { .. } | crate::git::WorkTreeLocation::NotGit => {
            return (None, false, false);
        }
    };
    let local_branch =
        crate::git::run_text(&git_bin, folder, &["symbolic-ref", "--short", "-q", "HEAD"])
            .ok()
            .filter(|b| !b.is_empty());
    let remote_default = crate::git::run_text(
        &git_bin,
        folder,
        &["symbolic-ref", "--short", "-q", "refs/remotes/origin/HEAD"],
    )
    .ok()
    .and_then(|s| s.strip_prefix("origin/").map(str::to_owned))
    .filter(|b| !b.is_empty());
    let is_non_default =
        local_branch
            .as_deref()
            .is_some_and(|branch| match remote_default.as_deref() {
                Some(default_branch) => branch != default_branch,
                None => !matches!(branch, "main" | "master"),
            });
    (local_branch, is_root, is_non_default)
}

fn write_new_file(path: &Path, bytes: &[u8], created: &mut Vec<PathBuf>) -> Result<(), String> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|err| format!("Could not write {}: {err}", path.display()))?;
    created.push(path.to_path_buf());
    file.write_all(bytes)
        .map_err(|err| format!("Could not write {}: {err}", path.display()))
}

fn write_atomic_replace(
    path: &Path,
    bytes: &[u8],
    permissions: &std::fs::Permissions,
) -> Result<(), String> {
    use std::os::unix::fs::OpenOptionsExt;
    let parent = path
        .parent()
        .ok_or_else(|| format!("Could not resolve parent directory for {}", path.display()))?;
    let temp = parent.join(format!(
        ".pockets-atomic-{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)
            .map_err(|err| format!("Could not stage {}: {err}", path.display()))?;
        file.write_all(bytes)
            .and_then(|()| file.set_permissions(permissions.clone()))
            .and_then(|()| file.sync_all())
            .map_err(|err| {
                let _ = std::fs::remove_file(&temp);
                format!("Could not flush {}: {err}", path.display())
            })?;
    }
    std::fs::rename(&temp, path).map_err(|err| {
        let _ = std::fs::remove_file(&temp);
        format!("Could not replace {}: {err}", path.display())
    })
}

fn rollback(
    mut error: String,
    created: &[PathBuf],
    created_dirs: &[PathBuf],
    agents_backup: &Option<(PathBuf, Vec<u8>, std::fs::Permissions)>,
) -> String {
    if let Some((path, original, permissions)) = agents_backup {
        if let Err(err) = write_atomic_replace(path, original, permissions) {
            error.push_str(&format!(" Could not restore {}. {err}", path.display()));
        }
    }
    for path in created.iter().rev() {
        if let Err(err) = std::fs::remove_file(path) {
            if err.kind() != std::io::ErrorKind::NotFound {
                error.push_str(&format!(" Could not remove {}. {err}", path.display()));
            }
        }
    }
    for dir in created_dirs.iter().rev() {
        if let Err(err) = std::fs::remove_dir(dir) {
            if err.kind() != std::io::ErrorKind::NotFound {
                error.push_str(&format!(" Could not remove {}. {err}", dir.display()));
            }
        }
    }
    error
}

/// Non-destructively adds missing Pocket contract files to an existing folder,
/// links it as a Draft Pocket, and rolls back every filesystem change on error.
pub fn pocketize(
    store: &Store,
    folder: &Path,
    name: &str,
    id: &str,
) -> Result<PocketizeResult, String> {
    scaffold::inputs(name, id)?;

    let meta = std::fs::symlink_metadata(folder)
        .map_err(|err| format!("Could not read '{}': {err}", folder.display()))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(format!(
            "'{}' is not a folder. Choose a real project directory.",
            folder.display()
        ));
    }

    let canonical = std::fs::canonicalize(folder)
        .map_err(|err| format!("Could not resolve '{}': {err}", folder.display()))?;
    development::check_new_destination(store, &canonical)?;

    if path_exists_any(&canonical.join("pocket.yaml")) {
        return Err(
            "This folder already contains pocket.yaml. Use Link existing project instead.".into(),
        );
    }
    let nested_pocket_dir = canonical.join("pocket");
    if std::fs::symlink_metadata(&nested_pocket_dir)
        .is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
        && std::fs::symlink_metadata(nested_pocket_dir.join("pocket.yaml"))
            .is_ok_and(|m| !m.file_type().is_symlink() && m.is_file())
    {
        return Err(
            "This folder already contains a Pocket under 'pocket/pocket.yaml'. Link the 'pocket' subfolder instead."
                .into(),
        );
    }

    // Dry-run source rules before writing anything so obvious blockers fail cleanly.
    source::source_signature(&canonical)?;

    let detected_stack = detect_stack(&canonical);
    let compose_file = detect_compose_file(&canonical);
    let has_dockerfile = canonical.join("Dockerfile").is_file();
    let has_containerfile = canonical.join("Containerfile").is_file();
    let include_edition_brand = should_include_edition_brand(&canonical, compose_file);

    let manifest_text = if let Some(cf) = compose_file {
        let raw = inspect_local_compose(&canonical, cf)?;
        let (entry_service, entry_port) = infer_compose_entrypoint_from_str(&raw, cf);
        render_compose_pocket_yaml(name, id, cf, &entry_service, entry_port)?
    } else {
        render_pocket_yaml(name, id)?
    };
    let pockets_md = render_pockets_md(include_edition_brand)?;
    let containerignore = render_containerignore();
    let starter_agents = render_adapted_agents_md(include_edition_brand)?;

    let mut created_paths: Vec<PathBuf> = Vec::new();
    let mut created_dirs: Vec<PathBuf> = Vec::new();
    let mut agents_backup = None;
    let mut files_added: Vec<String> = Vec::new();
    let mut files_updated: Vec<String> = Vec::new();
    let mut existing_files_kept: Vec<String> = Vec::new();

    let write_outcome: Result<(), String> = (|| {
        // 1. pocket.yaml (always newly created; checked absent above)
        write_new_file(
            &canonical.join("pocket.yaml"),
            manifest_text.as_bytes(),
            &mut created_paths,
        )?;
        files_added.push("pocket.yaml".to_owned());

        // 2. Containerfile (only needed for v1alpha1 non-Compose folders)
        if compose_file.is_none() {
            let containerfile_path = canonical.join("Containerfile");
            if path_exists_any(&containerfile_path) {
                existing_files_kept.push("Containerfile".to_owned());
            } else {
                let content =
                    placeholder_containerfile(name.trim(), has_dockerfile, detected_stack);
                write_new_file(&containerfile_path, content.as_bytes(), &mut created_paths)?;
                files_added.push("Containerfile".to_owned());
            }
        }

        // 3. .containerignore
        let ignore_path = canonical.join(".containerignore");
        if path_exists_any(&ignore_path) {
            existing_files_kept.push(".containerignore".to_owned());
        } else {
            write_new_file(&ignore_path, containerignore.as_bytes(), &mut created_paths)?;
            files_added.push(".containerignore".to_owned());
        }

        // 4. .gitignore
        let gitignore_path = canonical.join(".gitignore");
        if path_exists_any(&gitignore_path) {
            existing_files_kept.push(".gitignore".to_owned());
        } else {
            write_new_file(
                &gitignore_path,
                ADAPTED_GITIGNORE.as_bytes(),
                &mut created_paths,
            )?;
            files_added.push(".gitignore".to_owned());
        }

        // 5. POCKETS.md
        let pockets_md_path = canonical.join("POCKETS.md");
        if path_exists_any(&pockets_md_path) {
            existing_files_kept.push("POCKETS.md".to_owned());
        } else {
            write_new_file(&pockets_md_path, pockets_md.as_bytes(), &mut created_paths)?;
            files_added.push("POCKETS.md".to_owned());
        }

        // 6. POCKETS_CHANGES.md
        let changes_path = canonical.join("POCKETS_CHANGES.md");
        if path_exists_any(&changes_path) {
            existing_files_kept.push("POCKETS_CHANGES.md".to_owned());
        } else {
            write_new_file(
                &changes_path,
                DEFAULT_CHANGES_MD.as_bytes(),
                &mut created_paths,
            )?;
            files_added.push("POCKETS_CHANGES.md".to_owned());
        }

        // 7. AGENTS.md (create if missing, append if present without POCKETS.md)
        let agents_path = canonical.join("AGENTS.md");
        match classify_agents_md(&canonical) {
            AgentsPlan::Create => {
                write_new_file(&agents_path, starter_agents.as_bytes(), &mut created_paths)?;
                files_added.push("AGENTS.md".to_owned());
            }
            AgentsPlan::Append => {
                let original = std::fs::read(&agents_path)
                    .map_err(|err| format!("Could not read AGENTS.md: {err}"))?;
                let existing_text = String::from_utf8(original.clone())
                    .map_err(|_| "Existing AGENTS.md is not valid UTF-8.".to_owned())?;
                let permissions = std::fs::metadata(&agents_path)
                    .map_err(|err| err.to_string())?
                    .permissions();
                let separator = if existing_text.is_empty() || existing_text.ends_with("\n\n") {
                    ""
                } else if existing_text.ends_with('\n') {
                    "\n"
                } else {
                    "\n\n"
                };
                let append_section = if include_edition_brand {
                    AGENTS_APPEND_SECTION_WITH_EDITION
                } else {
                    AGENTS_APPEND_SECTION_BASE
                };
                let updated = format!("{existing_text}{separator}{append_section}");
                write_atomic_replace(&agents_path, updated.as_bytes(), &permissions)
                    .map_err(|err| format!("Could not update AGENTS.md: {err}"))?;
                agents_backup = Some((agents_path, original, permissions));
                files_updated.push("AGENTS.md".to_owned());
            }
            AgentsPlan::Keep => {
                existing_files_kept.push("AGENTS.md".to_owned());
            }
        }

        // 8. Pockets Edition brand SVGs (`pockets-brand/pockets-edition-{dark,light}.svg`)
        //    Only copied for source-backed adaptations, never for image-only Compose wrappers.
        if include_edition_brand {
            let brand_dir = canonical.join(EDITION_BRAND_DIR);
            let brand_dir_ready = match std::fs::symlink_metadata(&brand_dir) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    std::fs::create_dir(&brand_dir).map_err(|err| {
                        format!("Could not create {}: {err}", brand_dir.display())
                    })?;
                    created_dirs.push(brand_dir.clone());
                    true
                }
                Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => true,
                _ => false,
            };
            if brand_dir_ready {
                for (rel, svg) in [
                    (EDITION_BADGE_DARK_REL, EDITION_BADGE_DARK_SVG),
                    (EDITION_BADGE_LIGHT_REL, EDITION_BADGE_LIGHT_SVG),
                ] {
                    let target = canonical.join(rel);
                    if path_exists_any(&target) {
                        existing_files_kept.push(rel.to_owned());
                    } else {
                        write_new_file(&target, svg.as_bytes(), &mut created_paths)?;
                        files_added.push(rel.to_owned());
                    }
                }
            }
        }

        Ok(())
    })();

    if let Err(err) = write_outcome {
        return Err(rollback(err, &created_paths, &created_dirs, &agents_backup));
    }

    let project = match development::register_new(store, &canonical) {
        Ok(project) => project,
        Err(err) => {
            return Err(rollback(err, &created_paths, &created_dirs, &agents_backup));
        }
    };

    let (_, _, git_is_non_default_branch) = inspect_folder_git(&canonical);
    let mut ai_prompt = build_ai_prompt(
        name.trim(),
        has_dockerfile,
        has_containerfile,
        detected_stack,
        include_edition_brand,
    );
    if git_is_non_default_branch {
        ai_prompt.push_str(
            " Since this is on a dedicated branch, keep edits to existing upstream files minimal \
             (prefer Containerfile, pocket.yaml, and env/config) so future upstream merges stay clean — \
             or advise if heavier customization makes more sense as an independent fork.",
        );
    }

    Ok(PocketizeResult {
        project,
        files_added,
        files_updated,
        existing_files_kept,
        ai_prompt,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugifies_and_title_cases_folder_names() {
        assert_eq!(slugify_folder_name("My_Budget App!"), "my-budget-app");
        assert_eq!(slugify_folder_name("---"), "my-pocket");
        assert_eq!(slugify_folder_name("Café déjà"), "cafe-deja");
        assert_eq!(slugify_folder_name("家計簿"), "my-pocket");
        for n in [47, 62] {
            let prefix = "1".repeat(n);
            let id = slugify_folder_name(&format!("{prefix} test"));
            scaffold::inputs("Test", &id).unwrap();
            assert_eq!(
                id,
                if n == 47 {
                    format!("{prefix}-test")
                } else {
                    prefix
                }
            );
        }
        assert_eq!(title_case_name("my_budget-app"), "My Budget App");
        assert_eq!(title_case_name("___"), "My Pocket");
    }

    #[test]
    fn in_place_setup_preserves_modes_on_success_and_rollback() {
        use std::os::unix::fs::PermissionsExt;
        for fail in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let store = Store::new(temp.path().join("store/projects"));
            let repo = temp.path().join("repo");
            std::fs::create_dir(&repo).unwrap();
            let agents = repo.join("AGENTS.md");
            std::fs::write(&agents, "Original\n").unwrap();
            std::fs::set_permissions(&agents, std::fs::Permissions::from_mode(0o600)).unwrap();
            if fail {
                std::fs::write(repo.join("Containerfile"), "").unwrap();
            }
            assert_eq!(pocketize(&store, &repo, "Test", "test").is_err(), fail);
            assert_eq!(
                std::fs::metadata(&agents).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                std::fs::read_to_string(&agents).unwrap() == "Original\n",
                fail
            );
            assert!(
                rollback("failure".into(), std::slice::from_ref(&repo), &[], &None)
                    .contains(repo.to_str().unwrap())
            );
        }
    }

    #[test]
    fn in_place_setup_rejects_literal_secrets_before_writing() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().join("store/projects"));
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        std::fs::write(repo.join("compose.yaml"),"services:\n  web:\n    image: nginx\n    environment:\n      DB_PASSWORD: dummy-audit-marker\n").unwrap();
        assert!(inspect(&store, &repo)
            .unwrap()
            .in_place_blocker
            .unwrap()
            .contains("DB_PASSWORD"));
        let err = pocketize(&store, &repo, "Web", "web").unwrap_err();
        assert!(!err.contains("dummy-audit-marker"));
        assert_eq!(std::fs::read_dir(repo).unwrap().count(), 1);
        assert!(store.list().unwrap().is_empty());
    }

    #[test]
    fn inspects_and_pocketizes_python_repo_with_existing_agents_and_venv() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().join("store/projects"));
        let repo = temp.path().join("budget_tracker");
        std::fs::create_dir(&repo).unwrap();
        std::fs::write(repo.join("requirements.txt"), "fastapi\n").unwrap();
        std::fs::write(repo.join("app.py"), "print('hi')\n").unwrap();
        std::fs::write(repo.join("AGENTS.md"), "# Repo rules\nUse pytest.\n").unwrap();
        // Excluded Python artifacts (including a symlink inside venv) must not block capture.
        std::fs::create_dir_all(repo.join("venv/bin")).unwrap();
        std::fs::create_dir_all(repo.join("__pycache__")).unwrap();
        std::fs::write(repo.join("__pycache__/app.cpython-312.pyc"), b"pyc").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/usr/bin/python3", repo.join("venv/bin/python")).unwrap();

        let preflight = inspect(&store, &repo).unwrap();
        assert!(!preflight.already_pocket);
        assert_eq!(preflight.suggested_name, "Budget Tracker");
        assert_eq!(preflight.suggested_id, "budget-tracker");
        assert_eq!(preflight.detected_stack.as_deref(), Some("Python"));
        assert!(preflight.blockers.is_empty(), "{:?}", preflight.blockers);
        assert!(preflight.files_to_add.contains(&"pocket.yaml".to_owned()));
        assert!(preflight.files_to_add.contains(&"Containerfile".to_owned()));
        assert!(preflight
            .files_to_add
            .contains(&"pockets-brand/pockets-edition-dark.svg".to_owned()));
        assert!(preflight
            .files_to_add
            .contains(&"pockets-brand/pockets-edition-light.svg".to_owned()));
        assert_eq!(preflight.files_to_update, vec!["AGENTS.md".to_owned()]);

        let result = pocketize(&store, &repo, "Budget Tracker", "budget-tracker").unwrap();
        assert_eq!(result.project.manifest.metadata.id, "budget-tracker");
        assert_eq!(result.project.manifest.metadata.name, "Budget Tracker");
        assert!(is_placeholder_containerfile(&result.project.containerfile));
        assert!(ensure_containerfile_adapted(&result.project.containerfile).is_err());
        assert_eq!(result.files_updated, vec!["AGENTS.md".to_owned()]);
        assert!(result
            .files_added
            .contains(&"pockets-brand/pockets-edition-dark.svg".to_owned()));
        assert!(result
            .files_added
            .contains(&"pockets-brand/pockets-edition-light.svg".to_owned()));
        assert!(result.ai_prompt.contains("Python"));
        assert!(result.ai_prompt.contains("AGENTS.md"));
        assert!(result.ai_prompt.contains("POCKETS.md"));
        assert!(result.ai_prompt.contains("previewApis"));
        assert!(result.ai_prompt.contains("pockets-brand/"));
        assert!(result.ai_prompt.contains("Pockets Edition"));
        assert!(result.ai_prompt.contains("pockets validate"));

        // Existing app code is untouched and AGENTS.md kept its original content.
        assert_eq!(
            std::fs::read_to_string(repo.join("app.py")).unwrap(),
            "print('hi')\n"
        );
        let agents = std::fs::read_to_string(repo.join("AGENTS.md")).unwrap();
        assert!(agents.starts_with("# Repo rules\nUse pytest.\n\n## Working on this Pocket"));
        assert!(agents.contains("POCKETS.md"));
        assert!(agents.contains("Pockets Edition"));
        assert!(agents.contains("https://github.com/runpockets/pockets"));
        let pockets_md = std::fs::read_to_string(repo.join("POCKETS.md")).unwrap();
        assert!(pockets_md.contains("Adapting an existing project"));
        assert!(pockets_md.contains("Pockets Edition branding"));
        assert!(pockets_md.contains("pockets-brand/pockets-edition-dark.svg"));
        assert!(pockets_md.contains("pockets-brand/pockets-edition-light.svg"));
        assert!(pockets_md.contains("Plain HTTP Compatibility"));
        assert!(pockets_md.contains("crypto.getRandomValues()"));
        assert!(pockets_md.contains("https://github.com/runpockets/pockets"));
        let dark_svg =
            std::fs::read_to_string(repo.join("pockets-brand/pockets-edition-dark.svg")).unwrap();
        let light_svg =
            std::fs::read_to_string(repo.join("pockets-brand/pockets-edition-light.svg")).unwrap();
        assert!(dark_svg.contains("fill=\"#181818\""));
        assert!(dark_svg.contains("fill=\"#ECECEC\""));
        assert!(dark_svg.contains("fill=\"#6BCB8B\""));
        assert!(!light_svg.contains("fill=\"#111111\""));
        assert!(light_svg.contains("fill=\"#FFFFFF\""));
        assert!(light_svg.contains("fill=\"#3D3C38\""));
        assert!(light_svg.contains("fill=\"#35A866\""));
        assert!(light_svg.contains("fill=\"#B8B5AC\""));
        assert!(light_svg.contains("fill=\"#2A7D47\""));
    }

    #[test]
    fn preserves_existing_containerfile_and_already_updated_agents_md() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().join("store/projects"));
        let repo = temp.path().join("go-service");
        std::fs::create_dir(&repo).unwrap();
        std::fs::write(repo.join("go.mod"), "module example.com/svc\n").unwrap();
        let custom_containerfile = "FROM golang:1.23-alpine\nUSER nobody\nCMD [\"/app\"]\n";
        std::fs::write(repo.join("Containerfile"), custom_containerfile).unwrap();
        let existing_agents = "# Notes\nSee POCKETS.md.\n";
        std::fs::write(repo.join("AGENTS.md"), existing_agents).unwrap();

        let preflight = inspect(&store, &repo).unwrap();
        assert!(preflight.has_containerfile);
        assert!(preflight
            .existing_files_kept
            .contains(&"Containerfile".to_owned()));
        assert!(preflight
            .existing_files_kept
            .contains(&"AGENTS.md".to_owned()));
        assert!(preflight.files_to_update.is_empty());

        let result = pocketize(&store, &repo, "Go Service", "go-service").unwrap();
        assert!(!is_placeholder_containerfile(&result.project.containerfile));
        assert!(ensure_containerfile_adapted(&result.project.containerfile).is_ok());
        assert_eq!(
            std::fs::read_to_string(repo.join("Containerfile")).unwrap(),
            custom_containerfile
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("AGENTS.md")).unwrap(),
            existing_agents
        );
    }

    #[test]
    fn adds_gitignore_when_missing() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().join("store/projects"));
        for (id, compose) in [("plain", false), ("composed", true)] {
            let repo = temp.path().join(id);
            std::fs::create_dir(&repo).unwrap();
            std::fs::write(repo.join("app.py"), "print('hi')\n").unwrap();
            if compose {
                std::fs::write(
                    repo.join("compose.yaml"),
                    "services:\n  web:\n    image: nginx:1.27\n    ports:\n      - \"8080:80\"\n",
                )
                .unwrap();
            }

            let preflight = inspect(&store, &repo).unwrap();
            assert!(preflight.files_to_add.contains(&".gitignore".to_owned()));
            assert_eq!(preflight.gitignore_warning, None);

            let result = pocketize(&store, &repo, "Test", id).unwrap();
            assert!(result.files_added.contains(&".gitignore".to_owned()));
            assert_eq!(
                std::fs::read_to_string(repo.join(".gitignore")).unwrap(),
                ADAPTED_GITIGNORE
            );
        }
    }

    #[test]
    fn keeps_existing_gitignore_and_warns_when_env_is_not_ignored() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().join("store/projects"));
        for (id, text, warns) in [("gap", "build/\n", true), ("covered", ".env\n", false)] {
            let repo = temp.path().join(id);
            std::fs::create_dir(&repo).unwrap();
            std::fs::write(repo.join(".gitignore"), text).unwrap();

            let preflight = inspect(&store, &repo).unwrap();
            assert!(!preflight.files_to_add.contains(&".gitignore".to_owned()));
            assert!(preflight
                .existing_files_kept
                .contains(&".gitignore".to_owned()));
            assert_eq!(preflight.gitignore_warning.is_some(), warns);

            let result = pocketize(&store, &repo, "Test", id).unwrap();
            assert!(result
                .existing_files_kept
                .contains(&".gitignore".to_owned()));
            assert_eq!(
                std::fs::read_to_string(repo.join(".gitignore")).unwrap(),
                text
            );
        }
    }

    #[test]
    fn recognizes_gitignore_patterns_that_cover_env() {
        for text in [
            ".env",
            "/.env\r\n",
            "**/.env\n",
            ".env*\n!.env.example\n",
            "*.env\n",
            "!.env\n.env\n",
            ADAPTED_GITIGNORE,
            scaffold::template_file(".gitignore").unwrap(),
        ] {
            assert!(gitignore_covers_env(text), "{text:?}");
        }
        for text in ["", "# .env\n", ".env.*\n", ".env.local\n", ".env\n!.env\n"] {
            assert!(!gitignore_covers_env(text), "{text:?}");
        }
    }

    #[test]
    fn generated_gitignores_hide_secrets_but_keep_shared_files() {
        let Some(git_bin) = crate::git::find_git() else {
            return;
        };
        let starter = scaffold::template_file(".gitignore").unwrap();
        for text in [ADAPTED_GITIGNORE, starter] {
            let temp = tempfile::tempdir().unwrap();
            let repo = temp.path();
            crate::git::run(&git_bin, repo, &["init", "-q"]).unwrap();
            // Keep the developer's own global ignore rules out of the result.
            crate::git::run(
                &git_bin,
                repo,
                &["config", "core.excludesFile", "/dev/null"],
            )
            .unwrap();
            std::fs::write(repo.join(".gitignore"), text).unwrap();
            // `git::run` forces literal pathspecs, which check-ignore rejects.
            let ignored = |path: &str| {
                let status = std::process::Command::new(&git_bin)
                    .arg("-C")
                    .arg(repo)
                    .args(["check-ignore", "-q", path])
                    .env_remove("GIT_DIR")
                    .env_remove("GIT_WORK_TREE")
                    .env_remove("GIT_LITERAL_PATHSPECS")
                    .status()
                    .unwrap();
                match status.code() {
                    Some(0) => true,
                    Some(1) => false,
                    code => panic!("git check-ignore {path} failed: {code:?}"),
                }
            };
            for path in [
                ".env",
                ".env.local",
                "credentials.json",
                "tls.pem",
                "tls.key",
                "data/app.db",
                "CLAUDE.local.md",
                ".claude/settings.local.json",
            ] {
                assert!(ignored(path), "{path} should be ignored");
            }
            for path in [
                ".env.example",
                ".env.defaults",
                "AGENTS.md",
                "POCKETS.md",
                "POCKETS_CHANGES.md",
                "pocket.yaml",
            ] {
                assert!(!ignored(path), "{path} should be committed");
            }
            // Adapted projects may already have source or shared settings here.
            if text == ADAPTED_GITIGNORE {
                assert!(!ignored("src/data/seed.json"));
                assert!(!ignored(".claude/settings.json"));
            }
        }
    }

    #[test]
    fn rolls_back_created_files_and_agents_append_when_link_fails() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().join("store/projects"));
        // Seed an existing project with the same manifest ID so linking a second
        // folder with that ID fails or — even simpler — force an invalid existing
        // Containerfile (empty) so `development::link` fails during `capture_approved`!
        let repo = temp.path().join("broken-containerfile");
        std::fs::create_dir(&repo).unwrap();
        std::fs::write(repo.join("Containerfile"), "").unwrap();
        let original_agents = "# Original instructions\n";
        std::fs::write(repo.join("AGENTS.md"), original_agents).unwrap();

        let err = pocketize(&store, &repo, "Broken", "broken").unwrap_err();
        assert!(err.contains("Containerfile"), "unexpected error: {err}");

        // Every created file and directory must be rolled back and AGENTS.md restored verbatim.
        assert!(!repo.join("pocket.yaml").exists());
        assert!(!repo.join("POCKETS.md").exists());
        assert!(!repo.join("POCKETS_CHANGES.md").exists());
        assert!(!repo.join(".containerignore").exists());
        assert!(!repo.join(".gitignore").exists());
        assert!(!repo.join("pockets-brand").exists());
        assert_eq!(
            std::fs::read_to_string(repo.join("AGENTS.md")).unwrap(),
            original_agents
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("Containerfile")).unwrap(),
            ""
        );
    }

    #[test]
    fn inspect_reports_blockers_for_symlinks_and_already_pocket_folders() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().join("store/projects"));

        // Already a pocket:
        let existing = temp.path().join("already");
        std::fs::create_dir(&existing).unwrap();
        let manifest_text = render_pocket_yaml("Notes Pocket", "notes-pocket").unwrap();
        std::fs::write(existing.join("pocket.yaml"), manifest_text).unwrap();
        let info = inspect(&store, &existing).unwrap();
        assert!(info.already_pocket);
        assert_eq!(info.folder_name, "already");
        assert_eq!(info.existing_name.as_deref(), Some("Notes Pocket"));
        assert_eq!(info.existing_id.as_deref(), Some("notes-pocket"));
        assert!(info.blockers.is_empty(), "{:?}", info.blockers);
        assert!(pocketize(&store, &existing, "Already", "already").is_err());

        // Already pocketized in a `pocket/` subfolder:
        let parent_with_nested = temp.path().join("dabn");
        std::fs::create_dir_all(parent_with_nested.join("pocket")).unwrap();
        let nested_manifest = render_pocket_yaml("Dabn", "dabn").unwrap();
        std::fs::write(
            parent_with_nested.join("pocket/pocket.yaml"),
            nested_manifest,
        )
        .unwrap();
        let nested_info = inspect(&store, &parent_with_nested).unwrap();
        assert!(nested_info.already_pocket);
        assert_eq!(nested_info.folder_name, "dabn/pocket");
        assert!(nested_info.folder_path.ends_with("dabn/pocket"));
        assert_eq!(nested_info.existing_name.as_deref(), Some("Dabn"));
        assert_eq!(nested_info.existing_id.as_deref(), Some("dabn"));
        assert!(
            nested_info.blockers.is_empty(),
            "{:?}",
            nested_info.blockers
        );

        // Symlink inside repo does not block clean-room inspection,
        // but in-place pocketize (`pockets init`) still refuses it before writing anything.
        #[cfg(unix)]
        {
            let with_link = temp.path().join("with-link");
            std::fs::create_dir(&with_link).unwrap();
            std::fs::write(with_link.join("a.txt"), "hello").unwrap();
            std::os::unix::fs::symlink(with_link.join("a.txt"), with_link.join("b.txt")).unwrap();
            let info = inspect(&store, &with_link).unwrap();
            assert!(info.blockers.is_empty());
            assert!(pocketize(&store, &with_link, "With Link", "with-link").is_err());
            assert!(!with_link.join("pocket.yaml").exists());
        }
    }

    #[test]
    fn detects_and_pocketizes_compose_folder_into_thin_v1alpha2_manifest() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().join("store/projects"));
        let repo = temp.path().join("my_media_stack");
        std::fs::create_dir(&repo).unwrap();
        std::fs::write(
            repo.join("compose.yaml"),
            r#"services:
  redis:
    image: redis:7-alpine
  web:
    image: nginx:alpine
    ports:
      - "8080:80"
    depends_on:
      - redis
"#,
        )
        .unwrap();

        let preflight = inspect(&store, &repo).unwrap();
        assert!(!preflight.already_pocket);
        assert_eq!(preflight.compose_file.as_deref(), Some("compose.yaml"));
        assert!(preflight.files_to_add.contains(&"pocket.yaml".to_owned()));
        assert!(!preflight.files_to_add.contains(&"Containerfile".to_owned()));
        assert!(!preflight
            .files_to_add
            .contains(&"pockets-brand/pockets-edition-dark.svg".to_owned()));

        let result = pocketize(&store, &repo, "My Media Stack", "my-media-stack").unwrap();
        assert!(!repo.join("Containerfile").exists());
        assert!(!repo.join("pockets-brand").exists());
        assert!(!result.ai_prompt.contains("pockets-brand/"));
        assert!(!std::fs::read_to_string(repo.join("POCKETS.md"))
            .unwrap()
            .contains("Pockets Edition branding"));
        assert_eq!(result.project.manifest.api_version, "pockets.dev/v1alpha2");
        let v2 = result
            .project
            .manifest
            .v2
            .as_ref()
            .expect("v2 manifest section present");
        let compose = v2.compose.as_ref().expect("compose section present");
        assert_eq!(compose.file, "compose.yaml");
        assert_eq!(compose.entrypoint.service, "web");
        assert_eq!(compose.entrypoint.port, 80);
        assert_eq!(
            v2.compatibility.runtime_preference,
            Some(crate::engine::EngineKind::Docker)
        );
        assert_eq!(result.project.manifest.web.port, 80);

        // Compose handoff prompt should walk the user through v1alpha2 choices
        // (entrypoint, volume tiers/backupPolicy, externalFolderBindings, runtimeVariables)
        // rather than asking for a single-container Containerfile.
        assert!(result.ai_prompt.contains("AGENTS.md"));
        assert!(result.ai_prompt.contains("POCKETS.md"));
        assert!(result.ai_prompt.contains("v1alpha2"));
        assert!(result.ai_prompt.contains("compose.volumeBindings"));
        assert!(result.ai_prompt.contains("compose.externalFolderBindings"));
        assert!(result.ai_prompt.contains("pockets validate"));
        assert!(!result.ai_prompt.contains("Containerfile"));

        // Resulting folder must also pass validate_path cleanly.
        let report = crate::validate::validate_path(&repo);
        assert!(report.ok, "validate_path errors: {:?}", report.errors);

        // Source-backed Compose repo (with `build:`) DOES receive Pockets Edition brand assets.
        let built_repo = temp.path().join("custom_stack");
        std::fs::create_dir(&built_repo).unwrap();
        std::fs::write(
            built_repo.join("compose.yaml"),
            "services:\n  web:\n    build: .\n    ports:\n      - \"8080:8080\"\n",
        )
        .unwrap();
        let built_preflight = inspect(&store, &built_repo).unwrap();
        assert!(built_preflight
            .files_to_add
            .contains(&"pockets-brand/pockets-edition-dark.svg".to_owned()));
        let built_result = pocketize(&store, &built_repo, "Custom Stack", "custom-stack").unwrap();
        assert!(built_repo
            .join("pockets-brand/pockets-edition-dark.svg")
            .is_file());
        assert!(built_repo
            .join("pockets-brand/pockets-edition-light.svg")
            .is_file());
        assert!(built_result.ai_prompt.contains("pockets-brand/"));
        assert!(std::fs::read_to_string(built_repo.join("POCKETS.md"))
            .unwrap()
            .contains("Pockets Edition branding"));
    }

    #[test]
    fn inspect_reports_git_root_and_non_default_branch_for_forks() {
        let Some(git_bin) = crate::git::find_git() else {
            return;
        };
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().join("store/projects"));
        let fork = temp.path().join("my-fork");
        std::fs::create_dir(&fork).unwrap();
        std::fs::write(fork.join("package.json"), "{}\n").unwrap();

        crate::git::run(&git_bin, &fork, &["init", "-q", "-b", "master"]).unwrap();
        let on_master = inspect(&store, &fork).unwrap();
        assert!(on_master.git_is_root);
        assert_eq!(on_master.git_branch.as_deref(), Some("master"));
        assert!(!on_master.git_is_non_default_branch);

        crate::git::run(&git_bin, &fork, &["checkout", "-q", "-b", "pockets"]).unwrap();
        let on_pockets = inspect(&store, &fork).unwrap();
        assert!(on_pockets.git_is_root);
        assert_eq!(on_pockets.git_branch.as_deref(), Some("pockets"));
        assert!(on_pockets.git_is_non_default_branch);
        assert_eq!(on_pockets.in_place_blocker, None);
    }

    #[test]
    fn inspect_reports_in_place_blocker_when_folder_exceeds_snapshot_limits() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().join("store/projects"));
        let large = temp.path().join("huge-game");
        std::fs::create_dir(&large).unwrap();
        // Exceed the 25 MiB per-file snapshot limit without creating 10,000 files.
        std::fs::write(large.join("assets.bin"), vec![0u8; 26 * 1024 * 1024]).unwrap();

        let report = inspect(&store, &large).unwrap();
        assert!(!report.already_pocket);
        assert!(report.blockers.is_empty());
        assert!(
            report
                .in_place_blocker
                .as_deref()
                .is_some_and(|msg| msg.contains("25 MiB")),
            "expected in_place_blocker for oversized file, got {:?}",
            report.in_place_blocker
        );
    }
}
