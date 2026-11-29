import { useCallback, useState } from "react";
import { invoke } from "./api";
import type { Project } from "./CreationPanel";

function errorMessage(err: unknown): string {
  if (typeof err === "string") return err;
  if (err instanceof Error) return err.message;
  return "Something went wrong.";
}

interface InstalledRuntimeControlsProps {
  project: Project;
  running: boolean;
  runtimeReady: boolean;
  busy: boolean;
  onUpdated: () => void;
}

/**
 * Lightweight installed-app controls for Phase 1 runtime features:
 * - Network isolation toggle (`standard` vs `offline` internal bridge)
 * - Bounded container logs viewer (`project_logs`)
 *
 * Both disclosures are lazy: no RPC calls fire until the user opens or toggles.
 */
export function InstalledRuntimeControls({
  project,
  running,
  runtimeReady,
  busy,
  onUpdated,
}: InstalledRuntimeControlsProps) {
  const [networkMode, setNetworkMode] = useState<"standard" | "offline">(
    project.networkMode ?? "standard",
  );
  const [networkBusy, setNetworkBusy] = useState(false);
  const [networkError, setNetworkError] = useState<string | null>(null);
  const [restartNotice, setRestartNotice] = useState(false);

  const [logs, setLogs] = useState<string | null>(null);
  const [logsLoading, setLogsLoading] = useState(false);
  const [logsError, setLogsError] = useState<string | null>(null);
  const [logsCopied, setLogsCopied] = useState(false);

  // Keep local toggle aligned when the parent project prop refreshes.
  const effectiveMode =
    networkBusy ? networkMode : (project.networkMode ?? networkMode);
  const isOffline = effectiveMode === "offline";

  const handleToggleOffline = useCallback(async () => {
    if (networkBusy || busy) return;
    const nextMode: "standard" | "offline" = isOffline ? "standard" : "offline";
    setNetworkBusy(true);
    setNetworkError(null);
    setNetworkMode(nextMode);
    try {
      const updated = await invoke<Project>("set_project_network_mode", {
        id: project.id,
        mode: nextMode,
      });
      setNetworkMode(updated.networkMode ?? nextMode);
      setRestartNotice(running);
      onUpdated();
    } catch (err) {
      setNetworkMode(project.networkMode ?? "standard");
      setNetworkError(errorMessage(err));
    } finally {
      setNetworkBusy(false);
    }
  }, [busy, isOffline, networkBusy, onUpdated, project.id, project.networkMode, running]);

  const loadLogs = useCallback(async () => {
    if (logsLoading || !runtimeReady) return;
    setLogsLoading(true);
    setLogsError(null);
    try {
      const output = await invoke<string>("project_logs", {
        id: project.id,
        tail: 200,
      });
      setLogs(output);
    } catch (err) {
      setLogsError(errorMessage(err));
    } finally {
      setLogsLoading(false);
    }
  }, [logsLoading, project.id, runtimeReady]);

  const copyLogs = useCallback(async () => {
    if (!logs) return;
    try {
      await navigator.clipboard.writeText(logs);
      setLogsCopied(true);
      window.setTimeout(() => setLogsCopied(false), 1800);
    } catch {
      // Clipboard may be unavailable in restricted contexts.
    }
  }, [logs]);

  return (
    <>
      <details className="creation-network">
        <summary className="section-disclosure">
          Network
          <span
            className={
              isOffline
                ? "creation-disclosure-meta creation-tailscale-meta-active"
                : "creation-disclosure-meta"
            }
          >
            {isOffline ? "Offline (no egress)" : "Standard"}
          </span>
        </summary>
        <div className="creation-tailscale-body">
          <div className="creation-tailscale-row">
            <div className="creation-tailscale-label">
              <span>Offline mode</span>
              <p className="hint">
                Run on an isolated internal bridge with no outbound internet,
                LAN, or DNS access. Localhost and Tailscale Serve still work.
              </p>
            </div>
            <button
              type="button"
              role="switch"
              className="tailscale-switch"
              aria-checked={isOffline}
              aria-label={`Offline mode for ${project.manifest.metadata.name}`}
              disabled={busy || networkBusy}
              onClick={handleToggleOffline}
            >
              <span className="tailscale-switch-pip" aria-hidden="true" />
              {networkBusy ? "Saving…" : isOffline ? "On" : "Off"}
            </button>
          </div>
          {restartNotice && (
            <p className="hint" role="status">
              Restart this Pocket to apply the updated network mode.
            </p>
          )}
          {networkError && (
            <p className="error" role="alert">
              {networkError}
            </p>
          )}
        </div>
      </details>

      <details
        className="creation-logs"
        onToggle={(event) => {
          if (event.currentTarget.open && logs === null && !logsLoading) {
            void loadLogs();
          }
        }}
      >
        <summary className="section-disclosure">
          Logs
          <span className="creation-disclosure-meta">Installed container</span>
        </summary>
        <div className="creation-logs-body">
          <div className="creation-data-actions">
            <button
              type="button"
              disabled={!runtimeReady || logsLoading}
              onClick={() => void loadLogs()}
            >
              {logsLoading ? "Loading…" : "Refresh logs"}
            </button>
            {logs && logs.length > 0 && (
              <button type="button" onClick={() => void copyLogs()}>
                {logsCopied ? "Copied" : "Copy"}
              </button>
            )}
          </div>
          {logsError && (
            <p className="error" role="alert">
              {logsError}
            </p>
          )}
          {logs !== null && logs.trim().length === 0 && !logsError && (
            <p className="hint">
              No log output yet. Start this Pocket to capture container logs.
            </p>
          )}
          {logs !== null && logs.trim().length > 0 && (
            <pre className="creation-containerfile creation-installed-logs">
              {logs}
            </pre>
          )}
        </div>
      </details>
    </>
  );
}
