// __POCKET_NAME__: dependency-free Node Todo List Pocket with an indigo
// accent theme, dark/light toggle, completion counter, and /data JSON storage.

import { createServer } from "node:http";
import { randomUUID } from "node:crypto";
import { mkdir, readFile, rename, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

const MAX_BODY_BYTES = 16 * 1024;
const MAX_TEXT_LENGTH = 200;

const STARTER_TODOS = [
  { id: "starter-1", text: "Explore your new Todo List Pocket", done: true },
  { id: "starter-2", text: "Add a personal task below", done: false },
  {
    id: "starter-3",
    text: "Click Build & start to install locally",
    done: false,
  },
];

function homePage() {
  return `<!doctype html>
<html lang="en" data-theme="light">
  <head>
    <meta charset="utf-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1" />
    <title>My todo list</title>
    <style>
      :root {
        --bg: #eef2ff;
        --bg-glow: linear-gradient(155deg, #eef2ff 0%, #f5f3ff 48%, #e0f2fe 100%);
        --surface: #ffffff;
        --surface-2: #f8faff;
        --surface-hover: #eef2ff;
        --border: #dbe3fb;
        --border-hover: #6366f1;
        --text: #0f172a;
        --text-dim: #64748b;
        --accent: #4f46e5;
        --accent-hover: #4338ca;
        --accent-strong: #4338ca;
        --accent-soft: rgba(79, 70, 229, 0.12);
        --on-accent: #ffffff;
        --danger: #dc2626;
        --shadow: 0 22px 48px rgba(79, 70, 229, 0.16);
      }
      :root[data-theme="dark"] {
        --bg: #090d1a;
        --bg-glow: linear-gradient(155deg, #0b1024 0%, #11132e 52%, #0a192f 100%);
        --surface: #11182c;
        --surface-2: #18223d;
        --surface-hover: #213058;
        --border: #26355e;
        --border-hover: #818cf8;
        --text: #f1f5ff;
        --text-dim: #94a3c8;
        --accent: #6366f1;
        --accent-hover: #7c82ff;
        --accent-strong: #a5b4fc;
        --accent-soft: rgba(99, 102, 241, 0.18);
        --on-accent: #ffffff;
        --danger: #f87171;
        --shadow: 0 24px 52px rgba(0, 0, 0, 0.45);
      }
      * { box-sizing: border-box; }
      body {
        margin: 0;
        min-height: 100vh;
        background: var(--bg-glow);
        background-color: var(--bg);
        color: var(--text);
        font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", system-ui, sans-serif;
        display: grid;
        place-items: start center;
        padding: 36px 16px;
        transition: background 0.25s ease, color 0.25s ease;
      }
      main {
        width: 100%;
        max-width: 520px;
        background: var(--surface);
        border: 1px solid var(--border);
        border-radius: 18px;
        overflow: hidden;
        box-shadow: var(--shadow);
      }
      header {
        display: flex;
        align-items: center;
        justify-content: space-between;
        gap: 12px;
        padding: 22px 24px;
        background: linear-gradient(135deg, #4f46e5 0%, #7c3aed 58%, #2563eb 100%);
        color: #ffffff;
      }
      .heading-wrap {
        display: grid;
        gap: 2px;
      }
      .kicker {
        font-size: 11px;
        letter-spacing: 0.08em;
        text-transform: uppercase;
        color: rgba(255, 255, 255, 0.8);
      }
      h1 {
        margin: 0;
        font-size: 23px;
        font-weight: 700;
        letter-spacing: -0.02em;
        color: #ffffff;
      }
      .content {
        padding: 22px 24px 24px;
      }
      .theme-toggle {
        border: 1px solid rgba(255, 255, 255, 0.35);
        background: rgba(255, 255, 255, 0.16);
        color: #ffffff;
        border-radius: 999px;
        padding: 6px 13px;
        font-size: 12px;
        font-weight: 600;
        cursor: pointer;
        backdrop-filter: blur(6px);
        transition: background-color 0.16s ease, border-color 0.16s ease;
      }
      .theme-toggle:hover {
        background: rgba(255, 255, 255, 0.28);
        border-color: rgba(255, 255, 255, 0.65);
      }
      .progress-block {
        margin-bottom: 18px;
        padding: 12px 14px;
        border-radius: 10px;
        background: var(--surface-2);
        border: 1px solid var(--border);
      }
      .progress-meta {
        display: flex;
        justify-content: space-between;
        align-items: baseline;
        font-size: 13px;
        margin-bottom: 8px;
      }
      .progress-count {
        font-weight: 600;
        color: var(--accent-strong);
      }
      .progress-pct {
        color: var(--text-dim);
        font-variant-numeric: tabular-nums;
      }
      .progress-track {
        height: 6px;
        border-radius: 999px;
        background: var(--border);
        overflow: hidden;
      }
      .progress-fill {
        height: 100%;
        width: 0%;
        background: linear-gradient(90deg, #4f46e5 0%, #7c3aed 100%);
        transition: width 0.25s ease;
      }
      form {
        display: flex;
        gap: 8px;
        margin-bottom: 16px;
      }
      input[type="text"] {
        flex: 1;
        min-width: 0;
        padding: 10px 12px;
        border-radius: 9px;
        border: 1px solid var(--border);
        background: var(--surface-2);
        color: var(--text);
        font-size: 14px;
      }
      input[type="text"]:focus {
        outline: 2px solid var(--accent);
        outline-offset: 1px;
      }
      button.add-btn {
        padding: 10px 16px;
        border: 0;
        border-radius: 9px;
        background: var(--accent);
        color: var(--on-accent);
        font-size: 14px;
        font-weight: 600;
        cursor: pointer;
      }
      button.add-btn:hover {
        background: var(--accent-hover);
      }
      ul {
        list-style: none;
        margin: 0;
        padding: 0;
        display: grid;
        gap: 8px;
      }
      li {
        display: flex;
        align-items: center;
        gap: 10px;
        padding: 10px 12px;
        border-radius: 10px;
        border: 1px solid var(--border);
        background: var(--surface-2);
        transition: background-color 0.16s ease, border-color 0.16s ease;
      }
      li:hover {
        background: var(--surface-hover);
        border-color: var(--border-hover);
      }
      li.done {
        opacity: 0.72;
      }
      li label {
        flex: 1;
        display: flex;
        align-items: center;
        gap: 10px;
        cursor: pointer;
        min-width: 0;
      }
      li input[type="checkbox"] {
        width: 17px;
        height: 17px;
        accent-color: var(--accent);
        cursor: pointer;
      }
      li .task-text {
        font-size: 14px;
        overflow-wrap: anywhere;
      }
      li.done .task-text {
        text-decoration: line-through;
        color: var(--text-dim);
      }
      button.delete-btn {
        border: 0;
        background: transparent;
        color: var(--text-dim);
        font-size: 16px;
        line-height: 1;
        padding: 4px 6px;
        border-radius: 6px;
        cursor: pointer;
      }
      button.delete-btn:hover {
        color: var(--danger);
        background: var(--accent-soft);
      }
      .empty {
        text-align: center;
        color: var(--text-dim);
        font-size: 13px;
        padding: 18px 8px;
      }
    </style>
  </head>
  <body>
    <main>
      <header>
        <div class="heading-wrap">
          <span class="kicker">Personal Tasks</span>
          <h1>My todo list</h1>
        </div>
        <button type="button" class="theme-toggle" id="theme-toggle" aria-label="Toggle theme">
          Dark mode
        </button>
      </header>
      <div class="content">
        <section class="progress-block" aria-live="polite">
          <div class="progress-meta">
            <span class="progress-count" id="completion-count">0 of 0 completed</span>
            <span class="progress-pct" id="completion-pct">0%</span>
          </div>
          <div class="progress-track">
            <div class="progress-fill" id="progress-fill"></div>
          </div>
        </section>
        <form id="todo-form">
          <input
            id="todo-input"
            type="text"
            maxlength="200"
            placeholder="Add a new task…"
            autocomplete="off"
            required
          />
          <button type="submit" class="add-btn">Add</button>
        </form>
        <ul id="todo-list"></ul>
      </div>
    </main>
    <script>
      const root = document.documentElement;
      const themeBtn = document.getElementById("theme-toggle");
      const listEl = document.getElementById("todo-list");
      const formEl = document.getElementById("todo-form");
      const inputEl = document.getElementById("todo-input");
      const countEl = document.getElementById("completion-count");
      const pctEl = document.getElementById("completion-pct");
      const fillEl = document.getElementById("progress-fill");

      function applyTheme(theme) {
        root.setAttribute("data-theme", theme);
        themeBtn.textContent = theme === "dark" ? "Light mode" : "Dark mode";
        try { localStorage.setItem("todo-theme", theme); } catch {}
      }

      const savedTheme = (() => {
        try { return localStorage.getItem("todo-theme"); } catch { return null; }
      })();
      applyTheme(savedTheme === "dark" ? "dark" : "light");

      themeBtn.addEventListener("click", () => {
        applyTheme(root.getAttribute("data-theme") === "dark" ? "light" : "dark");
      });

      let todos = [];

      function render() {
        const done = todos.filter((t) => t.done).length;
        const total = todos.length;
        const pct = total === 0 ? 0 : Math.round((done / total) * 100);
        countEl.textContent = done + " of " + total + " completed";
        pctEl.textContent = pct + "%";
        fillEl.style.width = pct + "%";

        listEl.innerHTML = "";
        if (todos.length === 0) {
          const empty = document.createElement("li");
          empty.className = "empty";
          empty.textContent = "All caught up — add a task above.";
          listEl.appendChild(empty);
          return;
        }
        for (const item of todos) {
          const li = document.createElement("li");
          if (item.done) li.className = "done";

          const label = document.createElement("label");
          const cb = document.createElement("input");
          cb.type = "checkbox";
          cb.checked = Boolean(item.done);
          cb.addEventListener("change", async () => {
            const res = await fetch("/api/todos/" + encodeURIComponent(item.id), {
              method: "PATCH",
              headers: { "content-type": "application/json" },
              body: JSON.stringify({ done: cb.checked }),
            });
            if (res.ok) {
              todos = await res.json();
              render();
            }
          });
          const text = document.createElement("span");
          text.className = "task-text";
          text.textContent = item.text;
          label.append(cb, text);

          const del = document.createElement("button");
          del.type = "button";
          del.className = "delete-btn";
          del.setAttribute("aria-label", "Delete " + item.text);
          del.textContent = "×";
          del.addEventListener("click", async () => {
            const res = await fetch("/api/todos/" + encodeURIComponent(item.id), {
              method: "DELETE",
            });
            if (res.ok) {
              todos = await res.json();
              render();
            }
          });

          li.append(label, del);
          listEl.appendChild(li);
        }
      }

      formEl.addEventListener("submit", async (event) => {
        event.preventDefault();
        const text = inputEl.value.trim();
        if (!text) return;
        const res = await fetch("/api/todos", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ text }),
        });
        if (res.ok) {
          todos = await res.json();
          inputEl.value = "";
          render();
        }
      });

      fetch("/api/todos")
        .then((r) => r.json())
        .then((data) => {
          todos = Array.isArray(data) ? data : [];
          render();
        })
        .catch(() => {});
    </script>
  </body>
</html>
`;
}

async function readJsonBody(req) {
  const chunks = [];
  let total = 0;
  for await (const chunk of req) {
    total += chunk.length;
    if (total > MAX_BODY_BYTES) {
      throw Object.assign(new Error("Payload too large"), { statusCode: 413 });
    }
    chunks.push(chunk);
  }
  const raw = Buffer.concat(chunks).toString("utf8");
  try {
    return raw.trim() ? JSON.parse(raw) : {};
  } catch {
    throw Object.assign(new Error("Invalid JSON"), { statusCode: 400 });
  }
}

function sendJson(res, status, payload) {
  res.writeHead(status, { "content-type": "application/json; charset=utf-8" });
  res.end(JSON.stringify(payload) + "\n");
}

export function createPocket(options = {}) {
  const dataDir = options.dataDir ?? process.env.DATA_DIR ?? "/data";
  const host = options.host ?? process.env.HOST ?? "0.0.0.0";
  const port = options.port ?? (Number(process.env.PORT) || 8080);
  const storePath = join(dataDir, "todos.json");

  let writeChain = Promise.resolve();

  async function loadTodos() {
    try {
      const raw = await readFile(storePath, "utf8");
      const parsed = JSON.parse(raw);
      if (Array.isArray(parsed)) return parsed;
    } catch (err) {
      if (err?.code !== "ENOENT") {
        throw err;
      }
    }
    const seeded = STARTER_TODOS.map((item) => ({ ...item }));
    await saveTodos(seeded);
    return seeded;
  }

  async function saveTodos(todos) {
    await mkdir(dataDir, { recursive: true });
    const tmpPath = `${storePath}.${randomUUID()}.tmp`;
    await writeFile(tmpPath, JSON.stringify(todos, null, 2) + "\n", "utf8");
    await rename(tmpPath, storePath);
  }

  function mutateTodos(fn) {
    const next = writeChain.then(async () => {
      const current = await loadTodos();
      const updated = fn(current);
      await saveTodos(updated);
      return updated;
    });
    writeChain = next.catch(() => {});
    return next;
  }

  const server = createServer(async (req, res) => {
    let pathname;
    try {
      pathname = new URL(req.url ?? "/", "http://localhost").pathname;
    } catch {
      res.writeHead(400, { "content-type": "text/plain; charset=utf-8" });
      res.end("Bad request\n");
      return;
    }

    try {
      if (pathname === "/health") {
        if (req.method !== "GET") {
          res.writeHead(405, { "content-type": "text/plain; charset=utf-8" });
          res.end("Method not allowed\n");
          return;
        }
        sendJson(res, 200, { status: "ok" });
        return;
      }

      if (pathname === "/") {
        if (req.method !== "GET") {
          res.writeHead(405, { "content-type": "text/plain; charset=utf-8" });
          res.end("Method not allowed\n");
          return;
        }
        res.writeHead(200, { "content-type": "text/html; charset=utf-8" });
        res.end(homePage());
        return;
      }

      if (pathname === "/api/todos") {
        if (req.method === "GET") {
          sendJson(res, 200, await loadTodos());
          return;
        }
        if (req.method === "POST") {
          const body = await readJsonBody(req);
          const text = typeof body.text === "string" ? body.text.trim() : "";
          if (!text || text.length > MAX_TEXT_LENGTH) {
            sendJson(res, 400, {
              error: "Task text must be 1–200 characters.",
            });
            return;
          }
          const updated = await mutateTodos((todos) => [
            ...todos,
            { id: randomUUID(), text, done: false },
          ]);
          sendJson(res, 201, updated);
          return;
        }
        res.writeHead(405, { "content-type": "text/plain; charset=utf-8" });
        res.end("Method not allowed\n");
        return;
      }

      if (pathname.startsWith("/api/todos/")) {
        const id = decodeURIComponent(pathname.slice("/api/todos/".length));
        if (!id || id.includes("/")) {
          sendJson(res, 404, { error: "Not found" });
          return;
        }
        if (req.method === "PATCH") {
          const body = await readJsonBody(req);
          let found = false;
          const updated = await mutateTodos((todos) =>
            todos.map((item) => {
              if (item.id !== id) return item;
              found = true;
              return {
                ...item,
                done: typeof body.done === "boolean" ? body.done : !item.done,
              };
            }),
          );
          if (!found) {
            sendJson(res, 404, { error: "Task not found" });
            return;
          }
          sendJson(res, 200, updated);
          return;
        }
        if (req.method === "DELETE") {
          let found = false;
          const updated = await mutateTodos((todos) =>
            todos.filter((item) => {
              if (item.id === id) {
                found = true;
                return false;
              }
              return true;
            }),
          );
          if (!found) {
            sendJson(res, 404, { error: "Task not found" });
            return;
          }
          sendJson(res, 200, updated);
          return;
        }
        res.writeHead(405, { "content-type": "text/plain; charset=utf-8" });
        res.end("Method not allowed\n");
        return;
      }

      res.writeHead(404, { "content-type": "text/plain; charset=utf-8" });
      res.end("Not found\n");
    } catch (err) {
      const status = typeof err?.statusCode === "number" ? err.statusCode : 500;
      sendJson(res, status, {
        error: status === 500 ? "Internal server error" : err.message,
      });
    }
  });

  let closing;

  return {
    dataDir,
    server,
    listen() {
      return new Promise((resolve, reject) => {
        const onError = (err) => reject(err);
        server.once("error", onError);
        server.listen(port, host, () => {
          server.removeListener("error", onError);
          resolve();
        });
      });
    },
    address() {
      return server.address();
    },
    close() {
      if (!closing) {
        closing = new Promise((resolve, reject) => {
          server.close((err) => (err ? reject(err) : resolve()));
        });
        server.closeIdleConnections();
      }
      return closing;
    },
  };
}

const isMain = Boolean(
  process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href,
);

if (isMain) {
  const pocket = createPocket();
  await pocket.listen();
  const addr = pocket.address();
  console.log(
    `pocket listening on http://${addr.address}:${addr.port} ` +
      `(data: ${pocket.dataDir})`,
  );

  let shuttingDown = false;
  const shutdown = (signal) => {
    if (shuttingDown) return;
    shuttingDown = true;
    console.log(`pocket received ${signal}, shutting down`);
    pocket.close().then(
      () => process.exit(0),
      (err) => {
        console.error("pocket: error during shutdown", err);
        process.exit(1);
      },
    );
  };
  process.on("SIGTERM", () => shutdown("SIGTERM"));
  process.on("SIGINT", () => shutdown("SIGINT"));
}
