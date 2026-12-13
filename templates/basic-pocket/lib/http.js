// Dependency-free HTTP helpers for Pockets:
// - Dynamic request origin detection (X-Forwarded-Proto / X-Forwarded-Host)
// - Automatic Brotli/gzip response compression (skipping SSE & binary formats)
// - Safe static & SPA file serving with ETag, Cache-Control hygiene, and compression
// - Same-origin CSRF verification for state-changing browser endpoints

import { createHash } from "node:crypto";
import { readFile, realpath, stat } from "node:fs/promises";
import { extname, resolve, sep } from "node:path";
import {
  brotliCompressSync,
  constants as zlibConstants,
  gzipSync,
} from "node:zlib";

const MIME_TYPES = {
  ".html": "text/html; charset=utf-8",
  ".htm": "text/html; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
  ".mjs": "text/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".json": "application/json; charset=utf-8",
  ".webmanifest": "application/manifest+json; charset=utf-8",
  ".svg": "image/svg+xml",
  ".txt": "text/plain; charset=utf-8",
  ".xml": "application/xml; charset=utf-8",
  ".wasm": "application/wasm",
  ".png": "image/png",
  ".jpg": "image/jpeg",
  ".jpeg": "image/jpeg",
  ".gif": "image/gif",
  ".webp": "image/webp",
  ".avif": "image/avif",
  ".ico": "image/x-icon",
  ".woff": "font/woff",
  ".woff2": "font/woff2",
  ".ttf": "font/ttf",
  ".otf": "font/otf",
};

const COMPRESSIBLE_EXACT = new Set([
  "application/javascript",
  "application/json",
  "application/manifest+json",
  "application/wasm",
  "application/xml",
  "image/svg+xml",
]);

function firstHeaderValue(value) {
  if (typeof value !== "string") return "";
  return value.split(",")[0].trim();
}

function isCompressibleContentType(contentType) {
  if (!contentType) return false;
  const mime = contentType.split(";")[0].trim().toLowerCase();
  if (mime === "text/event-stream" || mime === "application/octet-stream") {
    return false;
  }
  if (mime.startsWith("text/")) return true;
  if (COMPRESSIBLE_EXACT.has(mime)) return true;
  if (mime.endsWith("+json") || mime.endsWith("+xml")) return true;
  return false;
}

function parseQuality(acceptEncoding, token) {
  if (!acceptEncoding) return 0;
  for (const part of String(acceptEncoding).split(",")) {
    const [rawName, ...params] = part.trim().split(";");
    if (rawName.trim().toLowerCase() !== token) continue;
    for (const param of params) {
      const [k, v] = param.trim().split("=");
      if (k?.trim().toLowerCase() === "q") {
        const parsed = Number.parseFloat(v);
        return Number.isFinite(parsed) ? parsed : 0;
      }
    }
    return 1;
  }
  return 0;
}

/**
 * Derive the public origin (`http(s)://host[:port]`) for an incoming request
 * using Pockets' forwarded headers (`X-Forwarded-Proto` / `X-Forwarded-Host`)
 * with safe fallback to `Host`. Works across localhost, Preview, and Tailscale
 * HTTPS without configuring a static `PUBLIC_BASE_URL`.
 */
export function getRequestOrigin(req) {
  const rawProto = firstHeaderValue(
    req.headers?.["x-forwarded-proto"],
  ).toLowerCase();
  const proto = rawProto === "https" || rawProto === "http" ? rawProto : "http";
  const host =
    firstHeaderValue(req.headers?.["x-forwarded-host"]) ||
    firstHeaderValue(req.headers?.host) ||
    "localhost";
  return `${proto}://${host}`;
}

/**
 * Choose the best supported compression encoding (`"br"`, `"gzip"`, or `null`)
 * for a request + response pair, respecting `Accept-Encoding`, existing
 * `Content-Encoding`, `Cache-Control: no-transform`, and MIME type.
 */
export function negotiateEncoding(req, contentType, headers = {}) {
  const lowerHeaders = Object.fromEntries(
    Object.entries(headers).map(([k, v]) => [k.toLowerCase(), String(v)]),
  );
  if (lowerHeaders["content-encoding"]) return null;
  if (/\bno-transform\b/i.test(lowerHeaders["cache-control"] ?? ""))
    return null;
  if (!isCompressibleContentType(contentType)) return null;

  const accept = req.headers?.["accept-encoding"] ?? "";
  const brQ = parseQuality(accept, "br");
  const gzipQ = parseQuality(accept, "gzip");
  if (brQ > 0 && brQ >= gzipQ) return "br";
  if (gzipQ > 0) return "gzip";
  return null;
}

function appendVary(existing, token) {
  if (!existing) return token;
  const parts = String(existing)
    .split(",")
    .map((p) => p.trim())
    .filter(Boolean);
  if (!parts.some((p) => p.toLowerCase() === token.toLowerCase())) {
    parts.push(token);
  }
  return parts.join(", ");
}

/**
 * Send a string or Buffer response with automatic Brotli/gzip compression when
 * beneficial (greatly speeding up remote/Tailscale loads for JS, CSS, JSON,
 * SVG, and WASM while skipping SSE and already-compressed binary payloads).
 */
