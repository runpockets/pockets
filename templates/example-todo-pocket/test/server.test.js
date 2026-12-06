import assert from "node:assert/strict";
import { test } from "node:test";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createPocket } from "../server.js";

async function startPocket(dataDir) {
  const pocket = createPocket({ dataDir, host: "127.0.0.1", port: 0 });
  await pocket.listen();
  return { pocket, base: `http://127.0.0.1:${pocket.address().port}` };
}

async function makeDataDir(t) {
  const dataDir = await mkdtemp(join(tmpdir(), "pockets-todo-"));
  t.after(() => rm(dataDir, { recursive: true, force: true }));
  return dataDir;
}

test("GET /health returns 200 JSON", async (t) => {
  const dataDir = await makeDataDir(t);
  const { pocket, base } = await startPocket(dataDir);
  t.after(() => pocket.close());

  const res = await fetch(`${base}/health`);
  assert.equal(res.status, 200);
  assert.deepEqual(await res.json(), { status: "ok" });
});

test("GET / returns styled todo HTML with theme toggle and completion counter", async (t) => {
  const dataDir = await makeDataDir(t);
  const { pocket, base } = await startPocket(dataDir);
  t.after(() => pocket.close());

  const res = await fetch(`${base}/`);
  assert.equal(res.status, 200);
  assert.match(res.headers.get("content-type"), /text\/html/);
  const html = await res.text();
  assert.match(html, /My todo list/);
  assert.match(html, /completion-count/);
  assert.match(html, /theme-toggle/);
});

test("POST, PATCH, DELETE /api/todos persist tasks to DATA_DIR", async (t) => {
  const dataDir = await makeDataDir(t);
  const { pocket, base } = await startPocket(dataDir);
  t.after(() => pocket.close());

  const initial = await (await fetch(`${base}/api/todos`)).json();
  assert.equal(initial.length, 3);

  const addRes = await fetch(`${base}/api/todos`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ text: "Ship example Pocket" }),
  });
  assert.equal(addRes.status, 201);
  const afterAdd = await addRes.json();
  assert.equal(afterAdd.length, 4);
  const added = afterAdd[3];
  assert.equal(added.text, "Ship example Pocket");
  assert.equal(added.done, false);

  const patchRes = await fetch(`${base}/api/todos/${added.id}`, {
    method: "PATCH",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ done: true }),
  });
  assert.equal(patchRes.status, 200);
  const afterPatch = await patchRes.json();
  assert.equal(afterPatch.find((item) => item.id === added.id).done, true);

  await pocket.close();

  // Restart on the same DATA_DIR to verify persistence.
  const restarted = await startPocket(dataDir);
  t.after(() => restarted.pocket.close());

  const persisted = await (await fetch(`${restarted.base}/api/todos`)).json();
  assert.equal(persisted.find((item) => item.id === added.id)?.done, true);

  const delRes = await fetch(`${restarted.base}/api/todos/${added.id}`, {
    method: "DELETE",
  });
  assert.equal(delRes.status, 200);
  const afterDel = await delRes.json();
  assert.equal(afterDel.length, 3);
});
