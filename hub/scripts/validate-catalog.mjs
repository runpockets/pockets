#!/usr/bin/env node
/**
 * Strict Pockets Hub catalog & submission validator (Node 22+, npm ci).
 *
 * Usage:
 *   node scripts/validate-catalog.mjs [catalog.json] [--base <base-catalog.json>] [--offline]
 *   node scripts/validate-catalog.mjs --local <pocket-dir>
 *
 * Environment:
 *   GITHUB_TOKEN           Optional token to avoid GitHub API rate limits in CI.
 *   ALLOW_VERIFIED_CHANGE  Set to "1" by maintainers when intentionally approving
 *                          a `verified: true` change in a PR.
 */

import { parseDocument } from "yaml";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const MAX_CATALOG_BYTES = 512 * 1024;
const MAX_CATALOG_ENTRIES = 64;
const MAX_ROOT_CONFIG_BYTES = 128 * 1024;
const MAX_SNAPSHOT_FILES = 2000;
const MAX_FILE_BYTES = 5 * 1024 * 1024;
const MAX_TOTAL_BYTES = 50 * 1024 * 1024;

const REPO_SLUG_RE =
  /^[A-Za-z0-9](?:[A-Za-z0-9._-]{0,98}[A-Za-z0-9_])?\/[A-Za-z0-9](?:[A-Za-z0-9._-]{0,98}[A-Za-z0-9_])?$/;
