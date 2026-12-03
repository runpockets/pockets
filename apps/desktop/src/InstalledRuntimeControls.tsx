import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "./api";
import type { Project, ServiceStatusView } from "./CreationPanel";

interface StorageGrant {
  kind: "user-selected-volume" | "external-folder";
  name: string;
  service: string;
  mountTarget: string;
  hostPath: string;
  access: "read-only" | "read-write";
  fsType?: string | null;
}

interface DeclaredStorageSlot {
  kind: "user-selected-volume" | "external-folder";
  name: string;
  service: string;
  mountTarget: string;
  access: "read-only" | "read-write";
  required: boolean;
  description?: string | null;
  workload?: "generic" | "database" | "media" | "cache" | null;
}

interface GrantHealthReport {
  name: string;
  service: string;
  mountTarget: string;
  hostPath: string;
  state: "ready" | "disconnected" | "permission-denied" | "vm-not-shared";
  fsType?: string | null;
  message?: string | null;
  warnings?: string[];
}

interface BackupCoverageReport {
  autoVolumes: string[];
  manualVolumes: string[];
  excludedVolumes: string[];
  externalFolders: string[];
  hasDatabaseWorkload: boolean;
  notes: string[];
}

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
  services?: ServiceStatusView[];
  onUpdated: () => void;
}

/**
 * Progressive-disclosure installed-app controls:
 * - Services breakdown (shown only for multi-service / v1alpha2 Pockets)
 * - Storage, External Folder Permissions & Backup Coverage (shown for v1alpha2 Pockets)
 * - Network isolation toggle (`standard` vs `offline` internal bridge)
 * - Bounded container logs viewer with optional per-service selector (`project_logs`)
 *
 * All disclosures are lazy: no RPC calls fire until the user opens or toggles.
 */
