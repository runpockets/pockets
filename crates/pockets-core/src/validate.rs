//! Local Pocket folder validation for CLI and coding agents.
//!
//! Runs Pockets' canonical manifest parser, snapshot capture rules, and
//! Containerfile security audit without executing any code, pulling images,
//! or reading host secrets.

use std::path::Path;

use serde::Serialize;

use crate::manifest::{Architecture, PreviewApi, RuntimeVariable};
use crate::{hub, manifest, source};

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ManifestSummary {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub port: u16,
    pub healthcheck: String,
    pub storage_path: String,
    pub architectures: Vec<Architecture>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preview_apis: Vec<PreviewApi>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runtime_variables: Vec<RuntimeVariable>,
}

impl From<&manifest::Manifest> for ManifestSummary {
    fn from(m: &manifest::Manifest) -> Self {
        Self {
            id: m.metadata.id.clone(),
            name: m.metadata.name.clone(),
            version: m.metadata.version.clone(),
            description: m.metadata.description.clone(),
            port: m.web.port,
            healthcheck: m.web.healthcheck.clone(),
            storage_path: m.storage.path.clone(),
            architectures: m.runtime.architectures.clone(),
            preview_apis: m.preview_apis.clone(),
            runtime_variables: m.runtime_variables.clone(),
        }
    }
}

/// Machine-readable validation report for a local Pocket folder.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ValidationReport {
    pub ok: bool,
    pub ready_to_build: bool,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest: Option<ManifestSummary>,
    pub file_count: usize,
    pub total_bytes: u64,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

fn read_regular_text_capped(path: &Path, max_bytes: usize) -> Option<String> {
    use std::io::Read;

    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take((max_bytes + 1) as u64)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > max_bytes {
        return None;
    }
    String::from_utf8(buf).ok()
}

/// Validates a local Pocket directory (or direct path to `pocket.yaml`) against
/// Pockets' manifest schema, snapshot capture rules, and Containerfile security
/// policy. Never executes code or accesses the network.
pub fn validate_path(path: &Path) -> ValidationReport {
    let target_dir = if path.file_name().is_some_and(|name| name == "pocket.yaml")
        && std::fs::symlink_metadata(path)
            .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_file())
    {
        path.parent().unwrap_or(path)
    } else {
        path
    };

    let display_path = std::fs::canonicalize(target_dir)
        .unwrap_or_else(|_| target_dir.to_path_buf())
        .display()
        .to_string();

    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    let mut manifest_summary: Option<ManifestSummary> = None;
    let mut file_count = 0usize;
    let mut total_bytes = 0u64;
    let mut containerfile_text: Option<String> = None;
    let mut captured_paths: Option<Vec<String>> = None;

    let mut audit_containerfile = true;

    match source::capture_approved(target_dir, "Pocket folder") {
        Ok((files, parsed_manifest, summary)) => {
            manifest_summary = Some(ManifestSummary::from(&parsed_manifest));
            file_count = summary.files.len();
            total_bytes = summary.total_bytes;
            audit_containerfile = parsed_manifest.requires_root_containerfile();
            containerfile_text = Some(summary.containerfile);
            captured_paths = Some(summary.files);

            if parsed_manifest.is_v2() {
                match crate::compose::compile_app_plan(
                    &parsed_manifest,
                    target_dir,
                    &std::collections::BTreeMap::new(),
                    crate::compose::CompileMode::StaticValidation,
                ) {
                    Ok(plan) => {
                        for warn in plan.warnings {
                            warnings.push(warn);
                        }
                        for (svc_name, svc) in &plan.services {
                            if let crate::app_plan::ServiceImageSource::LocalBuild {
                                context,
                                containerfile,
                                ..
                            } = &svc.source
                            {
                                let ctx_rel = context
                                    .strip_prefix("./")
                                    .unwrap_or(context)
                                    .trim_end_matches('/');
                                let cf_name = containerfile.as_deref().unwrap_or("Containerfile");
                                let rel_cf = if ctx_rel.is_empty() || ctx_rel == "." {
                                    cf_name.to_owned()
                                } else {
                                    format!("{ctx_rel}/{cf_name}")
                                };
                                match crate::compose::read_contained_snapshot_utf8(
                                    target_dir,
                                    &rel_cf,
                                    &format!("Service '{svc_name}' Containerfile"),
                                    256 * 1024,
                                ) {
                                    Ok(cf_text) => {
                                        if let Err(placeholder_err) =
                                            crate::pocketize::ensure_containerfile_adapted(&cf_text)
                                        {
                                            errors.push(format!(
                                                "Service '{svc_name}': {placeholder_err}"
                                            ));
                                        }
                                        for issue in hub::audit_containerfile(&cf_text) {
                                            errors.push(format!("Service '{svc_name}': {issue}"));
                                        }
                                    }
                                    Err(err) => errors.push(err),
                                }
                            }
                        }
                    }
                    Err(plan_err) => {
                        errors.push(plan_err);
                    }
                }
            } else {
                let has_root_server_js = files.iter().any(|(rel, _)| rel == "server.js");
                if !has_root_server_js {
                    warnings.push(
                        "No root server.js found. Live preview will build and run your Containerfile; dependency-free root server.js apps get instant reload."
                            .to_owned(),
                    );
                }
            }
            if parsed_manifest.runtime.architectures.len() < 2 {
                warnings.push(
                    "pocket.yaml declares only one architecture. If this Pocket has no native binaries, consider architectures: [arm64, amd64] for Mac and Linux portability."
                        .to_owned(),
                );
            }
            for warning in warn_unguarded_secure_context_apis(&files) {
                if !warnings.contains(&warning) {
                    warnings.push(warning);
                }
            }
        }
        Err(capture_err) => {
            errors.push(capture_err);
            // Best-effort secondary reads so agents see manifest and
            // Containerfile issues in a single pass (symlink-safe & capped at 128 KiB).
            let manifest_path = target_dir.join("pocket.yaml");
            if let Some(yaml) = read_regular_text_capped(&manifest_path, 128 * 1024) {
                match manifest::parse_manifest(&yaml) {
                    Ok(parsed) => {
                        audit_containerfile = parsed.requires_root_containerfile();
                        if let Err(host_err) = parsed.validate_host() {
                            if !errors.iter().any(|e| e == &host_err) {
                                errors.push(host_err);
                            }
                        }
                        manifest_summary = Some(ManifestSummary::from(&parsed));
                    }
                    Err(manifest_err) => {
                        if !errors.iter().any(|e| e.contains(&manifest_err)) {
                            errors.push(format!("pocket.yaml: {manifest_err}"));
                        }
                    }
                }
            }
            let cf_path = target_dir.join("Containerfile");
            if let Some(cf) = read_regular_text_capped(&cf_path, 128 * 1024) {
                containerfile_text = Some(cf);
            }
        }
    }

    if audit_containerfile {
        if let Some(cf) = containerfile_text.as_deref() {
            if let Err(placeholder_err) = crate::pocketize::ensure_containerfile_adapted(cf) {
                if !errors.contains(&placeholder_err) {
                    errors.push(placeholder_err);
                }
            }
            for issue in hub::audit_containerfile(cf) {
                if !errors.contains(&issue) {
                    errors.push(issue);
                }
            }
            if let Some(ref paths) = captured_paths {
                for warning in warn_excluded_copy_sources(cf, paths) {
                    if !warnings.contains(&warning) {
                        warnings.push(warning);
                    }
                }
            }
        }
    }

    // Warn when local secret files are present in the folder (Pockets excludes
    // them from snapshots, but agents should avoid committing or depending on them).
    for secret_name in [
        ".env",
        ".env.local",
        ".env.production",
        ".env.development",
        "credentials.json",
        "id_rsa",
        "id_ed25519",
        "id_ecdsa",
    ] {
        if std::fs::symlink_metadata(target_dir.join(secret_name)).is_ok() {
            warnings.push(format!(
                "Found local secret file '{secret_name}'. Pockets excludes it from snapshots and previews; declare variables under runtimeVariables in pocket.yaml instead."
            ));
        }
    }

    let ok = errors.is_empty();
    ValidationReport {
        ok,
        ready_to_build: ok,
        path: display_path,
        manifest: manifest_summary,
        file_count,
        total_bytes,
        errors,
        warnings,
    }
}

