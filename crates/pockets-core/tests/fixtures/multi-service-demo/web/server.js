"use strict";
const http = require("node:http");
const net = require("node:net");

const REDIS_HOST = process.env.REDIS_HOST || "database";
const REDIS_PORT = Number(process.env.REDIS_PORT || "6379");
const SHARED_SECRET = process.env.API_SHARED_SECRET || "";

function redisCmd(args) {
  return new Promise((resolve, reject) => {
    const payload =
      `*${args.length}\r\n` +
      args.map((a) => `$${Buffer.byteLength(a)}\r\n${a}\r\n`).join("");
    const sock = net.connect({ host: REDIS_HOST, port: REDIS_PORT });
    let buf = "";
    sock.setTimeout(3000);
    sock.on("connect", () => sock.write(payload));
    sock.on("data", (chunk) => {
      buf += chunk.toString("utf8");
      if (buf.endsWith("\r\n")) {
        sock.destroy();
        resolve(buf);
      }
    });
    sock.on("timeout", () => {
      sock.destroy();
      reject(new Error("redis timeout"));
    });
    sock.on("error", reject);
  });
}

function parseRespValue(raw) {
  if (raw.startsWith("+")) return raw.slice(1).trim();
  if (raw.startsWith("$-1")) return null;
  if (raw.startsWith("$")) {
    const idx = raw.indexOf("\r\n");
    const len = Number(raw.slice(1, idx));
    return raw.slice(idx + 2, idx + 2 + len);
  }
  return raw.trim();
}

const server = http.createServer(async (req, res) => {
  try {
    const url = new URL(req.url, "http://localhost");
    if (url.pathname === "/health") {
      const pong = parseRespValue(await redisCmd(["PING"]));
      res.writeHead(pong === "PONG" ? 200 : 503, {
        "content-type": "application/json",
      });
      res.end(
        JSON.stringify({
          ok: pong === "PONG",
          hasSecret: SHARED_SECRET.length > 0,
        }),
      );
      return;
    }
    if (url.pathname === "/kv" && req.method === "POST") {
      const key = url.searchParams.get("key") || "note";
      const val = url.searchParams.get("val") || "";
      await redisCmd(["SET", key, val]);
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ saved: true, key, val }));
      return;
    }
    if (url.pathname === "/kv" && req.method === "GET") {
      const key = url.searchParams.get("key") || "note";
      const val = parseRespValue(await redisCmd(["GET", key]));
      res.writeHead(200, { "content-type": "application/json" });
      res.end(
        JSON.stringify({
          key,
          val,
          secretOk: SHARED_SECRET === "multi-secret-42",
        }),
      );
      return;
    }
    res.writeHead(404);
    res.end("not found");
  } catch (err) {
    res.writeHead(500, { "content-type": "application/json" });
    res.end(JSON.stringify({ error: String(err) }));
  }
});

server.listen(8080, "0.0.0.0", () => {
  console.log("multi-service-web listening on 8080");
});
