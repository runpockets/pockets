import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { InstalledRuntimeControls } from "./InstalledRuntimeControls";
import type { Project } from "./CreationPanel";

const invokeMock = vi.fn();

vi.mock("./api", () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
}));

function sampleProject(overrides: Partial<Project> = {}): Project {
  return {
    id: "0123456789abcdef0123456789abcdef",
    manifest: {
      metadata: {
        id: "notes-pocket",
        name: "Notes Pocket",
        version: "0.1.0",
        description: "Personal notes.",
      },
      runtime: {
        image: "localhost/notes:0.1.0",
        architectures: ["arm64", "amd64"],
      },
      web: { port: 8080, healthcheck: "/health" },
      storage: { name: "data", path: "/data" },
    },
    phase: "installed",
    builtImageId: `sha256:${"a".repeat(64)}`,
    files: ["pocket.yaml", "Containerfile", "server.js"],
    totalBytes: 512,
    containerfile: "FROM node:24-alpine\nUSER node\n",
    sourceDigest: "b".repeat(64),
    networkMode: "standard",
    ...overrides,
  };
}

describe("InstalledRuntimeControls", () => {
  beforeEach(() => {
    invokeMock.mockReset();
  });

  afterEach(() => {
    cleanup();
  });

  it("toggles offline mode via set_project_network_mode and warns to restart when running", async () => {
    const project = sampleProject();
    const onUpdated = vi.fn();
    invokeMock.mockResolvedValueOnce({ ...project, networkMode: "offline" });

    render(
      <InstalledRuntimeControls
        project={project}
        running={true}
        runtimeReady={true}
        busy={false}
        onUpdated={onUpdated}
      />,
    );

    expect(invokeMock).not.toHaveBeenCalled();

    const toggle = screen.getByRole("switch", {
      name: "Offline mode for Notes Pocket",
    });
    expect(toggle.getAttribute("aria-checked")).toBe("false");

    fireEvent.click(toggle);

    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("set_project_network_mode", {
        id: project.id,
        mode: "offline",
      });
    });
    expect(onUpdated).toHaveBeenCalledTimes(1);
    expect(
      screen.getByText(
        "Restart this Pocket to apply the updated network mode.",
      ),
    ).toBeTruthy();
  });

  it("loads installed container logs lazily when Logs disclosure opens and refreshes on demand", async () => {
    const project = sampleProject();
    invokeMock
      .mockResolvedValueOnce("listening on :8080\n")
      .mockResolvedValueOnce("listening on :8080\nGET /health 200\n");

    const { container } = render(
      <InstalledRuntimeControls
        project={project}
        running={true}
        runtimeReady={true}
        busy={false}
        onUpdated={() => {}}
      />,
    );

    expect(invokeMock).not.toHaveBeenCalled();

    const logsDetails = container.querySelector(
      "details.creation-logs",
    ) as HTMLDetailsElement;
    logsDetails.open = true;
    fireEvent(logsDetails, new Event("toggle"));

    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("project_logs", {
        id: project.id,
        tail: 200,
      });
    });
    expect(screen.getByText(/listening on :8080/)).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "Refresh logs" }));

    await waitFor(() => {
      expect(screen.getByText(/GET \/health 200/)).toBeTruthy();
    });
  });

  it("syncs back to standard when project.networkMode is omitted on refresh and clears restart notice when stopped", async () => {
    const offlineProject = {
      ...sampleProject(),
      networkMode: "offline" as const,
    };
    invokeMock.mockResolvedValueOnce({
      ...sampleProject(),
      networkMode: undefined,
    });

    const { rerender } = render(
      <InstalledRuntimeControls
        project={offlineProject}
        running={true}
        runtimeReady={true}
        busy={false}
        onUpdated={() => {}}
      />,
    );

    const toggle = screen.getByRole("switch", {
      name: "Offline mode for Notes Pocket",
    });
    expect(toggle.getAttribute("aria-checked")).toBe("true");

    // External refresh switches back to standard (omitted networkMode in JSON).
    rerender(
      <InstalledRuntimeControls
        project={sampleProject()}
        running={true}
        runtimeReady={true}
        busy={false}
        onUpdated={() => {}}
      />,
    );
    expect(toggle.getAttribute("aria-checked")).toBe("false");

    // Toggling while running shows restart notice, then stopping clears it.
    invokeMock.mockResolvedValueOnce({
      ...sampleProject(),
      networkMode: "offline",
    });
    fireEvent.click(toggle);
    await waitFor(() => {
      expect(
        screen.getByText(
          "Restart this Pocket to apply the updated network mode.",
        ),
      ).toBeTruthy();
    });

    rerender(
      <InstalledRuntimeControls
        project={{ ...sampleProject(), networkMode: "offline" }}
        running={false}
        runtimeReady={true}
        busy={false}
        onUpdated={() => {}}
      />,
    );
    expect(
      screen.queryByText(
        "Restart this Pocket to apply the updated network mode.",
      ),
    ).toBeNull();
  });

  it("discloses multi-service status, per-service logs selector, and v1alpha2 storage & backup coverage", async () => {
    const project = sampleProject({
      manifest: {
        apiVersion: "pockets.dev/v1alpha2",
        metadata: {
          id: "media-stack",
          name: "Media Stack",
          version: "1.0.0",
          description: "Multi-service media browser.",
        },
        runtime: {
          image: "localhost/media:1.0.0",
          architectures: ["arm64", "amd64"],
        },
        web: { port: 8080, healthcheck: "/health" },
        storage: { name: "data", path: "/data" },
      },
      runtimeBinding: {
        engine: "docker",
        provider: "docker-desktop",
      },
    });

    invokeMock.mockImplementation(
      (cmd: string, args?: Record<string, unknown>) => {
        if (cmd === "project_logs") {
          return Promise.resolve(
            args?.service
              ? `[${String(args.service)}] ok\n`
              : "combined logs\n",
          );
        }
        if (cmd === "list_storage_grants") {
          return Promise.resolve([
            {
              kind: "externalFolder",
              name: "photos",
              service: "web",
              mountTarget: "/photos",
              hostPath: "/Users/alice/Photos",
              access: "ro",
            },
          ]);
        }
        if (cmd === "check_storage_health") {
          return Promise.resolve([
            {
              kind: "externalFolder",
              name: "photos",
              service: "web",
              mountTarget: "/photos",
              hostPath: "/Users/alice/Photos",
              state: "healthy",
              warnings: [],
            },
          ]);
        }
        if (cmd === "project_backup_coverage") {
          return Promise.resolve({
            autoVolumes: ["db_data"],
            manualVolumes: [],
            excludedVolumes: ["cache"],
            notes: ["External folders are never archived."],
          });
        }
        if (cmd === "revoke_storage_grant") {
          return Promise.resolve(true);
        }
        return Promise.resolve(null);
      },
    );

    const { container } = render(
      <InstalledRuntimeControls
        project={project}
        running={true}
        runtimeReady={true}
        busy={false}
        services={[
          { name: "web", state: "running", isEntrypoint: true },
          { name: "db", state: "running", isEntrypoint: false },
        ]}
        onUpdated={() => {}}
      />,
    );

    // Offline toggle is disabled on Docker with a clear explanation.
    const toggle = screen.getByRole("switch", {
      name: "Offline mode for Media Stack",
    });
    expect(toggle.hasAttribute("disabled")).toBe(true);
    expect(
      screen.getByText(/currently supported on Podman Pockets only/i),
    ).toBeTruthy();

    // Progressive-disclosure Services drawer shows service count and statuses.
    expect(screen.getByText("Services")).toBeTruthy();
    expect(screen.getByText("2/2 running")).toBeTruthy();
    expect(screen.getByText("Entrypoint")).toBeTruthy();

    // Opening Storage & Permissions loads grants, health, and backup coverage.
    const storageDetails = container.querySelector(
      "details.creation-storage",
    ) as HTMLDetailsElement;
    expect(storageDetails).toBeTruthy();
    storageDetails.open = true;
    fireEvent(storageDetails, new Event("toggle"));

    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("list_storage_grants", {
        id: project.id,
        environment: "installed",
      });
      expect(invokeMock).toHaveBeenCalledWith("check_storage_health", {
        id: project.id,
        environment: "installed",
      });
      expect(invokeMock).toHaveBeenCalledWith("project_backup_coverage", {
        id: project.id,
      });
    });
    expect(screen.getByText(/\/Users\/alice\/Photos/)).toBeTruthy();
    expect(screen.getByText(/db_data/)).toBeTruthy();

    // Revoking a grant invokes revoke_storage_grant with scoped parameters.
    fireEvent.click(screen.getByRole("button", { name: "Revoke access" }));
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("revoke_storage_grant", {
        id: project.id,
        environment: "installed",
        kind: "externalFolder",
        name: "photos",
        service: "web",
        mountTarget: "/photos",
      });
    });

    // Opening Logs drawer allows filtering by a specific service.
    const logsDetails = container.querySelector(
      "details.creation-logs",
    ) as HTMLDetailsElement;
    logsDetails.open = true;
    fireEvent(logsDetails, new Event("toggle"));

    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("project_logs", {
        id: project.id,
        tail: 200,
      });
    });

    const serviceSelect = screen.getByLabelText("Service logs filter");
    fireEvent.change(serviceSelect, { target: { value: "db" } });
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("project_logs", {
        id: project.id,
        tail: 200,
        service: "db",
      });
    });
    expect(screen.getByText(/\[db\] ok/)).toBeTruthy();
  });

  it("lets the owner grant an ungranted declared storage slot via Choose folder…", async () => {
    const project = sampleProject({
      manifest: {
        apiVersion: "pockets.dev/v1alpha2",
        metadata: {
          id: "jellyfin-demo",
          name: "Jellyfin Demo",
          version: "1.0.0",
          description: "Media server.",
        },
        runtime: {
          image: "jellyfin/jellyfin:latest",
          architectures: ["arm64", "amd64"],
        },
        web: { port: 8096, healthcheck: "/health" },
        storage: { name: "config", path: "/config" },
      },
    });

    let granted = false;
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "list_storage_slots") {
        return Promise.resolve([
          {
            kind: "external-folder",
            name: "movies",
            service: "jellyfin",
            mountTarget: "/media/movies",
            access: "read-only",
            required: true,
            description: "Your movies library",
          },
        ]);
      }
      if (cmd === "list_storage_grants") {
        return Promise.resolve(
          granted
            ? [
                {
                  kind: "external-folder",
                  name: "movies",
                  service: "jellyfin",
                  mountTarget: "/media/movies",
                  hostPath: "/Volumes/Media/Movies",
                  access: "read-only",
                },
              ]
            : [],
        );
      }
      if (cmd === "check_storage_health") {
        return Promise.resolve([]);
      }
      if (cmd === "project_backup_coverage") {
        return Promise.resolve({
          autoVolumes: ["config"],
          manualVolumes: [],
          excludedVolumes: [],
          externalFolders: ["movies"],
          hasDatabaseWorkload: false,
          notes: [],
        });
      }
      if (cmd === "set_storage_grant") {
        granted = true;
        return Promise.resolve({
          grant: { name: "movies" },
          health: { state: "ready" },
        });
      }
      return Promise.resolve(null);
    });

    const { container } = render(
      <InstalledRuntimeControls
        project={project}
        running={false}
        runtimeReady={true}
        busy={false}
        onUpdated={() => {}}
      />,
    );

    const storageDetails = container.querySelector(
      "details.creation-storage",
    ) as HTMLDetailsElement;
    storageDetails.open = true;
    fireEvent(storageDetails, new Event("toggle"));

    await waitFor(() => {
      expect(screen.getByText("Your movies library")).toBeTruthy();
      expect(screen.getByText("Not granted")).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: "Choose folder…" }));

    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("set_storage_grant", {
        id: project.id,
        environment: "installed",
        kind: "external-folder",
        name: "movies",
        service: "jellyfin",
        mountTarget: "/media/movies",
        access: "read-only",
        workload: null,
        description: "Your movies library",
      });
    });

    await waitFor(() => {
      expect(screen.getByText(/\/Volumes\/Media\/Movies/)).toBeTruthy();
      expect(
        screen.getByRole("button", { name: "Change folder…" }),
      ).toBeTruthy();
    });
  });
});