/// Checks Containerfile `COPY` and `ADD` instructions (excluding multi-stage
/// `--from=...` copies) for context source paths that are absent from the
/// captured snapshot—catching hidden paths (like `.github/assets`) or excluded
/// directories (`dist/`, `node_modules/`, `data/`) before a build fails.
fn warn_excluded_copy_sources(containerfile: &str, captured_paths: &[String]) -> Vec<String> {
    let mut logical_lines = Vec::new();
    let mut buf = String::new();
    for raw in containerfile.lines() {
        let trimmed = raw.trim();
        if trimmed.starts_with('#') {
            continue;
        }
        if trimmed.is_empty() {
            if !buf.is_empty() {
                logical_lines.push(std::mem::take(&mut buf).trim().to_owned());
            }
            continue;
        }
        if let Some(stripped) = trimmed.strip_suffix('\\') {
            buf.push_str(stripped);
            buf.push(' ');
        } else {
            buf.push_str(trimmed);
            logical_lines.push(std::mem::take(&mut buf).trim().to_owned());
        }
    }
    if !buf.trim().is_empty() {
        logical_lines.push(buf.trim().to_owned());
    }

    let mut warnings = Vec::new();
    for line in logical_lines {
        let mut parts = line.splitn(2, char::is_whitespace);
        let Some(instr_raw) = parts.next() else {
            continue;
        };
        let instr = instr_raw.to_ascii_uppercase();
        if instr != "COPY" && instr != "ADD" {
            continue;
        }
        let rest = parts.next().unwrap_or("").trim();
        if rest.is_empty() {
            continue;
        }
        // Skip flags (`--from=...`, `--chown=...`, `--chmod=...`, `--link`, etc.).
        let mut tokens: Vec<String> = Vec::new();
        let mut from_stage = false;
        let mut remaining = rest;
        while remaining.starts_with("--") {
            let mut split = remaining.splitn(2, char::is_whitespace);
            let flag = split.next().unwrap_or("");
            if flag.to_ascii_lowercase().starts_with("--from=") {
                from_stage = true;
            }
            remaining = split.next().unwrap_or("").trim_start();
        }
        if from_stage || remaining.is_empty() {
            continue;
        }
        // Skip heredoc syntax (`COPY <<EOF ...`).
        if remaining.starts_with("<<") {
            continue;
        }
        if remaining.starts_with('[') {
            if let Ok(arr) = serde_json::from_str::<Vec<String>>(remaining) {
                tokens = arr;
            }
        } else {
            tokens = remaining
                .split_whitespace()
                .map(|t| t.trim_matches(|c| c == '"' || c == '\'').to_owned())
                .collect();
        }
        if tokens.len() < 2 {
            continue;
        }
        // All arguments except the last (destination) are build-context sources.
        for raw_src in &tokens[..tokens.len() - 1] {
            let trimmed = raw_src.trim();
            if trimmed.is_empty()
                || trimmed.starts_with("http://")
                || trimmed.starts_with("https://")
                || trimmed.contains('$')
            {
                continue;
            }
            let normalized = trimmed
                .trim_start_matches("./")
                .trim_start_matches('/')
                .trim_end_matches('/');
            if normalized.is_empty() || normalized == "." || normalized == "*" {
                continue;
            }
            if copy_source_matches_snapshot(normalized, captured_paths) {
                continue;
            }
            let segments: Vec<&str> = normalized.split('/').collect();
            let forbidden_seg = segments
                .iter()
                .find(|seg| crate::manifest::is_forbidden_snapshot_segment(seg));
            if let Some(seg) = forbidden_seg {
                warnings.push(format!(
                    "Containerfile {instr} references '{raw_src}', which contains excluded path component '{seg}'. Pockets strips it from snapshots; build artifacts inside Containerfile or store runtime data under DATA_DIR instead."
                ));
            } else if segments.iter().any(|seg| seg.starts_with('.')) {
                warnings.push(format!(
                    "Containerfile {instr} references hidden path '{raw_src}', which Pockets excludes from snapshots by default. Add it under snapshot.include in pocket.yaml (or move it out of a hidden folder)."
                ));
            } else {
                warnings.push(format!(
                    "Containerfile {instr} references '{raw_src}', which is not present in the captured snapshot."
                ));
            }
        }
    }
    warnings
}

fn copy_source_matches_snapshot(pattern: &str, captured_paths: &[String]) -> bool {
    if !pattern.contains('*') && !pattern.contains('?') {
        let prefix = format!("{pattern}/");
        return captured_paths
            .iter()
            .any(|p| p == pattern || p.starts_with(&prefix));
    }
    captured_paths.iter().any(|p| simple_glob_match(pattern, p))
}

