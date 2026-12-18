import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "./api";
import type { Project, ServiceStatusView } from "./CreationPanel";
import { ExternalDrivesControl } from "./ExternalDrivesControl";
import { IconAlertTriangle, IconFolder, IconNas } from "./Icons";
import {
  describeMemoryWarningShort,
  evaluateStartMemoryWarning,
  formatMemoryBudget,
  getPocketMemoryBudget,
  type MemoryRuntimeOverview,
  type MemoryUsageLike,
  type OtherRunningProjectContext,
} from "./memoryBudget";
import { Segmented } from "./Status";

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
  { label: "256 MiB", bytes: 256 * 1024 * 1024 },
  { label: "512 MiB", bytes: 512 * 1024 * 1024 },
  { label: "1 GiB", bytes: 1024 * 1024 * 1024 },
  { label: "2 GiB", bytes: 2 * 1024 * 1024 * 1024 },
  { label: "4 GiB", bytes: 4 * 1024 * 1024 * 1024 },
  { label: "6 GiB", bytes: 6 * 1024 * 1024 * 1024 },
  { label: "8 GiB", bytes: 8 * 1024 * 1024 * 1024 },
  { label: "12 GiB", bytes: 12 * 1024 * 1024 * 1024 },
  { label: "16 GiB", bytes: 16 * 1024 * 1024 * 1024 },
  { label: "24 GiB", bytes: 24 * 1024 * 1024 * 1024 },
  { label: "32 GiB", bytes: 32 * 1024 * 1024 * 1024 },
  { label: "48 GiB", bytes: 48 * 1024 * 1024 * 1024 },
  { label: "64 GiB", bytes: 64 * 1024 * 1024 * 1024 },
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

function abbreviateHostPath(raw: string): string {
  const macMatch = /^\/Users\/[^/]+(\/.*)?$/.exec(raw);
  if (macMatch) return `~${macMatch[1] ?? ""}`;
  const linuxMatch = /^\/home\/[^/]+(\/.*)?$/.exec(raw);
  if (linuxMatch) return `~${linuxMatch[1] ?? ""}`;
  return raw;
}

function predictExtraMountTarget(
  hostPath: string,
  usedMounts: Set<string>,
): string {
  const trimmed = hostPath.replace(/\/+$/, "");
  const leaf = trimmed.split("/").pop() ?? "";
  const slug =
    leaf
      .toLowerCase()
      .replace(/[^a-z0-9]+/g, "-")
      .replace(/^-+|-+$/g, "") || "folder";
  let candidate = `/mnt/${slug}`;
  let idx = 2;
  while (usedMounts.has(candidate) && idx < 100) {
    candidate = `/mnt/${slug}-${idx}`;
    idx += 1;
  }
  return candidate;
}

function formatAccessLabel(access: string): string {
  return access === "read-write" || access === "rw"
    ? "Read & write"
    : "Read-only";
}

function accessExplanation(access: "read-only" | "read-write"): string {
  return access === "read-write"
    ? "The app can read, edit, and delete files in this folder."
    : "The app can read files but never change them.";
}

function isUnhealthyState(state?: string | null): boolean {
  return (
    state === "disconnected" ||
    state === "permission-denied" ||
    state === "vm-not-shared"
  );
}

function unhealthyStatusText(kind: string, state: string): string {
  if (kind === "network-share" && state === "disconnected") {
    return "Can't reach share";
  }
  if (state === "disconnected") return "Folder unavailable";
  if (state === "permission-denied") return "Permission denied";
  if (state === "vm-not-shared") return "Drive not shared with VM";
  return state;
}

interface InstalledRuntimeControlsProps {
  project: Project;
  running: boolean;
  statusLoading?: boolean;
  runtimeReady: boolean;
  busy: boolean;
  restarting?: boolean;
  services?: ServiceStatusView[];
  runtimeOverview?: MemoryRuntimeOverview | null;
  usageByProject?: Record<string, MemoryUsageLike>;
  otherRunningContext?: OtherRunningProjectContext;
  onUpdated: () => void;
  onRestart?: (projectOverride?: Project) => Promise<boolean> | void;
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
  statusLoading = false,
  runtimeReady,
  busy,
  restarting = false,
  services,
  runtimeOverview,
  usageByProject,
  otherRunningContext,
  onUpdated,
  onRestart,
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
  const [pendingServiceMemoryLimits, setPendingServiceMemoryLimits] = useState<
    Record<string, number | null>
  >({});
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
  const [pendingFolderPath, setPendingFolderPath] = useState<string | null>(
    null,
  );
  const [reconnectingKey, setReconnectingKey] = useState<string | null>(null);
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
  const [podmanVmIsolated, setPodmanVmIsolated] = useState<boolean | null>(
    null,
  );
  const wasRunningRef = useRef(running);

