import { describe, expect, it } from "vitest";
import {
  evaluateStartMemoryWarning,
  formatMemoryBudget,
  getPocketMemoryBudget,
  type MemoryProjectLike,
  type MemoryRuntimeOverview,
} from "./memoryBudget";

const MIB = 1024 * 1024;
const GIB = 1024 * 1024 * 1024;

function makeOverview(
  overrides?: Partial<{
    defaultEngine: "podman" | "docker";
    podmanMemBytes: number;
    podmanHostMemBytes: number;
    podmanVmIsolated: boolean;
    dockerMemBytes: number;
    dockerVmIsolated: boolean;
  }>,
): MemoryRuntimeOverview {
  return {
    defaultEngine: overrides?.defaultEngine ?? "podman",
    engines: [
      {
        engine: "podman",
        state: "ready",
        capabilities: {
          memoryBytes: overrides?.podmanMemBytes ?? Math.round(3.85 * GIB),
          hostMemoryBytes: overrides?.podmanHostMemBytes ?? 128 * GIB,
          vmIsolated: overrides?.podmanVmIsolated ?? true,
        },
      },
      {
        engine: "docker",
        state: "ready",
        capabilities: {
          memoryBytes: overrides?.dockerMemBytes ?? Math.round(3.85 * GIB),
          hostMemoryBytes: 128 * GIB,
          vmIsolated: overrides?.dockerVmIsolated ?? true,
        },
      },
    ],
  };
}

function makeImmichProject(
  memoryLimitBytes: number | null = null,
): MemoryProjectLike {
  return {
    id: "immich-1",
    manifest: {
      apiVersion: "pockets.dev/v1alpha2",
      metadata: { name: "Immich" },
    },
    runtimeBinding: { engine: "podman" },
    memoryLimitBytes,
    defaultMemoryLimitBytes: 512 * MIB,
    defaultMemoryLimitMaxBytes: 4 * GIB,
    defaultTotalMemoryLimitBytes: 8.5 * GIB,
    serviceCount: 4,
  };
}

