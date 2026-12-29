import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import CreationPanel, { type Project } from "./CreationPanel";
import { InstalledRuntimeControls } from "./InstalledRuntimeControls";
import type { MemoryRuntimeOverview } from "./memoryBudget";

const invokeMock = vi.fn();

vi.mock("./api", () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
  listen: vi.fn().mockResolvedValue(() => {}),
}));

const MIB = 1024 * 1024;
const GIB = 1024 * 1024 * 1024;

function immichProject(overrides: Partial<Project> = {}): Project {
  return {
    id: "immich0123456789abcdef0123456789",
    manifest: {
      apiVersion: "pockets.dev/v1alpha2",
      metadata: {
        id: "immich",
        name: "Immich",
        version: "1.0.0",
        description: "Self-hosted photo and video management.",
      },
      runtime: {
        image: "ghcr.io/immich-app/immich-server:release",
        architectures: ["arm64", "amd64"],
      },
      web: { port: 2283, healthcheck: "/api/server/ping" },
      storage: { name: "data", path: "/data" },
    },
    phase: "installed",
    builtImageId: `sha256:${"a".repeat(64)}`,
    installed: {
      imageId: `sha256:${"a".repeat(64)}`,
      manifest: {
        apiVersion: "pockets.dev/v1alpha2",
        metadata: {
          id: "immich",
          name: "Immich",
          version: "1.0.0",
          description: "Self-hosted photo and video management.",
        },
        runtime: {
          image: "ghcr.io/immich-app/immich-server:release",
          architectures: ["arm64", "amd64"],
        },
        web: { port: 2283, healthcheck: "/api/server/ping" },
        storage: { name: "data", path: "/data" },
      },
      sourceDigest: "b".repeat(64),
    },
    files: ["pocket.yaml", "compose.yaml"],
    totalBytes: 1024,
    containerfile: "",
    sourceDigest: "b".repeat(64),
    runtimeBinding: { engine: "podman" },
    defaultMemoryLimitBytes: 512 * MIB,
    defaultMemoryLimitMaxBytes: 4 * GIB,
    defaultTotalMemoryLimitBytes: 8.5 * GIB,
    serviceCount: 4,
    ...overrides,
  };
}

const smallPodmanOverview: MemoryRuntimeOverview = {
  defaultEngine: "podman",
  engines: [
    {
      engine: "podman",
      state: "ready",
      capabilities: {
        memoryBytes: Math.round(3.85 * GIB),
        hostMemoryBytes: 128 * GIB,
        vmIsolated: true,
      },
    },
  ],
};

async function startImmich() {
  const card = await screen.findByRole("article", { name: "Immich" });
  await within(card).findByText("Stopped");
  fireEvent.click(within(card).getByRole("button", { name: "More actions" }));
  fireEvent.click(
    within(card).getByRole("menuitem", { name: "Start without opening" }),
  );
}

