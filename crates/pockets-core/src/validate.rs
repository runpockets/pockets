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

    match source::capture_approved(target_dir, "Pocket folder") {
        Ok((files, parsed_manifest, summary)) => {
            manifest_summary = Some(ManifestSummary::from(&parsed_manifest));
            file_count = summary.files.len();
            total_bytes = summary.total_bytes;

            if parsed_manifest.is_v2() {
                match crate::compose::compile_app_plan(
                    &parsed_manifest,
                    target_dir,
                    &std::collections::BTreeMap::new(),
                    crate::compose::CompileMode::StaticValidation,
                ) {
                    Ok(plan) => {
                        warnings.extend(plan.warnings);
                        for (name, service) in &plan.services {
                            match &service.source {
                                crate::app_plan::ServiceImageSource::Prebuilt { image } => {
                                    warn_unqualified_image(
                                        &service_image_field(&parsed_manifest, name),
                                        image,
                                        &mut warnings,
                                    );
                                }
                                crate::app_plan::ServiceImageSource::LocalBuild {
                                    context,
                                    containerfile,
                                    ..
                                } => {
                                    validate_service_build(
                                        name,
                                        context,
                                        containerfile.as_deref(),
                                        &files,
                                        &mut errors,
                                        &mut warnings,
                                    );
                                }
                            }
                        }
                    }
                    Err(plan_err) => {
                        errors.push(plan_err);
                    }
                }
            } else {
                let paths: Vec<_> = summary.files.iter().map(String::as_str).collect();
                validate_containerfile(
                    "Containerfile",
                    &summary.containerfile,
                    Some(&paths),
                    &mut errors,
                    &mut warnings,
                );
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
            warn_manifest_version(&parsed_manifest.metadata.version, &mut warnings);
            for warning in warn_unguarded_secure_context_apis(&files) {
                if !warnings.contains(&warning) {
                    warnings.push(warning);
                }
            }
            for warning in warn_restrictive_framing_headers(&files) {
                if !warnings.contains(&warning) {
                    warnings.push(warning);
                }
            }
        }
        Err(capture_err) => {
            errors.push(capture_err);
            let mut audit_containerfile = true;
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
                        if let Some(v2) = &parsed.v2 {
                            for (svc_name, svc) in &v2.services {
                                if svc.build.is_none() {
                                    if let Some(image) = &svc.image {
                                        let field =
                                            format!("pocket.yaml services.{svc_name}.image");
                                        if manifest::validate_image(&field, image).is_ok() {
                                            warn_unqualified_image(&field, image, &mut warnings);
                                        }
                                    }
                                }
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
            if audit_containerfile {
                if let Some(cf) =
                    read_regular_text_capped(&target_dir.join("Containerfile"), 128 * 1024)
                {
                    validate_containerfile("Containerfile", &cf, None, &mut errors, &mut warnings);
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

/// Soft hygiene warnings for `metadata.version` so issues surface during
/// `pockets validate` instead of failing later in **Publish release**.
fn warn_manifest_version(version: &str, warnings: &mut Vec<String>) {
    let trimmed = version.trim();
    if trimmed.is_empty() {
        return;
    }
    if trimmed.starts_with('v') || trimmed.starts_with('V') {
        let bare = trimmed.trim_start_matches(['v', 'V']);
        let example = if bare.is_empty() { "1.0.0" } else { bare };
        warnings.push(format!(
            "pocket.yaml metadata.version '{trimmed}' has a leading 'v'. Omit the prefix (e.g. '{example}') since Pockets adds 'v' automatically in the UI and release tags."
        ));
    }
    let bare = trimmed.strip_prefix('v').unwrap_or(trimmed);
    let candidate_tag = format!("v{bare}");
    if !crate::github_install::valid_branch_ref(&candidate_tag) || candidate_tag.contains('/') {
        warnings.push(format!(
            "pocket.yaml metadata.version '{trimmed}' is not valid as a GitHub release tag. Use a clean version string (e.g. '1.0.0') with no spaces or slashes if you plan to publish releases."
        ));
    }
}

/// Use the exact captured bytes, with the same default file order as the builder.
fn validate_service_build(
    service: &str,
    context: &str,
    explicit: Option<&str>,
    files: &[(String, Vec<u8>)],
    errors: &mut Vec<String>,
    warnings: &mut Vec<String>,
) {
    let prefix = match context.trim_start_matches("./") {
        "." => String::new(),
        dir => format!("{dir}/"),
    };
    let paths: Vec<_> = files
        .iter()
        .filter_map(|(path, _)| path.strip_prefix(&prefix))
        .collect();
    let name = match explicit {
        Some(name) => name.trim_start_matches("./"),
        None if !paths.contains(&"Containerfile") && paths.contains(&"Dockerfile") => "Dockerfile",
        None => "Containerfile",
    };
    let rel = format!("{prefix}{name}");
    let label = format!("Service '{service}' {rel}");
    let Some((_, bytes)) = files.iter().find(|(path, _)| path == &rel) else {
        errors.push(format!("{label} is missing from the captured snapshot."));
        return;
    };
    if bytes.len() > 256 * 1024 {
        errors.push(format!("{label} exceeds Pockets' 256 KiB limit."));
        return;
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => validate_containerfile(&label, text, Some(&paths), errors, warnings),
        Err(_) => errors.push(format!("{label} must be UTF-8.")),
    }
}

/// Only compare local sources with files in the captured build context. Neither
/// stage copies nor dynamic paths can be checked against the host filesystem.
fn validate_containerfile(
    label: &str,
    text: &str,
    paths: Option<&[&str]>,
    errors: &mut Vec<String>,
    warnings: &mut Vec<String>,
) {
    for issue in crate::pocketize::ensure_containerfile_adapted(text)
        .err()
        .into_iter()
        .chain(hub::audit_containerfile(text))
    {
        let issue = if label == "Containerfile" {
            issue
        } else {
            format!("{label}: {issue}")
        };
        if !errors.contains(&issue) {
            errors.push(issue);
        }
    }

    let mut stages = std::collections::BTreeSet::new();
    for instruction in crate::containerfile::instructions(text) {
        let line = instruction.text.trim();
        let (instr, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let instr = instr.to_ascii_uppercase();
        if !matches!(instr.as_str(), "FROM" | "COPY" | "ADD" | "RUN") {
            continue;
        }
        let field = format!("{label}:{} {instr}", instruction.line);
        let mut remaining = rest.trim_start();
        let mut from = None;
        while remaining.starts_with("--") {
            let (flag, tail) = remaining
                .split_once(char::is_whitespace)
                .unwrap_or((remaining, ""));
            if let Some((key, value)) = flag.split_once('=') {
                if key.eq_ignore_ascii_case("--from") {
                    from = Some(value);
                }
            }
            remaining = tail.trim_start();
        }

        if instruction.heredoc || instr == "RUN" {
            continue;
        }
        if instr == "FROM" {
            let words: Vec<_> = remaining.split_whitespace().collect();
            let (image, alias) = match words.as_slice() {
                [image] => (*image, None),
                [image, keyword, alias] if keyword.eq_ignore_ascii_case("AS") => {
                    (*image, Some(*alias))
                }
                _ => {
                    errors.push(format!(
                        "{field} expects an image reference followed by optional AS <stage>."
                    ));
                    continue;
                }
            };
            if !stages.contains(&image.to_ascii_lowercase())
                && check_build_image(&field, image, errors)
            {
                warn_unqualified_image(&field, image, warnings);
            }
            if let Some(alias) = alias {
                stages.insert(alias.to_ascii_lowercase());
            }
            continue;
        }
        if let Some(image) = from {
            if !stages.contains(&image.to_ascii_lowercase()) {
                let _ = check_build_image(&format!("{field} --from"), image, errors);
            }
            continue;
        }
        let Some(paths) = paths else { continue };
        let tokens = if remaining.starts_with('[') {
            serde_json::from_str::<Vec<String>>(remaining).ok()
        } else {
            shlex::split(remaining)
        };
        let Some(tokens) = tokens else { continue };
        // The last argument is the destination, never a build-context input.
        for raw_src in tokens.iter().take(tokens.len().saturating_sub(1)) {
            if raw_src.contains('$') || raw_src.contains("://") || raw_src.starts_with("git@") {
                continue;
            }
            let segments: Vec<_> = raw_src
                .split('/')
                .filter(|s| !s.is_empty() && *s != ".")
                .collect();
            let normalized = segments.join("/");
            if normalized.is_empty() || copy_source_matches_snapshot(&normalized, paths) {
                continue;
            }
            if let Some(seg) = segments
                .iter()
                .find(|seg| crate::manifest::is_forbidden_snapshot_segment(seg))
            {
                warnings.push(format!(
                    "{field} references '{raw_src}', which contains excluded path component '{seg}'. Pockets strips it from snapshots; build artifacts inside Containerfile or store runtime data under DATA_DIR instead."
                ));
            } else if segments.iter().any(|seg| seg.starts_with('.')) {
                warnings.push(format!(
                    "{field} references hidden path '{raw_src}', which Pockets excludes from snapshots by default. Add it under snapshot.include in pocket.yaml (or move it out of a hidden folder)."
                ));
            } else if normalized.contains(['*', '?', '[']) {
                warnings.push(format!(
                    "{field} pattern '{raw_src}' has no known match in the captured build context."
                ));
            } else {
                errors.push(format!(
                    "{field} source '{raw_src}' is missing from the captured build context."
                ));
            }
        }
    }
}

fn service_image_field(manifest: &manifest::Manifest, service_name: &str) -> String {
    if let Some(compose) = manifest.v2.as_ref().and_then(|v2| v2.compose.as_ref()) {
        format!("{} services.{service_name}.image", compose.file)
    } else {
        format!("pocket.yaml services.{service_name}.image")
    }
}

fn warn_unqualified_image(field: &str, image: &str, warnings: &mut Vec<String>) {
    if let manifest::ImageRefQualification::Unqualified { qualified } =
        manifest::classify_image_ref(image)
    {
        let suggested = if image.ends_with(':') {
            format!("{qualified}<tag>")
        } else {
            qualified
        };
        let msg = format!(
            "{field} uses unqualified image reference '{image}' without an explicit registry hostname. \
             Podman hosts without unqualified-search-registries can fail to resolve short names; \
             use '{suggested}' instead."
        );
        if !warnings.contains(&msg) {
            warnings.push(msg);
        }
    }
}

fn check_build_image(field: &str, image: &str, errors: &mut Vec<String>) -> bool {
    // Defer build-argument expansion, but still check a literal digest on a dynamic base.
    let result = if image.contains('$') {
        match image.split_once('@') {
            Some((_, digest)) if !digest.contains('$') => {
                manifest::validate_image(field, &format!("base@{digest}"))
            }
            _ => return true,
        }
    } else {
        manifest::validate_image(field, image)
    };
    if let Err(issue) = result {
        errors.push(issue);
        false
    } else {
        true
    }
}

fn copy_source_matches_snapshot(pattern: &str, captured_paths: &[&str]) -> bool {
    if !pattern.contains('*') && !pattern.contains('?') {
        let prefix = format!("{pattern}/");
        return captured_paths
            .iter()
            .any(|p| *p == pattern || p.starts_with(&prefix));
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
/// opened on a non-secure plain-HTTP origin (`window.isSecureContext === false`),
/// such as behind a user-managed HTTP reverse proxy or self-hosted outside Pockets.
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
                "Client file '{rel_path}:{line}' calls 'crypto.randomUUID()' without a Secure Context guard. Browsers leave crypto.randomUUID undefined on non-secure plain-HTTP origins (for example behind an HTTP reverse proxy or when self-hosted outside Pockets), which can crash the app with a blank white screen. Guard with optional chaining / feature detection and fall back to crypto.getRandomValues(), or serve over HTTPS (such as Tailscale)."
            ),
            SecureContextApi::ServiceWorkerRegister => format!(
                "Client file '{rel_path}:{line}' calls 'navigator.serviceWorker.register()' without a Secure Context guard. Browsers leave navigator.serviceWorker undefined on non-secure plain-HTTP origins (for example behind an HTTP reverse proxy or when self-hosted outside Pockets), which can crash the app with a blank white screen. Guard with `'serviceWorker' in navigator` or `navigator.serviceWorker?.register(...)`, or serve over HTTPS (such as Tailscale)."
            ),
        };
        warnings.push(msg);
    }
    if total > MAX_SECURE_CONTEXT_WARNINGS {
        warnings.push(format!(
            "Found {} additional unguarded Secure-Context browser API call(s) across client files. Guard them with feature detection / crypto.getRandomValues() fallbacks so non-secure plain-HTTP access does not white-screen.",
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

const MAX_FRAMING_WARNINGS: usize = 6;

#[derive(Debug, Clone, PartialEq, Eq)]
enum FramingHeaderKind {
    XFrameOptions(&'static str),
    FrameAncestors(String),
}

/// Scans captured server/config source files for hardcoded restrictive framing
/// headers (`X-Frame-Options: DENY`/`SAMEORIGIN` or CSP `frame-ancestors 'none'`
/// / `'self'`) that block cross-port embedding in Live Preview and the Tailscale
/// mobile launcher (`https://<host>.ts.net` on :443 -> `:<port>`).
///
/// Emits non-blocking warnings only and skips docs, dependencies, build outputs,
/// comments, and test files to avoid false positives.
fn warn_restrictive_framing_headers(files: &[(String, Vec<u8>)]) -> Vec<String> {
    let mut findings: Vec<(String, usize, FramingHeaderKind)> = Vec::new();

    for (rel_path, bytes) in files {
        if bytes.len() > MAX_CLIENT_SCAN_BYTES {
            continue;
        }
        if !should_scan_file_for_framing_headers(rel_path) {
            continue;
        }
        let Ok(text) = std::str::from_utf8(bytes) else {
            continue;
        };
        scan_text_for_framing_headers(rel_path, text, &mut findings);
    }

    let mut unique: Vec<(String, usize, FramingHeaderKind)> = Vec::new();
    for item in findings {
        if !unique.contains(&item) {
            unique.push(item);
        }
    }

    let total = unique.len();
    let mut warnings = Vec::new();
    for (rel_path, line, kind) in unique.into_iter().take(MAX_FRAMING_WARNINGS) {
        let msg = match kind {
            FramingHeaderKind::XFrameOptions(val) => format!(
                "File '{rel_path}:{line}' sets X-Frame-Options ({val}), which blocks embedding in Live Preview and the Tailscale mobile launcher across ports (:443 to :<port>). Omit X-Frame-Options (for example helmet({{ frameguard: false }})) or allow 'self' http://pockets.localhost:* https://*.ts.net via Content-Security-Policy frame-ancestors."
            ),
            FramingHeaderKind::FrameAncestors(directive) => format!(
                "File '{rel_path}:{line}' sets a restrictive Content-Security-Policy directive ({directive}), which blocks embedding in Live Preview and the Tailscale mobile launcher across ports (:443 to :<port>). Omit frame-ancestors or allow 'self' http://pockets.localhost:* https://*.ts.net."
            ),
        };
        warnings.push(msg);
    }
    if total > MAX_FRAMING_WARNINGS {
        warnings.push(format!(
            "Found {} additional restrictive framing header(s). Omit X-Frame-Options or allow Tailscale/Preview origins in frame-ancestors so the Pocket embeds cleanly.",
            total - MAX_FRAMING_WARNINGS
        ));
    }
    warnings
}

fn should_scan_file_for_framing_headers(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    let segments: Vec<&str> = lower.split('/').filter(|s| !s.is_empty()).collect();
    let Some((&filename, dirs)) = segments.split_last() else {
        return false;
    };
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
                | "docs"
        )
    }) {
        return false;
    }
    if filename.contains(".test.")
        || filename.contains(".spec.")
        || filename.contains("_test.")
        || filename.starts_with("test_")
        || filename == "package-lock.json"
        || filename == "cargo.lock"
    {
        return false;
    }
    if filename == "caddyfile" || filename == "nginx.conf" {
        return true;
    }
    let Some((_, ext)) = filename.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext,
        "js" | "mjs"
            | "cjs"
            | "ts"
            | "mts"
            | "cts"
            | "py"
            | "go"
            | "rs"
            | "rb"
            | "php"
            | "java"
            | "kt"
            | "cs"
            | "conf"
            | "nginx"
            | "caddy"
            | "yaml"
            | "yml"
            | "json"
            | "toml"
            | "html"
            | "htm"
    )
}

fn contains_ascii_word(haystack_lower: &str, word_lower: &str) -> bool {
    let bytes = haystack_lower.as_bytes();
    let mut cursor = 0usize;
    while let Some(rel) = haystack_lower[cursor..].find(word_lower) {
        let start = cursor + rel;
        let end = start + word_lower.len();
        cursor = end;
        let left_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
    }
    false
}

fn scan_text_for_framing_headers(
    rel_path: &str,
    text: &str,
    findings: &mut Vec<(String, usize, FramingHeaderKind)>,
) {
    for (idx, raw_line) in text.lines().enumerate() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("//")
            || trimmed.starts_with('#')
            || trimmed.starts_with("/*")
            || trimmed.starts_with('*')
            || trimmed.starts_with("--")
        {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        let line_no = idx + 1;

        // 1. `X-Frame-Options: DENY` / `SAMEORIGIN` (and Django `X_FRAME_OPTIONS = "DENY"`).
        if let Some(pos) = lower
            .find("x-frame-options")
            .or_else(|| lower.find("x_frame_options"))
        {
            let after = &lower[pos + "x-frame-options".len()..];
            if contains_ascii_word(after, "deny") {
                findings.push((
                    rel_path.to_owned(),
                    line_no,
                    FramingHeaderKind::XFrameOptions("DENY"),
                ));
            } else if contains_ascii_word(after, "sameorigin") {
                findings.push((
                    rel_path.to_owned(),
                    line_no,
                    FramingHeaderKind::XFrameOptions("SAMEORIGIN"),
                ));
            }
        }

        // 2. `frame-ancestors 'none'` or `'self'` without Tailscale/Preview allowances.
        if let Some(pos) = lower.find("frame-ancestors") {
            let after = &lower[pos + "frame-ancestors".len()..];
            let end = after
                .find([';', '"', '`', ')', '\r', '\n'])
                .unwrap_or(after.len());
            let segment = after[..end].trim();
            let allows_remote = segment.contains("ts.net")
                || segment.contains("pockets.localhost")
                || segment.contains("https:")
                || segment.split_whitespace().any(|tok| tok == "*");
            if !allows_remote {
                if segment.contains("'none'") {
                    findings.push((
                        rel_path.to_owned(),
                        line_no,
                        FramingHeaderKind::FrameAncestors("frame-ancestors 'none'".to_owned()),
                    ));
                } else if segment.contains("'self'") {
                    findings.push((
                        rel_path.to_owned(),
                        line_no,
                        FramingHeaderKind::FrameAncestors("frame-ancestors 'self'".to_owned()),
                    ));
                }
            }
        }
    }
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
    fn rejects_invalid_root_images_and_missing_local_inputs_together() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("pocket.yaml"), valid_manifest()).unwrap();
        std::fs::write(root.join("server.js"), "").unwrap();
        std::fs::write(
            root.join("Containerfile"),
            r#"FROM docker.io/library/node:26@sha256:abc
FROM https://registry.example/repo
COPY --chown=node server.js \
    missing.js /app/
COPY --from=org/image@sha256:abc /out /app
ADD ["missing file.txt", "/app/"]
USER node
"#,
        )
        .unwrap();

        let report = validate_path(root);
        assert!(!report.ok && !report.ready_to_build);
        assert_eq!(report.errors.len(), 5, "{:?}", report.errors);
        for (location, message) in [
            ("Containerfile:1 FROM", "64 lowercase"),
            ("Containerfile:2 FROM", "image reference"),
            ("Containerfile:3 COPY", "missing.js"),
            ("Containerfile:5 COPY --from", "SHA-256"),
            ("Containerfile:6 ADD", "missing file.txt"),
        ] {
            assert!(
                report
                    .errors
                    .iter()
                    .any(|e| e.contains(location) && e.contains(message)),
                "{:?}",
                report.errors
            );
        }
    }

    #[test]
    fn accepts_pins_stages_and_dynamic_or_inline_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("pocket.yaml"), valid_manifest()).unwrap();
        std::fs::write(root.join("server.js"), "").unwrap();
        std::fs::write(root.join("with space"), "").unwrap();
        std::fs::write(
            root.join("Containerfile"),
            r#"ARG BASE=node
FROM --platform=$BUILDPLATFORM registry.example:5000/org/app:Tag@sha256:HEX AS Builder
COPY --chown=node ["with space", "server.js", "/app/"]
COPY "with space" /app/
COPY *.js /app/
COPY <<EOF /app/message
COPY not-a-source /app/
EOF
FROM Builder AS intermediate
FROM $BASE
COPY --from=Builder /out /app
COPY --from=0 /out /app
COPY $SRC /app/
FROM scratch
USER 1000
"#
            .replace("HEX", &"ab".repeat(32)),
        )
        .unwrap();
        let report = validate_path(root);
        assert!(
            report.ready_to_build && report.warnings.is_empty(),
            "{report:?}"
        );
    }

    #[test]
    fn compose_checks_resolved_images_and_scopes_copy_to_service_context() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("pocket.yaml"),
            r#"apiVersion: pockets.dev/v1alpha2
kind: Pocket
metadata:
  id: demo
  name: Demo
  version: "1"
  description: Test a service build.
compatibility:
  architectures: [arm64, amd64]
compose:
  file: compose.yaml
  entrypoint:
    service: web
    port: 8080
    healthcheck: /health
"#,
        )
        .unwrap();
        let compose = root.join("compose.yaml");
        std::fs::write(
            &compose,
            "services:\n  web:\n    image: node:${TAG:-26}@sha256:abc\n",
        )
        .unwrap();
        let report = validate_path(root);
        assert!(
            !report.ready_to_build
                && report
                    .errors
                    .iter()
                    .any(|e| e.contains("services.web.image") && e.contains("SHA-256")),
            "{report:?}"
        );

        std::fs::write(
            &compose,
            "services:\n  web:\n    build: ./web\n    image: invalid//name\n",
        )
        .unwrap();
        let report = validate_path(root);
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.contains("services.web.image")),
            "{report:?}"
        );

        std::fs::write(&compose, "services:\n  web:\n    build: ./web\n").unwrap();
        std::fs::create_dir(root.join("web")).unwrap();
        std::fs::write(root.join("server.js"), "").unwrap();
        let file = root.join("web/Dockerfile");
        std::fs::write(
            &file,
            "FROM node@sha256:abc\nCOPY server.js ./\nUSER node\n",
        )
        .unwrap();
        let report = validate_path(root);
        assert!(!report.ready_to_build);
        assert_eq!(report.errors.len(), 2, "{report:?}");
        assert!(report
            .errors
            .iter()
            .all(|e| e.contains("Service 'web' web/Dockerfile")));
        assert!(report.errors.iter().any(|e| e.contains("server.js")));
        std::fs::write(root.join("web/server.js"), "").unwrap();
        std::fs::write(&file, valid_containerfile()).unwrap();
        let fixed = validate_path(root);
        assert!(fixed.ok && fixed.ready_to_build, "{fixed:?}");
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
            "expected crypto?.randomUUID() warning at id.ts:8 (crypto exists on plain HTTP), got {:?}",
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
            r#"// Avoid unguarded crypto.randomUUID() on plain HTTP origins!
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

    #[test]
    fn warns_on_restrictive_framing_headers_but_allows_tailscale_and_comments() {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(dir.path().join("pocket.yaml"), valid_manifest()).unwrap();
        std::fs::write(dir.path().join("Containerfile"), valid_containerfile()).unwrap();
        std::fs::write(
            dir.path().join("server.js"),
            r#"
// X-Frame-Options: DENY in a comment is ignored.
const headers = {
  "x-frame-options": "SAMEORIGIN",
  "content-security-policy": "default-src 'self'; frame-ancestors 'none'",
};
const safeCsp = "default-src 'self'; frame-ancestors 'self' http://pockets.localhost:* https://*.ts.net";
res.removeHeader("X-Frame-Options");
console.log(headers, safeCsp);
"#,
        )
        .unwrap();
        std::fs::write(dir.path().join("settings.py"), "X_FRAME_OPTIONS = 'DENY'\n").unwrap();
        std::fs::create_dir_all(dir.path().join("test")).unwrap();
        std::fs::write(
            dir.path().join("test/headers.test.js"),
            "const bad = 'X-Frame-Options: DENY';\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("POCKETS.md"),
            "Do not send X-Frame-Options: DENY or frame-ancestors 'none'.\n",
        )
        .unwrap();

        let report = validate_path(dir.path());
        assert!(
            report.ok,
            "framing checks must be warnings only: {:?}",
            report.errors
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("server.js:4") && w.contains("X-Frame-Options (SAMEORIGIN)")),
            "expected SAMEORIGIN warning at server.js:4, got {:?}",
            report.warnings
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("server.js:5") && w.contains("frame-ancestors 'none'")),
            "expected frame-ancestors 'none' warning at server.js:5, got {:?}",
            report.warnings
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("settings.py:1") && w.contains("X-Frame-Options (DENY)")),
            "expected Django X_FRAME_OPTIONS warning at settings.py:1, got {:?}",
            report.warnings
        );
        assert!(
            !report.warnings.iter().any(|w| w.contains("server.js:2")
                || w.contains("server.js:7")
                || w.contains("server.js:8")),
            "should not warn on comments, permissive CSP, or removeHeader: {:?}",
            report.warnings
        );
        assert!(
            !report
                .warnings
                .iter()
                .any(|w| w.contains("headers.test.js") || w.contains("POCKETS.md")),
            "should skip test files and markdown docs: {:?}",
            report.warnings
        );
    }

    #[test]
    fn warns_on_unqualified_containerfile_from_refs_and_skips_qualified_scratch_and_stages() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path();
        let hex64 = "a".repeat(64);
        std::fs::write(root.join("pocket.yaml"), valid_manifest()).unwrap();
        std::fs::write(root.join("server.js"), "console.log('ok');\n").unwrap();
        std::fs::write(
            root.join("Containerfile"),
            format!(
                "FROM node:24-alpine AS builder\n\
                 FROM builder AS tester\n\
                 FROM itzg/minecraft-server:latest\n\
                 FROM node@sha256:{hex64}\n\
                 FROM ghcr.io/org/app:1.0\n\
                 FROM localhost:5000/local-app:dev\n\
                 FROM docker.io/library/node:24-alpine@sha256:{hex64}\n\
                 FROM scratch\n\
                 USER 1000\n"
            ),
        )
        .unwrap();

        let report = validate_path(root);
        assert!(
            report.ok && report.ready_to_build,
            "short-name findings must be warnings only: {:?}",
            report.errors
        );

        let short_name_warnings: Vec<&String> = report
            .warnings
            .iter()
            .filter(|w| w.contains("unqualified image reference"))
            .collect();
        assert_eq!(
            short_name_warnings.len(),
            3,
            "expected warnings for single-segment, two-segment, and unqualified digest only: {short_name_warnings:?}"
        );
        assert!(short_name_warnings.iter().any(|w| {
            w.contains("Containerfile:1 FROM")
                && w.contains("'node:24-alpine'")
                && w.contains("'docker.io/library/node:24-alpine'")
        }));
        assert!(short_name_warnings.iter().any(|w| {
            w.contains("Containerfile:3 FROM")
                && w.contains("'itzg/minecraft-server:latest'")
                && w.contains("'docker.io/itzg/minecraft-server:latest'")
        }));
        assert!(short_name_warnings.iter().any(|w| {
            w.contains("Containerfile:4 FROM")
                && w.contains(&format!("'node@sha256:{hex64}'"))
                && w.contains(&format!("'docker.io/library/node@sha256:{hex64}'"))
        }));

        // Multi-stage alias, qualified refs, qualified digests, and scratch must not warn.
        for forbidden in [
            "builder",
            "ghcr.io/org/app:1.0",
            "localhost:5000/local-app:dev",
            "docker.io/library/node:24-alpine@",
            "scratch",
        ] {
            assert!(
                !short_name_warnings.iter().any(|w| w.contains(forbidden)),
                "unexpected warning mentioning {forbidden}: {short_name_warnings:?}"
            );
        }
    }

    #[test]
    fn warns_on_unqualified_images_in_docker_compose_and_v2_pocket_services() {
        let hex64 = "d".repeat(64);

        // 1. Compose Pocket with docker-compose.yml
        let compose_dir = tempfile::tempdir().expect("temp dir");
        let root = compose_dir.path();
        std::fs::write(
            root.join("pocket.yaml"),
            r#"apiVersion: pockets.dev/v1alpha2
kind: Pocket
metadata:
  id: mc-stack
  name: MC Stack
  version: "0.1.0"
  description: Test Compose short-name warnings.
compatibility:
  architectures: [arm64, amd64]
compose:
  file: docker-compose.yml
  entrypoint:
    service: web
    port: 8080
    healthcheck: /health
"#,
        )
        .unwrap();
        std::fs::write(
            root.join("docker-compose.yml"),
            format!(
                "services:\n\
                 \x20 web:\n\
                 \x20   image: ghcr.io/org/web:1.0\n\
                 \x20 mc:\n\
                 \x20   image: itzg/minecraft-server:latest\n\
                 \x20 cache:\n\
                 \x20   image: node:24-alpine\n\
                 \x20 local_reg:\n\
                 \x20   image: localhost:5000/custom:1\n\
                 \x20 pinned:\n\
                 \x20   image: ghcr.io/org/pinned@sha256:{hex64}\n"
            ),
        )
        .unwrap();

        let compose_report = validate_path(root);
        assert!(
            compose_report.ok && compose_report.ready_to_build,
            "unexpected errors: {:?}",
            compose_report.errors
        );
        let compose_short: Vec<&String> = compose_report
            .warnings
            .iter()
            .filter(|w| w.contains("unqualified image reference"))
            .collect();
        assert_eq!(compose_short.len(), 2, "{compose_short:?}");
        assert!(compose_short.iter().any(|w| {
            w.contains("docker-compose.yml services.mc.image")
                && w.contains("'itzg/minecraft-server:latest'")
                && w.contains("'docker.io/itzg/minecraft-server:latest'")
        }));
        assert!(compose_short.iter().any(|w| {
            w.contains("docker-compose.yml services.cache.image")
                && w.contains("'node:24-alpine'")
                && w.contains("'docker.io/library/node:24-alpine'")
        }));

        // 2. Native v2 pocket.yaml services
        let native_dir = tempfile::tempdir().expect("temp dir");
        let nroot = native_dir.path();
        std::fs::write(
            nroot.join("pocket.yaml"),
            format!(
                r#"apiVersion: pockets.dev/v1alpha2
kind: Pocket
metadata:
  id: native-stack
  name: Native Stack
  version: "0.1.0"
  description: Test native v2 service short-name warnings.
compatibility:
  architectures: [arm64, amd64]
entrypoint:
  service: web
  port: 8080
  healthcheck: /health
services:
  web:
    image: ghcr.io/org/web:1.0
  mc:
    image: itzg/minecraft-server:latest
  cache:
    image: redis:7-alpine
  local_reg:
    image: localhost:5000/custom:1
  pinned:
    image: docker.io/library/alpine@sha256:{hex64}
"#
            ),
        )
        .unwrap();

        let native_report = validate_path(nroot);
        assert!(
            native_report.ok && native_report.ready_to_build,
            "unexpected errors: {:?}",
            native_report.errors
        );
        let native_short: Vec<&String> = native_report
            .warnings
            .iter()
            .filter(|w| w.contains("unqualified image reference"))
            .collect();
        assert_eq!(native_short.len(), 2, "{native_short:?}");
        assert!(native_short.iter().any(|w| {
            w.contains("pocket.yaml services.mc.image")
                && w.contains("'itzg/minecraft-server:latest'")
                && w.contains("'docker.io/itzg/minecraft-server:latest'")
        }));
        assert!(native_short.iter().any(|w| {
            w.contains("pocket.yaml services.cache.image")
                && w.contains("'redis:7-alpine'")
                && w.contains("'docker.io/library/redis:7-alpine'")
        }));
    }

    #[test]
    fn warns_on_leading_v_or_invalid_release_tag_in_manifest_version() {
        let mut warnings = Vec::new();
        warn_manifest_version("1.0.0", &mut warnings);
        warn_manifest_version("2026.12.1", &mut warnings);
        warn_manifest_version("1.0.0-rc.1", &mut warnings);
        assert!(warnings.is_empty(), "{warnings:?}");

        warn_manifest_version("v1.0.0", &mut warnings);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("leading 'v'"), "{warnings:?}");

        warnings.clear();
        warn_manifest_version("1.0.0 beta/1", &mut warnings);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("not valid as a GitHub release tag"),
            "{warnings:?}"
        );
    }
}