fn simple_glob_match(pattern: &str, candidate: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let s: Vec<char> = candidate.chars().collect();
    let (mut pi, mut si) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_si = 0usize;
    while si < s.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_si = si;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_si += 1;
            si = star_si;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

const MAX_CLIENT_SCAN_BYTES: usize = 512 * 1024;
const MAX_SECURE_CONTEXT_WARNINGS: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SecureContextScanMode {
    Skip,
    ScriptBlocksOnly,
    ClientJs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum SecureContextApi {
    CryptoRandomUuid,
    ServiceWorkerRegister,
}

/// Scans captured client/frontend source files for likely unguarded
/// Secure-Context-only browser API calls (such as `crypto.randomUUID()` and
/// `navigator.serviceWorker.register()`) that throw and white-screen apps when
/// opened over plain HTTP on a LAN IP (`window.isSecureContext === false`).
///
/// Emits warnings only (never hard errors) and skips server-only files,
/// build outputs, dependencies, configs, and test files to minimize false
/// positives.
fn warn_unguarded_secure_context_apis(files: &[(String, Vec<u8>)]) -> Vec<String> {
    let mut findings: Vec<(String, usize, SecureContextApi)> = Vec::new();

    for (rel_path, bytes) in files {
        if bytes.len() > MAX_CLIENT_SCAN_BYTES {
            continue;
        }
        let Ok(text) = std::str::from_utf8(bytes) else {
            continue;
        };
        let mode = classify_file_for_secure_context_scan(rel_path, text);
        match mode {
            SecureContextScanMode::Skip => continue,
            SecureContextScanMode::ClientJs => {
                scan_js_for_unguarded_secure_context_apis(rel_path, text, 1, &mut findings);
            }
            SecureContextScanMode::ScriptBlocksOnly => {
                for (start_line, block) in extract_inline_script_blocks(text) {
                    scan_js_for_unguarded_secure_context_apis(
                        rel_path,
                        block,
                        start_line,
                        &mut findings,
                    );
                }
            }
        }
    }

    // Deduplicate identical (file, line, api) findings while preserving order.
    let mut unique: Vec<(String, usize, SecureContextApi)> = Vec::new();
    for item in findings {
        if !unique.contains(&item) {
            unique.push(item);
        }
    }

    let total = unique.len();
    let mut warnings = Vec::new();
    for (rel_path, line, api) in unique.into_iter().take(MAX_SECURE_CONTEXT_WARNINGS) {
        let msg = match api {
            SecureContextApi::CryptoRandomUuid => format!(
                "Client file '{rel_path}:{line}' calls 'crypto.randomUUID()' without a Secure Context guard. Browsers leave crypto.randomUUID undefined on plain HTTP LAN IPs (for example http://192.168.x.x on mobile), which can crash the app with a blank white screen. Guard with optional chaining / feature detection and fall back to crypto.getRandomValues(), or serve over HTTPS (such as Tailscale)."
            ),
            SecureContextApi::ServiceWorkerRegister => format!(
                "Client file '{rel_path}:{line}' calls 'navigator.serviceWorker.register()' without a Secure Context guard. Browsers leave navigator.serviceWorker undefined on plain HTTP LAN IPs (for example http://192.168.x.x on mobile), which can crash the app with a blank white screen. Guard with `'serviceWorker' in navigator` or `navigator.serviceWorker?.register(...)`, or serve over HTTPS (such as Tailscale)."
            ),
        };
        warnings.push(msg);
    }
    if total > MAX_SECURE_CONTEXT_WARNINGS {
        warnings.push(format!(
            "Found {} additional unguarded Secure-Context browser API call(s) across client files. Guard them with feature detection / crypto.getRandomValues() fallbacks so plain HTTP LAN access does not white-screen.",
            total - MAX_SECURE_CONTEXT_WARNINGS
        ));
    }
    warnings
}

fn classify_file_for_secure_context_scan(rel_path: &str, text: &str) -> SecureContextScanMode {
    let lower = rel_path.to_ascii_lowercase();
    let segments: Vec<&str> = lower.split('/').filter(|s| !s.is_empty()).collect();
    let Some((&filename, dirs)) = segments.split_last() else {
        return SecureContextScanMode::Skip;
    };

    // Always skip dependency, build-output, cache, vendor, and test directories.
    if dirs.iter().any(|dir| {
        matches!(
            *dir,
            "node_modules"
                | "dist"
                | "build"
                | "out"
                | "target"
                | "coverage"
                | ".next"
                | ".nuxt"
                | ".svelte-kit"
                | ".output"
                | ".cache"
                | "vendor"
                | "third_party"
                | "__pycache__"
                | "venv"
                | ".venv"
                | "test"
                | "tests"
                | "__tests__"
                | "__mocks__"
                | "e2e"
                | "playwright"
                | "cypress"
                | "spec"
                | "specs"
                | "fixtures"
                | "__fixtures__"
                | "stories"
        )
    }) {
        return SecureContextScanMode::Skip;
    }

    // Skip declaration files, minified/prebuilt bundles, test files, and tooling configs.
    if filename.ends_with(".d.ts")
        || filename.ends_with(".d.mts")
        || filename.ends_with(".d.cts")
        || filename.ends_with(".min.js")
        || filename.ends_with(".min.mjs")
        || filename.ends_with(".bundle.js")
        || filename.ends_with(".cjs")
        || filename.contains(".test.")
        || filename.contains(".spec.")
        || filename.contains(".stories.")
        || filename.contains(".e2e.")
        || filename.contains(".config.")
        || matches!(filename, "gulpfile.js" | "gruntfile.js" | "karma.conf.js")
    {
        return SecureContextScanMode::Skip;
    }

    let stem = filename
        .rsplit_once('.')
        .map(|(s, _)| s)
        .unwrap_or(filename);
    if stem.starts_with("test_")
        || stem.starts_with("test-")
        || stem.ends_with("_test")
        || stem.ends_with("-test")
    {
        return SecureContextScanMode::Skip;
    }

    // HTML and SFC templates execute inline <script> blocks in the browser.
    if filename.ends_with(".html")
        || filename.ends_with(".htm")
        || filename.ends_with(".vue")
        || filename.ends_with(".svelte")
        || filename.ends_with(".astro")
    {
        return SecureContextScanMode::ScriptBlocksOnly;
    }

    let is_js_or_ts = filename.ends_with(".js")
        || filename.ends_with(".jsx")
        || filename.ends_with(".ts")
        || filename.ends_with(".tsx")
        || filename.ends_with(".mjs");
    if !is_js_or_ts {
        return SecureContextScanMode::Skip;
    }

    let server_by_path = dirs.iter().any(|dir| {
        matches!(
            *dir,
            "server" | "backend" | "scripts" | "migrations" | "prisma" | "drizzle" | "cli" | "bin"
        )
    }) || has_adjacent_segments(dirs, "pages", "api")
        || has_adjacent_segments(dirs, "app", "api")
        || has_adjacent_segments(dirs, "routes", "api")
        || matches!(
            filename,
            "server.js"
                | "server.mjs"
                | "server.ts"
                | "+server.js"
                | "+server.ts"
                | "+page.server.js"
                | "+page.server.ts"
                | "+layout.server.js"
                | "+layout.server.ts"
        )
        || filename.contains(".server.")
        || (matches!(filename, "route.js" | "route.ts") && dirs.contains(&"app"));

    if server_by_path || looks_like_server_js(text) {
        // Server files (such as a single-file root `server.js`) may still serve
        // inline browser `<script>` blocks; scan only those blocks, never Node code.
        if text.to_ascii_lowercase().contains("<script") {
            SecureContextScanMode::ScriptBlocksOnly
        } else {
            SecureContextScanMode::Skip
        }
    } else {
        SecureContextScanMode::ClientJs
    }
}

fn has_adjacent_segments(dirs: &[&str], first: &str, second: &str) -> bool {
    dirs.windows(2).any(|w| w[0] == first && w[1] == second)
}

fn looks_like_server_js(text: &str) -> bool {
    let trimmed_start = text.trim_start();
    if trimmed_start.starts_with("#!") {
        return true;
    }

    // Next.js / React Server Actions directive near the top of the file.
    let mut non_comment_lines = 0usize;
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with("//") || t.starts_with("/*") || t.starts_with('*') {
            continue;
        }
        if t == "\"use server\";"
            || t == "'use server';"
            || t == "\"use server\""
            || t == "'use server'"
        {
            return true;
        }
        non_comment_lines += 1;
        if non_comment_lines >= 5 {
            break;
        }
    }

    // Any `node:` built-in import/require strongly indicates server-side Node code.
    if text.contains("\"node:") || text.contains("'node:") {
        for needle in [
            "from \"node:",
            "from 'node:",
            "require(\"node:",
            "require('node:",
            "import(\"node:",
            "import('node:",
            "import \"node:",
            "import 'node:",
        ] {
            if text.contains(needle) {
                return true;
            }
        }
    }

    // Bare Node server built-ins (excluding modules commonly polyfilled in browsers).
    const SERVER_BUILTINS: &[&str] = &[
        "crypto",
        "http",
        "https",
        "http2",
        "fs",
        "fs/promises",
        "child_process",
        "net",
        "tls",
        "os",
        "worker_threads",
        "cluster",
        "dgram",
        "dns",
        "readline",
        "zlib",
    ];
    for module in SERVER_BUILTINS {
        for quote in ['"', '\''] {
            let from_pat = format!("from {quote}{module}{quote}");
            let req_pat = format!("require({quote}{module}{quote})");
            let dyn_pat = format!("import({quote}{module}{quote})");
            if text.contains(&from_pat) || text.contains(&req_pat) || text.contains(&dyn_pat) {
                return true;
            }
        }
    }
    false
}

/// Extracts inline JavaScript/TypeScript `<script>...</script>` blocks with
/// their 1-based starting line number, skipping external `src=` scripts and
/// non-executable MIME types (such as `application/json` or `importmap`).
fn extract_inline_script_blocks(src: &str) -> Vec<(usize, &str)> {
    let lower = src.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut blocks = Vec::new();
    let mut cursor = 0usize;

    while let Some(rel_open) = lower[cursor..].find("<script") {
        let tag_start = cursor + rel_open;
        let after_name = tag_start + "<script".len();
        if after_name >= bytes.len() {
            break;
        }
        let next_b = bytes[after_name];
        if !next_b.is_ascii_whitespace() && next_b != b'>' && next_b != b'/' {
            cursor = after_name;
            continue;
        }

        // Locate the closing `>` of the opening `<script ...>` tag.
        let mut i = after_name;
        let mut quote: Option<u8> = None;
        let mut tag_end = None;
        while i < bytes.len() {
            let b = bytes[i];
            if let Some(q) = quote {
                if b == q {
                    quote = None;
                }
            } else if b == b'"' || b == b'\'' {
                quote = Some(b);
            } else if b == b'>' {
                tag_end = Some(i);
                break;
            }
            i += 1;
        }
        let Some(open_gt) = tag_end else {
            break;
        };

        let attrs = &lower[after_name..open_gt];
        let self_closing = attrs.trim_end().ends_with('/');
        let body_start = open_gt + 1;
        if self_closing {
            cursor = body_start;
            continue;
        }

        // Find matching `</script>` tag.
        let mut search = body_start;
        let mut body_end = None;
        let mut next_cursor = bytes.len();
        while let Some(rel_close) = lower[search..].find("</script") {
            let close_start = search + rel_close;
            let after_close = close_start + "</script".len();
            if after_close < bytes.len()
                && (bytes[after_close].is_ascii_whitespace() || bytes[after_close] == b'>')
            {
                body_end = Some(close_start);
                next_cursor = lower[after_close..]
                    .find('>')
                    .map(|off| after_close + off + 1)
                    .unwrap_or(after_close);
                break;
            }
            search = after_close;
        }
        let Some(end) = body_end else {
            break;
        };

        if script_tag_is_inline_js(attrs) {
            let body = &src[body_start..end];
            if !body.trim().is_empty() {
                let start_line = 1 + src[..body_start].bytes().filter(|&b| b == b'\n').count();
                blocks.push((start_line, body));
            }
        }
        cursor = next_cursor;
    }

    blocks
}

fn script_tag_is_inline_js(lower_attrs: &str) -> bool {
    // External script tags carry no inline executable body.
    if has_html_attr(lower_attrs, "src") {
        return false;
    }
    if let Some(mime) = html_attr_value(lower_attrs, "type") {
        let m = mime.trim();
        if !m.is_empty()
            && !matches!(
                m,
                "module"
                    | "text/javascript"
                    | "application/javascript"
                    | "text/ecmascript"
                    | "application/ecmascript"
                    | "text/typescript"
                    | "ts"
                    | "tsx"
                    | "jsx"
            )
        {
            return false;
        }
    }
    true
}

fn has_html_attr(lower_attrs: &str, name: &str) -> bool {
    html_attr_value(lower_attrs, name).is_some()
}

fn html_attr_value<'a>(lower_attrs: &'a str, name: &str) -> Option<&'a str> {
    let bytes = lower_attrs.as_bytes();
    let mut pos = 0usize;
    while let Some(rel) = lower_attrs[pos..].find(name) {
        let idx = pos + rel;
        let before_ok = idx == 0 || bytes[idx - 1].is_ascii_whitespace();
        let after = idx + name.len();
        if before_ok && after < bytes.len() {
            let mut j = after;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'=' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j >= bytes.len() {
                    return Some("");
                }
                let q = bytes[j];
                if q == b'"' || q == b'\'' {
                    let val_start = j + 1;
                    let val_end = lower_attrs[val_start..]
                        .find(q as char)
                        .map(|off| val_start + off)
                        .unwrap_or(bytes.len());
                    return Some(&lower_attrs[val_start..val_end]);
                } else {
                    let val_start = j;
                    let mut val_end = val_start;
                    while val_end < bytes.len() && !bytes[val_end].is_ascii_whitespace() {
                        val_end += 1;
                    }
                    return Some(&lower_attrs[val_start..val_end]);
                }
            }
        }
        pos = after;
    }
    None
}