export function InstalledRuntimeControls({
  project,
  running,
  runtimeReady,
  busy,
  services,
  onUpdated,
}: InstalledRuntimeControlsProps) {
  const isV2 =
    (project.installed?.manifest ?? project.manifest).apiVersion ===
    "pockets.dev/v1alpha2";
  const isDocker = project.runtimeBinding?.engine === "docker";
  const serviceList = services ?? [];
  const hasMultipleServices = serviceList.length > 1;

  const serverMode: "standard" | "offline" =
    project.networkMode === "offline" ? "offline" : "standard";
  const [pendingMode, setPendingMode] = useState<"standard" | "offline" | null>(
    null,
  );
  const [networkBusy, setNetworkBusy] = useState(false);
  const [networkError, setNetworkError] = useState<string | null>(null);
  const [restartNotice, setRestartNotice] = useState(false);

  const [logs, setLogs] = useState<string | null>(null);
  const [logsLoading, setLogsLoading] = useState(false);
  const [logsError, setLogsError] = useState<string | null>(null);
  const [logsCopied, setLogsCopied] = useState(false);
  const [selectedService, setSelectedService] = useState<string>("");
  const copyTimerRef = useRef<number | null>(null);

  const [storageLoading, setStorageLoading] = useState(false);
  const [storageError, setStorageError] = useState<string | null>(null);
  const [slots, setSlots] = useState<DeclaredStorageSlot[]>([]);
  const [grants, setGrants] = useState<StorageGrant[] | null>(null);
  const [healthReports, setHealthReports] = useState<GrantHealthReport[]>([]);
  const [coverage, setCoverage] = useState<BackupCoverageReport | null>(null);

  // Clear optimistic override once the parent project prop reflects it.
  useEffect(() => {
    if (pendingMode !== null && serverMode === pendingMode) {
      setPendingMode(null);
    }
  }, [pendingMode, serverMode]);

  // Reset per-project UI state when switching Pockets.
  useEffect(() => {
    setPendingMode(null);
    setNetworkError(null);
    setRestartNotice(false);
    setLogs(null);
    setLogsError(null);
    setLogsCopied(false);
    setSelectedService("");
    setSlots([]);
    setGrants(null);
    setHealthReports([]);
    setCoverage(null);
    setStorageError(null);
    return () => {
      if (copyTimerRef.current !== null) {
        window.clearTimeout(copyTimerRef.current);
        copyTimerRef.current = null;
      }
    };
  }, [project.id]);

  // Once the Pocket is stopped, the new network mode will take effect on next start.
  useEffect(() => {
    if (!running) {
      setRestartNotice(false);
    }
  }, [running]);

  const effectiveMode = pendingMode ?? serverMode;
  const isOffline = effectiveMode === "offline";

  const handleToggleOffline = useCallback(async () => {
    if (networkBusy || busy) return;
    const nextMode: "standard" | "offline" = isOffline ? "standard" : "offline";
    setNetworkBusy(true);
    setNetworkError(null);
    setPendingMode(nextMode);
    try {
      const updated = await invoke<Project>("set_project_network_mode", {
        id: project.id,
        mode: nextMode,
      });
      setPendingMode(
        updated.networkMode === "offline" ? "offline" : "standard",
      );
      setRestartNotice(running);
      onUpdated();
    } catch (err) {
      setPendingMode(null);
      setNetworkError(errorMessage(err));
    } finally {
      setNetworkBusy(false);
    }
  }, [busy, isOffline, networkBusy, onUpdated, project.id, running]);

  const loadLogs = useCallback(
    async (serviceOverride?: string) => {
      if (logsLoading || !runtimeReady) return;
      const targetService = serviceOverride ?? selectedService;
      setLogsLoading(true);
      setLogsError(null);
      try {
        const args: Record<string, unknown> = {
          id: project.id,
          tail: 200,
        };
        if (targetService) {
          args.service = targetService;
        }
        const output = await invoke<string>("project_logs", args);
        setLogs(output);
      } catch (err) {
        setLogsError(errorMessage(err));
      } finally {
        setLogsLoading(false);
      }
    },
    [logsLoading, project.id, runtimeReady, selectedService],
  );

  const loadStorageDetails = useCallback(async () => {
    if (storageLoading) return;
    setStorageLoading(true);
    setStorageError(null);
    try {
      const [slotList, grantList, healthList, cov] = await Promise.all([
        invoke<DeclaredStorageSlot[]>("list_storage_slots", {
          id: project.id,
        }).catch(() => [] as DeclaredStorageSlot[]),
        invoke<StorageGrant[]>("list_storage_grants", {
          id: project.id,
          environment: "installed",
        }),
        invoke<GrantHealthReport[]>("check_storage_health", {
          id: project.id,
          environment: "installed",
        }),
        invoke<BackupCoverageReport>("project_backup_coverage", {
          id: project.id,
        }),
      ]);
      setSlots(Array.isArray(slotList) ? slotList : []);
      setGrants(grantList);
      setHealthReports(healthList);
      setCoverage(cov);
    } catch (err) {
      setStorageError(errorMessage(err));
    } finally {
      setStorageLoading(false);
    }
  }, [project.id, storageLoading]);

  const handleGrantSlot = useCallback(
    async (slot: DeclaredStorageSlot) => {
      setStorageError(null);
      try {
        const result = await invoke<unknown>("set_storage_grant", {
          id: project.id,
          environment: "installed",
          kind: slot.kind,
          name: slot.name,
          service: slot.service,
          mountTarget: slot.mountTarget,
          access: slot.access,
          workload: slot.workload ?? null,
          description: slot.description ?? undefined,
        });
        if (result === null) return; // User cancelled folder picker.
        await loadStorageDetails();
        onUpdated();
      } catch (err) {
        setStorageError(errorMessage(err));
      }
    },
    [loadStorageDetails, onUpdated, project.id],
  );

  const handleRevokeGrant = useCallback(
    async (grant: StorageGrant) => {
      try {
        await invoke<boolean>("revoke_storage_grant", {
          id: project.id,
          environment: "installed",
          kind: grant.kind,
          name: grant.name,
          service: grant.service,
          mountTarget: grant.mountTarget,
        });
        await loadStorageDetails();
        onUpdated();
      } catch (err) {
        setStorageError(errorMessage(err));
      }
    },
    [loadStorageDetails, onUpdated, project.id],
  );

  const copyLogs = useCallback(async () => {
    if (!logs) return;
    try {
      await navigator.clipboard.writeText(logs);
      setLogsCopied(true);
      if (copyTimerRef.current !== null) {
        window.clearTimeout(copyTimerRef.current);
      }
      copyTimerRef.current = window.setTimeout(() => {
        copyTimerRef.current = null;
        setLogsCopied(false);
      }, 1800);
    } catch {
      // Clipboard may be unavailable in restricted contexts.
    }
  }, [logs]);

  return (
    <>
      {serviceList.length > 0 && (
        <details className="creation-services">
          <summary className="section-disclosure">
            Services
            <span className="creation-disclosure-meta">
              {serviceList.filter((s) => s.state === "running").length}/
              {serviceList.length} running
            </span>
          </summary>
          <div className="creation-tailscale-body">
            <ul className="runtime-engine-list">
              {serviceList.map((svc) => (
                <li key={svc.name} className="runtime-engine-row">
                  <div className="runtime-engine-head">
                    <strong>{svc.name}</strong>
                    {svc.isEntrypoint && (
                      <span className="badge">Entrypoint</span>
                    )}
                    <span className={`badge badge-${svc.state}`}>
                      {svc.health ? `${svc.state} (${svc.health})` : svc.state}
                    </span>
                  </div>
                </li>
              ))}
            </ul>
          </div>
        </details>
      )}

      {isV2 && (
        <details
          className="creation-storage"
          onToggle={(event) => {
            if (
              event.currentTarget.open &&
              grants === null &&
              !storageLoading
            ) {
              void loadStorageDetails();
            }
          }}
        >
          <summary className="section-disclosure">
            Storage &amp; Permissions
            <span className="creation-disclosure-meta">
              {grants
                ? slots.length > 0
                  ? `${
                      slots.filter((slot) =>
                        grants.some(
                          (g) =>
                            g.kind === slot.kind &&
                            g.name === slot.name &&
                            g.service === slot.service &&
                            g.mountTarget === slot.mountTarget,
                        ),
                      ).length
                    }/${slots.length} folder${slots.length === 1 ? "" : "s"} granted`
                  : `${grants.length} host folder${grants.length === 1 ? "" : "s"}`
                : "Managed & external storage"}
            </span>
          </summary>
          <div className="creation-tailscale-body">
            {storageError && (
              <p className="error" role="alert">
                {storageError}
              </p>
            )}
            {storageLoading && <p className="hint">Checking storage…</p>}
            {slots.length > 0 && (
              <ul className="storage-list">
                {slots.map((slot) => {
                  const granted = (grants ?? []).find(
                    (g) =>
                      g.kind === slot.kind &&
                      g.name === slot.name &&
                      g.service === slot.service &&
                      g.mountTarget === slot.mountTarget,
                  );
                  const health = granted
                    ? healthReports.find(
                        (h) =>
                          h.name === granted.name &&
                          h.service === granted.service &&
                          h.mountTarget === granted.mountTarget,
                      )
                    : undefined;
                  return (
                    <li
                      key={`${slot.kind}-${slot.name}-${slot.service}-${slot.mountTarget}`}
                      className="storage-item"
                      data-granted={String(Boolean(granted))}
                    >
                      <div className="storage-item-head">
                        <span className="storage-item-name">{slot.name}</span>
                        <span className="storage-tags">
                          <span className="storage-tag">{slot.access}</span>
                          {slot.required && (
                            <span className="storage-tag">Required</span>
                          )}
                          {health && (
                            <span
                              className={`storage-tag storage-tag-${health.state}`}
                            >
                              {health.state}
                            </span>
                          )}
                          {!granted && (
                            <span className="storage-tag storage-tag-pending">
                              Not granted
                            </span>
                          )}
                        </span>
                      </div>
                      {slot.description && (
                        <p className="storage-item-desc">{slot.description}</p>
                      )}
                      <dl className="storage-item-paths">
                        {granted && (
                          <>
                            <dt>Host</dt>
                            <dd>
                              <code>{granted.hostPath}</code>
                              {granted.fsType ? ` (${granted.fsType})` : ""}
                            </dd>
                          </>
                        )}
                        <dt>Mount</dt>
                        <dd>
                          <code>
                            {slot.service}:{slot.mountTarget}
                          </code>
                        </dd>
                      </dl>
                      {health?.message && (
                        <p className="error" role="alert">
                          {health.message}
                        </p>
                      )}
                      {health?.warnings?.map((w, i) => (
                        <p key={i} className="storage-item-desc">
                          {w}
                        </p>
                      ))}
                      <div className="storage-item-actions">
                        <button
                          type="button"
                          disabled={busy}
                          onClick={() => void handleGrantSlot(slot)}
                        >
                          {granted ? "Change folder…" : "Choose folder…"}
                        </button>
                        {granted && (
                          <button
                            type="button"
                            disabled={busy}
                            onClick={() => void handleRevokeGrant(granted)}
                          >
                            Revoke access
                          </button>
                        )}
                      </div>
                    </li>
                  );
                })}
              </ul>
            )}
            {(() => {
              const extraGrants = (grants ?? []).filter(
                (g) =>
                  !slots.some(
                    (s) =>
                      s.kind === g.kind &&
                      s.name === g.name &&
                      s.service === g.service &&
                      s.mountTarget === g.mountTarget,
                  ),
              );
              if (extraGrants.length === 0) return null;
              return (
                <ul className="storage-list">
                  {extraGrants.map((g) => {
                    const health = healthReports.find(
                      (h) =>
                        h.name === g.name &&
                        h.service === g.service &&
                        h.mountTarget === g.mountTarget,
                    );
                    return (
                      <li
                        key={`${g.kind}-${g.name}-${g.service}-${g.mountTarget}`}
                        className="storage-item"
                        data-granted="true"
                      >
                        <div className="storage-item-head">
                          <span className="storage-item-name">{g.name}</span>
                          <span className="storage-tags">
                            <span className="storage-tag">{g.access}</span>
                            {health && (
                              <span
                                className={`storage-tag storage-tag-${health.state}`}
                              >
                                {health.state}
                              </span>
                            )}
                          </span>
                        </div>
                        <dl className="storage-item-paths">
                          <dt>Host</dt>
                          <dd>
                            <code>{g.hostPath}</code>
                            {g.fsType ? ` (${g.fsType})` : ""}
                          </dd>
                          <dt>Mount</dt>
                          <dd>
                            <code>
                              {g.service}:{g.mountTarget}
                            </code>
                          </dd>
                        </dl>
                        {health?.message && (
                          <p className="error" role="alert">
                            {health.message}
                          </p>
                        )}
                        {health?.warnings?.map((w, i) => (
                          <p key={i} className="storage-item-desc">
                            {w}
                          </p>
                        ))}
                        <div className="storage-item-actions">
                          <button
                            type="button"
                            disabled={busy}
                            onClick={() => void handleRevokeGrant(g)}
                          >
                            Revoke access
                          </button>
                        </div>
                      </li>
                    );
                  })}
                </ul>
              );
            })()}
            {grants &&
              grants.length === 0 &&
              slots.length === 0 &&
              !storageLoading && (
                <p className="hint">
                  No external folders or user-selected host paths are currently
                  declared for this Pocket.
                </p>
              )}
            {coverage && (
              <div className="storage-backup">
                <h4 className="storage-backup-title">Backup coverage</h4>
                <dl className="storage-backup-grid">
                  <dt>Auto</dt>
                  <dd>
                    {coverage.autoVolumes.length > 0
                      ? coverage.autoVolumes.join(", ")
                      : "none"}
                  </dd>
                  <dt>Manual</dt>
                  <dd>
                    {coverage.manualVolumes.length > 0
                      ? coverage.manualVolumes.join(", ")
                      : "none"}
                  </dd>
                  {coverage.excludedVolumes.length > 0 && (
                    <>
                      <dt>Excluded</dt>
                      <dd>{coverage.excludedVolumes.join(", ")}</dd>
                    </>
                  )}
                </dl>
                {coverage.notes.map((note, idx) => (
                  <p key={idx} className="storage-backup-note">
                    {note}
                  </p>
                ))}
              </div>
            )}
          </div>
        </details>
      )}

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
                {isDocker
                  ? "Offline internal-bridge mode is currently supported on Podman Pockets only."
                  : "Run on an isolated internal bridge with no outbound internet, LAN, or DNS access. Localhost and Tailscale Serve still work."}
              </p>
            </div>
            <button
              type="button"
              role="switch"
              className="tailscale-switch"
              aria-checked={isOffline}
              aria-label={`Offline mode for ${project.manifest.metadata.name}`}
              disabled={busy || networkBusy || isDocker}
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
          <span className="creation-disclosure-meta">
            {hasMultipleServices ? "All services" : "Installed container"}
          </span>
        </summary>
        <div className="creation-logs-body">
          <div className="creation-data-actions">
            {hasMultipleServices && (
              <select
                aria-label="Service logs filter"
                value={selectedService}
                disabled={logsLoading}
                onChange={(e) => {
                  const next = e.target.value;
                  setSelectedService(next);
                  void loadLogs(next);
                }}
              >
                <option value="">All services</option>
                {serviceList.map((svc) => (
                  <option key={svc.name} value={svc.name}>
                    {svc.name}
                  </option>
                ))}
              </select>
            )}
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
