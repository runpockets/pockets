import { formatMemoryCap } from "./formatBytes";

export type MemoryEngineKind = "podman" | "docker";

export interface MemoryEngineSnapshot {
  engine: MemoryEngineKind;
  state: "missing" | "unavailable" | "ready";
  capabilities: {
    memoryBytes?: number | null;
    hostMemoryBytes?: number | null;
    vmIsolated: boolean;
  };
}

export interface MemoryRuntimeOverview {
  defaultEngine: MemoryEngineKind;
  engines: MemoryEngineSnapshot[];
}

export interface MemoryProjectLike {
  id: string;
  manifest: {
    apiVersion?: string;
    metadata: {
      name: string;
    };
  };
  installed?: {
    manifest: {
      apiVersion?: string;
    };
  } | null;
  runtimeBinding?: {
    engine: MemoryEngineKind;
  } | null;
  memoryLimitBytes?: number | null;
  serviceMemoryLimits?: Record<string, number>;
  defaultMemoryLimitBytes?: number | null;
  defaultMemoryLimitMaxBytes?: number | null;
  defaultTotalMemoryLimitBytes?: number | null;
  serviceCount?: number | null;
  serviceDefaultMemoryLimits?: Record<string, number>;
}

export interface MemoryUsageLike {
  state?: string;
  engine?: MemoryEngineKind | null;
  memoryBytes?: number | null;
  memoryLimitBytes?: number | null;
}

export interface OtherRunningProjectContext {
  projects?: MemoryProjectLike[];
  runningProjectIds?: Iterable<string>;
}

export interface PocketMemoryBudget {
  totalBytes: number;
  serviceCount: number;
  perServiceOverrideBytes: number | null;
}

export interface StartMemoryWarning {
  projectId: string;
  projectName: string;
  engine: MemoryEngineKind;
  engineLabel: string;
  vmIsolated: boolean;
  /** Pocket's combined memory budget across all of its containers. */
  pocketTotalBytes: number;
  serviceCount: number;
  perServiceOverrideBytes: number | null;
  /** Number of other Pockets currently running on the same engine. */
  otherRunningCount: number;
  /** Actual RAM currently used by other running Pockets on the same engine. */
  otherRunningUsageBytes: number;
  /** Sum of configured memory limits across other running Pockets on the same engine. */
  otherRunningLimitBytes: number;
  /** Usable RAM reported by the container engine / VM. */
  engineUsableBytes: number;
  /** Rounded configured VM memory in MiB when `vmIsolated` is true. */
  currentVmMemoryMib: number | null;
  /** True when the Pocket alone exceeds 100% of the engine's usable RAM. */
  exceedsEngineAlone: boolean;
  /** True when Pocket + other running live usage exceeds 100% of usable RAM. */
  exceedsEngineCombined: boolean;
  /** True when Pocket + other running configured limits exceed 100% of usable RAM. */
  overcommitsEngineLimits: boolean;
  /** Recommended Podman VM resize target in MiB (macOS Podman Machine only). */
  recommendedPodmanMemoryMib: number | null;
  /** True when the recommended resize target clears the 85% headroom threshold. */
  recommendedCoversBudget: boolean;
  /** Maximum safe Podman VM memory on this host in MiB (75% of host RAM, max 16 GiB). */
  maxSafePodmanMemoryMib: number | null;
}

const MIB = 1024 * 1024;
const GIB = 1024 * 1024 * 1024;
const DEFAULT_V1_MEMORY_BYTES = 512 * MIB;
const DEFAULT_V2_SERVICE_MEMORY_BYTES = 2 * GIB;

/** Warn when planned memory exceeds 85% of usable engine RAM. */
export const ENGINE_MEMORY_WARN_RATIO = 0.85;

/** Approximate Linux guest usable ratio after VM kernel reservation (~5%). */
const VM_USABLE_RATIO = 0.95;

export const PODMAN_VM_MEMORY_PRESETS_MIB = [
  2048, 4096, 6144, 8192, 12288, 16384, 24576, 32768, 49152, 65536,
] as const;

const MIN_PODMAN_VM_MEMORY_MIB = 1024;
const MAX_PODMAN_VM_MEMORY_MIB = 65536;

export function formatEngineDisplayName(engine: MemoryEngineKind): string {
  return engine === "docker" ? "Docker" : "Podman";
}