describe("memoryBudget", () => {
  it("flags Immich (8.5 GiB across 4 services) on a 4 GiB Podman VM and recommends 12 GiB", () => {
    const warning = evaluateStartMemoryWarning(
      makeImmichProject(),
      makeOverview(),
    );
    expect(warning).not.toBeNull();
    expect(warning!.exceedsEngineAlone).toBe(true);
    expect(warning!.pocketTotalBytes).toBe(8.5 * GIB);
    expect(warning!.serviceCount).toBe(4);
    expect(warning!.currentVmMemoryMib).toBe(4096);
    expect(warning!.recommendedPodmanMemoryMib).toBe(12288);
    expect(warning!.recommendedCoversBudget).toBe(true);
  });

  it("clears Immich once Podman VM is resized to 12 GiB", () => {
    const warning = evaluateStartMemoryWarning(
      makeImmichProject(),
      makeOverview({ podmanMemBytes: Math.round(11.5 * GIB) }),
    );
    expect(warning).toBeNull();
  });

  it("multiplies per-container override across all services in a Compose Pocket", () => {
    const budget = getPocketMemoryBudget(makeImmichProject(2 * GIB));
    expect(budget.totalBytes).toBe(8 * GIB);
    expect(budget.serviceCount).toBe(4);

    const warning = evaluateStartMemoryWarning(
      makeImmichProject(2 * GIB),
      makeOverview(),
    );
    expect(warning).not.toBeNull();
    expect(warning!.exceedsEngineAlone).toBe(true);
    expect(warning!.recommendedPodmanMemoryMib).toBe(12288);
  });

  it("does not warn for a normal 512 MiB or 2 GiB Pocket on a 4 GiB VM", () => {
    const v1: MemoryProjectLike = {
      id: "notes-1",
      manifest: {
        apiVersion: "pockets.dev/v1alpha1",
        metadata: { name: "Notes" },
      },
      defaultTotalMemoryLimitBytes: 512 * MIB,
      serviceCount: 1,
    };
    expect(evaluateStartMemoryWarning(v1, makeOverview())).toBeNull();

    const smallCompose: MemoryProjectLike = {
      id: "app-1",
      manifest: {
        apiVersion: "pockets.dev/v1alpha2",
        metadata: { name: "Small App" },
      },
      defaultTotalMemoryLimitBytes: 2 * GIB,
      serviceCount: 1,
    };
    expect(evaluateStartMemoryWarning(smallCompose, makeOverview())).toBeNull();
  });

  it("warns when other actively running Pockets push combined demand over the VM limit", () => {
    const smallCompose: MemoryProjectLike = {
      id: "app-2",
      manifest: {
        apiVersion: "pockets.dev/v1alpha2",
        metadata: { name: "Second App" },
      },
      defaultTotalMemoryLimitBytes: 2 * GIB,
      serviceCount: 1,
    };
    const warning = evaluateStartMemoryWarning(smallCompose, makeOverview(), {
      "app-1": { state: "running", engine: "podman", memoryBytes: 2.2 * GIB },
    });
    expect(warning).not.toBeNull();
    expect(warning!.exceedsEngineAlone).toBe(false);
    expect(warning!.exceedsEngineCombined).toBe(true);
    expect(warning!.otherRunningCount).toBe(1);
    expect(warning!.otherRunningUsageBytes).toBe(2.2 * GIB);
    expect(warning!.recommendedPodmanMemoryMib).toBe(6144);
  });

  it("warns when an idle heavy Pocket's configured ceiling plus the new Pocket overcommit the VM", () => {
    // 12 GiB VM (~11.5 GiB usable): Jellyfin (4 GiB configured, 400 MiB idle)
    // is running; starting Immich (8.5 GiB) reaches 12.5 GiB > 11.5 GiB.
    const warning = evaluateStartMemoryWarning(
      makeImmichProject(),
      makeOverview({ podmanMemBytes: Math.round(11.5 * GIB) }),
      {
        "jellyfin-1": {
          state: "running",
          engine: "podman",
          memoryBytes: 400 * MIB,
          memoryLimitBytes: 4 * GIB,
        },
      },
    );
    expect(warning).not.toBeNull();
    expect(warning!.exceedsEngineAlone).toBe(false);
    expect(warning!.overcommitsEngineLimits).toBe(true);
    expect(warning!.otherRunningCount).toBe(1);
    expect(warning!.otherRunningLimitBytes).toBe(4 * GIB);
    expect(warning!.recommendedPodmanMemoryMib).toBe(16384);
    expect(warning!.recommendedCoversBudget).toBe(true);
  });

  it("uses catalog + lifecycle status when usageByProject has not polled yet", () => {
    const jellyfin: MemoryProjectLike = {
      id: "jellyfin-1",
      manifest: {
        apiVersion: "pockets.dev/v1alpha2",
        metadata: { name: "Jellyfin" },
      },
      runtimeBinding: { engine: "podman" },
      defaultTotalMemoryLimitBytes: 4 * GIB,
      serviceCount: 1,
    };
    const immich = makeImmichProject();
    const warning = evaluateStartMemoryWarning(
      immich,
      makeOverview({ podmanMemBytes: Math.round(11.5 * GIB) }),
      undefined,
      undefined,
      {
        projects: [jellyfin, immich],
        runningProjectIds: ["jellyfin-1"],
      },
    );
    expect(warning).not.toBeNull();
    expect(warning!.overcommitsEngineLimits).toBe(true);
    expect(warning!.otherRunningCount).toBe(1);
    expect(warning!.otherRunningLimitBytes).toBe(4 * GIB);
    expect(warning!.recommendedPodmanMemoryMib).toBe(16384);
  });

  it("does not false-alarm when multiple small Pockets stay within VM RAM", () => {
    const app: MemoryProjectLike = {
      id: "notes-4",
      manifest: {
        apiVersion: "pockets.dev/v1alpha1",
        metadata: { name: "Notes 4" },
      },
      defaultTotalMemoryLimitBytes: 512 * MIB,
      serviceCount: 1,
    };
    const warning = evaluateStartMemoryWarning(app, makeOverview(), {
      "notes-1": {
        state: "running",
        engine: "podman",
        memoryBytes: 64 * MIB,
        memoryLimitBytes: 512 * MIB,
      },
      "notes-2": {
        state: "running",
        engine: "podman",
        memoryBytes: 64 * MIB,
        memoryLimitBytes: 512 * MIB,
      },
      "notes-3": {
        state: "running",
        engine: "podman",
        memoryBytes: 64 * MIB,
        memoryLimitBytes: 512 * MIB,
      },
    });
    expect(warning).toBeNull();
  });

  it("does not offer a Podman resize recommendation for Docker Desktop Pockets", () => {
    const dockerImmich: MemoryProjectLike = {
      ...makeImmichProject(),
      runtimeBinding: { engine: "docker" },
    };
    const warning = evaluateStartMemoryWarning(dockerImmich, makeOverview());
    expect(warning).not.toBeNull();
    expect(warning!.engine).toBe("docker");
    expect(warning!.recommendedPodmanMemoryMib).toBeNull();
  });

  it("respects the 75% host RAM safety cap on smaller Macs", () => {
    // 8 GiB Mac -> max safe VM is 6 GiB (6144 MiB), currently at 2 GiB
    const warning = evaluateStartMemoryWarning(
      makeImmichProject(),
      makeOverview({
        podmanMemBytes: Math.round(1.9 * GIB),
        podmanHostMemBytes: 8 * GIB,
      }),
    );
    expect(warning).not.toBeNull();
    expect(warning!.maxSafePodmanMemoryMib).toBe(6144);
    expect(warning!.recommendedPodmanMemoryMib).toBe(6144);
    expect(warning!.recommendedCoversBudget).toBe(false);
  });

  it("recommends up to 32 GiB on a 128 GiB Mac and offers no resize button at the 64 GiB max", () => {
    const huge: MemoryProjectLike = {
      ...makeImmichProject(6 * GIB), // 4 * 6 GiB = 24 GiB
    };
    const from16 = evaluateStartMemoryWarning(
      huge,
      makeOverview({ podmanMemBytes: Math.round(15.5 * GIB) }),
    );
    expect(from16).not.toBeNull();
    expect(from16!.recommendedPodmanMemoryMib).toBe(32768);
    expect(from16!.recommendedCoversBudget).toBe(true);

    const atMax = evaluateStartMemoryWarning(
      makeImmichProject(20 * GIB), // 4 * 20 GiB = 80 GiB
      makeOverview({ podmanMemBytes: Math.round(62 * GIB) }),
    );
    expect(atMax).not.toBeNull();
    expect(atMax!.recommendedPodmanMemoryMib).toBeNull();
  });

  it("formats byte budgets cleanly", () => {
    expect(formatMemoryBudget(512 * MIB)).toBe("512 MiB");
    expect(formatMemoryBudget(2 * GIB)).toBe("2 GiB");
    expect(formatMemoryBudget(8.5 * GIB)).toBe("8.5 GiB");
  });

  it("applies per-service memory overrides without inflating other services", () => {
    const immichWithServices: MemoryProjectLike = {
      ...makeImmichProject(),
      serviceDefaultMemoryLimits: {
        database: 2 * GIB,
        "immich-machine-learning": 4 * GIB,
        "immich-server": 2 * GIB,
        redis: 512 * MIB,
      },
      serviceMemoryLimits: {
        "immich-machine-learning": 6 * GIB,
      },
    };
    const budget = getPocketMemoryBudget(immichWithServices);
    expect(budget.serviceCount).toBe(4);
    expect(budget.totalBytes).toBe(10.5 * GIB);
  });
});