export function sendCompressed(
  req,
  res,
  body,
  {
    status = 200,
    contentType = "text/plain; charset=utf-8",
    headers = {},
    minBytes = 1024,
  } = {},
) {
  const raw = Buffer.isBuffer(body) ? body : Buffer.from(String(body), "utf8");
  const outHeaders = { "Content-Type": contentType, ...headers };
  const varyKey =
    Object.keys(outHeaders).find((k) => k.toLowerCase() === "vary") ?? "Vary";

  let payload = raw;
  const encoding =
    raw.length >= minBytes
      ? negotiateEncoding(req, contentType, outHeaders)
      : null;
  if (encoding) {
    outHeaders[varyKey] = appendVary(outHeaders[varyKey], "Accept-Encoding");
    const compressed =
      encoding === "br"
        ? brotliCompressSync(raw, {
            params: { [zlibConstants.BROTLI_PARAM_QUALITY]: 4 },
          })
        : gzipSync(raw, { level: 6 });
    if (compressed.length < raw.length) {
      payload = compressed;
      outHeaders["Content-Encoding"] = encoding;
    }
  }

  outHeaders["Content-Length"] = String(payload.length);
  res.writeHead(status, outHeaders);
  if (req.method === "HEAD") {
    res.end();
  } else {
    res.end(payload);
  }
}

/**
 * Check that a state-changing browser request (`POST`/`PUT`/`PATCH`/`DELETE`)
 * originates from the same origin as this Pocket (works across localhost,
 * Preview, and Tailscale HTTPS).
 */
export function isSameOriginWrite(req) {
  const secFetchSite = firstHeaderValue(
    req.headers?.["sec-fetch-site"],
  ).toLowerCase();
  if (
    secFetchSite &&
    secFetchSite !== "same-origin" &&
    secFetchSite !== "none"
  ) {
    return false;
  }
  const origin = firstHeaderValue(req.headers?.origin);
  if (!origin) return true;
  return origin.toLowerCase() === getRequestOrigin(req).toLowerCase();
}

/**
 * Serve static files from `rootDir` (for example a Vite `dist/` folder) with:
 * - Path traversal & symlink-escape protection
 * - Safe Cache-Control (`immutable` only under `immutablePrefix`, `no-cache` for HTML/unhashed files)
 * - ETag + `304 Not Modified`
 * - Automatic Brotli/gzip compression for text/JS/CSS/JSON/SVG/WASM
 * - Optional SPA fallback to `index.html`
 *
 * Returns `true` if the request was handled, or `false` if no file matched.
 */
export async function serveStatic(
  req,
  res,
  { rootDir, spaFallback = false, immutablePrefix = "/assets/" } = {},
) {
  if (req.method !== "GET" && req.method !== "HEAD") return false;
  const url = new URL(req.url ?? "/", "http://localhost");
  let decodedPath;
  try {
    decodedPath = decodeURIComponent(url.pathname);
  } catch {
    return false;
  }
  if (decodedPath.includes("\0")) return false;

  const segments = decodedPath.split("/").filter(Boolean);
  if (
    segments.some((seg) => seg === "." || seg === ".." || seg.startsWith("."))
  ) {
    return false;
  }

  const canonicalRoot = await realpath(rootDir);

  async function tryReadFile(relSegments) {
    const candidate = resolve(canonicalRoot, ...relSegments);
    if (
      candidate !== canonicalRoot &&
      !candidate.startsWith(canonicalRoot + sep)
    ) {
      return null;
    }
    let resolved;
    try {
      resolved = await realpath(candidate);
    } catch {
      return null;
    }
    if (
      resolved !== canonicalRoot &&
      !resolved.startsWith(canonicalRoot + sep)
    ) {
      return null;
    }
    const info = await stat(resolved).catch(() => null);
    if (!info || !info.isFile()) return null;
    return { path: resolved, data: await readFile(resolved) };
  }

  let matched = null;
  let matchedUrlPath = decodedPath;
  if (segments.length === 0) {
    matched = await tryReadFile(["index.html"]);
    matchedUrlPath = "/index.html";
  } else {
    matched = await tryReadFile(segments);
    if (!matched && !extname(segments[segments.length - 1])) {
      matched = await tryReadFile([...segments, "index.html"]);
      matchedUrlPath = `${decodedPath.replace(/\/+$/, "")}/index.html`;
    }
  }

  if (!matched && spaFallback && !extname(decodedPath)) {
    matched = await tryReadFile(["index.html"]);
    matchedUrlPath = "/index.html";
  }

  if (!matched) return false;

  const ext = extname(matched.path).toLowerCase();
  const contentType = MIME_TYPES[ext] ?? "application/octet-stream";
  const etag = `"${createHash("sha256").update(matched.data).digest("hex").slice(0, 16)}"`;
  const isImmutable =
    immutablePrefix &&
    matchedUrlPath.startsWith(immutablePrefix) &&
    ext !== ".html" &&
    ext !== ".htm";
  const cacheControl = isImmutable
    ? "public, max-age=31536000, immutable"
    : "no-cache";

  if (req.headers?.["if-none-match"] === etag) {
    res.writeHead(304, { ETag: etag, "Cache-Control": cacheControl });
    res.end();
    return true;
  }

  sendCompressed(req, res, matched.data, {
    status: 200,
    contentType,
    headers: {
      ETag: etag,
      "Cache-Control": cacheControl,
      "X-Content-Type-Options": "nosniff",
    },
  });
  return true;
}