const ID_RE = /^[a-z0-9]+(-[a-z0-9]+)*$/;
const SERVICE_NAME_RE = /^[a-z0-9][a-z0-9_-]{0,62}$/;
const IMAGE_RE = /^[^\s-][^\s]*$/;
const HEALTHCHECK_RE = /^\/(?!\/)[^\s?#]*$/;
const STORAGE_PATH_RE =
  /^\/(?!(?:\.|\.\.)(?:\/|$))[A-Za-z0-9_.-]+(?:\/(?!(?:\.|\.\.)(?:\/|$))[A-Za-z0-9_.-]+)*$/;
const RELATIVE_PATH_RE =
  /^(?!\/)(?!\.\.(?:\/|$))(?!.*(?:\/\.\.(?:\/|$)))[^\s\u0000-\u001f]+$/;
const ALLOWED_CAPABILITIES = new Set([
  "CHOWN",
  "DAC_OVERRIDE",
  "FOWNER",
  "SETGID",
  "SETUID",
]);
const PREVIEW_HOST_RE =
  /^(?!.*\.(?:localhost|local|internal|test|invalid)$)(?!.*\.home\.arpa$)(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z](?:[a-z0-9-]{0,61}[a-z0-9])?$/;
const ENV_NAME_RE =
  /^(?!(?:HOST|PORT|DATA_DIR)$)(?!POCKETS_)[A-Za-z_][A-Za-z0-9_]*$/;
const SOURCE_REPO_RE =
  /^(?![A-Za-z0-9-]*--)[A-Za-z0-9](?:[A-Za-z0-9-]{0,37}[A-Za-z0-9])?\/(?!.*\.\.)(?:[A-Za-z0-9_]|[A-Za-z0-9_][A-Za-z0-9._-]{0,98}[A-Za-z0-9_-])$/;
const SOURCE_COMMIT_RE = /^[0-9a-f]{7,40}$/;
const SOURCE_TAG_RE =
  /^(?![-/])(?!.*\.\.)(?!.*\/$)[^\s\u0000-\u001f\u007f-\u009f?#%\\]+$/;
const HIDDEN_DISPLAY_RE =
  /[\u0000-\u001f\u007f-\u009f\u061c\u200e-\u200f\u2028-\u202e\u2066-\u2069]/;

const EXCLUDED_DIRS = new Set([
  ".git",
  "node_modules",
  "venv",
  ".venv",
  "__pycache__",
  "data",
  "dist",
  "target",
]);
const FORBIDDEN_CREDENTIAL_NAMES = new Set([
  ".env",
  ".env.local",
  ".env.production",
  ".env.development",
  "credentials.json",
  "id_rsa",
  "id_ed25519",
  "id_ecdsa",
]);
const FORBIDDEN_CREDENTIAL_EXTS = new Set([".pem", ".key", ".p12", ".pfx"]);
const ALLOWED_CATALOG_ENTRY_KEYS = new Set([
  "repo",
  "branch",
  "name",
  "description",
  "verified",
]);

const BRANCH_SEGMENT_RE = /^[A-Za-z0-9_][A-Za-z0-9._-]{0,99}$/;

export function isValidBranchRef(branch) {
  if (
    typeof branch !== "string" ||
    branch.length === 0 ||
    branch.length > 200
  ) {
    return false;
  }
  if (branch.toUpperCase() === "HEAD") return false;
  if (branch.startsWith("/") || branch.endsWith("/") || branch.includes("//")) {
    return false;
  }
  if (branch.startsWith("refs/") || branch.endsWith(".lock")) return false;
  return branch.split("/").every((seg) => {
    if (!BRANCH_SEGMENT_RE.test(seg)) return false;
    if (seg.endsWith(".") || seg.includes("..")) return false;
    return true;
  });
}

function catalogEntryKey(entry) {
  const repo = typeof entry?.repo === "string" ? entry.repo.toLowerCase() : "";
  const branch = typeof entry?.branch === "string" ? entry.branch : "";
  return branch ? `${repo}@${branch}` : repo;
}

const STARTER_PLACEHOLDER_DESCRIPTIONS = [
  "a small persistent web app you control",
  "a minimal pocket starter",
  "minimal hello pocket",
  "starter pocket",
];
const PLACEHOLDER_CONTAINERFILE_MARKER = "# POCKETS-PLACEHOLDER-CONTAINERFILE";

// ---------------------------------------------------------------------------
// Minimal strict YAML subset parser for `pocket.yaml` (zero dependencies).
// Rejects multi-document streams, anchors/aliases, merge keys, and duplicate
// keys — matching Pockets' canonical manifest parser.
// ---------------------------------------------------------------------------

function stripYamlComment(line) {
  let quote = null;
  for (let i = 0; i < line.length; i++) {
    const ch = line[i];
    if (quote) {
      if (ch === "\\" && quote === '"') {
        i++;
      } else if (ch === quote) {
        quote = null;
      }
    } else if (ch === '"' || ch === "'") {
      quote = ch;
    } else if (ch === "#" && (i === 0 || /\s/.test(line[i - 1]))) {
      return line.slice(0, i).trimEnd();
    }
  }
  return line.trimEnd();
}

function parseYamlScalar(raw, lineNo) {
  const s = raw.trim();
  if (s === "") return "";
  if (s.startsWith("&") || s.startsWith("*")) {
    throw new Error(`Line ${lineNo}: YAML anchors and aliases are forbidden.`);
  }
  if (s.startsWith('"')) {
    if (!s.endsWith('"') || s.length < 2) {
      throw new Error(`Line ${lineNo}: Unterminated double-quoted string.`);
    }
    try {
      return JSON.parse(s);
    } catch (err) {
      throw new Error(
        `Line ${lineNo}: Invalid double-quoted string (${err.message}).`,
      );
    }
  }
  if (s.startsWith("'")) {
    if (!s.endsWith("'") || s.length < 2) {
      throw new Error(`Line ${lineNo}: Unterminated single-quoted string.`);
    }
    return s.slice(1, -1).replace(/''/g, "'");
  }
  if (s.startsWith("[") && s.endsWith("]")) {
    const inner = s.slice(1, -1).trim();
    if (inner === "") return [];
    const items = [];
    let current = "";
    let quote = null;
    for (let i = 0; i < inner.length; i++) {
      const ch = inner[i];
      if (quote) {
        current += ch;
        if (ch === "\\" && quote === '"') {
          current += inner[++i] ?? "";
        } else if (ch === quote) {
          quote = null;
        }
      } else if (ch === '"' || ch === "'") {
        quote = ch;
        current += ch;
      } else if (ch === ",") {
        items.push(parseYamlScalar(current, lineNo));
        current = "";
      } else {
        current += ch;
      }
    }
    items.push(parseYamlScalar(current, lineNo));
    return items;
  }
  if (s === "true") return true;
  if (s === "false") return false;
  if (s === "null" || s === "~") return null;
  if (/^-?[0-9]+$/.test(s)) return Number(s);
  return s;
}

export function parseStrictPocketYaml(text) {
  if (Buffer.byteLength(text, "utf8") > MAX_ROOT_CONFIG_BYTES) {
    throw new Error("pocket.yaml exceeds the 128 KiB size limit.");
  }
  if (text.includes("\t")) {
    throw new Error("pocket.yaml must use spaces, not tabs, for indentation.");
  }
  const rawLines = text.replace(/\r\n/g, "\n").split("\n");
  const lines = [];
  let sawDocStart = false;
  for (let idx = 0; idx < rawLines.length; idx++) {
    const lineNo = idx + 1;
    const cleaned = stripYamlComment(rawLines[idx]);
    const trimmed = cleaned.trim();
    if (trimmed === "") continue;
    if (trimmed === "---") {
      if (sawDocStart || lines.length > 0) {
        throw new Error(
          `Line ${lineNo}: Multiple YAML documents are forbidden.`,
        );
      }
      sawDocStart = true;
      continue;
    }
    if (trimmed === "...") {
      break;
    }
    const indent = cleaned.length - cleaned.trimStart().length;
    lines.push({ indent, text: trimmed, lineNo });
  }

  let cursor = 0;

  function parseBlock(minIndent) {
    if (cursor >= lines.length) return {};
    if (lines[cursor].text.startsWith("- ") || lines[cursor].text === "-") {
      return parseSeq(lines[cursor].indent);
    }
    return parseMap(minIndent);
  }

  function splitKeyValue(text, lineNo) {
    let quote = null;
    for (let i = 0; i < text.length; i++) {
      const ch = text[i];
      if (quote) {
        if (ch === "\\" && quote === '"') i++;
        else if (ch === quote) quote = null;
      } else if (ch === '"' || ch === "'") {
        quote = ch;
      } else if (
        ch === ":" &&
        (i + 1 === text.length || /\s/.test(text[i + 1]))
      ) {
        const key = text.slice(0, i).trim();
        const val = text.slice(i + 1).trim();
        if (key === "<<") {
          throw new Error(
            `Line ${lineNo}: YAML merge keys (<<) are forbidden.`,
          );
        }
        return [key.replace(/^["']|["']$/g, ""), val];
      }
    }
    throw new Error(`Line ${lineNo}: Expected 'key: value' mapping entry.`);
  }

  function parseMap(expectedIndent) {
    const obj = {};
    while (cursor < lines.length) {
      const { indent, text, lineNo } = lines[cursor];
      if (indent < expectedIndent) break;
      if (indent > expectedIndent) {
        throw new Error(`Line ${lineNo}: Unexpected indentation.`);
      }
      if (text.startsWith("- ") || text === "-") break;
      const [key, valStr] = splitKeyValue(text, lineNo);
      if (Object.prototype.hasOwnProperty.call(obj, key)) {
        throw new Error(`Line ${lineNo}: Duplicate YAML key '${key}'.`);
      }
      cursor++;
      if (valStr === "") {
        if (cursor < lines.length && lines[cursor].indent > indent) {
          obj[key] = parseBlock(lines[cursor].indent);
        } else {
          obj[key] = null;
        }
      } else {
        if (
          valStr === "|" ||
          valStr === ">" ||
          valStr === "|-" ||
          valStr === ">-"
        ) {
          throw new Error(
            `Line ${lineNo}: Block scalars are not supported for '${key}'.`,
          );
        }
        obj[key] = parseYamlScalar(valStr, lineNo);
      }
    }
    return obj;
  }

  function parseSeq(seqIndent) {
    const arr = [];
    while (cursor < lines.length) {
      const { indent, text, lineNo } = lines[cursor];
      if (indent < seqIndent) break;
      if (indent > seqIndent) {
        throw new Error(`Line ${lineNo}: Unexpected sequence indentation.`);
      }
      if (!(text.startsWith("- ") || text === "-")) break;
      const rest = text === "-" ? "" : text.slice(2).trim();
      cursor++;
      if (rest === "") {
        if (cursor < lines.length && lines[cursor].indent > seqIndent) {
          arr.push(parseBlock(lines[cursor].indent));
        } else {
          arr.push(null);
        }
      } else if (/^[A-Za-z0-9_.-]+\s*:/.test(rest)) {
        // Inline first key of an object item inside a sequence.
        const itemIndent = indent + 2;
        const [k, vStr] = splitKeyValue(rest, lineNo);
        const item = {};
        if (vStr === "") {
          item[k] =
            cursor < lines.length && lines[cursor].indent > itemIndent
              ? parseBlock(lines[cursor].indent)
              : null;
        } else {
          item[k] = parseYamlScalar(vStr, lineNo);
        }
        if (cursor < lines.length && lines[cursor].indent >= itemIndent) {
          const more = parseMap(lines[cursor].indent);
          for (const [mk, mv] of Object.entries(more)) {
            if (Object.prototype.hasOwnProperty.call(item, mk)) {
              throw new Error(`Line ${lineNo}: Duplicate YAML key '${mk}'.`);
            }
            item[mk] = mv;
          }
        }
        arr.push(item);
      } else {
        arr.push(parseYamlScalar(rest, lineNo));
      }
    }
    return arr;
  }

  const parsed = parseBlock(lines[0]?.indent ?? 0);
  if (cursor < lines.length) {
    throw new Error(
      `Line ${lines[cursor].lineNo}: Unexpected trailing content.`,
    );
  }
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
    throw new Error("pocket.yaml root must be a YAML mapping.");
  }
  return parsed;
}

// ---------------------------------------------------------------------------
// Strict pocket.yaml schema & content validation
// ---------------------------------------------------------------------------

function checkNoUnknownKeys(obj, allowed, scope, errors) {
  for (const key of Object.keys(obj)) {
    if (!allowed.has(key)) {
      errors.push(`${scope}: unknown field '${key}' is not allowed.`);
    }
  }
}

function checkDisplayLine(value, maxLen, field, errors) {
  if (typeof value !== "string" || value.trim().length === 0) {
    errors.push(`${field} must be a non-empty string.`);
    return;
  }
  if (value.length > maxLen) {
    errors.push(`${field} must be at most ${maxLen} characters.`);
  }
  if (HIDDEN_DISPLAY_RE.test(value)) {
    errors.push(
      `${field} must be a single line with no control or bidi characters.`,
    );
  }
}

function validateArchitectures(arches, scope, errors) {
  if (!Array.isArray(arches) || arches.length < 1 || arches.length > 2) {
    errors.push(
      `${scope} must contain 1 or 2 architectures ('arm64', 'amd64').`,
    );
    return;
  }
  const seen = new Set();
  for (const arch of arches) {
    if (arch !== "arm64" && arch !== "amd64") {
      errors.push(`${scope} contains unsupported architecture '${arch}'.`);
    } else if (seen.has(arch)) {
      errors.push(`${scope} contains duplicate architecture '${arch}'.`);
    }
    seen.add(arch);
  }
}

function validateEntrypoint(ep, scope, errors) {
  if (!ep || typeof ep !== "object" || Array.isArray(ep)) {
    errors.push(`${scope} must be an object.`);
    return;
  }
  checkNoUnknownKeys(
    ep,
    new Set(["service", "port", "healthcheck"]),
    scope,
    errors,
  );
  if (typeof ep.service !== "string" || !SERVICE_NAME_RE.test(ep.service)) {
    errors.push(`${scope}.service must be a valid lowercase service name.`);
  }
  if (!Number.isInteger(ep.port) || ep.port < 1 || ep.port > 65535) {
    errors.push(`${scope}.port must be an integer between 1 and 65535.`);
  }
  if (
    typeof ep.healthcheck !== "string" ||
    !HEALTHCHECK_RE.test(ep.healthcheck)
  ) {
    errors.push(
      `${scope}.healthcheck must be an absolute path like '/health' with no query string or spaces.`,
    );
  }
}

function validateVolumeSpec(vol, scope, errors) {
  if (!vol || typeof vol !== "object" || Array.isArray(vol)) {
    errors.push(`${scope} must be an object.`);
    return;
  }
  checkNoUnknownKeys(
    vol,
    new Set(["type", "backupPolicy", "workload", "description"]),
    scope,
    errors,
  );
  if (
    vol.type !== undefined &&
    vol.type !== "managed" &&
    vol.type !== "user-selected"
  ) {
    errors.push(`${scope}.type must be 'managed' or 'user-selected'.`);
  }
  if (
    vol.backupPolicy !== undefined &&
    !["auto", "manual", "exclude", "external"].includes(vol.backupPolicy)
  ) {
    errors.push(
      `${scope}.backupPolicy must be one of 'auto', 'manual', 'exclude', or 'external'.`,
    );
  }
  if (
    vol.workload !== undefined &&
    !["generic", "database", "media", "cache"].includes(vol.workload)
  ) {
    errors.push(
      `${scope}.workload must be one of 'generic', 'database', 'media', or 'cache'.`,
    );
  }
  if (vol.description !== undefined) {
    checkDisplayLine(vol.description, 240, `${scope}.description`, errors);
  }
}

function validateV2ManifestBody(manifest, errors) {
  checkNoUnknownKeys(
    manifest,
    new Set([
      "apiVersion",
      "kind",
      "metadata",
      "compatibility",
      "entrypoint",
      "services",
      "volumes",
      "externalFolders",
      "networks",
      "compose",
      "previewApis",
      "runtimeVariables",
      "snapshot",
      "sources",
    ]),
    "pocket.yaml",
    errors,
  );

  // compatibility
  const compat = manifest.compatibility;
  if (!compat || typeof compat !== "object" || Array.isArray(compat)) {
    errors.push("compatibility must be an object.");
  } else {
    checkNoUnknownKeys(
      compat,
      new Set(["architectures", "runtimePreference", "requiredRuntime"]),
      "compatibility",
      errors,
    );
    validateArchitectures(
      compat.architectures,
      "compatibility.architectures",
      errors,
    );
    for (const key of ["runtimePreference", "requiredRuntime"]) {
      if (
        compat[key] !== undefined &&
        compat[key] !== "podman" &&
        compat[key] !== "docker"
      ) {
        errors.push(`compatibility.${key} must be 'podman' or 'docker'.`);
      }
    }
  }

  const hasCompose = manifest.compose !== undefined;
  const hasNative =
    manifest.services !== undefined || manifest.entrypoint !== undefined;
  if (hasCompose && hasNative) {
    errors.push(
      "v1alpha2 manifest cannot combine 'compose' with native 'services'/'entrypoint'.",
    );
  } else if (!hasCompose && !hasNative) {
    errors.push(
      "v1alpha2 manifest must declare either 'compose' or 'entrypoint' + 'services'.",
    );
  }

  if (hasCompose) {
    const c = manifest.compose;
    if (!c || typeof c !== "object" || Array.isArray(c)) {
      errors.push("compose must be an object.");
    } else {
      checkNoUnknownKeys(
        c,
        new Set([
          "file",
          "overrideFiles",
          "profiles",
          "entrypoint",
          "volumeBindings",
          "externalFolderBindings",
        ]),
        "compose",
        errors,
      );
      if (typeof c.file !== "string" || !RELATIVE_PATH_RE.test(c.file)) {
        errors.push("compose.file must be a safe snapshot-relative path.");
      }
      if (c.overrideFiles !== undefined) {
        if (!Array.isArray(c.overrideFiles)) {
          errors.push("compose.overrideFiles must be an array.");
        } else {
          c.overrideFiles.forEach((f, idx) => {
            if (typeof f !== "string" || !RELATIVE_PATH_RE.test(f)) {
              errors.push(
                `compose.overrideFiles[${idx}] must be a safe snapshot-relative path.`,
              );
            }
          });
        }
      }
      validateEntrypoint(c.entrypoint, "compose.entrypoint", errors);
      if (c.volumeBindings !== undefined) {
        if (
          !c.volumeBindings ||
          typeof c.volumeBindings !== "object" ||
          Array.isArray(c.volumeBindings)
        ) {
          errors.push("compose.volumeBindings must be a mapping.");
        } else {
          for (const [k, v] of Object.entries(c.volumeBindings)) {
            if (!SERVICE_NAME_RE.test(k)) {
              errors.push(`compose.volumeBindings.${k}: invalid volume name.`);
            }
            validateVolumeSpec(v, `compose.volumeBindings.${k}`, errors);
          }
        }
      }
      if (c.externalFolderBindings !== undefined) {
        if (
          !c.externalFolderBindings ||
          typeof c.externalFolderBindings !== "object" ||
          Array.isArray(c.externalFolderBindings)
        ) {
          errors.push("compose.externalFolderBindings must be a mapping.");
        } else {
          for (const [k, v] of Object.entries(c.externalFolderBindings)) {
            const scope = `compose.externalFolderBindings.${k}`;
            if (!SERVICE_NAME_RE.test(k)) {
              errors.push(`${scope}: invalid folder name.`);
            }
            if (!v || typeof v !== "object" || Array.isArray(v)) {
              errors.push(`${scope} must be an object.`);
              continue;
            }
            checkNoUnknownKeys(
              v,
              new Set([
                "service",
                "mountTarget",
                "description",
                "access",
                "required",
              ]),
              scope,
              errors,
            );
            if (
              typeof v.service !== "string" ||
              !SERVICE_NAME_RE.test(v.service)
            ) {
              errors.push(`${scope}.service must be a valid service name.`);
            }
            if (
              typeof v.mountTarget !== "string" ||
              !STORAGE_PATH_RE.test(v.mountTarget)
            ) {
              errors.push(
                `${scope}.mountTarget must be a clean absolute container path.`,
              );
            }
            checkDisplayLine(
              v.description,
              240,
              `${scope}.description`,
              errors,
            );
            if (
              v.access !== undefined &&
              v.access !== "read-only" &&
              v.access !== "read-write"
            ) {
              errors.push(
                `${scope}.access must be 'read-only' or 'read-write'.`,
              );
            }
            if (v.required !== undefined && typeof v.required !== "boolean") {
              errors.push(`${scope}.required must be a boolean.`);
            }
          }
        }
      }
    }
  } else if (hasNative) {
    validateEntrypoint(manifest.entrypoint, "entrypoint", errors);
    const svcs = manifest.services;
    if (!svcs || typeof svcs !== "object" || Array.isArray(svcs)) {
      errors.push("services must be a non-empty mapping.");
    } else {
      const names = Object.keys(svcs);
      if (names.length < 1 || names.length > 16) {
        errors.push("services must declare between 1 and 16 services.");
      }
      if (
        manifest.entrypoint &&
        typeof manifest.entrypoint.service === "string" &&
        !Object.prototype.hasOwnProperty.call(svcs, manifest.entrypoint.service)
      ) {
        errors.push(
          `entrypoint.service '${manifest.entrypoint.service}' does not exist in services.`,
        );
      }
      for (const [svcName, svc] of Object.entries(svcs)) {
        const scope = `services.${svcName}`;
        if (!SERVICE_NAME_RE.test(svcName)) {
          errors.push(`${scope}: invalid service name.`);
        }
        if (!svc || typeof svc !== "object" || Array.isArray(svc)) {
          errors.push(`${scope} must be an object.`);
          continue;
        }
        checkNoUnknownKeys(
          svc,
          new Set([
            "image",
            "build",
            "command",
            "entrypoint",
            "workingDir",
            "user",
            "environment",
            "secrets",
            "dependsOn",
            "volumes",
            "externalFolders",
            "healthcheck",
            "resources",
            "security",
            "stopGracePeriod",
            "restart",
            "networks",
          ]),
          scope,
          errors,
        );
        if (svc.image === undefined && svc.build === undefined) {
          errors.push(`${scope} must define 'image' or 'build'.`);
        }
        if (
          svc.image !== undefined &&
          (typeof svc.image !== "string" || !IMAGE_RE.test(svc.image))
        ) {
          errors.push(
            `${scope}.image must be a valid container image reference.`,
          );
        }
        if (svc.security !== undefined) {
          if (
            !svc.security ||
            typeof svc.security !== "object" ||
            Array.isArray(svc.security)
          ) {
            errors.push(`${scope}.security must be an object.`);
          } else {
            checkNoUnknownKeys(
              svc.security,
              new Set(["capabilities", "readOnlyRootfs"]),
              `${scope}.security`,
              errors,
            );
            if (svc.security.capabilities !== undefined) {
              if (!Array.isArray(svc.security.capabilities)) {
                errors.push(`${scope}.security.capabilities must be an array.`);
              } else {
                for (const cap of svc.security.capabilities) {
                  if (
                    typeof cap !== "string" ||
                    !ALLOWED_CAPABILITIES.has(cap)
                  ) {
                    errors.push(
                      `${scope}.security.capabilities contains disallowed capability '${cap}'.`,
                    );
                  }
                }
              }
            }
          }
        }
      }
    }
  }

  if (manifest.volumes !== undefined) {
    if (
      !manifest.volumes ||
      typeof manifest.volumes !== "object" ||
      Array.isArray(manifest.volumes)
    ) {
      errors.push("volumes must be a mapping.");
    } else {
      for (const [k, v] of Object.entries(manifest.volumes)) {
        if (!SERVICE_NAME_RE.test(k)) {
          errors.push(`volumes.${k}: invalid volume name.`);
        }
        validateVolumeSpec(v, `volumes.${k}`, errors);
      }
    }
  }

  if (manifest.externalFolders !== undefined) {
    if (
      !manifest.externalFolders ||
      typeof manifest.externalFolders !== "object" ||
      Array.isArray(manifest.externalFolders)
    ) {
      errors.push("externalFolders must be a mapping.");
    } else {
      for (const [k, v] of Object.entries(manifest.externalFolders)) {
        const scope = `externalFolders.${k}`;
        if (!SERVICE_NAME_RE.test(k)) {
          errors.push(`${scope}: invalid folder name.`);
        }
        if (!v || typeof v !== "object" || Array.isArray(v)) {
          errors.push(`${scope} must be an object.`);
          continue;
        }
        checkNoUnknownKeys(
          v,
          new Set(["description", "access", "required"]),
          scope,
          errors,
        );
        checkDisplayLine(v.description, 240, `${scope}.description`, errors);
        if (
          v.access !== undefined &&
          v.access !== "read-only" &&
          v.access !== "read-write"
        ) {
          errors.push(`${scope}.access must be 'read-only' or 'read-write'.`);
        }
        if (v.required !== undefined && typeof v.required !== "boolean") {
          errors.push(`${scope}.required must be a boolean.`);
        }
      }
    }
  }
}

function validateSources(sources, errors) {
  if (!sources || typeof sources !== "object" || Array.isArray(sources)) {
    errors.push("sources must be a mapping.");
    return;
  }
  const entries = Object.entries(sources);
  if (entries.length > 16) {
    errors.push("sources supports at most 16 repositories.");
  }
  const seenBuildArgs = new Set();
  for (const [name, spec] of entries) {
    const scope = `sources.${name}`;
    if (!SERVICE_NAME_RE.test(name)) {
      errors.push(`${scope}: invalid source name.`);
    }
    if (!spec || typeof spec !== "object" || Array.isArray(spec)) {
      errors.push(`${scope} must be an object.`);
      continue;
    }
    checkNoUnknownKeys(
      spec,
      new Set(["repo", "branch", "commit", "tag", "buildArg"]),
      scope,
      errors,
    );
    if (
      typeof spec.repo !== "string" ||
      spec.repo.endsWith(".git") ||
      !SOURCE_REPO_RE.test(spec.repo)
    ) {
      errors.push(
        `${scope}.repo must be a valid public GitHub repository in 'owner/repo' form.`,
      );
    }
    if (spec.branch !== undefined && !isValidBranchRef(spec.branch)) {
      errors.push(`${scope}.branch must be a valid Git branch name.`);
    }
    if (spec.commit !== undefined && spec.tag !== undefined) {
      errors.push(
        `${scope} cannot specify both 'commit' and 'tag'; choose one.`,
      );
    }
    if (
      spec.commit !== undefined &&
      (typeof spec.commit !== "string" || !SOURCE_COMMIT_RE.test(spec.commit))
    ) {
      errors.push(
        `${scope}.commit must be a 7 to 40 character lowercase hexadecimal Git commit SHA.`,
      );
    }
    if (
      spec.tag !== undefined &&
      (typeof spec.tag !== "string" ||
        spec.tag.length < 1 ||
        spec.tag.length > 128 ||
        !SOURCE_TAG_RE.test(spec.tag))
    ) {
      errors.push(
        `${scope}.tag must be a valid Git tag or release name (1-128 chars, no whitespace or traversal).`,
      );
    }
    if (spec.buildArg !== undefined) {
      if (
        typeof spec.buildArg !== "string" ||
        spec.buildArg.length > 128 ||
        !ENV_NAME_RE.test(spec.buildArg)
      ) {
        errors.push(
          `${scope}.buildArg must be a valid non-reserved environment variable name (max 128 chars).`,
        );
      } else if (seenBuildArgs.has(spec.buildArg)) {
        errors.push(
          `${scope}.buildArg '${spec.buildArg}' must appear only once across sources.`,
        );
      } else {
        seenBuildArgs.add(spec.buildArg);
      }
      if (spec.commit === undefined && spec.tag === undefined) {
        errors.push(`${scope}.buildArg requires a pinned 'commit' or 'tag'.`);
      }
    }
  }
}

export function validatePocketManifest(yamlText) {
  const errors = [];
  let manifest;
  try {
    manifest = parseStrictPocketYaml(yamlText);
  } catch (err) {
    return {
      ok: false,
      errors: [`pocket.yaml parse error: ${err.message}`],
      manifest: null,
    };
  }

  const isV2 = manifest.apiVersion === "pockets.dev/v1alpha2";
  if (manifest.apiVersion !== "pockets.dev/v1alpha1" && !isV2) {
    errors.push(
      "apiVersion must be 'pockets.dev/v1alpha1' or 'pockets.dev/v1alpha2'.",
    );
  }
  if (manifest.kind !== "Pocket") {
    errors.push("kind must be 'Pocket'.");
  }

  // metadata
  const md = manifest.metadata;
  if (!md || typeof md !== "object" || Array.isArray(md)) {
    errors.push("metadata must be an object.");
  } else {
    checkNoUnknownKeys(
      md,
      new Set(["id", "name", "version", "description"]),
      "metadata",
      errors,
    );
    if (typeof md.id !== "string" || !ID_RE.test(md.id) || md.id.length > 63) {
      errors.push(
        "metadata.id must be a lowercase alphanumeric slug with single hyphens (max 63 chars).",
      );
    }
    checkDisplayLine(md.name, 80, "metadata.name", errors);
    checkDisplayLine(md.version, 64, "metadata.version", errors);
    checkDisplayLine(md.description, 240, "metadata.description", errors);
    if (typeof md.description === "string") {
      const lower = md.description.trim().toLowerCase();
      if (
        lower.includes("__pocket_") ||
        STARTER_PLACEHOLDER_DESCRIPTIONS.some(
          (p) => lower === p || lower.startsWith(p),
        )
      ) {
        errors.push(
          "metadata.description still contains a starter placeholder; describe what your Pocket does.",
        );
      }
    }
  }

  if (isV2) {
    validateV2ManifestBody(manifest, errors);
  } else {
    checkNoUnknownKeys(
      manifest,
      new Set([
        "apiVersion",
        "kind",
        "metadata",
        "runtime",
        "web",
        "storage",
        "previewApis",
        "runtimeVariables",
        "snapshot",
        "sources",
      ]),
      "pocket.yaml",
      errors,
    );

    // runtime
    const rt = manifest.runtime;
    if (!rt || typeof rt !== "object" || Array.isArray(rt)) {
      errors.push("runtime must be an object.");
    } else {
      checkNoUnknownKeys(
        rt,
        new Set(["image", "architectures"]),
        "runtime",
        errors,
      );
      if (typeof rt.image !== "string" || !IMAGE_RE.test(rt.image)) {
        errors.push(
          "runtime.image must be a valid non-empty image reference without spaces or leading '-'.",
        );
      }
      validateArchitectures(rt.architectures, "runtime.architectures", errors);
    }

    // web
    const web = manifest.web;
    if (!web || typeof web !== "object" || Array.isArray(web)) {
      errors.push("web must be an object.");
    } else {
      checkNoUnknownKeys(web, new Set(["port", "healthcheck"]), "web", errors);
      if (!Number.isInteger(web.port) || web.port < 1 || web.port > 65535) {
        errors.push("web.port must be an integer between 1 and 65535.");
      }
      if (
        typeof web.healthcheck !== "string" ||
        !HEALTHCHECK_RE.test(web.healthcheck)
      ) {
        errors.push(
          "web.healthcheck must be an absolute path like '/health' with no query string or spaces.",
        );
      }
    }

    // storage
    const storage = manifest.storage;
    if (!storage || typeof storage !== "object" || Array.isArray(storage)) {
      errors.push("storage must be an object.");
    } else {
      checkNoUnknownKeys(storage, new Set(["name", "path"]), "storage", errors);
      if (
        typeof storage.name !== "string" ||
        !ID_RE.test(storage.name) ||
        storage.name.length > 63
      ) {
        errors.push(
          "storage.name must be a lowercase alphanumeric slug with single hyphens (max 63 chars).",
        );
      }
      if (
        typeof storage.path !== "string" ||
        !STORAGE_PATH_RE.test(storage.path)
      ) {
        errors.push(
          "storage.path must be a clean absolute container path like '/data'.",
        );
      }
    }
  }

  // previewApis (optional)
  if (manifest.previewApis !== undefined) {
    if (!Array.isArray(manifest.previewApis)) {
      errors.push("previewApis must be an array.");
    } else {
      if (manifest.previewApis.length > 16) {
        errors.push("previewApis supports at most 16 entries.");
      }
      const hosts = new Set();
      manifest.previewApis.forEach((api, idx) => {
        const scope = `previewApis[${idx}]`;
        if (!api || typeof api !== "object" || Array.isArray(api)) {
          errors.push(`${scope} must be an object.`);
          return;
        }
        checkNoUnknownKeys(
          api,
          new Set(["host", "name", "purpose"]),
          scope,
          errors,
        );
        if (
          typeof api.host !== "string" ||
          api.host.length > 253 ||
          !PREVIEW_HOST_RE.test(api.host)
        ) {
          errors.push(
            `${scope}.host must be a lowercase public hostname (no schemes, ports, paths, or private TLDs).`,
          );
        } else if (hosts.has(api.host)) {
          errors.push(`${scope}.host '${api.host}' is duplicated.`);
        } else {
          hosts.add(api.host);
        }
        checkDisplayLine(api.name, 80, `${scope}.name`, errors);
        checkDisplayLine(api.purpose, 240, `${scope}.purpose`, errors);
      });
    }
  }

  // runtimeVariables (optional)
  if (manifest.runtimeVariables !== undefined) {
    if (!Array.isArray(manifest.runtimeVariables)) {
      errors.push("runtimeVariables must be an array.");
    } else {
      if (manifest.runtimeVariables.length > 32) {
        errors.push("runtimeVariables supports at most 32 entries.");
      }
      const names = new Set();
      manifest.runtimeVariables.forEach((v, idx) => {
        const scope = `runtimeVariables[${idx}]`;
        if (!v || typeof v !== "object" || Array.isArray(v)) {
          errors.push(`${scope} must be an object.`);
          return;
        }
        checkNoUnknownKeys(
          v,
          new Set(["name", "kind", "purpose", "required", "autoGenerate"]),
          scope,
          errors,
        );
        if (
          typeof v.name !== "string" ||
          v.name.length > 128 ||
          !ENV_NAME_RE.test(v.name)
        ) {
          errors.push(
            `${scope}.name must be a valid non-reserved environment variable name.`,
          );
        } else if (names.has(v.name)) {
          errors.push(`${scope}.name '${v.name}' is duplicated.`);
        } else {
          names.add(v.name);
        }
        if (v.kind !== "secret" && v.kind !== "plain") {
          errors.push(`${scope}.kind must be 'secret' or 'plain'.`);
        }
        checkDisplayLine(v.purpose, 240, `${scope}.purpose`, errors);
        if (v.required !== undefined && typeof v.required !== "boolean") {
          errors.push(`${scope}.required must be a boolean.`);
        }
        if (
          v.autoGenerate !== undefined &&
          typeof v.autoGenerate !== "boolean"
        ) {
          errors.push(`${scope}.autoGenerate must be a boolean.`);
        } else if (v.autoGenerate === true && v.kind !== "secret") {
          errors.push(
            `${scope}.autoGenerate is only supported for kind: secret.`,
          );
        }
      });
    }
  }

  // snapshot (optional)
  if (manifest.snapshot !== undefined) {
    const snap = manifest.snapshot;
    if (!snap || typeof snap !== "object" || Array.isArray(snap)) {
      errors.push("snapshot must be an object.");
    } else {
      checkNoUnknownKeys(snap, new Set(["include"]), "snapshot", errors);
      if (snap.include !== undefined) {
        if (!Array.isArray(snap.include)) {
          errors.push("snapshot.include must be an array.");
        } else {
          if (snap.include.length > 32) {
            errors.push("snapshot.include supports at most 32 entries.");
          }
          const seen = new Set();
          snap.include.forEach((raw, idx) => {
            const scope = `snapshot.include[${idx}]`;
            if (typeof raw !== "string" || raw.trim().length === 0) {
              errors.push(`${scope} must be a non-empty relative path.`);
              return;
            }
            const normalized = raw.replace(/\/\*\*$/, "").replace(/\/+$/, "");
            if (
              normalized.length === 0 ||
              normalized.length > 240 ||
              normalized.startsWith("/") ||
              normalized.includes("\\") ||
              normalized.includes(":") ||
              normalized.includes("*") ||
              normalized.includes("?") ||
              /[\s\u0000-\u001f]/.test(normalized)
            ) {
              errors.push(
                `${scope} must be a safe relative path (optional trailing '/**').`,
              );
              return;
            }
            const segs = normalized.split("/");
            if (segs.some((s) => s === "" || s === "." || s === "..")) {
              errors.push(
                `${scope} must not contain empty, '.', or '..' segments.`,
              );
              return;
            }
            const forbiddenDirs = new Set([
              ...EXCLUDED_DIRS,
              ".ssh",
              ".aws",
              ".gnupg",
              ".kube",
              ".docker",
              ".npmrc",
              ".netrc",
              ".pypirc",
            ]);
            for (const seg of segs) {
              const lower = seg.toLowerCase();
              if (
                forbiddenDirs.has(lower) ||
                FORBIDDEN_CREDENTIAL_NAMES.has(lower) ||
                lower === ".env" ||
                (lower.startsWith(".env.") &&
                  lower !== ".env.defaults" &&
                  lower !== ".env.example") ||
                FORBIDDEN_CREDENTIAL_EXTS.has(path.extname(lower))
              ) {
                errors.push(
                  `${scope} cannot include forbidden path component '${seg}'.`,
                );
                return;
              }
            }
            if (seen.has(normalized)) {
              errors.push(`${scope} '${raw}' is duplicated.`);
            } else {
              seen.add(normalized);
            }
          });
        }
      }
    }
  }

  // sources (optional)
  if (manifest.sources !== undefined) {
    validateSources(manifest.sources, errors);
  }

  return { ok: errors.length === 0, errors, manifest };
}

// ---------------------------------------------------------------------------
// Strict Containerfile security audit
// ---------------------------------------------------------------------------

export function validateContainerfile(text) {
  const errors = [];
  if (typeof text !== "string" || text.trim().length === 0) {
    return { ok: false, errors: ["Containerfile must be non-empty."] };
  }
  if (Buffer.byteLength(text, "utf8") > MAX_ROOT_CONFIG_BYTES) {
    errors.push("Containerfile exceeds the 128 KiB size limit.");
  }
  if (text.includes(PLACEHOLDER_CONTAINERFILE_MARKER)) {
    errors.push(
      "Containerfile is still the unadapted Pockets placeholder; adapt it for your app and remove '# POCKETS-PLACEHOLDER-CONTAINERFILE'.",
    );
  }

  // Join backslash-continued lines for instruction inspection.
  // In Containerfile/Dockerfile syntax, `#` comment lines inside a backslash
  // continuation are ignored without breaking the continuation.
  const logicalLines = [];
  let buf = "";
  for (const rawLine of text.replace(/\r\n/g, "\n").split("\n")) {
    const trimmed = rawLine.trim();
    if (trimmed.startsWith("#")) {
      continue;
    }
    if (trimmed === "") {
      if (buf) {
        logicalLines.push(buf.trim());
        buf = "";
      }
      continue;
    }
    if (trimmed.endsWith("\\")) {
      buf += `${trimmed.slice(0, -1)} `;
    } else {
      logicalLines.push((buf + trimmed).trim());
      buf = "";
    }
  }
  if (buf) logicalLines.push(buf.trim());

  let fromCount = 0;
  let lastUser = null;

  for (const line of logicalLines) {
    const match = /^([A-Za-z]+)\s+(.*)$/.exec(line);
    if (!match) continue;
    const instr = match[1].toUpperCase();
    const args = match[2].trim();

    if (instr === "FROM") {
      fromCount++;
      lastUser = null; // New stage resets active user.
    } else if (instr === "USER") {
      const userSpec = args.split(/\s+/)[0] ?? "";
      lastUser = userSpec;
    } else if (instr === "ADD") {
      if (/\bhttps?:\/\//i.test(args)) {
        errors.push(
          "Containerfile must not use 'ADD http(s)://...' to fetch unverified remote URLs during build.",
        );
      }
    } else if (instr === "RUN") {
      if (
        /\b(?:curl|wget)\b[^]*\|\s*(?:\/(?:usr\/)?bin\/)?(?:ba|z|da)?sh\b/i.test(
          args,
        )
      ) {
        errors.push(
          "Containerfile must not pipe curl/wget directly into a shell in RUN instructions.",
        );
      }
      if (/\b(?:docker|podman)\.sock\b/i.test(args)) {
        errors.push(
          "Containerfile must not reference container engine sockets.",
        );
      }
      if (/--privileged\b/i.test(args)) {
        errors.push("Containerfile must not use --privileged.");
      }
    } else if (instr === "ENV") {
      const secretAssignRe =
        /\b([A-Z0-9_]*(?:API_KEY|SECRET|TOKEN|PASSWORD|PRIVATE_KEY)[A-Z0-9_]*)\s*(?:=|\s+)\s*([^\s]+)/gi;
      let secretAssign;
      while ((secretAssign = secretAssignRe.exec(args)) !== null) {
        const val = secretAssign[2].replace(/^["']|["']$/g, "");
        if (val !== "" && !val.startsWith("$")) {
          errors.push(
            `Containerfile ENV '${secretAssign[1]}' appears to hardcode a credential; declare it under runtimeVariables instead.`,
          );
        }
      }
    }
  }

  if (fromCount === 0) {
    errors.push("Containerfile must contain at least one FROM instruction.");
  }
  if (!lastUser) {
    errors.push(
      "Containerfile must end its final stage with a non-root USER instruction (for example, 'USER node').",
    );
  } else {
    const userPart = lastUser.split(":")[0].toLowerCase();
    const isNumericZero = /^\d+$/.test(userPart) && Number(userPart) === 0;
    if (userPart === "root" || isNumericZero || userPart.includes("$")) {
      errors.push(
        "Containerfile final USER must be an explicit non-root user (found root/0 or variable).",
      );
    }
  }

  return { ok: errors.length === 0, errors };
}

// ---------------------------------------------------------------------------
// Strict Compose file security audit for v1alpha2 Hub submissions
// ---------------------------------------------------------------------------

const SENSITIVE_ENV_SUFFIXES = [
  "PASSWORD",
  "PASSWD",
  "SECRET",
  "SECRET_KEY",
  "TOKEN",
  "API_KEY",
  "APIKEY",
  "PRIVATE_KEY",
  "ACCESS_KEY",
];

function isSensitiveEnvKey(key) {
  const upper = key.trim().toUpperCase().replace(/-/g, "_");
  return SENSITIVE_ENV_SUFFIXES.some(
    (suffix) => upper === suffix || upper.endsWith(`_${suffix}`),
  );
}

function isSafeSecretRef(value) {
  const trimmed = value.trim();
  if (trimmed === "") return true;
  if (trimmed.startsWith("$")) {
    const ref = trimmed.slice(1);
    let name;
    if (ref.startsWith("{") && ref.endsWith("}")) {
      const inner = ref.slice(1, -1);
      if (inner.includes("}")) return false;
      const qIdx = inner.indexOf("?");
      if (qIdx !== -1) {
        const lhs = inner.slice(0, qIdx);
        name = lhs.endsWith(":") ? lhs.slice(0, -1) : lhs;
      } else if (inner.endsWith(":-")) {
        name = inner.slice(0, -2);
      } else if (inner.endsWith("-")) {
        name = inner.slice(0, -1);
      } else {
        name = inner;
      }
    } else {
      name = ref;
    }
    if (/^[A-Za-z_][A-Za-z0-9_]*$/.test(name)) {
      return true;
    }
  }
  return false;
}

// Inspect the parsed service environments, including YAML merges, rather
// than treating shell scripts or commented examples as configuration.
function findInlineSecretKeysInCompose(text) {
  const doc = parseDocument(text, { merge: true, logLevel: "silent" });
  if (doc.errors.length || doc.warnings.length) {
    throw new Error("Invalid or unsupported Compose YAML");
  }
  const root = doc.toJS({ mapAsMap: true, maxAliasCount: 100 });
  if (!(root instanceof Map)) throw new Error("Expected a mapping");
  const services = root.get("services");
  if (services == null) return []; // An override may omit services.
  if (!(services instanceof Map))
    throw new Error("Expected a services mapping");

  const flagged = new Set();
  function inspect(key, value) {
    if (typeof key !== "string") throw new Error("Invalid environment key");
    if (value == null || !isSensitiveEnvKey(key)) return;
    if (typeof value !== "string" || !isSafeSecretRef(value)) {
      flagged.add(key.trim());
    }
  }

  for (const service of services.values()) {
    if (service == null) continue;
    if (!(service instanceof Map))
      throw new Error("Expected a service mapping");
    const env = service.get("environment");
    if (env == null) continue;
    if (env instanceof Map) {
      for (const [key, value] of env) inspect(key, value);
    } else if (Array.isArray(env)) {
      for (const item of env) {
        if (typeof item !== "string")
          throw new Error("Invalid environment item");
        const eq = item.indexOf("=");
        if (eq !== -1) inspect(item.slice(0, eq), item.slice(eq + 1));
      }
    } else {
      throw new Error("Expected an environment mapping or list");
    }
  }
  return [...flagged].sort();
}

export function validateComposeFile(text, label = "compose.yaml") {
  const errors = [];
  if (typeof text !== "string" || text.trim().length === 0) {
    return { ok: false, errors: [`${label} must be non-empty.`] };
  }
  if (Buffer.byteLength(text, "utf8") > MAX_ROOT_CONFIG_BYTES) {
    return { ok: false, errors: [`${label} exceeds the 128 KiB size limit.`] };
  }
  // Parser diagnostics may include the source line and a credential. Never
  // echo them, or send offending lines on to the directive checks below.
  let keys;
  try {
    keys = findInlineSecretKeysInCompose(text);
  } catch {
    return {
      ok: false,
      errors: [
        `${label}: invalid or unsupported Compose YAML. Check the service and environment declarations.`,
      ],
    };
  }
  if (keys.length) {
    return {
      ok: false,
      errors: [
        `${label}: possible inline secrets in ${keys.join(", ")}. Use a variable reference such as \${DB_PASSWORD} or \${DB_PASSWORD:-} and declare it as a secret under runtimeVariables in pocket.yaml.`,
      ],
    };
  }
  if (text.includes("# POCKETS-WRAPPER-PLACEHOLDER")) {
    errors.push(
      `${label}: still contains the unadapted # POCKETS-WRAPPER-PLACEHOLDER header.`,
    );
  }

  const lines = text.replace(/\r\n/g, "\n").split("\n");
  for (let i = 0; i < lines.length; i++) {
    const cleaned = stripYamlComment(lines[i]).trim();
    if (!cleaned) continue;
    const lineNo = i + 1;

    if (/^privileged\s*:\s*true\b/i.test(cleaned)) {
      errors.push(
        `${label}:${lineNo}: 'privileged: true' is forbidden in Hub Pockets.`,
      );
    }
    if (
      /^(?:pid|ipc|uts|userns_mode|cgroup|cgroup_parent|network_mode)\s*:/i.test(
        cleaned,
      )
    ) {
      errors.push(
        `${label}:${lineNo}: host/namespace directive (${cleaned}) is forbidden.`,
      );
    }
    if (
      /^(?:devices|extra_hosts|volumes_from|secrets|security_opt)\s*:/i.test(
        cleaned,
      )
    ) {
      errors.push(
        `${label}:${lineNo}: disallowed Compose directive (${cleaned}) is forbidden in Hub Pockets.`,
      );
    }
    if (/(?:docker|podman)\.sock\b/i.test(cleaned)) {
      errors.push(
        `${label}:${lineNo}: mounting container engine sockets is forbidden.`,
      );
    }
    if (/(?:seccomp|apparmor)\s*[:=]\s*unconfined\b/i.test(cleaned)) {
      errors.push(
        `${label}:${lineNo}: disabling seccomp/apparmor is forbidden.`,
      );
    }
    if (
      /^-\s*["']?(?:\/|~\/|\.\.?\/|\$)[^:]*:/.test(cleaned) ||
      /^type\s*:\s*["']?bind["']?\b/i.test(cleaned)
    ) {
      errors.push(
        `${label}:${lineNo}: raw host bind mounts (${cleaned}) are forbidden in Hub submissions; use named volumes or externalFolderBindings.`,
      );
    }
    const capInline = /^cap_add\s*:\s*\[([^\]]*)\]/i.exec(cleaned);
    if (capInline) {
      for (const rawCap of capInline[1].split(",")) {
        const cap = rawCap
          .trim()
          .replace(/^["']|["']$/g, "")
          .toUpperCase()
          .replace(/^CAP_/, "");
        if (cap && !ALLOWED_CAPABILITIES.has(cap)) {
          errors.push(
            `${label}:${lineNo}: disallowed capability '${cap}' in cap_add.`,
          );
        }
      }
    }
  }

  // Also check multi-line `cap_add:` blocks.
  for (let i = 0; i < lines.length; i++) {
    const cleaned = stripYamlComment(lines[i]);
    const trimmed = cleaned.trim();
    if (/^cap_add\s*:\s*$/.test(trimmed)) {
      const baseIndent = cleaned.length - cleaned.trimStart().length;
      for (let j = i + 1; j < lines.length; j++) {
        const nextClean = stripYamlComment(lines[j]);
        const nextTrim = nextClean.trim();
        if (!nextTrim) continue;
        const nextIndent = nextClean.length - nextClean.trimStart().length;
        if (nextIndent <= baseIndent) break;
        const m = /^-\s*["']?([A-Za-z0-9_]+)["']?$/.exec(nextTrim);
        if (m) {
          const cap = m[1].toUpperCase().replace(/^CAP_/, "");
          if (!ALLOWED_CAPABILITIES.has(cap)) {
            errors.push(
              `${label}:${j + 1}: disallowed capability '${cap}' in cap_add.`,
            );
          }
        }
      }
    }
  }

  return { ok: errors.length === 0, errors };
}

function manifestRequiresRootContainerfile(manifest) {
  if (!manifest || manifest.apiVersion !== "pockets.dev/v1alpha2") {
    return true;
  }
  if (manifest.compose) {
    return false;
  }
  const svcs = manifest.services;
  if (svcs && typeof svcs === "object") {
    return Object.values(svcs).some(
      (s) =>
        s &&
        typeof s === "object" &&
        s.build !== undefined &&
        (!s.build.context || s.build.context === "."),
    );
  }
  return false;
}

// ---------------------------------------------------------------------------
// File tree hygiene audit (shared by GitHub tree & local directory checks)
// ---------------------------------------------------------------------------

export function validateTreeEntries(entries) {
  const errors = [];
  let count = 0;
  let totalBytes = 0;
  let hasReadme = false;
  let hasLicense = false;

  for (const entry of entries) {
    const rel = entry.path.replace(/\\/g, "/").replace(/^\.\//, "");
    const parts = rel.split("/");
    if (parts.some((p) => EXCLUDED_DIRS.has(p))) continue;

    if (entry.isSymlink) {
      errors.push(
        `Repository contains symbolic link '${rel}' (Pockets rejects symlinks).`,
      );
      continue;
    }

    const base = parts[parts.length - 1];
    const baseLower = base.toLowerCase();
    if (parts.length === 1) {
      if (
        baseLower === "pockets_readme.md" ||
        baseLower === "readme.md" ||
        baseLower === "readme"
      ) {
        hasReadme = true;
      }
      if (
        baseLower === "license" ||
        baseLower === "license.md" ||
        baseLower === "license.txt"
      ) {
        hasLicense = true;
      }
    }

    if (FORBIDDEN_CREDENTIAL_NAMES.has(baseLower)) {
      errors.push(
        `Repository commits secret/credential file '${rel}'. Remove it before submitting.`,
      );
    }
    const ext = path.extname(baseLower);
    if (FORBIDDEN_CREDENTIAL_EXTS.has(ext)) {
      errors.push(
        `Repository commits private key/certificate '${rel}'. Remove it before submitting.`,
      );
    }

    if (entry.size > MAX_FILE_BYTES) {
      errors.push(
        `File '${rel}' exceeds Pockets' 5 MiB per-file snapshot limit.`,
      );
    }
    count++;
    totalBytes += entry.size;
  }

  if (count > MAX_SNAPSHOT_FILES) {
    errors.push(
      `Repository contains ${count} files (exceeds Pockets' 2,000 file limit).`,
    );
  }
  if (totalBytes > MAX_TOTAL_BYTES) {
    errors.push(`Repository exceeds Pockets' 50 MiB total snapshot limit.`);
  }
  if (!hasReadme) {
    errors.push(
      "Repository must include a root POCKETS_README.md or README.md.",
    );
  }
  if (!hasLicense) {
    errors.push("Repository must include a root LICENSE file.");
  }

  return { ok: errors.length === 0, errors };
}

// ---------------------------------------------------------------------------
// Catalog JSON & PR diff validation
// ---------------------------------------------------------------------------

export function validateCatalogStructure(
  rawBytes,
  baseRawBytes = null,
  options = {},
) {
  const errors = [];
  if (rawBytes.length > MAX_CATALOG_BYTES) {
    return {
      ok: false,
      errors: ["catalog.json exceeds the 512 KiB maximum size."],
      catalog: null,
    };
  }
  let catalog;
  try {
    catalog = JSON.parse(rawBytes.toString("utf8"));
  } catch (err) {
    return {
      ok: false,
      errors: [`catalog.json is not valid JSON: ${err.message}`],
      catalog: null,
    };
  }

  if (!catalog || typeof catalog !== "object" || Array.isArray(catalog)) {
    return {
      ok: false,
      errors: ["catalog.json root must be a JSON object."],
      catalog: null,
    };
  }
  checkNoUnknownKeys(
    catalog,
    new Set(["version", "pockets"]),
    "catalog.json",
    errors,
  );
  if (catalog.version !== 1) {
    errors.push("catalog.json 'version' must be 1.");
  }
  if (!Array.isArray(catalog.pockets)) {
    errors.push("catalog.json 'pockets' must be an array.");
    return { ok: false, errors, catalog: null };
  }
  if (catalog.pockets.length > MAX_CATALOG_ENTRIES) {
    errors.push(
      `catalog.json supports at most ${MAX_CATALOG_ENTRIES} entries.`,
    );
  }

  const seenRepos = new Set();
  catalog.pockets.forEach((entry, idx) => {
    const scope = `pockets[${idx}]`;
    if (!entry || typeof entry !== "object" || Array.isArray(entry)) {
      errors.push(`${scope} must be an object.`);
      return;
    }
    checkNoUnknownKeys(entry, ALLOWED_CATALOG_ENTRY_KEYS, scope, errors);
    if (
      typeof entry.repo !== "string" ||
      !REPO_SLUG_RE.test(entry.repo) ||
      entry.repo.includes("..")
    ) {
      errors.push(`${scope}.repo must be a valid GitHub 'owner/repo' slug.`);
    }
    if (entry.branch !== undefined && !isValidBranchRef(entry.branch)) {
      errors.push(
        `${scope}.branch must be a valid Git branch name (for example, 'pockets' or 'feature/pockets').`,
      );
    }
    if (
      typeof entry.repo === "string" &&
      REPO_SLUG_RE.test(entry.repo) &&
      !entry.repo.includes("..") &&
      (entry.branch === undefined || isValidBranchRef(entry.branch))
    ) {
      const key = catalogEntryKey(entry);
      if (seenRepos.has(key)) {
        const display = entry.branch
          ? `${entry.repo}@${entry.branch}`
          : entry.repo;
        errors.push(
          `${scope}.repo '${display}' is duplicated in catalog.json.`,
        );
      }
      seenRepos.add(key);
    }
    if (entry.name !== undefined) {
      checkDisplayLine(entry.name, 80, `${scope}.name`, errors);
    }
    if (entry.description !== undefined) {
      checkDisplayLine(entry.description, 240, `${scope}.description`, errors);
    }
    if (entry.verified !== undefined && typeof entry.verified !== "boolean") {
      errors.push(`${scope}.verified must be a boolean.`);
    }
  });

  // PR diff guard: prevent non-maintainers from self-assigning `verified: true`.
  if (baseRawBytes && !options.allowVerifiedChange) {
    let baseCatalog = null;
    try {
      baseCatalog = JSON.parse(baseRawBytes.toString("utf8"));
    } catch {
      baseCatalog = null;
    }
    const baseVerified = new Map();
    if (baseCatalog && Array.isArray(baseCatalog.pockets)) {
      for (const entry of baseCatalog.pockets) {
        if (entry && typeof entry.repo === "string") {
          baseVerified.set(catalogEntryKey(entry), entry.verified === true);
        }
      }
    }
    for (const entry of catalog.pockets) {
      if (!entry || typeof entry.repo !== "string") continue;
      const wasVerified = baseVerified.get(catalogEntryKey(entry)) === true;
      if (entry.verified === true && !wasVerified) {
        errors.push(
          `${entry.repo}: community submissions must set "verified": false (only maintainers grant Verified status).`,
        );
      }
    }
  }

  return { ok: errors.length === 0, errors, catalog };
}

// ---------------------------------------------------------------------------
// Remote GitHub repository validator
// ---------------------------------------------------------------------------

async function githubFetch(url, headers = {}) {
  const token = process.env.GITHUB_TOKEN;
  const reqHeaders = {
    "User-Agent": "pockets-hub-validator/1",
    ...headers,
  };
  if (token) {
    reqHeaders.Authorization = `Bearer ${token}`;
  }
  return fetch(url, {
    headers: reqHeaders,
    signal: AbortSignal.timeout(15_000),
  });
}

export async function validateRemoteRepo(entry) {
  const errors = [];
  const slug = entry.repo;
  const repoRes = await githubFetch(`https://api.github.com/repos/${slug}`, {
    Accept: "application/vnd.github+json",
  });
  if (repoRes.status === 404) {
    return {
      ok: false,
      errors: [`${slug}: repository not found or private.`],
      manifestId: null,
    };
  }
  if (!repoRes.ok) {
    return {
      ok: false,
      errors: [`${slug}: GitHub API returned HTTP ${repoRes.status}.`],
      manifestId: null,
    };
  }
  const meta = await repoRes.json();
  if (meta.private) errors.push(`${slug}: repository must be public.`);
  if (meta.archived)
    errors.push(`${slug}: archived repositories cannot be listed.`);
  if (meta.disabled)
    errors.push(`${slug}: disabled repositories cannot be listed.`);

  const explicitBranch =
    typeof entry.branch === "string" && entry.branch.length > 0
      ? entry.branch
      : null;
  const label = explicitBranch ? `${slug}@${explicitBranch}` : slug;

  const fail = (message) => ({
    ok: false,
    errors: [...errors, `${label}: ${message}`],
    manifestId: null,
  });
  const api = `https://api.github.com/repos/${slug}`;
  const latest = await githubFetch(`${api}/releases/latest`);
  if (!latest.ok) {
    return fail(
      latest.status === 404
        ? "Publish a stable GitHub release before submitting. A tag alone is insufficient."
        : `Could not check the latest release (HTTP ${latest.status}).`,
    );
  }
  const release = await latest.json();
  const tag = release.tag_name;
  if (
    release.draft !== false ||
    release.prerelease !== false ||
    !isValidBranchRef(tag) ||
    tag.includes("/")
  ) {
    return fail(
      "Expected a published stable release tagged with the Pocket version.",
    );
  }
  // Resolve once, including annotated tags. Audit every file at the same commit.
  const commit = await githubFetch(`${api}/commits/refs/tags/${tag}`);
  const treeRef = commit.ok && (await commit.json()).sha;
  if (!/^[a-f0-9]{40}$/.test(treeRef))
    return fail(`Cannot resolve release tag ${tag}.`);
  const branch = explicitBranch || meta.default_branch;
  if (!branch) return fail("Missing default branch.");
  const compare = await githubFetch(
    `${api}/compare/${treeRef}...${encodeURIComponent(branch)}?per_page=1`,
  );
  if (!compare.ok) {
    return fail(
      `Could not compare release ${tag} with branch '${branch}' (HTTP ${compare.status}).`,
    );
  }
  if (!["ahead", "identical"].includes((await compare.json()).status)) {
    return fail(`Release ${tag} must be on branch '${branch}'.`);
  }
  const rawBase = `https://raw.githubusercontent.com/${slug}/${treeRef}`;

  const [manifestRes, cfRes, treeRes] = await Promise.all([
    githubFetch(`${rawBase}/pocket.yaml`),
    githubFetch(`${rawBase}/Containerfile`),
    githubFetch(
      `https://api.github.com/repos/${slug}/git/trees/${treeRef}?recursive=1`,
      {
        Accept: "application/vnd.github+json",
      },
    ),
  ]);

  let manifestId = null;
  let parsedManifest = null;
  if (!manifestRes.ok) {
    errors.push(
      `${slug}: missing root pocket.yaml (HTTP ${manifestRes.status}).`,
    );
  } else {
    const read = await readResponseTextBounded(
      manifestRes,
      MAX_ROOT_CONFIG_BYTES,
      `${slug}: pocket.yaml`,
    );
    if (read.error) {
      errors.push(read.error);
    } else {
      const res = validatePocketManifest(read.text);
      if (!res.ok) {
        errors.push(...res.errors.map((e) => `${slug}: ${e}`));
      } else {
        parsedManifest = res.manifest;
        manifestId = res.manifest.metadata.id;
        const version = res.manifest.metadata.version;
        const bareVersion = version.startsWith("v")
          ? version.slice(1)
          : version;
        if (
          tag !== version &&
          tag !== `v${bareVersion}` &&
          tag !== `pocket-v${bareVersion}`
        ) {
          errors.push(
            `${label}: release tag ${tag} must match metadata.version ${version} (optional v or pocket-v prefix).`,
          );
        }
      }
    }
  }

  const requiresCf = manifestRequiresRootContainerfile(parsedManifest);
  if (!cfRes.ok) {
    if (requiresCf) {
      errors.push(
        `${slug}: missing root Containerfile (HTTP ${cfRes.status}).`,
      );
    }
  } else {
    const read = await readResponseTextBounded(
      cfRes,
      MAX_ROOT_CONFIG_BYTES,
      `${slug}: Containerfile`,
    );
    if (read.error) {
      errors.push(read.error);
    } else {
      const cf = validateContainerfile(read.text);
      if (!cf.ok) {
        errors.push(...cf.errors.map((e) => `${slug}: ${e}`));
      }
    }
  }

  if (
    parsedManifest?.apiVersion === "pockets.dev/v1alpha2" &&
    parsedManifest.compose
  ) {
    const composePaths = [
      parsedManifest.compose.file,
      ...(parsedManifest.compose.overrideFiles ?? []),
    ];
    for (const relPath of composePaths) {
      const composeRes = await githubFetch(`${rawBase}/${relPath}`);
      if (!composeRes.ok) {
        errors.push(
          `${slug}: missing Compose file '${relPath}' (HTTP ${composeRes.status}).`,
        );
      } else {
        const read = await readResponseTextBounded(
          composeRes,
          MAX_ROOT_CONFIG_BYTES,
          `${slug}: ${relPath}`,
        );
        if (read.error) {
          errors.push(read.error);
        } else {
          const audit = validateComposeFile(read.text, relPath);
          if (!audit.ok) {
            errors.push(...audit.errors.map((e) => `${slug}: ${e}`));
          }
        }
      }
    }
  }

  if (treeRes.ok) {
    const treeJson = await treeRes.json();
    if (treeJson.truncated) {
      errors.push(
        `${slug}: repository tree is too large for Pockets snapshot limits.`,
      );
    } else if (!Array.isArray(treeJson.tree)) {
      errors.push(`${slug}: GitHub returned an invalid repository tree.`);
    } else {
      const normalized = treeJson.tree
        .filter((node) => node.type === "blob")
        .map((node) => ({
          path: node.path,
          size: node.size ?? 0,
          isSymlink: node.mode === "120000",
        }));
      const treeCheck = validateTreeEntries(normalized);
      if (!treeCheck.ok) {
        errors.push(...treeCheck.errors.map((e) => `${slug}: ${e}`));
      }
    }
  } else {
    errors.push(
      `${slug}: could not inspect repository tree (HTTP ${treeRes.status}).`,
    );
  }

  return { ok: errors.length === 0, errors, manifestId };
}

// ---------------------------------------------------------------------------
// Local directory validation mode (--local <dir>)
// ---------------------------------------------------------------------------

const MAX_WALK_DEPTH = 16;

async function readResponseTextBounded(res, maxBytes, label) {
  const lenHeader = res.headers?.get?.("content-length");
  if (lenHeader && Number(lenHeader) > maxBytes) {
    return {
      error: `${label} exceeds the ${Math.round(maxBytes / 1024)} KiB size limit.`,
    };
  }
  if (!res.body || typeof res.body.getReader !== "function") {
    const text = await res.text();
    if (Buffer.byteLength(text, "utf8") > maxBytes) {
      return {
        error: `${label} exceeds the ${Math.round(maxBytes / 1024)} KiB size limit.`,
      };
    }
    return { text };
  }
  const reader = res.body.getReader();
  const chunks = [];
  let total = 0;
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      total += value.byteLength;
      if (total > maxBytes) {
        await reader.cancel().catch(() => {});
        return {
          error: `${label} exceeds the ${Math.round(maxBytes / 1024)} KiB size limit.`,
        };
      }
      chunks.push(Buffer.from(value));
    }
  } finally {
    reader.releaseLock();
  }
  return { text: Buffer.concat(chunks, total).toString("utf8") };
}

function readBoundedRegularFile(filePath, label, rootDir = null) {
  if (rootDir) {
    const cleanRel = path.relative(rootDir, filePath).replace(/\\/g, "/");
    if (!cleanRel || cleanRel.startsWith("..") || path.isAbsolute(cleanRel)) {
      return { error: `${label} escapes the Pocket folder.` };
    }
    let cur = rootDir;
    const parts = cleanRel.split("/");
    for (let i = 0; i < parts.length; i++) {
      const seg = parts[i];
      if (
        i + 1 < parts.length &&
        (seg.startsWith(".") || EXCLUDED_DIRS.has(seg))
      ) {
        return {
          error: `${label} cannot traverse hidden or excluded directory '${seg}'.`,
        };
      }
      cur = path.join(cur, seg);
      let st;
      try {
        st = fs.lstatSync(cur);
      } catch {
        return { missing: true };
      }
      if (st.isSymbolicLink()) {
        return {
          error: `${label} must not traverse or point to a symbolic link.`,
        };
      }
    }
  }
  let stat;
  try {
    stat = fs.lstatSync(filePath);
  } catch {
    return { missing: true };
  }
  if (stat.isSymbolicLink() || !stat.isFile()) {
    return {
      error: `${label} must be a regular file (not a symbolic link or directory).`,
    };
  }
  if (stat.size > MAX_ROOT_CONFIG_BYTES) {
    return { error: `${label} exceeds the 128 KiB size limit.` };
  }
  if (rootDir) {
    const realRoot = fs.realpathSync(rootDir);
    const realLeaf = fs.realpathSync(filePath);
    if (realLeaf !== realRoot && !realLeaf.startsWith(realRoot + path.sep)) {
      return { error: `${label} escapes the Pocket folder.` };
    }
  }
  return { content: fs.readFileSync(filePath, "utf8") };
}

function walkLocalDir(root, dir = root, out = [], depth = 0) {
  if (depth > MAX_WALK_DEPTH) {
    return out;
  }
  for (const dirent of fs.readdirSync(dir, { withFileTypes: true })) {
    if (EXCLUDED_DIRS.has(dirent.name)) continue;
    const full = path.join(dir, dirent.name);
    const rel = path.relative(root, full).replace(/\\/g, "/");
    if (dirent.isSymbolicLink()) {
      out.push({ path: rel, size: 0, isSymlink: true });
    } else if (dirent.isDirectory()) {
      walkLocalDir(root, full, out, depth + 1);
    } else if (dirent.isFile()) {
      const stat = fs.lstatSync(full);
      out.push({ path: rel, size: stat.size, isSymlink: false });
    }
  }
  return out;
}

export function validateLocalPocketDir(dir) {
  const errors = [];
  const manifestPath = path.join(dir, "pocket.yaml");
  const cfPath = path.join(dir, "Containerfile");

  let parsedManifest = null;
  const manifestFile = readBoundedRegularFile(manifestPath, "pocket.yaml");
  if (manifestFile.missing) {
    errors.push("Missing root pocket.yaml.");
  } else if (manifestFile.error) {
    errors.push(manifestFile.error);
  } else {
    const res = validatePocketManifest(manifestFile.content);
    errors.push(...res.errors);
    if (res.ok) {
      parsedManifest = res.manifest;
    }
  }

  const requiresCf = manifestRequiresRootContainerfile(parsedManifest);
  const cfFile = readBoundedRegularFile(cfPath, "Containerfile");
  if (cfFile.missing) {
    if (requiresCf) {
      errors.push("Missing root Containerfile.");
    }
  } else if (cfFile.error) {
    errors.push(cfFile.error);
  } else {
    const res = validateContainerfile(cfFile.content);
    errors.push(...res.errors);
  }

  if (
    parsedManifest?.apiVersion === "pockets.dev/v1alpha2" &&
    parsedManifest.compose
  ) {
    const composePaths = [
      parsedManifest.compose.file,
      ...(parsedManifest.compose.overrideFiles ?? []),
    ];
    for (const relPath of composePaths) {
      const fullComposePath = path.join(dir, relPath);
      const composeFile = readBoundedRegularFile(fullComposePath, relPath, dir);
      if (composeFile.missing) {
        errors.push(`Missing referenced Compose file '${relPath}'.`);
      } else if (composeFile.error) {
        errors.push(composeFile.error);
      } else {
        const audit = validateComposeFile(composeFile.content, relPath);
        errors.push(...audit.errors);
      }
    }
  }

  const tree = validateTreeEntries(walkLocalDir(dir));
  errors.push(...tree.errors);

  return { ok: errors.length === 0, errors };
}

// ---------------------------------------------------------------------------
// CLI entrypoint
// ---------------------------------------------------------------------------

async function main() {
  const args = process.argv.slice(2);
  let catalogPath = "catalog.json";
  let basePath = null;
  let localDir = null;
  let offline = false;

  for (let i = 0; i < args.length; i++) {
    if (args[i] === "--base") {
      basePath = args[++i];
    } else if (args[i] === "--local") {
      localDir = args[++i];
    } else if (args[i] === "--offline") {
      offline = true;
    } else if (!args[i].startsWith("-")) {
      catalogPath = args[i];
    }
  }

  if (localDir) {
    const result = validateLocalPocketDir(localDir);
    if (!result.ok) {
      for (const err of result.errors) console.error(`ERROR: ${err}`);
      process.exit(1);
    }
    console.log(`OK: ${localDir} passes all Pockets Hub submission checks.`);
    return;
  }

  const raw = fs.readFileSync(catalogPath);
  const baseRaw =
    basePath && fs.existsSync(basePath) ? fs.readFileSync(basePath) : null;
  const allowVerifiedChange = process.env.ALLOW_VERIFIED_CHANGE === "1";

  const structural = validateCatalogStructure(raw, baseRaw, {
    allowVerifiedChange,
  });
  if (!structural.ok) {
    for (const err of structural.errors) console.error(`ERROR: ${err}`);
    process.exit(1);
  }

  if (offline) {
    console.log(
      `OK (offline): ${structural.catalog.pockets.length} catalog entries passed structural checks.`,
    );
    return;
  }

  const allErrors = [];
  const manifestIds = new Map();
  for (const entry of structural.catalog.pockets) {
    const res = await validateRemoteRepo(entry);
    if (!res.ok) {
      allErrors.push(...res.errors);
    } else {
      if (res.manifestId) {
        const lowerId = res.manifestId.toLowerCase();
        if (manifestIds.has(lowerId)) {
          allErrors.push(
            `${entry.repo}: metadata.id '${res.manifestId}' collides with ${manifestIds.get(lowerId)}.`,
          );
        } else {
          manifestIds.set(lowerId, entry.repo);
        }
      }
      const display = entry.branch
        ? `${entry.repo}@${entry.branch}`
        : entry.repo;
      console.log(`OK: ${display} (id: ${res.manifestId})`);
    }
  }

  if (allErrors.length > 0) {
    for (const err of allErrors) console.error(`ERROR: ${err}`);
    process.exit(1);
  }
}

const thisFile = fileURLToPath(import.meta.url);
if (
  process.argv[1] &&
  path.resolve(process.argv[1]) === path.resolve(thisFile)
) {
  main().catch((err) => {
    console.error(`FATAL: ${err.message}`);
    process.exit(1);
  });
}
