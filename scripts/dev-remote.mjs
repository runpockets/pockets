#!/usr/bin/env node
// Remote Linux development workflow for Pockets:
// 1. Syncs the workspace to a remote Linux host over SSH and builds an isolated
//    `~/.local/bin/pockets-dev` binary (using a cached Podman Rust builder
//    container so the remote host needs no local Rust/Node toolchain, or local
//    `cargo` if already installed).
// 2. Starts `pockets-dev` on a separate loopback port & data directory so the
//    installed production `pockets.service` and its data are never touched.
// 3. Opens a loopback-only SSH tunnel (`127.0.0.1:<port>`) and starts Vite
//    locally (`http://localhost:1420`) with instant HMR + full Pockets auth.

import { execFile, spawn } from "node:child_process";
import process from "node:process";

const args = process.argv.slice(2);
let host = process.env.POCKETS_REMOTE_HOST ?? "";
let port = "19786";
let webPort = "1421";
let remoteDataDir = "$HOME/.local/share/pockets-dev";
let remoteBin = "$HOME/.local/bin/pockets-dev";
let skipBuild = false;
let autoOpen = true;

for (let i = 0; i < args.length; i += 1) {
  const arg = args[i];
  if (arg === "--skip-build") {
    skipBuild = true;
  } else if (arg === "--no-open") {
    autoOpen = false;
  } else if (arg === "--port" && args[i + 1]) {
    port = args[++i];
  } else if (arg.startsWith("--port=")) {
    port = arg.slice("--port=".length);
  } else if (arg === "--web-port" && args[i + 1]) {
    webPort = args[++i];
  } else if (arg.startsWith("--web-port=")) {
    webPort = arg.slice("--web-port=".length);
  } else if (arg === "--data-dir" && args[i + 1]) {
    remoteDataDir = args[++i];
  } else if (arg.startsWith("--data-dir=")) {
    remoteDataDir = arg.slice("--data-dir=".length);
  } else if (arg === "-h" || arg === "--help") {
    console.log(
      "Usage: npm run dev:remote -- <user@host> [--port 19786] [--web-port 1421] [--data-dir PATH] [--skip-build] [--no-open]\n" +
        "       (or set POCKETS_REMOTE_HOST=<user@host>)",
    );
    process.exit(0);
  } else if (arg.startsWith("-")) {
    console.error(`Unknown option: ${arg}`);
    process.exit(2);
  } else if (!host) {
    host = arg;
  } else {
    console.error(`Unexpected argument: ${arg}`);
    process.exit(2);
  }
}