/// Produces two byte-aligned, newline-preserving views of `src`:
/// 1. `comment_stripped`: `//...` and `/*...*/` comments replaced with spaces
///    (string literals preserved so guard expressions like `'serviceWorker' in navigator`
///    and `typeof crypto.randomUUID === 'function'` remain intact).
/// 2. `code_only`: both comments and string/template literal text replaced with
///    spaces (preserving `${...}` template expressions) so call matching never
///    triggers on log messages, docs, or string constants.
fn mask_js_source(src: &str) -> (String, String) {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Normal,
        LineComment,
        BlockComment,
        SingleQuote,
        DoubleQuote,
        Template,
    }

    let bytes = src.as_bytes();
    let mut comment_stripped = bytes.to_vec();
    let mut code_only = bytes.to_vec();
    let mut state = State::Normal;
    let mut template_brace_stack: Vec<usize> = Vec::new();
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        match state {
            State::Normal => {
                if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    comment_stripped[i] = b' ';
                    comment_stripped[i + 1] = b' ';
                    code_only[i] = b' ';
                    code_only[i + 1] = b' ';
                    state = State::LineComment;
                    i += 2;
                    continue;
                }
                if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                    comment_stripped[i] = b' ';
                    comment_stripped[i + 1] = b' ';
                    code_only[i] = b' ';
                    code_only[i + 1] = b' ';
                    state = State::BlockComment;
                    i += 2;
                    continue;
                }
                if b == b'\'' {
                    code_only[i] = b' ';
                    state = State::SingleQuote;
                } else if b == b'"' {
                    code_only[i] = b' ';
                    state = State::DoubleQuote;
                } else if b == b'`' {
                    code_only[i] = b' ';
                    state = State::Template;
                } else if b == b'{' {
                    if let Some(depth) = template_brace_stack.last_mut() {
                        *depth += 1;
                    }
                } else if b == b'}' {
                    if let Some(depth) = template_brace_stack.last_mut() {
                        if *depth == 0 {
                            template_brace_stack.pop();
                            code_only[i] = b' ';
                            state = State::Template;
                        } else {
                            *depth -= 1;
                        }
                    }
                }
                i += 1;
            }
            State::LineComment => {
                if b == b'\n' {
                    state = State::Normal;
                } else {
                    comment_stripped[i] = b' ';
                    code_only[i] = b' ';
                }
                i += 1;
            }
            State::BlockComment => {
                if b == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    comment_stripped[i] = b' ';
                    comment_stripped[i + 1] = b' ';
                    code_only[i] = b' ';
                    code_only[i + 1] = b' ';
                    state = State::Normal;
                    i += 2;
                    continue;
                }
                if b != b'\n' {
                    comment_stripped[i] = b' ';
                    code_only[i] = b' ';
                }
                i += 1;
            }
            State::SingleQuote => {
                if b == b'\n' {
                    // Single-quoted JS strings cannot span unescaped newlines; reset
                    // so regex literals like `/don't/` never desynchronize scanning.
                    state = State::Normal;
                    i += 1;
                } else if b == b'\\' && i + 1 < bytes.len() {
                    code_only[i] = b' ';
                    if bytes[i + 1] != b'\n' {
                        code_only[i + 1] = b' ';
                    }
                    i += 2;
                } else {
                    code_only[i] = b' ';
                    if b == b'\'' {
                        state = State::Normal;
                    }
                    i += 1;
                }
            }
            State::DoubleQuote => {
                if b == b'\n' {
                    state = State::Normal;
                    i += 1;
                } else if b == b'\\' && i + 1 < bytes.len() {
                    code_only[i] = b' ';
                    if bytes[i + 1] != b'\n' {
                        code_only[i + 1] = b' ';
                    }
                    i += 2;
                } else {
                    code_only[i] = b' ';
                    if b == b'"' {
                        state = State::Normal;
                    }
                    i += 1;
                }
            }
            State::Template => {
                if b == b'\\' && i + 1 < bytes.len() {
                    code_only[i] = b' ';
                    if bytes[i + 1] != b'\n' {
                        code_only[i + 1] = b' ';
                    }
                    i += 2;
                } else if b == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                    code_only[i] = b' ';
                    code_only[i + 1] = b' ';
                    template_brace_stack.push(0);
                    state = State::Normal;
                    i += 2;
                } else {
                    if b != b'\n' {
                        code_only[i] = b' ';
                    }
                    if b == b'`' {
                        state = State::Normal;
                    }
                    i += 1;
                }
            }
        }
    }

    // All unmasked slices come from valid UTF-8 `src` and masked bytes are ASCII spaces.
    let comment_stripped = String::from_utf8(comment_stripped).unwrap_or_else(|_| src.to_owned());
    let code_only = String::from_utf8(code_only).unwrap_or_else(|_| src.to_owned());
    (comment_stripped, code_only)
}

