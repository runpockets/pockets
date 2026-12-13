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
}