if (!host) {
  console.error(
    "Missing remote SSH host. Example: npm run dev:remote -- toast@100.120.83.6",
  );
  process.exit(2);
}
if (!/^\d+$/.test(port) || Number(port) < 1 || Number(port) > 65535) {
  console.error(`Invalid port: ${port}`);
  process.exit(2);
}
if (!/^\d+$/.test(webPort) || Number(webPort) < 1 || Number(webPort) > 65535) {
  console.error(`Invalid web port: ${webPort}`);
  process.exit(2);
}
const webOrigin = `http://localhost:${webPort}`;
if (/['"\n\r`$\\]/.test(host)) {
  console.error(`Invalid SSH host: ${host}`);
  process.exit(2);
}

const useColor = Boolean(process.stdout.isTTY);
const ansiPattern = /\x1b\[[0-9;]*m/g;

function tag(label, colorCode) {
  return useColor ? `\x1b[${colorCode}m[${label}]\x1b[0m` : `[${label}]`;
}

function shellQuote(value) {
  if (value.startsWith("$HOME/")) {
    const rest = value.slice("$HOME/".length);
    return `"$HOME/"'${rest.replace(/'/g, "'\\''")}'`;
  }
  return `'${value.replace(/'/g, "'\\''")}'`;
}

function pipePrefixed(stream, prefix, target, onLine) {
  let buffer = "";
  stream.setEncoding("utf8");
  stream.on("data", (chunk) => {
    buffer += chunk;
    const lines = buffer.split(/\r?\n/);
    buffer = lines.pop() ?? "";
    for (const line of lines) {
      target.write(`${prefix} ${line}\n`);
      onLine?.(line.replace(ansiPattern, ""));
    }
  });
  stream.on("end", () => {
    if (buffer.length > 0) {
      target.write(`${prefix} ${buffer}\n`);
      onLine?.(buffer.replace(ansiPattern, ""));
    }
  });
}

function runCommand(cmd, cmdArgs, options = {}) {
  return new Promise((resolve, reject) => {
    const child = spawn(cmd, cmdArgs, { stdio: "inherit", ...options });
    child.on("error", reject);
    child.on("exit", (code, signal) => {
      if (code === 0) resolve();
      else reject(new Error(`${cmd} exited with ${code ?? signal}`));
    });
  });
}

function localDevVersion() {
  return new Promise((resolve) => {
    execFile(
      "git",
      ["describe", "--tags", "--abbrev=0", "--match", "v*"],
      { encoding: "utf8" },
      (err, stdout) => {
        if (err) {
          resolve("");
          return;
        }
        const tag = stdout.trim().replace(/^v/, "");
        resolve(tag ? `${tag}-dev` : "");
      },
    );
  });
}

async function syncAndBuildRemote() {
  const devVersion = await localDevVersion();
  console.log(`${tag("remote", 33)} Building web bundle locally…`);
  await runCommand("npm", ["run", "build:web"]);

  console.log(
    `${tag("remote", 33)} Syncing source to ${host}:~/pockets-dev-src…`,
  );
  await new Promise((resolve, reject) => {
    const tarProc = spawn(
      "tar",
      [
        "-czf",
        "-",
        "--exclude=target",
        "--exclude=node_modules",
        "--exclude=.git",
        ".",
      ],
      {
        stdio: ["ignore", "pipe", "inherit"],
        env: { ...process.env, COPYFILE_DISABLE: "1" },
      },
    );
    const sshProc = spawn(
      "ssh",
      [
        "-o",
        "BatchMode=yes",
        host,
        "rm -rf ~/pockets-dev-src && mkdir -p ~/pockets-dev-src && tar --warning=no-unknown-keyword -xzf - -C ~/pockets-dev-src",
      ],
      { stdio: ["pipe", "inherit", "inherit"] },
    );
    tarProc.stdout.pipe(sshProc.stdin);
    let failed = false;
    const fail = (err) => {
      if (!failed) {
        failed = true;
        reject(err);
      }
    };
    tarProc.on("error", fail);
    sshProc.on("error", fail);
    sshProc.on("exit", (code) => {
      if (code === 0) resolve();
      else fail(new Error(`remote extract failed (${code})`));
    });
  });

  console.log(
    `${tag("remote", 33)} Building Linux binary on ${host} (cached cargo/target volumes)…`,
  );
  const quotedBin = shellQuote(remoteBin);
  const versionEnv = devVersion
    ? `POCKETS_VERSION=${shellQuote(devVersion)} `
    : "";
  const containerVersionEnv = devVersion
    ? `-e POCKETS_VERSION=${shellQuote(devVersion)} `
    : "";
  const buildScript = [
    "set -eu",
    'mkdir -p "$HOME/.local/bin"',
    "if command -v cargo >/dev/null 2>&1; then",
    "  cd ~/pockets-dev-src",
    `  ${versionEnv}CARGO_TARGET_DIR="$HOME/.cache/pockets-dev-target" cargo build --release -p pockets-cli`,
    `  install -m 0755 "$HOME/.cache/pockets-dev-target/release/pockets" ${quotedBin}.new`,
    "else",
    "  podman run --rm --userns=keep-id \\",
    "    -v ~/pockets-dev-src:/work \\",
    "    -v pockets-dev-cargo:/cargo \\",
    "    -v pockets-dev-target:/target \\",
    `    -w /work -e CARGO_HOME=/cargo -e CARGO_TARGET_DIR=/target ${containerVersionEnv}\\`,
    "    docker.io/library/rust:1-bookworm \\",
    '    sh -c "cargo build --release -p pockets-cli && cp /target/release/pockets /work/pockets-dev"',
    `  install -m 0755 ~/pockets-dev-src/pockets-dev ${quotedBin}.new`,
    "fi",
    `mv -f ${quotedBin}.new ${quotedBin}`,
  ].join("\n");
  await runCommand("ssh", ["-o", "BatchMode=yes", host, buildScript]);
}

function openBrowser(url) {
  const [cmd, cmdArgs] =
    process.platform === "darwin" ? ["open", [url]] : ["xdg-open", [url]];
  const opener = spawn(cmd, cmdArgs, { stdio: "ignore", detached: true });
  opener.on("error", () => {});
  opener.unref();
}

function fetchRemoteDevBootstrapUrl() {
  return new Promise((resolve, reject) => {
    const cmd = `${shellQuote(remoteBin)} --data-dir ${shellQuote(remoteDataDir)} url --origin ${webOrigin}`;
    execFile(
      "ssh",
      ["-o", "BatchMode=yes", host, cmd],
      { encoding: "utf8" },
      (err, stdout, stderr) => {
        if (err) {
          reject(new Error(stderr.trim() || err.message));
          return;
        }
        const line = stdout
          .split(/\r?\n/)
          .map((part) => part.trim())
          .find((part) => part.startsWith(`${webOrigin}/auth/bootstrap?code=`));
        if (!line) {
          reject(
            new Error("`pockets-dev url` did not return a dev sign-in URL."),
          );
          return;
        }
        resolve(line);
      },
    );
  });
}

async function main() {
  if (!skipBuild) {
    await syncAndBuildRemote();
  }

  console.log(
    `${tag("remote", 33)} Starting isolated dev daemon on ${host} (127.0.0.1:${port}, data: ${remoteDataDir}) + SSH tunnel…`,
  );
  const serveCmd = `${shellQuote(remoteBin)} --data-dir ${shellQuote(remoteDataDir)} serve --port ${port} --no-tailscale --dev-origin ${webOrigin}`;

  const tunnel = spawn(
    "ssh",
    [
      "-tt",
      "-o",
      "BatchMode=yes",
      "-o",
      "ExitOnForwardFailure=yes",
      "-L",
      `127.0.0.1:${port}:127.0.0.1:${port}`,
      host,
      serveCmd,
    ],
    { stdio: ["ignore", "pipe", "pipe"], detached: true },
  );

  const web = spawn("npm", ["run", "dev:web"], {
    stdio: ["ignore", "pipe", "pipe"],
    detached: true,
    env: {
      ...process.env,
      POCKETS_DAEMON_URL: `http://127.0.0.1:${port}`,
      POCKETS_WEB_PORT: webPort,
    },
  });

  const children = [tunnel, web];
  let shuttingDown = false;
  let daemonReady = false;
  let viteReady = false;
  let opened = false;

  function maybeOpen() {
    if (opened || !daemonReady || !viteReady) return;
    opened = true;
    fetchRemoteDevBootstrapUrl()
      .then((devUrl) => {
        if (shuttingDown) return;
        console.log(`${tag("dev", 32)} One-time sign-in URL: ${devUrl}`);
        if (autoOpen) {
          console.log(`${tag("dev", 32)} Opening ${webOrigin}/ in browser…`);
          openBrowser(devUrl);
        }
      })
      .catch((err) => {
        if (shuttingDown) return;
        console.error(
          `${tag("dev", 31)} Could not mint dev sign-in URL (${err.message}).`,
        );
      });
  }

  function terminate(child, signal) {
    if (child.exitCode !== null || child.signalCode !== null) return;
    try {
      if (child.pid) process.kill(-child.pid, signal);
      else child.kill(signal);
    } catch {
      // Already exited.
    }
  }

  function shutdown(exitCode) {
    if (shuttingDown) return;
    shuttingDown = true;
    for (const child of children) terminate(child, "SIGTERM");
    const forceTimer = setTimeout(() => {
      for (const child of children) terminate(child, "SIGKILL");
      process.exit(exitCode);
    }, 3000);
    forceTimer.unref();

    let remaining = children.filter(
      (c) => c.exitCode === null && c.signalCode === null,
    ).length;
    if (remaining === 0) {
      clearTimeout(forceTimer);
      process.exit(exitCode);
    }
    for (const child of children) {
      if (child.exitCode !== null || child.signalCode !== null) continue;
      child.once("exit", () => {
        remaining -= 1;
        if (remaining <= 0) {
          clearTimeout(forceTimer);
          process.exit(exitCode);
        }
      });
    }
  }

  const daemonTag = tag("remote-daemon", 36);
  const webTag = tag("web", 35);

  pipePrefixed(tunnel.stdout, daemonTag, process.stdout, (line) => {
    if (/Pockets daemon listening on http:\/\/127\.0\.0\.1:\d+/.test(line)) {
      daemonReady = true;
      maybeOpen();
    }
  });
  pipePrefixed(tunnel.stderr, daemonTag, process.stderr);

  pipePrefixed(web.stdout, webTag, process.stdout, (line) => {
    if (line.includes(webOrigin)) {
      viteReady = true;
      maybeOpen();
    }
  });
  pipePrefixed(web.stderr, webTag, process.stderr);

  tunnel.on("exit", (code) => {
    if (!shuttingDown) {
      console.error(
        `${tag("dev", 31)} Remote daemon/tunnel exited (${code ?? "signal"}).`,
      );
      shutdown(code || 1);
    }
  });
  web.on("exit", (code) => {
    if (!shuttingDown) {
      console.error(
        `${tag("dev", 31)} Vite dev server exited (${code ?? "signal"}).`,
      );
      shutdown(code || 1);
    }
  });

  process.on("SIGINT", () => shutdown(0));
  process.on("SIGTERM", () => shutdown(0));
}

main().catch((err) => {
  console.error(`${tag("remote", 31)} ${err.message}`);
  process.exit(1);
});
