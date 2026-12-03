import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "./api";
import type { Project, ServiceStatusView } from "./CreationPanel";
import { ExternalDrivesControl } from "./ExternalDrivesControl";

interface StorageGrant {
  kind: "user-selected-volume" | "external-folder" | "network-share";
  name: string;
  service: string;
  mountTarget: string;
  hostPath: string;
  access: "read-only" | "read-write";
  fsType?: string | null;
  shareUrl?: string | null;
  shareUsername?: string | null;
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

const MEMORY_LIMIT_PRESETS: Array<{ label: string; bytes: number }> = [
  { label: "512 MiB", bytes: 512 * 1024 * 1024 },
  { label: "1 GiB", bytes: 1024 * 1024 * 1024 },
  { label: "2 GiB", bytes: 2 * 1024 * 1024 * 1024 },
  { label: "4 GiB", bytes: 4 * 1024 * 1024 * 1024 },
  { label: "6 GiB", bytes: 6 * 1024 * 1024 * 1024 },
  { label: "8 GiB", bytes: 8 * 1024 * 1024 * 1024 },
  { label: "12 GiB", bytes: 12 * 1024 * 1024 * 1024 },
  { label: "16 GiB", bytes: 16 * 1024 * 1024 * 1024 },
];

function formatMemoryLimit(bytes: number): string {
  const gib = bytes / (1024 * 1024 * 1024);
  if (Number.isInteger(gib) && gib >= 1) return `${gib} GiB`;
  const mib = Math.round(bytes / (1024 * 1024));
  return `${mib} MiB`;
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

  const serverMemoryBytes = project.memoryLimitBytes ?? null;
  const [pendingMemoryBytes, setPendingMemoryBytes] = useState<
    number | null | undefined
  >(undefined);
  const [memoryBusy, setMemoryBusy] = useState(false);
  const [memoryError, setMemoryError] = useState<string | null>(null);
  const [memoryRestartNotice, setMemoryRestartNotice] = useState(false);

  const [logs, setLogs] = useState<string | null>(null);
  const [logsLoading, setLogsLoading] = useState(false);
  const [logsError, setLogsError] = useState<string | null>(null);
  const [logsCopied, setLogsCopied] = useState(false);
  const [selectedService, setSelectedService] = useState<string>("");
  const copyTimerRef = useRef<number | null>(null);

  const [storageLoading, setStorageLoading] = useState(false);
  const [storageBusy, setStorageBusy] = useState(false);
  const [storageError, setStorageError] = useState<string | null>(null);
  const [storageRestartNotice, setStorageRestartNotice] = useState(false);
  const [newFolderAccess, setNewFolderAccess] = useState<
    "read-only" | "read-write"
  >("read-only");
  const [newFolderService, setNewFolderService] = useState<string>("");
  const [nasFormOpen, setNasFormOpen] = useState(false);
  const [nasShareUrl, setNasShareUrl] = useState("");
  const [nasUsername, setNasUsername] = useState("");
  const [nasPassword, setNasPassword] = useState("");
  const [nasConnecting, setNasConnecting] = useState(false);
  const [slots, setSlots] = useState<DeclaredStorageSlot[]>([]);
  const [grants, setGrants] = useState<StorageGrant[] | null>(null);
  const [healthReports, setHealthReports] = useState<GrantHealthReport[]>([]);
  const [coverage, setCoverage] = useState<BackupCoverageReport | null>(null);
  const [podmanExternalDrivesShared, setPodmanExternalDrivesShared] = useState<
    boolean | null
  >(null);

  const defaultExtraService =
    serviceList.find((s) => s.isEntrypoint)?.name ?? serviceList[0]?.name ?? "";

  // Clear optimistic override once the parent project prop reflects it.
  useEffect(() => {
    if (pendingMode !== null && serverMode === pendingMode) {
      setPendingMode(null);
    }
  }, [pendingMode, serverMode]);

  useEffect(() => {
    if (
      pendingMemoryBytes !== undefined &&
      serverMemoryBytes === pendingMemoryBytes
    ) {
      setPendingMemoryBytes(undefined);
    }
  }, [pendingMemoryBytes, serverMemoryBytes]);

  // Reset per-project UI state when switching Pockets.
  useEffect(() => {
    setPendingMode(null);
    setNetworkError(null);
    setRestartNotice(false);
    setPendingMemoryBytes(undefined);
    setMemoryError(null);
    setMemoryRestartNotice(false);
    setLogs(null);
    setLogsError(null);
    setLogsCopied(false);
    setSelectedService("");
    setSlots([]);
    setGrants(null);
    setHealthReports([]);
    setCoverage(null);
    setPodmanExternalDrivesShared(null);
    setStorageError(null);
    setStorageRestartNotice(false);
    setNewFolderAccess("read-only");
    setNewFolderService("");
    setNasFormOpen(false);
    setNasShareUrl("");
    setNasUsername("");
    setNasPassword("");
    setNasConnecting(false);
    return () => {
      if (copyTimerRef.current !== null) {
        window.clearTimeout(copyTimerRef.current);
        copyTimerRef.current = null;
      }
    };
  }, [project.id]);

  // Once the Pocket is stopped, updated network mode, memory limits, and folder mounts take effect on next start.
  useEffect(() => {
    if (!running) {
      setRestartNotice(false);
      setMemoryRestartNotice(false);
      setStorageRestartNotice(false);
    }
  }, [running]);

  const effectiveMode = pendingMode ?? serverMode;
  const isOffline = effectiveMode === "offline";
  const effectiveMemoryBytes =
    pendingMemoryBytes !== undefined ? pendingMemoryBytes : serverMemoryBytes;

  const handleChangeMemoryLimit = useCallback(
    async (rawValue: string) => {
      if (memoryBusy || busy) return;
      const nextBytes = rawValue === "" ? null : Number(rawValue);
      if (
        nextBytes !== null &&
        (!Number.isFinite(nextBytes) || nextBytes <= 0)
      ) {
        return;
      }
      setMemoryBusy(true);
      setMemoryError(null);
      setPendingMemoryBytes(nextBytes);
      try {
        const updated = await invoke<Project>("set_project_memory_limit", {
          id: project.id,
          memoryBytes: nextBytes,
        });
        setPendingMemoryBytes(updated?.memoryLimitBytes ?? nextBytes);
        setMemoryRestartNotice(running);
        onUpdated();
      } catch (err) {
        setPendingMemoryBytes(undefined);
        setMemoryError(errorMessage(err));
      } finally {
        setMemoryBusy(false);
      }
    },
    [busy, memoryBusy, onUpdated, project.id, running],
  );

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
      const [slotList, grantList, healthList, cov, runtimeOverview] =
        await Promise.all([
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
          !isDocker
            ? invoke<{
                engines?: Array<{
                  engine: string;
                  state: string;
                  capabilities?: { externalDrivesShared?: boolean | null };
                }>;
              }>("detect_runtime_overview").catch(() => null)
            : Promise.resolve(null),
        ]);
      setSlots(Array.isArray(slotList) ? slotList : []);
      setGrants(grantList);
      setHealthReports(healthList);
      setCoverage(cov);
      const podman = runtimeOverview?.engines?.find(
        (e) => e.engine === "podman" && e.state === "ready",
      );
      setPodmanExternalDrivesShared(
        podman?.capabilities?.externalDrivesShared ?? null,
      );
    } catch (err) {
      setStorageError(errorMessage(err));
    } finally {
      setStorageLoading(false);
    }
  }, [isDocker, project.id, storageLoading]);

  const handleGrantSlot = useCallback(
    async (slot: DeclaredStorageSlot) => {
      setStorageError(null);
      setStorageBusy(true);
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
        if (running) setStorageRestartNotice(true);
        await loadStorageDetails();
        onUpdated();
      } catch (err) {
        setStorageError(errorMessage(err));
      } finally {
        setStorageBusy(false);
      }
    },
    [loadStorageDetails, onUpdated, project.id, running],
  );

  const handleChangeGrant = useCallback(
    async (grant: StorageGrant) => {
      setStorageError(null);
      setStorageBusy(true);
      try {
        const result = await invoke<unknown>("set_storage_grant", {
          id: project.id,
          environment: "installed",
          kind: grant.kind,
          name: grant.name,
          service: grant.service,
          mountTarget: grant.mountTarget,
          access: grant.access,
          workload: null,
        });
        if (result === null) return; // User cancelled folder picker.
        if (running) setStorageRestartNotice(true);
        await loadStorageDetails();
        onUpdated();
      } catch (err) {
        setStorageError(errorMessage(err));
      } finally {
        setStorageBusy(false);
      }
    },
    [loadStorageDetails, onUpdated, project.id, running],
  );

  const handleAddExtraFolder = useCallback(async () => {
    setStorageError(null);
    setStorageBusy(true);
    try {
      const targetService =
        newFolderService || defaultExtraService || undefined;
      const args: Record<string, unknown> = {
        id: project.id,
        environment: "installed",
        access: newFolderAccess,
      };
      if (targetService) {
        args.service = targetService;
      }
      const result = await invoke<unknown>("add_storage_grant", args);
      if (result === null) return; // User cancelled folder picker.
      if (running) setStorageRestartNotice(true);
      await loadStorageDetails();
      onUpdated();
    } catch (err) {
      setStorageError(errorMessage(err));
    } finally {
      setStorageBusy(false);
    }
  }, [
    defaultExtraService,
    loadStorageDetails,
    newFolderAccess,
    newFolderService,
    onUpdated,
    project.id,
    running,
  ]);

  const handleAddNasShare = useCallback(
    async (event: React.FormEvent) => {
      event.preventDefault();
      if (!nasShareUrl.trim() || nasConnecting) return;
      setStorageError(null);
      setStorageBusy(true);
      setNasConnecting(true);
      try {
        const targetService =
          newFolderService || defaultExtraService || undefined;
        const args: Record<string, unknown> = {
          id: project.id,
          environment: "installed",
          shareUrl: nasShareUrl.trim(),
          access: newFolderAccess,
        };
        if (targetService) args.service = targetService;
        if (nasUsername.trim()) args.username = nasUsername.trim();
        if (nasPassword) args.password = nasPassword;

        await invoke<unknown>("add_nas_storage_grant", args);
        setNasShareUrl("");
        setNasUsername("");
        setNasPassword("");
        setNasFormOpen(false);
        if (running) setStorageRestartNotice(true);
        await loadStorageDetails();
        onUpdated();
      } catch (err) {
        setStorageError(errorMessage(err));
      } finally {
        setNasConnecting(false);
        setStorageBusy(false);
      }
    },
    [
      defaultExtraService,
      loadStorageDetails,
      nasConnecting,
      nasPassword,
      nasShareUrl,
      nasUsername,
      newFolderAccess,
      newFolderService,
      onUpdated,
      project.id,
      running,
    ],
  );

  const handleRevokeGrant = useCallback(
    async (grant: StorageGrant) => {
      setStorageError(null);
      setStorageBusy(true);
      try {
        await invoke<boolean>("revoke_storage_grant", {
          id: project.id,
          environment: "installed",
          kind: grant.kind,
          name: grant.name,
          service: grant.service,
          mountTarget: grant.mountTarget,
        });
        if (running) setStorageRestartNotice(true);
        await loadStorageDetails();
        onUpdated();
      } catch (err) {
        setStorageError(errorMessage(err));
      } finally {
        setStorageBusy(false);
      }
    },
    [loadStorageDetails, onUpdated, project.id, running],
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
                ? (() => {
                    const extraCount = grants.filter(
                      (g) =>
                        !slots.some(
                          (s) =>
                            s.kind === g.kind &&
                            s.name === g.name &&
                            s.service === g.service &&
                            s.mountTarget === g.mountTarget,
                        ),
                    ).length;
                    if (slots.length > 0) {
                      const grantedSlots = slots.filter((slot) =>
                        grants.some(
                          (g) =>
                            g.kind === slot.kind &&
                            g.name === slot.name &&
                            g.service === slot.service &&
                            g.mountTarget === slot.mountTarget,
                        ),
                      ).length;
                      if (extraCount > 0) {
                        return `${grantedSlots}/${slots.length} + ${extraCount} extra`;
                      }
                      return `${grantedSlots}/${slots.length} folder${slots.length === 1 ? "" : "s"} granted`;
                    }
                    return `${grants.length} host folder${grants.length === 1 ? "" : "s"}`;
                  })()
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
                      data-health={
                        health?.state ?? (granted ? "ready" : "pending")
                      }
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
                          disabled={busy || storageBusy}
                          onClick={() => void handleGrantSlot(slot)}
                        >
                          {granted ? "Change folder…" : "Choose folder…"}
                        </button>
                        {granted && (
                          <button
                            type="button"
                            disabled={busy || storageBusy}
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
                        data-health={health?.state ?? "ready"}
                      >
                        <div className="storage-item-head">
                          <span className="storage-item-name">{g.name}</span>
                          <span className="storage-tags">
                            {g.kind === "network-share" && (
                              <span className="storage-tag">NAS (SMB)</span>
                            )}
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
                          {g.kind === "network-share" ? (
                            <>
                              <dt>Share</dt>
                              <dd>
                                <code>{g.shareUrl ?? g.hostPath}</code>
                                {g.shareUsername
                                  ? ` (${g.shareUsername})`
                                  : " (guest)"}
                              </dd>
                            </>
                          ) : (
                            <>
                              <dt>Host</dt>
                              <dd>
                                <code>{g.hostPath}</code>
                                {g.fsType ? ` (${g.fsType})` : ""}
                              </dd>
                            </>
                          )}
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
                          {g.kind !== "network-share" && (
                            <button
                              type="button"
                              disabled={busy || storageBusy}
                              onClick={() => void handleChangeGrant(g)}
                            >
                              Change folder…
                            </button>
                          )}
                          <button
                            type="button"
                            disabled={busy || storageBusy}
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
                  No host folders are currently granted to this Pocket.
                </p>
              )}
            {grants !== null && (
              <div className="storage-add-row">
                <span className="storage-add-label">
                  Grant another host folder
                </span>
                <span className="storage-add-controls">
                  <select
                    aria-label="Access mode for additional folder"
                    value={newFolderAccess}
                    disabled={busy || storageBusy}
                    onChange={(e) =>
                      setNewFolderAccess(
                        e.target.value === "read-write"
                          ? "read-write"
                          : "read-only",
                      )
                    }
                  >
                    <option value="read-only">read-only</option>
                    <option value="read-write">read-write</option>
                  </select>
                  {hasMultipleServices && (
                    <select
                      aria-label="Target service for additional folder"
                      value={newFolderService || defaultExtraService}
                      disabled={busy || storageBusy}
                      onChange={(e) => setNewFolderService(e.target.value)}
                    >
                      {serviceList.map((svc) => (
                        <option key={svc.name} value={svc.name}>
                          {svc.name}
                        </option>
                      ))}
                    </select>
                  )}
                  <button
                    type="button"
                    disabled={busy || storageBusy}
                    onClick={() => void handleAddExtraFolder()}
                  >
                    + Add folder…
                  </button>
                  {!isDocker && (
                    <button
                      type="button"
                      disabled={busy || storageBusy}
                      onClick={() => {
                        setStorageError(null);
                        setNasFormOpen((open) => !open);
                      }}
                    >
                      + Add NAS share…
                    </button>
                  )}
                </span>
              </div>
            )}
            {grants !== null && !isDocker && nasFormOpen && (
              <form
                className="storage-nas-form"
                onSubmit={(e) => void handleAddNasShare(e)}
              >
                <div className="storage-nas-head">
                  <span className="storage-item-name">Connect NAS (SMB)</span>
                  <span className="storage-tag">{newFolderAccess}</span>
                </div>
                <p className="storage-item-desc">
                  Mounts the SMB share directly inside the Podman VM. Your
                  password is stored locally with owner-only permissions and
                  never written to <code>pocket.yaml</code>.
                </p>
                <label className="storage-nas-field">
                  <span>SMB share path</span>
                  <input
                    type="text"
                    required
                    aria-label="SMB share path"
                    placeholder="smb://nas.local/Plex_/Movies"
                    value={nasShareUrl}
                    disabled={busy || storageBusy}
                    onChange={(e) => setNasShareUrl(e.target.value)}
                  />
                </label>
                <div className="storage-nas-creds">
                  <label className="storage-nas-field">
                    <span>Username (optional)</span>
                    <input
                      type="text"
                      aria-label="NAS username"
                      placeholder="Leave blank for guest"
                      autoComplete="username"
                      value={nasUsername}
                      disabled={busy || storageBusy}
                      onChange={(e) => setNasUsername(e.target.value)}
                    />
                  </label>
                  <label className="storage-nas-field">
                    <span>Password (optional)</span>
                    <input
                      type="password"
                      aria-label="NAS password"
                      placeholder="Optional"
                      autoComplete="current-password"
                      value={nasPassword}
                      disabled={busy || storageBusy}
                      onChange={(e) => setNasPassword(e.target.value)}
                    />
                  </label>
                </div>
                <div className="storage-item-actions">
                  <button
                    type="submit"
                    className="button-primary"
                    disabled={busy || storageBusy || !nasShareUrl.trim()}
                  >
                    {nasConnecting ? "Connecting…" : "Connect & add"}
                  </button>
                  <button
                    type="button"
                    disabled={nasConnecting}
                    onClick={() => {
                      setNasFormOpen(false);
                      setNasPassword("");
                    }}
                  >
                    Cancel
                  </button>
                </div>
              </form>
            )}
            {storageRestartNotice && (
              <p className="hint" role="status">
                Restart this Pocket to apply the updated folder mounts inside
                the running container.
              </p>
            )}
            {!isDocker && podmanExternalDrivesShared !== null && (
              <ExternalDrivesControl
                externalDrivesShared={podmanExternalDrivesShared}
                mode="storage"
                disabled={busy || storageBusy}
                onEnabled={() => {
                  void loadStorageDetails();
                  onUpdated();
                }}
              />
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

      <details className="creation-resources">
        <summary className="section-disclosure">
          Resources
          <span className="creation-disclosure-meta">
            {effectiveMemoryBytes !== null
              ? `${formatMemoryLimit(effectiveMemoryBytes)} limit`
              : isV2
                ? "App default"
                : "Default (512 MiB)"}
          </span>
        </summary>
        <div className="creation-tailscale-body">
          <div className="creation-tailscale-row">
            <div className="creation-tailscale-label">
              <span>Memory limit</span>
              <p className="hint">
                Upper RAM ceiling per container (does not reserve RAM while
                idle). Increase if this Pocket needs more headroom for media
                scanning, transcoding, or large workloads.
              </p>
            </div>
            <select
              className="resource-limit-select"
              aria-label={`Memory limit for ${project.manifest.metadata.name}`}
              value={
                effectiveMemoryBytes === null
                  ? ""
                  : String(effectiveMemoryBytes)
              }
              disabled={busy || memoryBusy}
              onChange={(e) => void handleChangeMemoryLimit(e.target.value)}
            >
              <option value="">
                {isV2 ? "App default" : "Default (512 MiB)"}
              </option>
              {MEMORY_LIMIT_PRESETS.map((opt) => (
                <option key={opt.bytes} value={String(opt.bytes)}>
                  {opt.label}
                </option>
              ))}
              {effectiveMemoryBytes !== null &&
                !MEMORY_LIMIT_PRESETS.some(
                  (opt) => opt.bytes === effectiveMemoryBytes,
                ) && (
                  <option value={String(effectiveMemoryBytes)}>
                    {formatMemoryLimit(effectiveMemoryBytes)}
                  </option>
                )}
            </select>
          </div>
          {memoryRestartNotice && (
            <p className="hint" role="status">
              Restart this Pocket to apply the updated memory limit.
            </p>
          )}
          {memoryError && (
            <p className="error" role="alert">
              {memoryError}
            </p>
          )}
        </div>
      </details>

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
