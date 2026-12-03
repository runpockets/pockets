"use strict";
const http = require("node:http");
const fs = require("node:fs");
const path = require("node:path");

const server = http.createServer((req, res) => {
  if (req.url === "/health") {
    res.writeHead(200, { "content-type": "application/json" });
    res.end(JSON.stringify({ ok: true }));
    return;
  }
  if (req.url === "/files") {
    const entries = fs.readdirSync("/media").sort();
    const sample = entries.includes("movie.txt")
      ? fs.readFileSync(path.join("/media", "movie.txt"), "utf8")
      : null;
    res.writeHead(200, { "content-type": "application/json" });
    res.end(JSON.stringify({ entries, sample }));
    return;
  }
  if (req.url === "/attempt-write" && req.method === "POST") {
    try {
      fs.writeFileSync("/media/should-fail.txt", "mutated");
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ wrote: true }));
    } catch (err) {
      res.writeHead(403, { "content-type": "application/json" });
      res.end(JSON.stringify({ wrote: false, code: err.code || String(err) }));
    }
    return;
  }
  res.writeHead(404);
  res.end("not found");
});

server.listen(8080, "0.0.0.0", () => {
  console.log("media-browser-demo listening on 8080");
});
