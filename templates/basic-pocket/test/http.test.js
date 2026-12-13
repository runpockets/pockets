import assert from "node:assert/strict";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { brotliDecompressSync, gunzipSync } from "node:zlib";

import {
  getRequestOrigin,
  isSameOriginWrite,
  negotiateEncoding,
  sendCompressed,
  serveStatic,
} from "../lib/http.js";

function mockResponse() {
  const state = { status: 0, headers: {}, body: Buffer.alloc(0) };
  return {
    state,
    writeHead(status, headers) {
      state.status = status;
      state.headers = Object.fromEntries(
        Object.entries(headers).map(([k, v]) => [k.toLowerCase(), String(v)]),
      );
    },
    end(chunk) {
      if (chunk !== undefined) {
        state.body = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk);
      }
    },
  };
}

test("getRequestOrigin prefers X-Forwarded-Proto and X-Forwarded-Host", () => {
  assert.equal(
    getRequestOrigin({
      headers: {
        host: "127.0.0.1:8080",
        "x-forwarded-proto": "https",
        "x-forwarded-host": "mac.tailnet.ts.net:18788",
      },
    }),
    "https://mac.tailnet.ts.net:18788",
  );
  assert.equal(
    getRequestOrigin({ headers: { host: "my-app.localhost:18788" } }),
    "http://my-app.localhost:18788",
  );
});

test("negotiateEncoding skips SSE, binary formats, and no-transform", () => {
  const req = { headers: { "accept-encoding": "gzip, deflate, br" } };
  assert.equal(
    negotiateEncoding(req, "application/javascript; charset=utf-8"),
    "br",
  );
  assert.equal(
    negotiateEncoding(req, "text/event-stream; charset=utf-8"),
    null,
  );
  assert.equal(negotiateEncoding(req, "image/webp"), null);
  assert.equal(
    negotiateEncoding(req, "application/json", {
      "Cache-Control": "no-transform",
    }),
    null,
  );
  assert.equal(
    negotiateEncoding(
      { headers: { "accept-encoding": "br;q=0, gzip" } },
      "text/css",
    ),
    "gzip",
  );
});

test("sendCompressed compresses compressible payloads with br/gzip", () => {
  const payload = JSON.stringify({
    items: Array.from({ length: 200 }, (_, i) => `item-${i}`),
  });

  const brRes = mockResponse();
  sendCompressed(
    { method: "GET", headers: { "accept-encoding": "gzip, br" } },
    brRes,
    payload,
    { contentType: "application/json; charset=utf-8" },
  );
  assert.equal(brRes.state.status, 200);
  assert.equal(brRes.state.headers["content-encoding"], "br");
  assert.equal(brRes.state.headers.vary, "Accept-Encoding");
  assert.equal(
    brotliDecompressSync(brRes.state.body).toString("utf8"),
    payload,
  );

  const gzRes = mockResponse();
  sendCompressed(
    { method: "GET", headers: { "accept-encoding": "gzip" } },
    gzRes,
    payload,
    { contentType: "application/json; charset=utf-8" },
  );
  assert.equal(gzRes.state.headers["content-encoding"], "gzip");
  assert.equal(gunzipSync(gzRes.state.body).toString("utf8"), payload);
});

test("isSameOriginWrite allows same-origin Tailscale/Preview writes and blocks cross-site", () => {
  assert.equal(
    isSameOriginWrite({
      headers: {
        "x-forwarded-proto": "https",
        "x-forwarded-host": "box.tailnet.ts.net:18788",
        origin: "https://box.tailnet.ts.net:18788",
        "sec-fetch-site": "same-origin",
      },
    }),
    true,
  );
  assert.equal(
    isSameOriginWrite({
      headers: {
        host: "127.0.0.1:8080",
        origin: "https://evil.example",
        "sec-fetch-site": "cross-site",
      },
    }),
    false,
  );
});

test("serveStatic serves assets with ETag, immutable cache hygiene, SPA fallback, and traversal block", async () => {
  const dir = await mkdtemp(join(tmpdir(), "pockets-http-test-"));
  try {
    await mkdir(join(dir, "assets"), { recursive: true });
    await writeFile(
      join(dir, "index.html"),
      "<!doctype html><html><body>SPA</body></html>",
    );
    await writeFile(
      join(dir, "assets", "app.abc123.js"),
      "console.log('hi');".repeat(120),
    );
    await writeFile(join(dir, ".secret"), "nope");

    // Traversal & dotfiles rejected.
    assert.equal(
      await serveStatic(
        { method: "GET", url: "/../etc/passwd", headers: {} },
        mockResponse(),
        {
          rootDir: dir,
        },
      ),
      false,
    );
    assert.equal(
      await serveStatic(
        { method: "GET", url: "/.secret", headers: {} },
        mockResponse(),
        {
          rootDir: dir,
        },
      ),
      false,
    );

    // Hashed asset gets immutable cache + compression + ETag.
    const assetRes = mockResponse();
    assert.equal(
      await serveStatic(
        {
          method: "GET",
          url: "/assets/app.abc123.js",
          headers: { "accept-encoding": "br" },
        },
        assetRes,
        { rootDir: dir },
      ),
      true,
    );
    assert.equal(assetRes.state.status, 200);
    assert.equal(assetRes.state.headers["content-encoding"], "br");
    assert.equal(
      assetRes.state.headers["cache-control"],
      "public, max-age=31536000, immutable",
    );
    assert.ok(assetRes.state.headers.etag);

    // Conditional request returns 304.
    const notModRes = mockResponse();
    assert.equal(
      await serveStatic(
        {
          method: "GET",
          url: "/assets/app.abc123.js",
          headers: { "if-none-match": assetRes.state.headers.etag },
        },
        notModRes,
        { rootDir: dir },
      ),
      true,
    );
    assert.equal(notModRes.state.status, 304);

    // SPA fallback serves index.html with no-cache.
    const spaRes = mockResponse();
    assert.equal(
      await serveStatic(
        { method: "GET", url: "/games/42", headers: {} },
        spaRes,
        {
          rootDir: dir,
          spaFallback: true,
        },
      ),
      true,
    );
    assert.equal(spaRes.state.status, 200);
    assert.equal(spaRes.state.headers["cache-control"], "no-cache");
    assert.match(spaRes.state.body.toString("utf8"), /SPA/);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});