  // Direct SMB NAS mounts in Pockets are supported on Docker (built-in CIFS
  // volume driver) and macOS Podman Machine (VM-side mount.cifs). Native Linux
  // Podman mounts SMB shares on the host and grants them via `+ Add a folder`.
  const isNativeLinuxPodman =
    !isDocker &&
    (project.runtimeBinding?.provider === "podman-native" ||
      podmanVmIsolated === false);
  const supportsDirectNasShare = isDocker || !isNativeLinuxPodman;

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

  useEffect(() => {
    setPendingServiceMemoryLimits((prev) => {
      const keys = Object.keys(prev);
      if (keys.length === 0) return prev;
      const serverMap = project.serviceMemoryLimits ?? {};
      let changed = false;
      const next: Record<string, number | null> = {};
      for (const key of keys) {
        const serverVal = serverMap[key] ?? null;
        if (serverVal === prev[key]) {
          changed = true;
        } else {
          next[key] = prev[key];
        }
      }
      return changed ? next : prev;
    });
  }, [project.serviceMemoryLimits]);

  // Reset per-project UI state when switching Pockets.
  useEffect(() => {
    setPendingMode(null);
    setNetworkError(null);
    setRestartNotice(false);
    setPendingMemoryBytes(undefined);
    setPendingServiceMemoryLimits({});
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
    setPodmanVmIsolated(null);
    setStorageError(null);
    setStorageRestartNotice(false);
    setNewFolderAccess("read-only");
    setNewFolderService("");
    setPendingFolderPath(null);
    setReconnectingKey(null);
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
  // Ignore transient status-loading pulses so an in-flight refresh does not wipe out a just-shown notice.
  useEffect(() => {
    if (!running && !statusLoading) {
      setRestartNotice(false);
      setMemoryRestartNotice(false);
      setStorageRestartNotice(false);
    }
    setStorageError(null);
  }, [running, statusLoading]);

  const effectiveMode = pendingMode ?? serverMode;
  const isOffline = effectiveMode === "offline";
  const effectiveMemoryBytes =
    pendingMemoryBytes !== undefined ? pendingMemoryBytes : serverMemoryBytes;
  const effectiveServiceMemoryLimits: Record<string, number> = (() => {
    const merged: Record<string, number> = {
      ...(project.serviceMemoryLimits ?? {}),
    };
    for (const [svc, val] of Object.entries(pendingServiceMemoryLimits)) {
      if (val === null) {
        delete merged[svc];
      } else {
        merged[svc] = val;
      }
    }
    return merged;
  })();
  const perServiceDefaults = Object.entries(
    project.serviceDefaultMemoryLimits ?? {},
  );
  const showPerServiceMemory = isV2 && perServiceDefaults.length > 1;
  const customServiceOverrideCount = Object.keys(
    effectiveServiceMemoryLimits,
  ).length;
  const hasAnyMemoryOverride =
    effectiveMemoryBytes !== null || customServiceOverrideCount > 0;
  const currentBudget = getPocketMemoryBudget(
    project,
    effectiveMemoryBytes,
    effectiveServiceMemoryLimits,
  );
  const effectiveServiceCount = Math.max(
    1,
    project.serviceCount ?? (serviceList.length > 0 ? serviceList.length : 1),
  );
  const targetEngine =
    project.runtimeBinding?.engine ?? runtimeOverview?.defaultEngine;
  const targetEngineEntry = runtimeOverview?.engines.find(
    (entry) => entry.engine === targetEngine,
  );
  const hostMemoryBytes =
    targetEngineEntry?.capabilities.hostMemoryBytes ?? null;
  const availableMemoryPresets = MEMORY_LIMIT_PRESETS.filter((opt) => {
    // Always offer up to 16 GiB; show 24–64 GiB when host RAM supports it
    // (or when host RAM is unknown).
    if (opt.bytes <= 16 * 1024 * 1024 * 1024) return true;
    if (
      typeof hostMemoryBytes === "number" &&
      Number.isFinite(hostMemoryBytes) &&
      hostMemoryBytes > 0
    ) {
      return opt.bytes <= hostMemoryBytes;
    }
    return true;
  });

  const memoryBudgetWarning = evaluateStartMemoryWarning(
    project,
    runtimeOverview,
    usageByProject,
    effectiveMemoryBytes,
    otherRunningContext,
    effectiveServiceMemoryLimits,
  );
  const defaultMemoryLabel = (() => {
    const baseBytes = project.defaultMemoryLimitBytes ?? null;
    const maxBytes = project.defaultMemoryLimitMaxBytes ?? null;
    if (baseBytes !== null && baseBytes > 0) {
      if (maxBytes !== null && maxBytes > baseBytes) {
        return `App default (${formatMemoryLimit(baseBytes)}–${formatMemoryLimit(maxBytes)})`;
      }
      return `${isV2 ? "App default" : "Default"} (${formatMemoryLimit(baseBytes)})`;
    }
    return isV2 ? "App default (2 GiB)" : "Default (512 MiB)";
  })();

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

  const handleChangeServiceMemoryLimit = useCallback(
    async (serviceName: string, rawValue: string) => {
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
      setPendingServiceMemoryLimits((prev) => ({
        ...prev,
        [serviceName]: nextBytes,
      }));
      try {
        const updated = await invoke<Project>("set_project_memory_limit", {
          id: project.id,
          service: serviceName,
          memoryBytes: nextBytes,
        });
        const confirmed = updated?.serviceMemoryLimits?.[serviceName] ?? null;
        setPendingServiceMemoryLimits((prev) => ({
          ...prev,
          [serviceName]: confirmed,
        }));
        setMemoryRestartNotice(running);
        onUpdated();
      } catch (err) {
        setPendingServiceMemoryLimits((prev) => {
          const next = { ...prev };
          delete next[serviceName];
          return next;
        });
        setMemoryError(errorMessage(err));
      } finally {
        setMemoryBusy(false);
      }
    },
    [busy, memoryBusy, onUpdated, project.id, running],
  );

  const handleRestartPocket = useCallback(async () => {
    if (!onRestart || busy || restarting || !runtimeReady) return;
    const restarted = await onRestart({
      ...project,
      memoryLimitBytes: effectiveMemoryBytes,
      serviceMemoryLimits: effectiveServiceMemoryLimits,
    });
    if (restarted === true) {
      setRestartNotice(false);
      setMemoryRestartNotice(false);
      setStorageRestartNotice(false);
    }
  }, [
    busy,
    effectiveMemoryBytes,
    effectiveServiceMemoryLimits,
    onRestart,
    project,
    restarting,
    runtimeReady,
  ]);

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
                  capabilities?: {
                    externalDrivesShared?: boolean | null;
                    vmIsolated?: boolean;
                  };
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
      setPodmanVmIsolated(
        typeof podman?.capabilities?.vmIsolated === "boolean"
          ? podman.capabilities.vmIsolated
          : null,
      );
    } catch (err) {
      setStorageError(errorMessage(err));
    } finally {
      setStorageLoading(false);
    }
  }, [isDocker, project.id, storageLoading]);

  // Re-check folder mount health automatically when a Pocket finishes starting
  // (e.g. after the user restarts it to apply newly granted folders).
  useEffect(() => {
    if (statusLoading) return;
    const wasRunning = wasRunningRef.current;
    wasRunningRef.current = running;
    if (!wasRunning && running && grants !== null && !storageLoading) {
      void loadStorageDetails();
    }
  }, [grants, loadStorageDetails, running, statusLoading, storageLoading]);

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

  const handlePickExtraFolder = useCallback(async () => {
    setStorageError(null);
    setNasFormOpen(false);
    try {
      const picked = await invoke<string | null>("pick_storage_folder");
      if (!picked) return;
      setNewFolderAccess("read-only");
      setPendingFolderPath(picked);
    } catch (err) {
      setStorageError(errorMessage(err));
    }
  }, []);

  const handleConfirmExtraFolder = useCallback(async () => {
    if (!pendingFolderPath) return;
    setStorageError(null);
    setStorageBusy(true);
    try {
      const targetService =
        newFolderService || defaultExtraService || undefined;
      const args: Record<string, unknown> = {
        id: project.id,
        environment: "installed",
        hostPath: pendingFolderPath,
        access: newFolderAccess,
      };
      if (targetService) {
        args.service = targetService;
      }
      const result = await invoke<unknown>("add_storage_grant", args);
      if (result === null) return;
      setPendingFolderPath(null);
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
    pendingFolderPath,
    project.id,
    running,
  ]);

  const handleReconnectNasGrant = useCallback(
    async (grant: StorageGrant) => {
      const key = `${grant.kind}-${grant.name}-${grant.service}-${grant.mountTarget}`;
      setStorageError(null);
      setStorageBusy(true);
      setReconnectingKey(key);
      try {
        await invoke<GrantHealthReport>("reconnect_nas_storage_grant", {
          id: project.id,
          environment: "installed",
          name: grant.name,
          service: grant.service,
          mountTarget: grant.mountTarget,
        });
        await loadStorageDetails();
        onUpdated();
      } catch (err) {
        setStorageError(errorMessage(err));
      } finally {
        setReconnectingKey(null);
        setStorageBusy(false);
      }
    },
    [loadStorageDetails, onUpdated, project.id],
  );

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

      {isV2 &&
        (() => {
          const matchedExtraGrants = (grants ?? []).filter(
            (g) =>
              !slots.some(
                (s) =>
                  s.kind === g.kind &&
                  s.name === g.name &&
                  s.service === g.service &&
                  s.mountTarget === g.mountTarget,
              ),
          );
          const findHealth = (
            name: string,
            service: string,
            mountTarget: string,
          ) =>
            healthReports.find(
              (h) =>
                h.name === name &&
                h.service === service &&
                h.mountTarget === mountTarget,
            );
          const slotMatches = slots.map((slot) => {
            const granted = (grants ?? []).find(
              (g) =>
                g.kind === slot.kind &&
                g.name === slot.name &&
                g.service === slot.service &&
                g.mountTarget === slot.mountTarget,
            );
            const health = granted
              ? findHealth(granted.name, granted.service, granted.mountTarget)
              : undefined;
            return { slot, granted, health };
          });
          const extraMatches = matchedExtraGrants.map((grant) => ({
            grant,
            health: findHealth(grant.name, grant.service, grant.mountTarget),
          }));

          const grantedCount = grants?.length ?? 0;
          const ungrantedRequiredCount = slotMatches.filter(
            (m) => !m.granted && m.slot.required,
          ).length;
          const unhealthyCount =
            slotMatches.filter(
              (m) => m.granted && isUnhealthyState(m.health?.state),
            ).length +
            extraMatches.filter((m) => isUnhealthyState(m.health?.state))
              .length;
          const attentionCount = unhealthyCount + ungrantedRequiredCount;
          const totalDisplayCount = grantedCount + ungrantedRequiredCount;

          let headerMeta = "Managed & external storage";
          if (grants !== null) {
            if (attentionCount > 0) {
              const folderWord = totalDisplayCount === 1 ? "folder" : "folders";
              headerMeta = `${totalDisplayCount} ${folderWord} · ${attentionCount} needs attention`;
            } else if (grantedCount > 0) {
              const folderWord = grantedCount === 1 ? "folder" : "folders";
              const connectedWord =
                grantedCount === 1 ? "connected" : "all connected";
              headerMeta = `${grantedCount} ${folderWord} · ${connectedWord}`;
            } else if (slots.length > 0) {
              headerMeta = "None set";
            } else {
              headerMeta = "No folders";
            }
          }

          const usedMounts = new Set<string>([
            ...slots.map((s) => s.mountTarget),
            ...(grants ?? []).map((g) => g.mountTarget),
          ]);
          const pendingMountTarget = pendingFolderPath
            ? predictExtraMountTarget(pendingFolderPath, usedMounts)
            : null;
          const formatTarget = (service: string, mountTarget: string) =>
            hasMultipleServices ? `${service}:${mountTarget}` : mountTarget;

          return (
            <details
              className="creation-storage"
              onToggle={(event) => {
                if (!event.currentTarget.open) {
                  setStorageError(null);
                  return;
                }
                if (grants === null && !storageLoading) {
                  void loadStorageDetails();
                }
              }}
            >
              <summary className="section-disclosure">
                Storage &amp; permissions
                <span
                  className={
                    attentionCount > 0
                      ? "creation-disclosure-meta storage-meta-warn"
                      : "creation-disclosure-meta"
                  }
                >
                  {headerMeta}
                </span>
              </summary>
              <div className="storage-body">
                {storageError && (
                  <div className="error-row">
                    <p className="error" role="alert">
                      {storageError}
                    </p>
                    <button
                      type="button"
                      className="error-dismiss"
                      onClick={() => setStorageError(null)}
                    >
                      Dismiss
                    </button>
                  </div>
                )}
                {storageLoading && <p className="hint">Checking storage…</p>}

                {(slotMatches.length > 0 || extraMatches.length > 0) && (
                  <ul className="storage-list">
                    {slotMatches.map(({ slot, granted, health }) => {
                      const unhealthy =
                        Boolean(granted) && isUnhealthyState(health?.state);
                      const healthState =
                        health?.state ?? (granted ? "ready" : "pending");
                      return (
                        <li
                          key={`${slot.kind}-${slot.name}-${slot.service}-${slot.mountTarget}`}
                          className="storage-item"
                          data-granted={String(Boolean(granted))}
                          data-health={healthState}
                        >
                          <span className="storage-item-icon">
                            <IconFolder size={15} />
                          </span>
                          <div className="storage-item-main">
                            <div className="storage-item-head">
                              <span className="storage-item-name">
                                {slot.name}
                              </span>
                              <span className="storage-item-access">
                                {formatAccessLabel(slot.access)}
                              </span>
                              {granted ? (
                                unhealthy && health ? (
                                  <span className="storage-item-warn">
                                    <span
                                      className="storage-pip-warn"
                                      aria-hidden="true"
                                    />
                                    {unhealthyStatusText(
                                      slot.kind,
                                      health.state,
                                    )}
                                  </span>
                                ) : (
                                  <span
                                    className="storage-pip-ok"
                                    aria-label="Connected"
                                    title="Connected"
                                  />
                                )
                              ) : slot.required ? (
                                <span className="storage-item-warn">
                                  <span
                                    className="storage-pip-warn"
                                    aria-hidden="true"
                                  />
                                  Required · not set
                                </span>
                              ) : (
                                <span className="storage-item-access">
                                  Not set
                                </span>
                              )}
                            </div>
                            {slot.description && (
                              <p className="storage-item-desc">
                                {slot.description}
                              </p>
                            )}
                            <p className="storage-item-mapping">
                              {granted ? (
                                <>
                                  <span
                                    className="storage-mapping-src"
                                    title={granted.hostPath}
                                  >
                                    {abbreviateHostPath(granted.hostPath)}
                                  </span>
                                  <span className="storage-mapping-dst">
                                    {" "}
                                    →{" "}
                                    {formatTarget(
                                      slot.service,
                                      slot.mountTarget,
                                    )}
                                  </span>
                                </>
                              ) : (
                                <span className="storage-mapping-dst">
                                  →{" "}
                                  {formatTarget(slot.service, slot.mountTarget)}
                                </span>
                              )}
                            </p>
                            {unhealthy && health?.message && (
                              <p className="storage-item-alert" role="alert">
                                {health.message}
                              </p>
                            )}
                            {health?.warnings?.map((w, i) => (
                              <p key={i} className="storage-item-desc">
                                {w}
                              </p>
                            ))}
                          </div>
                          <div className="storage-item-actions">
                            {granted ? (
                              <>
                                <button
                                  type="button"
                                  className="storage-action-link"
                                  aria-label={`Change ${slot.name}`}
                                  disabled={busy || storageBusy}
                                  onClick={() => void handleGrantSlot(slot)}
                                >
                                  Change
                                </button>
                                <button
                                  type="button"
                                  className="storage-action-link"
                                  aria-label={`Revoke ${slot.name}`}
                                  disabled={busy || storageBusy}
                                  onClick={() =>
                                    void handleRevokeGrant(granted)
                                  }
                                >
                                  Revoke
                                </button>
                              </>
                            ) : (
                              <button
                                type="button"
                                className="storage-action-btn"
                                aria-label={`Set ${slot.name}`}
                                disabled={busy || storageBusy}
                                onClick={() => void handleGrantSlot(slot)}
                              >
                                Set
                              </button>
                            )}
                          </div>
                        </li>
                      );
                    })}

                    {extraMatches.map(({ grant, health }) => {
                      const isNas = grant.kind === "network-share";
                      const unhealthy = isUnhealthyState(health?.state);
                      const healthState = health?.state ?? "ready";
                      const rowKey = `${grant.kind}-${grant.name}-${grant.service}-${grant.mountTarget}`;
                      const reconnecting = reconnectingKey === rowKey;
                      const sourceText = isNas
                        ? `${grant.shareUrl ?? grant.hostPath}${grant.shareUsername ? ` · ${grant.shareUsername}` : ""}`
                        : abbreviateHostPath(grant.hostPath);
                      return (
                        <li
                          key={rowKey}
                          className="storage-item"
                          data-granted="true"
                          data-health={healthState}
                        >
                          <span className="storage-item-icon">
                            {isNas ? (
                              <IconNas size={15} />
                            ) : (
                              <IconFolder size={15} />
                            )}
                          </span>
                          <div className="storage-item-main">
                            <div className="storage-item-head">
                              <span className="storage-item-name">
                                {grant.name}
                              </span>
                              <span className="storage-item-access">
                                {formatAccessLabel(grant.access)}
                              </span>
                              {unhealthy && health ? (
                                <span className="storage-item-warn">
                                  <span
                                    className="storage-pip-warn"
                                    aria-hidden="true"
                                  />
                                  {unhealthyStatusText(
                                    grant.kind,
                                    health.state,
                                  )}
                                </span>
                              ) : (
                                <span
                                  className="storage-pip-ok"
                                  aria-label="Connected"
                                  title="Connected"
                                />
                              )}
                            </div>
                            <p className="storage-item-mapping">
                              <span
                                className="storage-mapping-src"
                                title={
                                  isNas
                                    ? (grant.shareUrl ?? grant.hostPath)
                                    : grant.hostPath
                                }
                              >
                                {sourceText}
                              </span>
                              <span className="storage-mapping-dst">
                                {" "}
                                →{" "}
                                {formatTarget(grant.service, grant.mountTarget)}
                              </span>
                            </p>
                            {unhealthy &&
                              health?.message &&
                              !(isNas && health.state === "disconnected") && (
                                <p className="storage-item-alert" role="alert">
                                  {health.message}
                                </p>
                              )}
                            {health?.warnings?.map((w, i) => (
                              <p key={i} className="storage-item-desc">
                                {w}
                              </p>
                            ))}
                          </div>
                          <div className="storage-item-actions">
                            {isNas && unhealthy && (
                              <button
                                type="button"
                                className="storage-action-btn"
                                aria-label={`Reconnect ${grant.name}`}
                                disabled={busy || storageBusy}
                                onClick={() =>
                                  void handleReconnectNasGrant(grant)
                                }
                              >
                                {reconnecting ? "Reconnecting…" : "Reconnect"}
                              </button>
                            )}
                            {!isNas && (
                              <button
                                type="button"
                                className="storage-action-link"
                                aria-label={`Change ${grant.name}`}
                                disabled={busy || storageBusy}
                                onClick={() => void handleChangeGrant(grant)}
                              >
                                Change
                              </button>
                            )}
                            <button
                              type="button"
                              className="storage-action-link"
                              aria-label={`Revoke ${grant.name}`}
                              disabled={busy || storageBusy}
                              onClick={() => void handleRevokeGrant(grant)}
                            >
                              Revoke
                            </button>
                          </div>
                        </li>
                      );
                    })}
                  </ul>
                )}

                {grants !== null && pendingFolderPath !== null && (
                  <div className="storage-pending-grant">
                    <div className="storage-pending-head">
                      <span className="storage-pending-left">
                        <span className="storage-item-icon">
                          <IconFolder size={15} />
                        </span>
                        <span
                          className="storage-pending-path"
                          title={pendingFolderPath}
                        >
                          {abbreviateHostPath(pendingFolderPath)}
                        </span>
                      </span>
                      <span className="storage-pending-target">
                        →{" "}
                        {formatTarget(
                          newFolderService || defaultExtraService || "app",
                          pendingMountTarget ?? "/mnt/folder",
                        )}
                      </span>
                    </div>
                    <div className="storage-pending-controls">
                      <Segmented
                        ariaLabel="Access level"
                        value={newFolderAccess}
                        onChange={(id) => {
                          if (
                            !busy &&
                            !storageBusy &&
                            (id === "read-only" || id === "read-write")
                          ) {
                            setNewFolderAccess(id);
                          }
                        }}
                        items={[
                          { id: "read-only", label: "Read-only" },
                          { id: "read-write", label: "Read & write" },
                        ]}
                      />
                      <span className="storage-access-explain">
                        {accessExplanation(newFolderAccess)}
                      </span>
                      {hasMultipleServices && (
                        <select
                          className="storage-service-select"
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
                      <div className="storage-pending-actions">
                        <button
                          type="button"
                          disabled={storageBusy}
                          onClick={() => {
                            setPendingFolderPath(null);
                            setStorageError(null);
                          }}
                        >
                          Cancel
                        </button>
                        <button
                          type="button"
                          className="button-primary"
                          disabled={busy || storageBusy}
                          onClick={() => void handleConfirmExtraFolder()}
                        >
                          {storageBusy ? "Granting…" : "Grant"}
                        </button>
                      </div>
                    </div>
                  </div>
                )}

                {grants !== null && supportsDirectNasShare && nasFormOpen && (
                  <form
                    className="storage-nas-form"
                    onSubmit={(e) => void handleAddNasShare(e)}
                  >
                    <label className="storage-nas-field">
                      <span>SMB share path</span>
                      <input
                        type="text"
                        required
                        aria-label="SMB share path"
                        placeholder="smb://"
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
                    <div className="storage-pending-controls">
                      <Segmented
                        ariaLabel="Access level"
                        value={newFolderAccess}
                        onChange={(id) => {
                          if (
                            !busy &&
                            !storageBusy &&
                            (id === "read-only" || id === "read-write")
                          ) {
                            setNewFolderAccess(id);
                          }
                        }}
                        items={[
                          { id: "read-only", label: "Read-only" },
                          { id: "read-write", label: "Read & write" },
                        ]}
                      />
                      <span className="storage-access-explain">
                        {accessExplanation(newFolderAccess)}
                      </span>
                      <div className="storage-pending-actions">
                        <button
                          type="button"
                          disabled={nasConnecting}
                          onClick={() => {
                            setNasFormOpen(false);
                            setNasPassword("");
                            setStorageError(null);
                          }}
                        >
                          Cancel
                        </button>
                        <button
                          type="submit"
                          className="button-primary"
                          disabled={busy || storageBusy || !nasShareUrl.trim()}
                        >
                          {nasConnecting ? "Connecting…" : "Grant"}
                        </button>
                      </div>
                    </div>
                  </form>
                )}

                {grants !== null &&
                  pendingFolderPath === null &&
                  !nasFormOpen && (
                    <div className="storage-add-links">
                      <button
                        type="button"
                        className="storage-add-link"
                        disabled={busy || storageBusy}
                        onClick={() => void handlePickExtraFolder()}
                      >
                        + Add a folder
                      </button>
                      {supportsDirectNasShare && (
                        <button
                          type="button"
                          className="storage-add-link"
                          disabled={busy || storageBusy}
                          onClick={() => {
                            setStorageError(null);
                            setNewFolderAccess("read-only");
                            setNasFormOpen(true);
                          }}
                        >
                          + Add a NAS share
                        </button>
                      )}
                    </div>
                  )}

                {storageRestartNotice && (
                  <div className="runtime-restart-banner" role="status">
                    <span className="runtime-restart-text">
                      <span
                        className="runtime-restart-pip"
                        aria-hidden="true"
                      />
                      <span>
                        Restart this Pocket to apply the updated folder mounts
                        inside the running container.
                      </span>
                    </span>
                    {onRestart && (
                      <button
                        type="button"
                        className="runtime-restart-btn"
                        disabled={
                          busy || storageBusy || restarting || !runtimeReady
                        }
                        onClick={() => void handleRestartPocket()}
                      >
                        {restarting ? "Restarting…" : "Restart"}
                      </button>
                    )}
                  </div>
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
          );
        })()}

      <details className="creation-resources">
        <summary className="section-disclosure">
          Resources
          <span className="creation-disclosure-meta">
            {showPerServiceMemory
              ? `${formatMemoryBudget(currentBudget.totalBytes)} total${customServiceOverrideCount > 0 ? ` · ${customServiceOverrideCount} custom` : ""}`
              : effectiveMemoryBytes !== null
                ? `${formatMemoryLimit(effectiveMemoryBytes)} limit`
                : defaultMemoryLabel}
          </span>
        </summary>
        <div className="creation-tailscale-body">
          {showPerServiceMemory ? (
            <>
              <div className="creation-tailscale-label">
                <span>Service memory limits</span>
                <p className="hint">
                  Upper RAM ceiling per service (does not reserve RAM while
                  idle). Tune individual services without inflating every
                  container.
                </p>
              </div>
              {effectiveMemoryBytes !== null && (
                <div className="resource-legacy-override">
                  <span className="hint">
                    All-services override active (
                    {formatMemoryLimit(effectiveMemoryBytes)} each).
                  </span>
                  <button
                    type="button"
                    disabled={busy || memoryBusy}
                    onClick={() => void handleChangeMemoryLimit("")}
                  >
                    Clear override
                  </button>
                </div>
              )}
              <div className="resource-service-list">
                {perServiceDefaults.map(([svcName, defaultBytes]) => {
                  const overrideBytes =
                    effectiveServiceMemoryLimits[svcName] ?? null;
                  const fallbackLabel =
                    effectiveMemoryBytes !== null
                      ? `Override (${formatMemoryLimit(effectiveMemoryBytes)})`
                      : `App default (${formatMemoryLimit(defaultBytes)})`;
                  return (
                    <div key={svcName} className="resource-service-row">
                      <span className="resource-service-name">{svcName}</span>
                      <select
                        className="resource-limit-select"
                        aria-label={`Memory limit for ${svcName}`}
                        value={
                          overrideBytes === null ? "" : String(overrideBytes)
                        }
                        disabled={busy || memoryBusy}
                        onChange={(e) =>
                          void handleChangeServiceMemoryLimit(
                            svcName,
                            e.target.value,
                          )
                        }
                      >
                        <option value="">{fallbackLabel}</option>
                        {availableMemoryPresets.map((opt) => (
                          <option key={opt.bytes} value={String(opt.bytes)}>
                            {opt.label}
                          </option>
                        ))}
                        {overrideBytes !== null &&
                          !availableMemoryPresets.some(
                            (opt) => opt.bytes === overrideBytes,
                          ) && (
                            <option value={String(overrideBytes)}>
                              {formatMemoryLimit(overrideBytes)}
                            </option>
                          )}
                      </select>
                    </div>
                  );
                })}
              </div>
            </>
          ) : (
            <div className="creation-tailscale-row">
              <div className="creation-tailscale-label">
                <span>Memory limit</span>
                <p className="hint">
                  Upper RAM ceiling per container (does not reserve RAM while
                  idle).
                  {effectiveMemoryBytes !== null && effectiveServiceCount > 1
                    ? ` Applies to each of the ${effectiveServiceCount} services (${formatMemoryBudget(effectiveMemoryBytes * effectiveServiceCount)} combined).`
                    : " Increase if this Pocket needs more headroom for media scanning, transcoding, or large workloads."}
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
                <option value="">{defaultMemoryLabel}</option>
                {availableMemoryPresets.map((opt) => (
                  <option key={opt.bytes} value={String(opt.bytes)}>
                    {opt.label}
                  </option>
                ))}
                {effectiveMemoryBytes !== null &&
                  !availableMemoryPresets.some(
                    (opt) => opt.bytes === effectiveMemoryBytes,
                  ) && (
                    <option value={String(effectiveMemoryBytes)}>
                      {formatMemoryLimit(effectiveMemoryBytes)}
                    </option>
                  )}
              </select>
            </div>
          )}
          {hasAnyMemoryOverride && project.developmentLinked && (
            <p className="hint">
              Local memory overrides apply only on this machine — update{" "}
              <code>{isV2 ? "mem_limit in compose.yaml" : "your Pocket"}</code>{" "}
              before publishing to Pockets Hub.
            </p>
          )}
          {memoryRestartNotice && (
            <div className="runtime-restart-banner" role="status">
              <span className="runtime-restart-text">
                <span className="runtime-restart-pip" aria-hidden="true" />
                <span>
                  Restart this Pocket to apply the updated memory limit.
                </span>
              </span>
              {onRestart && (
                <button
                  type="button"
                  className="runtime-restart-btn"
                  disabled={busy || memoryBusy || restarting || !runtimeReady}
                  onClick={() => void handleRestartPocket()}
                >
                  {restarting ? "Restarting…" : "Restart"}
                </button>
              )}
            </div>
          )}
          {memoryBudgetWarning && (
            <div
              className="runtime-warning-banner resource-memory-warning"
              role="note"
            >
              <div className="runtime-warning-content">
                <IconAlertTriangle size={14} className="runtime-warning-icon" />
                <span>{describeMemoryWarningShort(memoryBudgetWarning)}</span>
              </div>
            </div>
          )}
          {memoryError && (
            <div className="error-row">
              <p className="error" role="alert">
                {memoryError}
              </p>
              <button
                type="button"
                className="error-dismiss"
                onClick={() => setMemoryError(null)}
              >
                Dismiss
              </button>
            </div>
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
            <div className="runtime-restart-banner" role="status">
              <span className="runtime-restart-text">
                <span className="runtime-restart-pip" aria-hidden="true" />
                <span>
                  Restart this Pocket to apply the updated network mode.
                </span>
              </span>
              {onRestart && (
                <button
                  type="button"
                  className="runtime-restart-btn"
                  disabled={busy || networkBusy || restarting || !runtimeReady}
                  onClick={() => void handleRestartPocket()}
                >
                  {restarting ? "Restarting…" : "Restart"}
                </button>
              )}
            </div>
          )}
          {networkError && (
            <div className="error-row">
              <p className="error" role="alert">
                {networkError}
              </p>
              <button
                type="button"
                className="error-dismiss"
                onClick={() => setNetworkError(null)}
              >
                Dismiss
              </button>
            </div>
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