describe("Pre-start memory warning", () => {
  beforeEach(() => {
    invokeMock.mockReset();
  });

  afterEach(() => {
    cleanup();
  });

  it("warns before starting an oversubscribed Pocket and allows resizing Podman VM then starting", async () => {
    const project = immichProject();
    const onRuntimeOverviewUpdated = vi.fn();

    invokeMock.mockImplementation(async (cmd: string) => {
      switch (cmd) {
        case "list_projects":
          return [project];
        case "project_status":
          return {
            state: "stopped",
            ready: false,
            message: "Stopped",
            url: null,
          };
        case "set_podman_machine_memory":
          return {
            defaultEngine: "podman",
            engines: [
              {
                engine: "podman",
                state: "ready",
                capabilities: {
                  memoryBytes: Math.round(11.5 * GIB),
                  hostMemoryBytes: 128 * GIB,
                  vmIsolated: true,
                },
              },
            ],
          };
        case "start_project":
          return {
            state: "running",
            ready: true,
            message: "Running",
            url: "http://immich.localhost:18788",
          };
        default:
          return null;
      }
    });

    render(
      <CreationPanel
        runtimeReady={true}
        page="live"
        runtimeOverview={smallPodmanOverview}
        onRuntimeOverviewUpdated={onRuntimeOverviewUpdated}
      />,
    );

    await startImmich();

    const dialog = await screen.findByRole("dialog");
    expect(dialog.textContent).toContain("Not enough Podman memory");
    expect(dialog.textContent).toContain("8.5 GiB across 4 services");
    expect(invokeMock).not.toHaveBeenCalledWith("start_project", {
      id: project.id,
    });

    const resizeBtn = screen.getByRole("button", {
      name: "Increase to 12 GiB & start",
    });
    fireEvent.click(resizeBtn);

    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("set_podman_machine_memory", {
        memoryMib: 12288,
      });
      expect(invokeMock).toHaveBeenCalledWith("start_project", {
        id: project.id,
      });
    });
    expect(onRuntimeOverviewUpdated).toHaveBeenCalledTimes(1);
  });

  it("cancels without starting and supports Start anyway", async () => {
    const project = immichProject();

    invokeMock.mockImplementation(async (cmd: string) => {
      switch (cmd) {
        case "list_projects":
          return [project];
        case "project_status":
          return {
            state: "stopped",
            ready: false,
            message: "Stopped",
            url: null,
          };
        case "start_project":
          return {
            state: "running",
            ready: true,
            message: "Running",
            url: "http://immich.localhost:18788",
          };
        default:
          return null;
      }
    });

    render(
      <CreationPanel
        runtimeReady={true}
        page="live"
        runtimeOverview={smallPodmanOverview}
      />,
    );

    await startImmich();
    await screen.findByRole("dialog");

    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(invokeMock).not.toHaveBeenCalledWith("start_project", {
      id: project.id,
    });

    await startImmich();
    await screen.findByRole("dialog");
    fireEvent.click(screen.getByRole("button", { name: "Start anyway" }));

    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("start_project", {
        id: project.id,
      });
    });
  });

  it("shows an inline warning in InstalledRuntimeControls when Pocket memory exceeds engine RAM", () => {
    const project = immichProject();
    render(
      <InstalledRuntimeControls
        project={project}
        running={false}
        runtimeReady={true}
        busy={false}
        runtimeOverview={smallPodmanOverview}
        onUpdated={vi.fn()}
      />,
    );

    const note = screen.getByRole("note");
    expect(note.textContent).toContain("8.5 GiB across 4 services exceeds");
  });

  it("warns when another running Pocket's configured budget causes combined overcommit", async () => {
    const immich = immichProject();
    const jellyfin = immichProject({
      id: "jellyfin0123456789abcdef01234567",
      manifest: {
        ...immich.manifest,
        metadata: {
          ...immich.manifest.metadata,
          id: "jellyfin",
          name: "Jellyfin",
        },
      },
      installed: {
        ...immich.installed!,
        manifest: {
          ...immich.installed!.manifest,
          metadata: {
            ...immich.manifest.metadata,
            id: "jellyfin",
            name: "Jellyfin",
          },
        },
      },
      defaultTotalMemoryLimitBytes: 4 * GIB,
      serviceCount: 1,
    });
    const twelveGibOverview: MemoryRuntimeOverview = {
      defaultEngine: "podman",
      engines: [
        {
          engine: "podman",
          state: "ready",
          capabilities: {
            memoryBytes: Math.round(11.5 * GIB),
            hostMemoryBytes: 128 * GIB,
            vmIsolated: true,
          },
        },
      ],
    };

    invokeMock.mockImplementation(
      async (cmd: string, args?: { id?: string }) => {
        switch (cmd) {
          case "list_projects":
            return [jellyfin, immich];
          case "project_status":
            if (args?.id === jellyfin.id) {
              return {
                state: "running",
                ready: true,
                message: "Running",
                url: "http://jellyfin.localhost:18788",
              };
            }
            return {
              state: "stopped",
              ready: false,
              message: "Stopped",
              url: null,
            };
          default:
            return null;
        }
      },
    );

    render(
      <CreationPanel
        runtimeReady={true}
        page="live"
        runtimeOverview={twelveGibOverview}
      />,
    );

    await startImmich();

    const dialog = await screen.findByRole("dialog");
    expect(dialog.textContent).toContain("1 other running Pocket");
    expect(dialog.textContent).toContain("12.5 GiB");
    expect(
      screen.getByRole("button", { name: "Increase to 16 GiB & start" }),
    ).toBeTruthy();
  });
});