/** Formats a byte budget like `512 MiB`, `2 GiB`, or `8.5 GiB`. */
export function formatMemoryBudget(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "0 MiB";
  if (bytes >= GIB) {
    const gib = bytes / GIB;
    const rounded = Math.round(gib * 10) / 10;
    return Number.isInteger(rounded)
      ? `${rounded} GiB`
      : `${rounded.toFixed(1)} GiB`;
  }
  return `${Math.round(bytes / MIB)} MiB`;
}

export function getPocketMemoryBudget(
  project: MemoryProjectLike,
  overrideBytes?: number | null,
  serviceOverrides?: Record<string, number>,
): PocketMemoryBudget {
  const effectiveManifest = project.installed?.manifest ?? project.manifest;
  const isV2 = effectiveManifest.apiVersion === "pockets.dev/v1alpha2";
  const perServiceOverride =
    overrideBytes !== undefined
      ? overrideBytes
      : (project.memoryLimitBytes ?? null);
  const perServiceOverridesMap =
    serviceOverrides !== undefined
      ? serviceOverrides
      : (project.serviceMemoryLimits ?? {});

  const defaultByService = project.serviceDefaultMemoryLimits;
  const serviceEntries =
    defaultByService && typeof defaultByService === "object"
      ? Object.entries(defaultByService)
      : [];

  if (serviceEntries.length > 0) {
    let totalBytes = 0;
    for (const [svcName, defaultBytes] of serviceEntries) {
      const svcOverride = perServiceOverridesMap[svcName];
      if (
        typeof svcOverride === "number" &&
        Number.isFinite(svcOverride) &&
        svcOverride > 0
      ) {
        totalBytes += svcOverride;
      } else if (
        typeof perServiceOverride === "number" &&
        Number.isFinite(perServiceOverride) &&
        perServiceOverride > 0
      ) {
        totalBytes += perServiceOverride;
      } else if (
        typeof defaultBytes === "number" &&
        Number.isFinite(defaultBytes) &&
        defaultBytes > 0
      ) {
        totalBytes += defaultBytes;
      } else {
        totalBytes += DEFAULT_V2_SERVICE_MEMORY_BYTES;
      }
    }
    return {
      totalBytes,
      serviceCount: serviceEntries.length,
      perServiceOverrideBytes: perServiceOverride,
    };
  }

  const serviceCount =
    typeof project.serviceCount === "number" &&
    Number.isFinite(project.serviceCount) &&
    project.serviceCount >= 1
      ? Math.floor(project.serviceCount)
      : 1;

  if (
    typeof perServiceOverride === "number" &&
    Number.isFinite(perServiceOverride) &&
    perServiceOverride > 0
  ) {
    return {
      totalBytes: perServiceOverride * serviceCount,
      serviceCount,
      perServiceOverrideBytes: perServiceOverride,
    };
  }

  if (
    typeof project.defaultTotalMemoryLimitBytes === "number" &&
    Number.isFinite(project.defaultTotalMemoryLimitBytes) &&
    project.defaultTotalMemoryLimitBytes > 0
  ) {
    return {
      totalBytes: project.defaultTotalMemoryLimitBytes,
      serviceCount,
      perServiceOverrideBytes: null,
    };
  }

  if (
    typeof project.defaultMemoryLimitBytes === "number" &&
    Number.isFinite(project.defaultMemoryLimitBytes) &&
    project.defaultMemoryLimitBytes > 0
  ) {
    return {
      totalBytes: project.defaultMemoryLimitBytes * serviceCount,
      serviceCount,
      perServiceOverrideBytes: null,
    };
  }

  return {
    totalBytes: isV2
      ? DEFAULT_V2_SERVICE_MEMORY_BYTES * serviceCount
      : DEFAULT_V1_MEMORY_BYTES,
    serviceCount,
    perServiceOverrideBytes: null,
  };
}

/**
 * Estimates the configured Podman VM memory in MiB from Linux guest usable RAM.
 * Guest kernels reserve ~2–5% of VM RAM (which is > 1 GiB on 32–64 GiB VMs),
 * so values within [90%, 101%] of a standard preset snap cleanly to that preset.
 */
export function estimatePodmanVmMemoryMib(usableBytes: number): number {
  for (const presetMib of PODMAN_VM_MEMORY_PRESETS_MIB) {
    const presetBytes = presetMib * MIB;
    if (usableBytes >= presetBytes * 0.9 && usableBytes <= presetBytes * 1.01) {
      return presetMib;
    }
  }
  return Math.max(
    MIN_PODMAN_VM_MEMORY_MIB,
    Math.round(usableBytes / GIB) * 1024,
  );
}

/**
 * Computes the maximum safe macOS Podman VM memory in MiB, mirroring
 * `validate_podman_vm_memory_mib` in `podman_volumes.rs` (75% of host RAM,
 * capped at 64 GiB).
 */