fn is_js_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn is_ident_boundary(bytes: &[u8], start: usize, end: usize) -> bool {
    let before_ok = start == 0 || !is_js_ident_byte(bytes[start - 1]);
    let after_ok = end >= bytes.len() || !is_js_ident_byte(bytes[end]);
    before_ok && after_ok
}

fn skip_ws_fwd(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

/// Steps backward over ASCII whitespace and returns the index of the preceding
/// non-whitespace byte, if any.
fn prev_non_ws(bytes: &[u8], mut i: usize) -> Option<usize> {
    while i > 0 {
        i -= 1;
        if !bytes[i].is_ascii_whitespace() {
            return Some(i);
        }
    }
    None
}

/// Reads an identifier ending at inclusive byte index `end`, returning
/// `(ident_start, ident_str)`.
fn read_ident_back(src: &str, end: usize) -> Option<(usize, &str)> {
    let bytes = src.as_bytes();
    if end >= bytes.len() || !is_js_ident_byte(bytes[end]) {
        return None;
    }
    let mut start = end;
    while start > 0 && is_js_ident_byte(bytes[start - 1]) {
        start -= 1;
    }
    Some((start, &src[start..=end]))
}

/// Steps backward across `.` or `?.` immediately before `before_pos`.
/// Returns `(operator_start, is_optional_chain)`.
fn step_back_member_op(bytes: &[u8], before_pos: usize) -> Option<(usize, bool)> {
    let dot = prev_non_ws(bytes, before_pos)?;
    if bytes[dot] != b'.' {
        return None;
    }
    if dot > 0 && bytes[dot - 1] == b'?' {
        Some((dot - 1, true))
    } else {
        Some((dot, false))
    }
}

/// Checks whether the identifier starting at `ident_start` is either bare (not
/// a property of another object) or accessed on `window`, `self`, or
/// `globalThis`, returning the start offset of the full receiver expression.
fn match_global_or_bare_receiver(src: &str, ident_start: usize) -> Option<usize> {
    let bytes = src.as_bytes();
    let Some(prev) = prev_non_ws(bytes, ident_start) else {
        return Some(ident_start);
    };
    if bytes[prev] != b'.' {
        return Some(ident_start);
    }
    let op_start = if prev > 0 && bytes[prev - 1] == b'?' {
        prev - 1
    } else {
        prev
    };
    let host_end = prev_non_ws(bytes, op_start)?;
    let (host_start, host_ident) = read_ident_back(src, host_end)?;
    if !matches!(host_ident, "window" | "self" | "globalThis") {
        return None;
    }
    // Reject chained receivers like `foo.window.crypto`.
    if let Some(before_host) = prev_non_ws(bytes, host_start) {
        if bytes[before_host] == b'.' {
            return None;
        }
    }
    Some(host_start)
}

fn line_starts(src: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (idx, b) in src.bytes().enumerate() {
        if b == b'\n' {
            starts.push(idx + 1);
        }
    }
    starts
}

fn line_index_for_offset(starts: &[usize], offset: usize) -> usize {
    starts.partition_point(|&s| s <= offset).saturating_sub(1)
}

fn scan_js_for_unguarded_secure_context_apis(
    rel_path: &str,
    src: &str,
    base_line: usize,
    findings: &mut Vec<(String, usize, SecureContextApi)>,
) {
    let has_random_uuid = src.contains("randomUUID");
    let has_sw_register = src.contains("serviceWorker") && src.contains("register");
    if !has_random_uuid && !has_sw_register {
        return;
    }

    let (comment_stripped, code_only) = mask_js_source(src);
    let code_bytes = code_only.as_bytes();
    let starts = line_starts(&comment_stripped);

    if has_random_uuid {
        let mut cursor = 0usize;
        while let Some(rel) = code_only[cursor..].find("randomUUID") {
            let prop_start = cursor + rel;
            let prop_end = prop_start + "randomUUID".len();
            cursor = prop_end;

            if !is_ident_boundary(code_bytes, prop_start, prop_end) {
                continue;
            }

            // Determine whether this is an unguarded call `randomUUID(` vs optional `randomUUID?.(`.
            let after = skip_ws_fwd(code_bytes, prop_end);
            if after + 1 < code_bytes.len()
                && code_bytes[after] == b'?'
                && code_bytes[after + 1] == b'.'
            {
                // `crypto.randomUUID?.()` is guarded by optional chaining.
                continue;
            }
            if after >= code_bytes.len() || code_bytes[after] != b'(' {
                continue;
            }

            // Must be accessed as `crypto.randomUUID(` or `window/self/globalThis.crypto.randomUUID(`.
            // Note: `crypto?.randomUUID(` is NOT safe in non-secure contexts because `crypto`
            // exists while `crypto.randomUUID` is `undefined`.
            let Some((op_start, _)) = step_back_member_op(code_bytes, prop_start) else {
                continue;
            };
            let Some(recv_end) = prev_non_ws(code_bytes, op_start) else {
                continue;
            };
            let Some((recv_start, recv_ident)) = read_ident_back(&code_only, recv_end) else {
                continue;
            };
            if recv_ident != "crypto" {
                continue;
            }
            let Some(expr_start) = match_global_or_bare_receiver(&code_only, recv_start) else {
                continue;
            };

            let line_idx = line_index_for_offset(&starts, prop_start);
            let win_start = starts[line_idx.saturating_sub(8)];
            let prefix_window = &comment_stripped[win_start..expr_start];

            if has_typeof_member_guard(prefix_window, "randomUUID")
                || has_in_operator_guard(prefix_window, "randomUUID")
                || has_property_truthiness_guard(prefix_window, "randomUUID")
                || has_is_secure_context_guard(prefix_window)
                || has_tight_try_catch(&comment_stripped, &starts, line_idx)
            {
                continue;
            }

            findings.push((
                rel_path.to_owned(),
                base_line + line_idx,
                SecureContextApi::CryptoRandomUuid,
            ));
        }
    }

    if has_sw_register {
        let mut cursor = 0usize;
        while let Some(rel) = code_only[cursor..].find("register") {
            let prop_start = cursor + rel;
            let prop_end = prop_start + "register".len();
            cursor = prop_end;

            if !is_ident_boundary(code_bytes, prop_start, prop_end) {
                continue;
            }

            let after = skip_ws_fwd(code_bytes, prop_end);
            let is_call = (after < code_bytes.len() && code_bytes[after] == b'(')
                || (after + 1 < code_bytes.len()
                    && code_bytes[after] == b'?'
                    && code_bytes[after + 1] == b'.'
                    && {
                        let after_opt = skip_ws_fwd(code_bytes, after + 2);
                        after_opt < code_bytes.len() && code_bytes[after_opt] == b'('
                    });
            if !is_call {
                continue;
            }

            // `navigator.serviceWorker?.register(` IS safe because `?.` guards `serviceWorker`.
            let Some((reg_op_start, reg_is_opt)) = step_back_member_op(code_bytes, prop_start)
            else {
                continue;
            };
            if reg_is_opt {
                continue;
            }
            let Some(sw_end) = prev_non_ws(code_bytes, reg_op_start) else {
                continue;
            };
            let Some((sw_start, sw_ident)) = read_ident_back(&code_only, sw_end) else {
                continue;
            };
            if sw_ident != "serviceWorker" {
                continue;
            }
            let Some((sw_op_start, _)) = step_back_member_op(code_bytes, sw_start) else {
                continue;
            };
            let Some(nav_end) = prev_non_ws(code_bytes, sw_op_start) else {
                continue;
            };
            let Some((nav_start, nav_ident)) = read_ident_back(&code_only, nav_end) else {
                continue;
            };
            if nav_ident != "navigator" {
                continue;
            }
            let Some(expr_start) = match_global_or_bare_receiver(&code_only, nav_start) else {
                continue;
            };

            let line_idx = line_index_for_offset(&starts, prop_start);
            let win_start = starts[line_idx.saturating_sub(10)];
            let prefix_window = &comment_stripped[win_start..expr_start];

            if has_in_operator_guard(prefix_window, "serviceWorker")
                || has_typeof_member_guard(prefix_window, "serviceWorker")
                || has_property_truthiness_guard(prefix_window, "serviceWorker")
                || has_is_secure_context_guard(prefix_window)
                || has_tight_try_catch(&comment_stripped, &starts, line_idx)
            {
                continue;
            }

            findings.push((
                rel_path.to_owned(),
                base_line + line_idx,
                SecureContextApi::ServiceWorkerRegister,
            ));
        }
    }
}

fn has_typeof_member_guard(window: &str, member: &str) -> bool {
    let bytes = window.as_bytes();
    let mut cursor = 0usize;
    while let Some(rel) = window[cursor..].find("typeof") {
        let start = cursor + rel;
        let end = start + "typeof".len();
        cursor = end;
        if !is_ident_boundary(bytes, start, end) {
            continue;
        }
        let mut max_end = (end + 64).min(window.len());
        while max_end < window.len() && !window.is_char_boundary(max_end) {
            max_end += 1;
        }
        let slice = &window[end..max_end];
        let upto_semi = slice.split(';').next().unwrap_or(slice);
        if let Some(m_rel) = upto_semi.find(member) {
            let m_abs = end + m_rel;
            let m_end = m_abs + member.len();
            if is_ident_boundary(bytes, m_abs, m_end) && step_back_member_op(bytes, m_abs).is_some()
            {
                return true;
            }
        }
    }
    false
}

fn has_in_operator_guard(window: &str, member: &str) -> bool {
    for quote in ['\'', '"'] {
        let needle = format!("{quote}{member}{quote}");
        let mut cursor = 0usize;
        while let Some(rel) = window[cursor..].find(&needle) {
            let after = cursor + rel + needle.len();
            cursor = after;
            let rest = window[after..].trim_start();
            if let Some(after_in) = rest.strip_prefix("in") {
                if after_in
                    .as_bytes()
                    .first()
                    .is_some_and(|b| !is_js_ident_byte(*b))
                {
                    return true;
                }
            }
        }
    }
    false
}

fn has_property_truthiness_guard(window: &str, member: &str) -> bool {
    let bytes = window.as_bytes();
    let mut cursor = 0usize;
    while let Some(rel) = window[cursor..].find(member) {
        let start = cursor + rel;
        let end = start + member.len();
        cursor = end;
        if !is_ident_boundary(bytes, start, end) {
            continue;
        }
        if step_back_member_op(bytes, start).is_none() {
            continue;
        }
        let after = skip_ws_fwd(bytes, end);
        if after >= bytes.len() {
            continue;
        }
        let rest = &window[after..];
        if rest.starts_with(')')
            || rest.starts_with("&&")
            || rest.starts_with("||")
            || rest.starts_with("===")
            || rest.starts_with("!==")
            || rest.starts_with("==")
            || rest.starts_with("!=")
            || (rest.starts_with('?') && !rest.starts_with("?."))
        {
            return true;
        }
    }
    false
}

fn has_is_secure_context_guard(window: &str) -> bool {
    let bytes = window.as_bytes();
    let mut cursor = 0usize;
    while let Some(rel) = window[cursor..].find("isSecureContext") {
        let start = cursor + rel;
        let end = start + "isSecureContext".len();
        cursor = end;
        if is_ident_boundary(bytes, start, end) {
            return true;
        }
    }
    false
}

fn has_tight_try_catch(comment_stripped: &str, starts: &[usize], line_idx: usize) -> bool {
    let pre_start = starts[line_idx.saturating_sub(2)];
    let post_end = starts
        .get(line_idx + 4)
        .copied()
        .unwrap_or(comment_stripped.len());
    let cur_end = starts
        .get(line_idx + 1)
        .copied()
        .unwrap_or(comment_stripped.len());

    let pre = &comment_stripped[pre_start..cur_end];
    let has_try = {
        let bytes = pre.as_bytes();
        let mut cursor = 0usize;
        let mut found = false;
        while let Some(rel) = pre[cursor..].find("try") {
            let start = cursor + rel;
            let end = start + 3;
            cursor = end;
            if is_ident_boundary(bytes, start, end) {
                let after = skip_ws_fwd(bytes, end);
                if after < bytes.len() && bytes[after] == b'{' {
                    found = true;
                    break;
                }
            }
        }
        found
    };
    if !has_try {
        return false;
    }

    let post = &comment_stripped[starts[line_idx]..post_end];
    let bytes = post.as_bytes();
    let mut cursor = 0usize;
    while let Some(rel) = post[cursor..].find("catch") {
        let start = cursor + rel;
        let end = start + 5;
        cursor = end;
        if is_ident_boundary(bytes, start, end) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_manifest() -> &'static str {
        include_str!("../../../examples/hello-pocket/pocket.yaml")
    }

    fn valid_containerfile() -> &'static str {
        "FROM docker.io/library/node:24-alpine\nWORKDIR /app\nCOPY server.js ./\nUSER node\nCMD [\"node\", \"server.js\"]\n"
    }

    #[test]
    fn valid_pocket_folder_and_manifest_path_pass() {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(dir.path().join("pocket.yaml"), valid_manifest()).unwrap();
        std::fs::write(dir.path().join("Containerfile"), valid_containerfile()).unwrap();
        std::fs::write(dir.path().join("server.js"), "console.log('ok');\n").unwrap();

        let report = validate_path(dir.path());
        assert!(report.ok, "expected valid report, got {:?}", report.errors);
        assert_eq!(report.manifest.as_ref().unwrap().id, "hello-pocket");
        assert!(report.warnings.is_empty(), "got {:?}", report.warnings);

        let via_manifest = validate_path(&dir.path().join("pocket.yaml"));
        assert!(via_manifest.ok, "validating pocket.yaml path should pass");
    }

    #[test]
    fn root_user_containerfile_and_bad_manifest_report_actionable_errors() {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(dir.path().join("pocket.yaml"), valid_manifest()).unwrap();
        std::fs::write(
            dir.path().join("Containerfile"),
            "FROM docker.io/library/node:24-alpine\nENV API_KEY=hardcoded\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("server.js"), "console.log('ok');\n").unwrap();
        std::fs::write(dir.path().join(".env"), "SECRET=1\n").unwrap();

        let report = validate_path(dir.path());
        assert!(!report.ok);
        assert!(
            report.errors.iter().any(|e| e.contains("non-root USER")),
            "expected non-root USER error: {:?}",
            report.errors
        );
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.contains("hardcodes a credential")),
            "expected hardcoded ENV secret error: {:?}",
            report.errors
        );
        assert!(
            report.warnings.iter().any(|w| w.contains(".env")),
            "expected .env warning: {:?}",
            report.warnings
        );
    }

    #[test]
    fn ready_to_build_flips_when_placeholder_is_adapted() {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(
            dir.path().join("pocket.yaml"),
            r#"apiVersion: pockets.dev/v1alpha2
kind: Pocket
metadata:
  id: jellyfin
  name: Jellyfin
  version: "0.1.0"
  description: Media server.
compatibility:
  architectures: [arm64, amd64]
compose:
  file: compose.yaml
  entrypoint:
    service: jellyfin
    port: 8096
    healthcheck: /health
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("compose.yaml"),
            format!(
                "{}\nservices:\n  jellyfin:\n    image: placeholder/replace-me:0.0.0\n",
                crate::compose::PLACEHOLDER_COMPOSE_MARKER
            ),
        )
        .unwrap();

        let blocked = validate_path(dir.path());
        assert!(!blocked.ready_to_build);
        assert!(blocked
            .errors
            .iter()
            .any(|e| e.contains("POCKETS-WRAPPER-PLACEHOLDER")));

        std::fs::write(
            dir.path().join("compose.yaml"),
            "services:\n  jellyfin:\n    image: docker.io/jellyfin/jellyfin:10.10.6\n    ports:\n      - \"8096:8096\"\n",
        )
        .unwrap();

        let ready = validate_path(dir.path());
        assert!(
            ready.ready_to_build,
            "expected ready_to_build=true once adapted, got {:?}",
            ready.errors
        );
    }

    #[test]
    fn warns_on_excluded_hidden_copy_until_allowed_in_snapshot_include() {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::create_dir_all(dir.path().join(".github/assets/landing")).unwrap();
        std::fs::write(dir.path().join(".github/assets/landing/hero.webp"), b"img").unwrap();
        std::fs::write(dir.path().join("server.js"), "console.log('ok');\n").unwrap();
        std::fs::write(dir.path().join("pocket.yaml"), valid_manifest()).unwrap();
        std::fs::write(
            dir.path().join("Containerfile"),
            "FROM docker.io/library/node:24-alpine\nWORKDIR /app\nCOPY .github/assets/landing ./landing\nCOPY --from=builder /out ./out\nCOPY server.js ./\nUSER node\nCMD [\"node\", \"server.js\"]\n",
        )
        .unwrap();

        let before = validate_path(dir.path());
        assert!(before.ok, "unexpected errors: {:?}", before.errors);
        assert!(
            before
                .warnings
                .iter()
                .any(|w| w.contains(".github/assets/landing") && w.contains("snapshot.include")),
            "expected hidden COPY warning, got {:?}",
            before.warnings
        );
        assert!(
            !before.warnings.iter().any(|w| w.contains("/out")),
            "multi-stage --from COPY should not warn: {:?}",
            before.warnings
        );

        // Allowing .github/assets/** clears the warning.
        std::fs::write(
            dir.path().join("pocket.yaml"),
            format!(
                "{}\nsnapshot:\n  include:\n    - .github/assets/**\n",
                valid_manifest()
            ),
        )
        .unwrap();
        let after = validate_path(dir.path());
        assert!(after.ok, "unexpected errors: {:?}", after.errors);
        assert!(
            !after
                .warnings
                .iter()
                .any(|w| w.contains(".github/assets/landing")),
            "warning should clear once included: {:?}",
            after.warnings
        );
    }

    #[test]
    fn warns_on_unguarded_client_secure_context_apis_without_blocking_build() {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(dir.path().join("pocket.yaml"), valid_manifest()).unwrap();
        std::fs::write(dir.path().join("Containerfile"), valid_containerfile()).unwrap();
        std::fs::write(dir.path().join("server.js"), "console.log('ok');\n").unwrap();
        std::fs::create_dir_all(dir.path().join("src/utils")).unwrap();
        std::fs::write(
            dir.path().join("src/utils/id.ts"),
            "export function makeId() {\n  return crypto.randomUUID();\n}\nexport function makeWinId() {\n  return window.crypto.randomUUID();\n}\nexport function unsafeOptChain() {\n  return crypto?.randomUUID();\n}\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("src/main.tsx"),
            "import './utils/id';\nnavigator.serviceWorker.register('/sw.js');\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("public")).unwrap();
        std::fs::write(
            dir.path().join("public/index.html"),
            "<!doctype html>\n<html>\n<body>\n<script>\nconst sessionId = crypto.randomUUID();\n</script>\n</body>\n</html>\n",
        )
        .unwrap();

        let report = validate_path(dir.path());
        assert!(
            report.ok && report.ready_to_build,
            "Secure Context findings must be warnings, not hard errors: {:?}",
            report.errors
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("src/utils/id.ts:2")
                    && w.contains("crypto.randomUUID()")
                    && w.contains("crypto.getRandomValues()")
                    && w.contains("white screen")),
            "expected crypto.randomUUID() warning at id.ts:2, got {:?}",
            report.warnings
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("src/utils/id.ts:5") && w.contains("crypto.randomUUID()")),
            "expected window.crypto.randomUUID() warning at id.ts:5, got {:?}",
            report.warnings
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("src/utils/id.ts:8") && w.contains("crypto.randomUUID()")),
            "expected crypto?.randomUUID() warning at id.ts:8 (crypto exists on HTTP LAN), got {:?}",
            report.warnings
        );
        assert!(
            report.warnings.iter().any(|w| w.contains("src/main.tsx:2")
                && w.contains("navigator.serviceWorker.register()")),
            "expected serviceWorker.register warning at main.tsx:2, got {:?}",
            report.warnings
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("public/index.html:5") && w.contains("crypto.randomUUID()")),
            "expected inline <script> warning at public/index.html:5, got {:?}",
            report.warnings
        );
    }

    #[test]
    fn no_false_positives_for_server_code_tests_or_guarded_client_helpers() {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(dir.path().join("pocket.yaml"), valid_manifest()).unwrap();
        std::fs::write(dir.path().join("Containerfile"), valid_containerfile()).unwrap();
        // Server-side `server.js` using node:crypto + global crypto on server, and safe inline script.
        std::fs::write(
            dir.path().join("server.js"),
            "import crypto from 'node:crypto';\nconst serverId = crypto.randomUUID();\nconst html = `<script>const ok = crypto.randomUUID?.() ?? 'fallback';</script>`;\nconsole.log(serverId, html);\n",
        )
        .unwrap();
        // Server-only files (by directory, suffix, or node:crypto import) must not warn.
        std::fs::create_dir_all(dir.path().join("server")).unwrap();
        std::fs::write(
            dir.path().join("server/auth.ts"),
            "export const token = () => crypto.randomUUID();\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("src/pages/api")).unwrap();
        std::fs::write(
            dir.path().join("src/pages/api/session.ts"),
            "export default function handler() { return crypto.randomUUID(); }\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("src/lib")).unwrap();
        std::fs::write(
            dir.path().join("src/lib/node-id.js"),
            "import { randomUUID } from 'node:crypto';\nimport crypto from 'node:crypto';\nexport const id = () => crypto.randomUUID() + randomUUID();\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("src/lib/auth.server.ts"),
            "export const makeSession = () => crypto.randomUUID();\n",
        )
        .unwrap();
        // Test files, build outputs, and tooling configs must not warn.
        std::fs::create_dir_all(dir.path().join("tests")).unwrap();
        std::fs::write(
            dir.path().join("tests/id.js"),
            "const id = crypto.randomUUID();\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("src/lib/id.test.ts"),
            "const id = crypto.randomUUID();\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("build")).unwrap();
        std::fs::write(
            dir.path().join("build/bundle.js"),
            "const id = crypto.randomUUID();\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("vite.config.ts"),
            "export const nonce = crypto.randomUUID();\n",
        )
        .unwrap();
        // Properly guarded client helpers, comments, strings, and non-JS script tags must not warn.
        std::fs::write(
            dir.path().join("src/lib/safe-client.ts"),
            r#"// Avoid unguarded crypto.randomUUID() on plain HTTP LAN IPs!
const helpText = "Never call crypto.randomUUID() or navigator.serviceWorker.register('/sw.js') unguarded";

export function safeOptionalChain(): string {
  return crypto.randomUUID?.() ?? "fallback";
}

export function safeTypeof(): string {
  // Multibyte UTF-8 check — ensures char boundary safety near typeof
  if (typeof crypto !== "undefined" && typeof crypto.randomUUID === "function") {
    return crypto.randomUUID();
  }
  return "fallback";
}

export function safeInOperator(): string {
  if (typeof crypto !== "undefined" && "randomUUID" in crypto) {
    return crypto.randomUUID();
  }
  return "fallback";
}

export function safeSecureContext(): string {
  if (window.isSecureContext) {
    return window.crypto.randomUUID();
  }
  return "fallback";
}

export function safeTryCatch(): string {
  try {
    return crypto.randomUUID();
  } catch {
    return "fallback";
  }
}

export function safeServiceWorker(): void {
  navigator.serviceWorker?.register("/sw.js");
  if ("serviceWorker" in navigator) {
    window.addEventListener("load", () => {
      navigator.serviceWorker.register("/sw.js");
    });
  }
}
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("index.html"),
            "<!doctype html>\n<script type=\"application/json\">{\"note\":\"crypto.randomUUID()\"}</script>\n",
        )
        .unwrap();

        let report = validate_path(dir.path());
        assert!(report.ok, "unexpected errors: {:?}", report.errors);
        assert!(
            report.warnings.is_empty(),
            "expected zero warnings for server/test/guarded files, got {:?}",
            report.warnings
        );
    }

    #[test]
    fn inline_script_inside_root_server_js_still_warns_when_unguarded() {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(dir.path().join("pocket.yaml"), valid_manifest()).unwrap();
        std::fs::write(dir.path().join("Containerfile"), valid_containerfile()).unwrap();
        std::fs::write(
            dir.path().join("server.js"),
            "import { randomUUID } from 'node:crypto';\nconst s = randomUUID();\nexport const html = `\n<script>\nconst clientId = crypto.randomUUID();\n</script>\n`;\nconsole.log(s, html);\n",
        )
        .unwrap();

        let report = validate_path(dir.path());
        assert!(report.ok, "unexpected errors: {:?}", report.errors);
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("server.js:5") && w.contains("crypto.randomUUID()")),
            "expected inline <script> warning at server.js:5, got {:?}",
            report.warnings
        );
    }
}
