import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

const env = (globalThis as { process?: { env?: Record<string, string> } })
  .process?.env;
const daemonTarget = env?.POCKETS_DAEMON_URL ?? "http://127.0.0.1:18786";
const parsedWebPort = Number(env?.POCKETS_WEB_PORT);
const webPort =
  Number.isInteger(parsedWebPort) &&
  parsedWebPort >= 1 &&
  parsedWebPort <= 65535
    ? parsedWebPort
    : 1420;

export default defineConfig({
  plugins: [react()],
  clearScreen: false,
  server: {
    port: webPort,
    strictPort: true,
    proxy: {
      "/api": {
        target: daemonTarget,
        changeOrigin: false,
      },
      "/auth": {
        target: daemonTarget,
        changeOrigin: false,
      },
    },
  },
  build: {
    target: "es2022",
    outDir: "dist",
  },
});