export function maxSafePodmanMemoryMib(
  hostMemoryBytes?: number | null,
): number {
  if (
    typeof hostMemoryBytes === "number" &&
    Number.isFinite(hostMemoryBytes) &&
    hostMemoryBytes > 0
  ) {
    const hostCapMib = Math.floor((Math.floor(hostMemoryBytes / MIB) * 3) / 4);
    if (hostCapMib >= MIN_PODMAN_VM_MEMORY_MIB) {
      return Math.min(MAX_PODMAN_VM_MEMORY_MIB, hostCapMib);
    }
  }
  return MAX_PODMAN_VM_MEMORY_MIB;
}

/**
 * Evaluates whether starting `project` (or applying `overrideBytes`) would
 * exceed or crowd its target container runtime's usable RAM, factoring in
 * both live RAM usage and configured memory ceilings of other running Pockets
 * on the same engine.
 */
export function evaluateStartMemoryWarning(
  project: MemoryProjectLike,
  runtimeOverview: MemoryRuntimeOverview | null | undefined,
  usageByProject?: Record<string, MemoryUsageLike>,
  overrideBytes?: number | null,
  otherContext?: OtherRunningProjectContext,
  serviceOverrides?: Record<string, number>,
): StartMemoryWarning | null {
  if (!runtimeOverview || !Array.isArray(runtimeOverview.engines)) {
    return null;
  }

  const targetEngine: MemoryEngineKind =
    project.runtimeBinding?.engine ?? runtimeOverview.defaultEngine;
  const engineEntry = runtimeOverview.engines.find(
    (entry) => entry.engine === targetEngine && entry.state === "ready",
  );
  const engineUsableBytes = engineEntry?.capabilities.memoryBytes ?? null;
  if (
    typeof engineUsableBytes !== "number" ||
    !Number.isFinite(engineUsableBytes) ||
    engineUsableBytes <= 0
  ) {
    return null;
  }

  const budget = getPocketMemoryBudget(
    project,
    overrideBytes,
    serviceOverrides,
  );
  const projectById = new Map<string, MemoryProjectLike>();
  if (otherContext?.projects) {
    for (const p of otherContext.projects) {
      projectById.set(p.id, p);
    }
  }

  const seenRunningIds = new Set<string>();
  let otherRunningCount = 0;
  let otherRunningUsageBytes = 0;
  let otherRunningLimitBytes = 0;

  if (usageByProject) {
    for (const [id, entry] of Object.entries(usageByProject)) {
      if (id === project.id) continue;
      if (entry.state !== "running") continue;
      const otherProject = projectById.get(id);
      const otherEngine =
        entry.engine ??
        otherProject?.runtimeBinding?.engine ??
        runtimeOverview.defaultEngine;
      if (otherEngine !== targetEngine) continue;
      seenRunningIds.add(id);
      otherRunningCount += 1;
      if (
        typeof entry.memoryBytes === "number" &&
        Number.isFinite(entry.memoryBytes) &&
        entry.memoryBytes > 0
      ) {
        otherRunningUsageBytes += entry.memoryBytes;
      }
      if (
        typeof entry.memoryLimitBytes === "number" &&
        Number.isFinite(entry.memoryLimitBytes) &&
        entry.memoryLimitBytes > 0
      ) {
        otherRunningLimitBytes += entry.memoryLimitBytes;
      } else if (otherProject) {
        otherRunningLimitBytes +=
          getPocketMemoryBudget(otherProject).totalBytes;
      }
    }
  }

  // Also include Pockets already known to be running from lifecycle status
  // before the first resource_snapshot poll populates `usageByProject`.
  if (otherContext?.runningProjectIds) {
    for (const id of otherContext.runningProjectIds) {
      if (id === project.id || seenRunningIds.has(id)) continue;
      const otherProject = projectById.get(id);
      if (!otherProject) continue;
      const otherEngine =
        otherProject.runtimeBinding?.engine ?? runtimeOverview.defaultEngine;
      if (otherEngine !== targetEngine) continue;
      seenRunningIds.add(id);
      otherRunningCount += 1;
      otherRunningLimitBytes += getPocketMemoryBudget(otherProject).totalBytes;
    }
  }

  const threshold = Math.floor(engineUsableBytes * ENGINE_MEMORY_WARN_RATIO);
  const combinedUsageBytes = budget.totalBytes + otherRunningUsageBytes;
  const combinedLimitsBytes = budget.totalBytes + otherRunningLimitBytes;

  const aloneWarns = budget.totalBytes > threshold;
  const usageWarns =
    otherRunningUsageBytes > 0 && combinedUsageBytes > threshold;
  const overcommitsEngineLimits =
    otherRunningLimitBytes > 0 && combinedLimitsBytes > engineUsableBytes;

  if (!aloneWarns && !usageWarns && !overcommitsEngineLimits) {
    return null;
  }

  const vmIsolated = engineEntry?.capabilities.vmIsolated === true;
  const currentVmMemoryMib = vmIsolated
    ? estimatePodmanVmMemoryMib(engineUsableBytes)
    : null;

  const sizingDemandBytes = Math.max(combinedUsageBytes, combinedLimitsBytes);

  let recommendedPodmanMemoryMib: number | null = null;
  let recommendedCoversBudget = false;
  let maxSafeMib: number | null = null;

  if (targetEngine === "podman" && vmIsolated && currentVmMemoryMib !== null) {
    maxSafeMib = maxSafePodmanMemoryMib(
      engineEntry?.capabilities.hostMemoryBytes,
    );
    const eligible = PODMAN_VM_MEMORY_PRESETS_MIB.filter(
      (mib) => mib > currentVmMemoryMib && mib <= maxSafeMib!,
    );
    const comfortable = eligible.find((mib) => {
      const expectedUsable = mib * MIB * VM_USABLE_RATIO;
      const fitsAloneAndUsage =
        combinedUsageBytes <= expectedUsable * ENGINE_MEMORY_WARN_RATIO;
      const fitsLimits = combinedLimitsBytes <= expectedUsable;
      return fitsAloneAndUsage && fitsLimits;
    });
    if (comfortable !== undefined) {
      recommendedPodmanMemoryMib = comfortable;
      recommendedCoversBudget = true;
    } else if (eligible.length > 0) {
      // Fallback: pick largest safe preset when demand exceeds max VM size,
      // or smallest preset that still moves closer to `sizingDemandBytes`.
      const coversDemand = eligible.find(
        (mib) => sizingDemandBytes <= mib * MIB * VM_USABLE_RATIO,
      );
      recommendedPodmanMemoryMib =
        coversDemand ?? eligible[eligible.length - 1];
      recommendedCoversBudget = coversDemand !== undefined;
    }
  }

  return {
    projectId: project.id,
    projectName: project.manifest.metadata.name,
    engine: targetEngine,
    engineLabel: formatEngineDisplayName(targetEngine),
    vmIsolated,
    pocketTotalBytes: budget.totalBytes,
    serviceCount: budget.serviceCount,
    perServiceOverrideBytes: budget.perServiceOverrideBytes,
    otherRunningCount,
    otherRunningUsageBytes,
    otherRunningLimitBytes,
    engineUsableBytes,
    currentVmMemoryMib,
    exceedsEngineAlone: budget.totalBytes > engineUsableBytes,
    exceedsEngineCombined: combinedUsageBytes > engineUsableBytes,
    overcommitsEngineLimits,
    recommendedPodmanMemoryMib,
    recommendedCoversBudget,
    maxSafePodmanMemoryMib: maxSafeMib,
  };
}

