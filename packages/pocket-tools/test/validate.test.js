import test from "node:test";
import assert from "node:assert/strict";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";

import { validateManifestFile } from "../src/validate.js";

async function makeTempFile(t, name, contents) {
  const dir = await mkdtemp(path.join(os.tmpdir(), "pocket-validate-test-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const filePath = path.join(dir, name);
  await writeFile(filePath, contents, "utf8");
  return filePath;
}

test("malformed YAML resolves to errors instead of throwing", async (t) => {
  const filePath = await makeTempFile(
    t,
    "broken.yaml",
    "runtime:\n  image: [unclosed\n",
  );
  const result = await validateManifestFile(filePath);
  assert.equal(result.ok, false);
  assert.equal(result.data, undefined);
  assert.ok(
    result.errors.some((message) => /YAML parse error/i.test(message)),
    `errors: ${JSON.stringify(result.errors)}`,
  );
});

test("duplicate keys and multiple documents are rejected", async (t) => {
  const dupPath = await makeTempFile(
    t,
    "duplicate-keys.yaml",
    "apiVersion: pockets.dev/v1alpha1\napiVersion: pockets.dev/v1alpha2\n",
  );
  const dup = await validateManifestFile(dupPath);
  assert.equal(dup.ok, false);
  assert.ok(
    dup.errors.some((message) => /unique/i.test(message)),
    `errors: ${JSON.stringify(dup.errors)}`,
  );

  const multiPath = await makeTempFile(
    t,
    "multi-doc.yaml",
    "apiVersion: pockets.dev/v1alpha1\n---\nkind: Pocket\n",
  );
  const multi = await validateManifestFile(multiPath);
  assert.equal(multi.ok, false);
  assert.ok(
    multi.errors.some((message) => /exactly one YAML document/i.test(message)),
    `errors: ${JSON.stringify(multi.errors)}`,
  );
});

test("bare anchors and aliases are both rejected", async (t) => {
  const anchoredPath = await makeTempFile(
    t,
    "anchored.yaml",
    "apiVersion: pockets.dev/v1alpha1\nmetadata:\n  id: &the-id hello-pocket\n",
  );
  const anchored = await validateManifestFile(anchoredPath);
  assert.equal(anchored.ok, false);
  assert.ok(
    anchored.errors.some((message) => /anchors and aliases/i.test(message)),
    `errors: ${JSON.stringify(anchored.errors)}`,
  );

  const aliasedPath = await makeTempFile(
    t,
    "aliased.yaml",
    "metadata:\n  id: &the-id hello-pocket\n  name: *the-id\n",
  );
  const aliased = await validateManifestFile(aliasedPath);
  assert.equal(aliased.ok, false);
  assert.ok(
    aliased.errors.some((message) => /anchors and aliases/i.test(message)),
    `errors: ${JSON.stringify(aliased.errors)}`,
  );
});

test("preview API declarations require distinct lowercase public hosts and display text", async (t) => {
  const base = await readFile(
    new URL("../../../examples/hello-pocket/pocket.yaml", import.meta.url),
    "utf8",
  );
  const request =
    "  - host: api.kraken.com\n    name: Kraken pricing\n    purpose: Show live BTC prices.\n";
  const path = await makeTempFile(
    t,
    "api.yaml",
    `${base}\npreviewApis:\n${request}`,
  );
  const parsed = await validateManifestFile(path);
  assert.equal(parsed.ok, true);
  assert.deepEqual(parsed.data.previewApis, [
    {
      host: "api.kraken.com",
      name: "Kraken pricing",
      purpose: "Show live BTC prices.",
    },
  ]);
  for (const invalid of [
    request + request,
    request.replace("api.kraken.com", "*.kraken.com"),
    request.replace("    purpose: Show live BTC prices.\n", ""),
  ]) {
    await writeFile(path, `${base}\npreviewApis:\n${invalid}`);
    assert.equal((await validateManifestFile(path)).ok, false);
  }
});

test("runtimeVariables declarations require distinct valid names, kind, and purpose", async (t) => {
  const base = await readFile(
    new URL("../../../examples/hello-pocket/pocket.yaml", import.meta.url),
    "utf8",
  );
  const decl =
    "  - name: PRICING_API_KEY\n    kind: secret\n    required: true\n    purpose: Authenticates market data lookups.\n  - name: CURRENCY\n    kind: plain\n    purpose: Default display currency.\n";
  const path = await makeTempFile(
    t,
    "runtime-vars.yaml",
    `${base}\nruntimeVariables:\n${decl}`,
  );
  const parsed = await validateManifestFile(path);
  assert.equal(parsed.ok, true, `errors: ${JSON.stringify(parsed.errors)}`);
  assert.deepEqual(parsed.data.runtimeVariables, [
    {
      name: "PRICING_API_KEY",
      kind: "secret",
      required: true,
      purpose: "Authenticates market data lookups.",
    },
    {
      name: "CURRENCY",
      kind: "plain",
      purpose: "Default display currency.",
    },
  ]);

  const single =
    "  - name: PRICING_API_KEY\n    kind: secret\n    purpose: Authenticates market data lookups.\n";
  for (const invalid of [
    single + single,
    single.replace("PRICING_API_KEY", "PORT"),
    single.replace("PRICING_API_KEY", "POCKETS_SECRET"),
    single.replace("PRICING_API_KEY", "BAD-NAME"),
    single.replace("kind: secret", "kind: password"),
    single.replace("    purpose: Authenticates market data lookups.\n", ""),
    `${single}    value: never-allowed\n`,
  ]) {
    await writeFile(path, `${base}\nruntimeVariables:\n${invalid}`);
    assert.equal(
      (await validateManifestFile(path)).ok,
      false,
      `expected rejection for:\n${invalid}`,
    );
  }
});

test("v1alpha2 native multi-service and compose manifests validate and reject unsafe fields", async (t) => {
  const nativeV2 = `apiVersion: pockets.dev/v1alpha2
kind: Pocket
metadata:
  id: media-stack
  name: Media Stack
  version: "1.0.0"
  description: Multi-service media stack.
compatibility:
  architectures: [arm64, amd64]
  runtimePreference: docker
entrypoint:
  service: web
  port: 8080
  healthcheck: /health
services:
  db:
    image: postgres:17-alpine
    security:
      capabilities: [CHOWN, SETUID, SETGID]
    volumes:
      - source: db_data
        target: /var/lib/postgresql/data
  web:
    image: nginx:alpine
    dependsOn:
      db:
        condition: started
    externalFolders:
      - source: library
        target: /library
        access: read-only
volumes:
  db_data:
    type: managed
    backupPolicy: auto
    workload: database
externalFolders:
  library:
    description: User photo library
    access: read-only
    required: false
`;
  const nativePath = await makeTempFile(t, "v2-native.yaml", nativeV2);
  const nativeRes = await validateManifestFile(nativePath);
  assert.equal(
    nativeRes.ok,
    true,
    `errors: ${JSON.stringify(nativeRes.errors)}`,
  );

  const composeV2 = `apiVersion: pockets.dev/v1alpha2
kind: Pocket
metadata:
  id: paperless-stack
  name: Paperless
  version: "1.0.0"
  description: Document management stack.
compatibility:
  architectures: [arm64, amd64]
  runtimePreference: docker
compose:
  file: compose.yaml
  entrypoint:
    service: webserver
    port: 8000
    healthcheck: /
`;
  const composePath = await makeTempFile(t, "v2-compose.yaml", composeV2);
  const composeRes = await validateManifestFile(composePath);
  assert.equal(
    composeRes.ok,
    true,
    `errors: ${JSON.stringify(composeRes.errors)}`,
  );

  // Reject unsafe capability, hostPath in manifest, or mixing v1+v2 fields.
  for (const bad of [
    nativeV2.replace("SETGID", "SYS_ADMIN"),
    nativeV2.replace("access: read-only", "hostPath: /Users/alice/Photos"),
    composeV2 + "storage:\n  name: data\n  path: /data\n",
    composeV2.replace("file: compose.yaml", "file: ../outside.yaml"),
  ]) {
    const badPath = await makeTempFile(t, "v2-bad.yaml", bad);
    const badRes = await validateManifestFile(badPath);
    assert.equal(badRes.ok, false, `expected rejection for:\n${bad}`);
  }
});

test("autoGenerate secrets and snapshot.include enforce security constraints", async (t) => {
  const base = `apiVersion: pockets.dev/v1alpha1
kind: Pocket
metadata:
  id: stateful-game
  name: Stateful Game
  version: "0.1.0"
  description: Game pocket with auto secrets and hidden assets.
runtime:
  image: localhost/pockets-stateful-game:0.1.0
  architectures: [arm64, amd64]
web:
  port: 8080
  healthcheck: /health
storage:
  name: data
  path: /data
`;

  const valid = `${base}runtimeVariables:
  - name: SESSION_SECRET
    kind: secret
    autoGenerate: true
    purpose: Signs session cookies.
snapshot:
  include:
    - .github/assets/**
`;
  const validPath = await makeTempFile(t, "valid-auto-snap.yaml", valid);
  const validRes = await validateManifestFile(validPath);
  assert.equal(validRes.ok, true, JSON.stringify(validRes.errors));

  for (const bad of [
    `${base}runtimeVariables:\n  - name: PLAIN_AUTO\n    kind: plain\n    autoGenerate: true\n    purpose: Invalid.\n`,
    `${base}snapshot:\n  include:\n    - .git\n`,
    `${base}snapshot:\n  include:\n    - .env.local\n`,
    `${base}snapshot:\n  include:\n    - .github/secret.key\n`,
  ]) {
    const p = await makeTempFile(t, "bad-auto-snap.yaml", bad);
    const r = await validateManifestFile(p);
    assert.equal(r.ok, false, `expected rejection for:\n${bad}`);
  }
});

test("sources declares external GitHub repositories with validation constraints", async (t) => {
  const base = `apiVersion: pockets.dev/v1alpha2
kind: Pocket
metadata:
  id: staker-console
  name: Staker Console
  version: "0.2.0"
  description: Multi-repo Ethereum validator console.
compatibility:
  architectures: [arm64, amd64]
entrypoint:
  service: web
  port: 3000
  healthcheck: /health
services:
  web:
    build:
      context: .
      containerfile: Containerfile
  deposit-backend:
    build:
      context: ./deposit-backend
      containerfile: Containerfile
`;

  const valid = `${base}sources:
  deposit-backend:
    repo: ethstaker/deposit-backend
    branch: master
    commit: 0462928a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e
    buildArg: DEPOSIT_BACKEND_COMMIT
  ui-kit:
    repo: ethstaker/ui-kit
    tag: v1.2.3
`;
  const validPath = await makeTempFile(t, "valid-sources.yaml", valid);
  const validRes = await validateManifestFile(validPath);
  assert.equal(validRes.ok, true, JSON.stringify(validRes.errors));

  for (const bad of [
    `${base}sources:\n  backend:\n    repo: https://github.com/ethstaker/deposit-backend\n`,
    `${base}sources:\n  backend:\n    repo: ethstaker/deposit-backend\n    commit: 0462928\n    tag: v1.0.0\n`,
    `${base}sources:\n  backend:\n    repo: ethstaker/deposit-backend\n    commit: 046292\n`,
    `${base}sources:\n  backend:\n    repo: ethstaker/deposit-backend\n    branch: master\n    buildArg: DEPOSIT_BACKEND_COMMIT\n`,
    `${base}sources:\n  a:\n    repo: ethstaker/a\n    commit: 0462928\n    buildArg: SHARED_REF\n  b:\n    repo: ethstaker/b\n    tag: v1.0.0\n    buildArg: SHARED_REF\n`,
  ]) {
    const p = await makeTempFile(t, "bad-sources.yaml", bad);
    const r = await validateManifestFile(p);
    assert.equal(r.ok, false, `expected rejection for:\n${bad}`);
  }
});