/** Concise one-sentence summary for inline resource warnings. */
export function describeMemoryWarningShort(
  warning: StartMemoryWarning,
): string {
  const budgetLabel = formatMemoryBudget(warning.pocketTotalBytes);
  const availLabel = formatMemoryCap(warning.engineUsableBytes);
  const scope =
    warning.serviceCount > 1
      ? `across ${warning.serviceCount} services`
      : "for this container";
  if (warning.exceedsEngineAlone) {
    return `${budgetLabel} ${scope} exceeds ${warning.engineLabel}'s ${availLabel} usable RAM. Increase ${warning.engineLabel} memory or lower this limit to avoid out-of-memory crashes.`;
  }
  if (warning.overcommitsEngineLimits && warning.otherRunningCount > 0) {
    const totalLabel = formatMemoryBudget(
      warning.pocketTotalBytes + warning.otherRunningLimitBytes,
    );
    const otherNoun =
      warning.otherRunningCount === 1
        ? "1 other running Pocket"
        : `${warning.otherRunningCount} other running Pockets`;
    return `${budgetLabel} ${scope} plus ${otherNoun} totals ${totalLabel} in combined limits, exceeding ${warning.engineLabel}'s ${availLabel} usable RAM.`;
  }
  return `${budgetLabel} ${scope} leaves little headroom in ${warning.engineLabel}'s ${availLabel} usable RAM.`;
}
