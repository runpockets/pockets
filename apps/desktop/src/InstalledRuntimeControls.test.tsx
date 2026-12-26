import {
  act,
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
    expect(screen.getByText(/~\/Photos/)).toBeTruthy();
    expect(screen.getByText(/db_data/)).toBeTruthy();

    // Revoking a grant invokes revoke_storage_grant with scoped parameters.
    fireEvent.click(screen.getByRole("button", { name: "Revoke photos" }));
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
      expect(screen.getByText(/Required · not set/)).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: "Set movies" }));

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
        screen.getByRole("button", { name: "Change movies" }),
      ).toBeTruthy();
    });
  });

  it("lets the owner add additional host folders via + Add folder… and shows a restart notice when running", async () => {
    const project = sampleProject({
      manifest: {
        apiVersion: "pockets.dev/v1alpha2",
        metadata: {
          id: "jellyfin-multi",
          name: "Jellyfin Multi",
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

    const extraGrants: Array<Record<string, unknown>> = [];
    invokeMock.mockImplementation(
      (cmd: string, args?: Record<string, unknown>) => {
        if (cmd === "list_storage_slots") {
          return Promise.resolve([
            {
              kind: "external-folder",
              name: "media",
              service: "jellyfin",
              mountTarget: "/media",
              access: "read-only",
              required: false,
              description: "Primary media folder",
            },
          ]);
        }
        if (cmd === "list_storage_grants") {
          return Promise.resolve([
            {
              kind: "external-folder",
              name: "media",
              service: "jellyfin",
              mountTarget: "/media",
              hostPath: "/Users/alice/Movies",
              access: "read-only",
            },
            ...extraGrants,
          ]);
        }
        if (cmd === "check_storage_health") {
          return Promise.resolve([]);
        }
        if (cmd === "project_backup_coverage") {
          return Promise.resolve({
            autoVolumes: ["config"],
            manualVolumes: [],
            excludedVolumes: [],
            externalFolders: ["media"],
            hasDatabaseWorkload: false,
            notes: [],
          });
        }
        if (cmd === "pick_storage_folder") {
          return Promise.resolve("/Users/alice/Pictures/Family");
        }
        if (cmd === "add_storage_grant") {
          extraGrants.push({
            kind: "external-folder",
            name: "family",
            service: args?.service ?? "jellyfin",
            mountTarget: "/mnt/family",
            hostPath: args?.hostPath ?? "/Users/alice/Pictures/Family",
            access: args?.access ?? "read-only",
          });
          return Promise.resolve({
            grant: extraGrants[extraGrants.length - 1],
            health: { state: "ready" },
          });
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
        services={[{ name: "jellyfin", state: "running", isEntrypoint: true }]}
        onUpdated={() => {}}
      />,
    );

    const storageDetails = container.querySelector(
      "details.creation-storage",
    ) as HTMLDetailsElement;
    storageDetails.open = true;
    fireEvent(storageDetails, new Event("toggle"));

    await waitFor(() => {
      expect(screen.getByText("~/Movies")).toBeTruthy();
      expect(
        screen.getByRole("button", { name: "+ Add a folder" }),
      ).toBeTruthy();
    });

    // Step 1: Pick folder first; access level is chosen inline afterwards.
    fireEvent.click(screen.getByRole("button", { name: "+ Add a folder" }));

    await waitFor(() => {
      expect(screen.getByText("~/Pictures/Family")).toBeTruthy();
      expect(screen.getByText("→ /mnt/family")).toBeTruthy();
      expect(
        screen.getByText("The app can read files but never change them."),
      ).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: "Grant" }));

    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("add_storage_grant", {
        id: project.id,
        environment: "installed",
        hostPath: "/Users/alice/Pictures/Family",
        service: "jellyfin",
        access: "read-only",
      });
    });

    await waitFor(() => {
      expect(screen.getByText("2 folders · all connected")).toBeTruthy();
      expect(
        screen.getByText(/Restart this Pocket to apply the updated folder/i),
      ).toBeTruthy();
    });
  });

  it("marks unhealthy grants with data-health and offers proactive Podman external drives enablement", async () => {
    const project = sampleProject({
      manifest: {
        apiVersion: "pockets.dev/v1alpha2",
        metadata: {
          id: "jellyfin-nas",
          name: "Jellyfin",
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
      runtimeBinding: {
        engine: "podman",
        provider: "podman-machine-libkrun",
      },
    });

    let volumesShared = false;
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "list_storage_slots") return Promise.resolve([]);
      if (cmd === "list_storage_grants") {
        return Promise.resolve([
          {
            kind: "external-folder",
            name: "movies",
            service: "jellyfin",
            mountTarget: "/mnt/movies",
            hostPath: "/Volumes/Plex_/Movies",
            access: "read-only",
            fsType: "smbfs",
          },
        ]);
      }
      if (cmd === "check_storage_health") {
        return Promise.resolve([
          {
            name: "movies",
            service: "jellyfin",
            mountTarget: "/mnt/movies",
            hostPath: "/Volumes/Plex_/Movies",
            state: volumesShared ? "ready" : "vm-not-shared",
            message: volumesShared
              ? null
              : "Podman Machine cannot access /Volumes/Plex_/Movies.",
          },
        ]);
      }
      if (cmd === "project_backup_coverage") {
        return Promise.resolve({
          autoVolumes: ["config"],
          manualVolumes: [],
          excludedVolumes: [],
          externalFolders: [],
          hasDatabaseWorkload: false,
          notes: [],
        });
      }
      if (cmd === "detect_runtime_overview") {
        return Promise.resolve({
          defaultEngine: "podman",
          engines: [
            {
              engine: "podman",
              state: "ready",
              capabilities: { externalDrivesShared: volumesShared },
            },
          ],
        });
      }
      if (cmd === "inspect_podman_external_drives_plan") {
        return Promise.resolve({
          supported: true,
          alreadyEnabled: false,
          machineName: "podman-machine-default",
          migratedPockets: ["Jellyfin"],
          otherContainers: [],
          otherVolumes: [],
        });
      }
      if (cmd === "enable_podman_external_drives") {
        volumesShared = true;
        return Promise.resolve({
          alreadyEnabled: false,
          migratedPockets: ["Jellyfin"],
          warnings: [],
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
      const card = container.querySelector(".storage-item");
      expect(card?.getAttribute("data-health")).toBe("vm-not-shared");
      expect(
        screen.getByRole("button", { name: "Enable external drives…" }),
      ).toBeTruthy();
    });

    fireEvent.click(
      screen.getByRole("button", { name: "Enable external drives…" }),
    );
    await waitFor(() => {
      expect(
        screen.getByText(
          /temporarily copy all managed volumes for Jellyfin, including those excluded from regular backups/i,
        ),
      ).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: "Enable now" }));
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("enable_podman_external_drives");
      const card = container.querySelector(".storage-item");
      expect(card?.getAttribute("data-health")).toBe("ready");
    });
  });

  it("lets the owner connect a direct SMB NAS share on Podman via + Add NAS share…", async () => {
    const project = sampleProject({
      manifest: {
        apiVersion: "pockets.dev/v1alpha2",
        metadata: {
          id: "jellyfin-smb",
          name: "Jellyfin",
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
      runtimeBinding: {
        engine: "podman",
        provider: "podman-machine-libkrun",
      },
    });

    const nasGrants: Array<Record<string, unknown>> = [];
    invokeMock.mockImplementation(
      (cmd: string, args?: Record<string, unknown>) => {
        if (cmd === "list_storage_slots") return Promise.resolve([]);
        if (cmd === "list_storage_grants") return Promise.resolve(nasGrants);
        if (cmd === "check_storage_health") {
          return Promise.resolve(
            nasGrants.map((g) => ({
              name: g.name,
              service: g.service,
              mountTarget: g.mountTarget,
              hostPath: g.hostPath,
              state: "ready",
              fsType: "cifs",
            })),
          );
        }
        if (cmd === "project_backup_coverage") {
          return Promise.resolve({
            autoVolumes: ["config"],
            manualVolumes: [],
            excludedVolumes: [],
            externalFolders: [],
            hasDatabaseWorkload: false,
            notes: [],
          });
        }
        if (cmd === "detect_runtime_overview") {
          return Promise.resolve({
            defaultEngine: "podman",
            engines: [
              {
                engine: "podman",
                state: "ready",
                capabilities: { externalDrivesShared: true },
              },
            ],
          });
        }
        if (cmd === "add_nas_storage_grant") {
          nasGrants.push({
            kind: "network-share",
            name: "movies",
            service: args?.service ?? "jellyfin",
            mountTarget: "/mnt/movies",
            hostPath: "/run/pockets-nas/proj/movies",
            access: args?.access ?? "read-only",
            fsType: "cifs",
            shareUrl: "//nas.local/Plex_/Movies",
            shareUsername: args?.username ?? null,
          });
          return Promise.resolve({
            grant: nasGrants[0],
            health: { state: "ready" },
          });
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
        services={[{ name: "jellyfin", state: "running", isEntrypoint: true }]}
        onUpdated={() => {}}
      />,
    );

    const storageDetails = container.querySelector(
      "details.creation-storage",
    ) as HTMLDetailsElement;
    storageDetails.open = true;
    fireEvent(storageDetails, new Event("toggle"));

    await waitFor(() => {
      expect(
        screen.getByRole("button", { name: "+ Add a NAS share" }),
      ).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: "+ Add a NAS share" }));
    fireEvent.change(screen.getByLabelText("SMB share path"), {
      target: { value: "smb://nas.local/Plex_/Movies" },
    });
    fireEvent.change(screen.getByLabelText("NAS username"), {
      target: { value: "alex" },
    });
    fireEvent.change(screen.getByLabelText("NAS password"), {
      target: { value: "secret123" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Grant" }));

    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("add_nas_storage_grant", {
        id: project.id,
        environment: "installed",
        service: "jellyfin",
        shareUrl: "smb://nas.local/Plex_/Movies",
        username: "alex",
        password: "secret123",
        access: "read-only",
      });
    });

    await waitFor(() => {
      expect(screen.getByText("//nas.local/Plex_/Movies · alex")).toBeTruthy();
      expect(screen.getByText(/→ \/mnt\/movies/)).toBeTruthy();
    });
  });

  it("shows amber attention header and Reconnect button when a NAS share is offline", async () => {
    const project = sampleProject({
      manifest: {
        apiVersion: "pockets.dev/v1alpha2",
        metadata: {
          id: "jellyfin-offline-nas",
          name: "Jellyfin",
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
      runtimeBinding: {
        engine: "podman",
        provider: "podman-machine-libkrun",
      },
    });

    let nasOnline = false;
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "list_storage_slots") {
        return Promise.resolve([
          {
            kind: "external-folder",
            name: "media",
            service: "jellyfin",
            mountTarget: "/media",
            access: "read-only",
            required: false,
            description: "Media library folder",
          },
        ]);
      }
      if (cmd === "list_storage_grants") {
        return Promise.resolve([
          {
            kind: "external-folder",
            name: "media",
            service: "jellyfin",
            mountTarget: "/media",
            hostPath: "/Users/alice/Movies",
            access: "read-only",
          },
          {
            kind: "network-share",
            name: "plex",
            service: "jellyfin",
            mountTarget: "/mnt/plex",
            hostPath: "/run/pockets-nas/proj/plex",
            access: "read-only",
            shareUrl: "//192.168.50.34/Plex_",
            shareUsername: "toast",
          },
        ]);
      }
      if (cmd === "check_storage_health") {
        return Promise.resolve([
          {
            name: "media",
            service: "jellyfin",
            mountTarget: "/media",
            hostPath: "/Users/alice/Movies",
            state: "ready",
          },
          {
            name: "plex",
            service: "jellyfin",
            mountTarget: "/mnt/plex",
            hostPath: "/run/pockets-nas/proj/plex",
            state: nasOnline ? "ready" : "disconnected",
          },
        ]);
      }
      if (cmd === "reconnect_nas_storage_grant") {
        nasOnline = true;
        return Promise.resolve({
          name: "plex",
          service: "jellyfin",
          mountTarget: "/mnt/plex",
          hostPath: "/run/pockets-nas/proj/plex",
          state: "ready",
        });
      }
      if (cmd === "project_backup_coverage") {
        return Promise.resolve({
          autoVolumes: ["config"],
          manualVolumes: [],
          excludedVolumes: [],
          externalFolders: ["media"],
          hasDatabaseWorkload: false,
          notes: [],
        });
      }
      return Promise.resolve(null);
    });

    const { container } = render(
      <InstalledRuntimeControls
        project={project}
        running={true}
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
      expect(screen.getByText("2 folders · 1 needs attention")).toBeTruthy();
      expect(screen.getByText("Can't reach share")).toBeTruthy();
      expect(screen.getByText("//192.168.50.34/Plex_ · toast")).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: "Reconnect plex" }));

    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("reconnect_nas_storage_grant", {
        id: project.id,
        environment: "installed",
        name: "plex",
        service: "jellyfin",
        mountTarget: "/mnt/plex",
      });
      expect(screen.getByText("2 folders · all connected")).toBeTruthy();
    });
  });

  it("lets the owner override a Pocket's container memory limit under Resources", async () => {
    const project = sampleProject({
      manifest: {
        apiVersion: "pockets.dev/v1alpha2",
        metadata: {
          id: "jellyfin-mem",
          name: "Jellyfin",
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

    const onUpdated = vi.fn();
    invokeMock.mockImplementation(
      (cmd: string, args?: Record<string, unknown>) => {
        if (cmd === "set_project_memory_limit") {
          return Promise.resolve({
            ...project,
            memoryLimitBytes: args?.memoryBytes ?? null,
          });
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
        onUpdated={onUpdated}
      />,
    );

    const resourcesDetails = container.querySelector(
      "details.creation-resources",
    ) as HTMLDetailsElement;
    expect(resourcesDetails).toBeTruthy();
    expect(screen.getAllByText("App default (2 GiB)").length).toBeGreaterThan(
      0,
    );
    resourcesDetails.open = true;

    const select = screen.getByLabelText("Memory limit for Jellyfin");
    fireEvent.change(select, {
      target: { value: String(4 * 1024 * 1024 * 1024) },
    });

    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("set_project_memory_limit", {
        id: project.id,
        memoryBytes: 4 * 1024 * 1024 * 1024,
      });
      expect(screen.getByText("4 GiB limit")).toBeTruthy();
      expect(
        screen.getByText(
          /Restart this Pocket to apply the updated memory limit/i,
        ),
      ).toBeTruthy();
      expect(onUpdated).toHaveBeenCalled();
    });
  });

  it("lets Docker Pockets attach a direct SMB NAS share without a Finder mount", async () => {
    const project = sampleProject({
      runtimeBinding: {
        engine: "docker",
      },
      manifest: {
        apiVersion: "pockets.dev/v1alpha2",
        metadata: {
          id: "jellyfin-docker-nas",
          name: "Jellyfin",
          version: "1.0.0",
          description: "Media server.",
        },
        runtime: {
          image: "ghcr.io/jellyfin/jellyfin:12.4",
          architectures: ["arm64", "amd64"],
        },
        web: { port: 8096, healthcheck: "/health" },
        storage: { name: "config", path: "/config" },
      },
    });

    const nasGrants: Array<Record<string, unknown>> = [];
    invokeMock.mockImplementation(
      (cmd: string, args?: Record<string, unknown>) => {
        if (cmd === "list_declared_external_folders") {
          return Promise.resolve([]);
        }
        if (cmd === "list_storage_grants") {
          return Promise.resolve([...nasGrants]);
        }
        if (cmd === "check_storage_health") {
          return Promise.resolve(
            nasGrants.map((g) => ({
              name: g.name,
              service: g.service,
              mountTarget: g.mountTarget,
              hostPath: g.hostPath,
              state: "ready",
              fsType: "cifs",
            })),
          );
        }
        if (cmd === "project_backup_coverage") {
          return Promise.resolve({
            autoVolumes: ["config"],
            manualVolumes: [],
            excludedVolumes: [],
            externalFolders: [],
            hasDatabaseWorkload: false,
            notes: [],
          });
        }
        if (cmd === "add_nas_storage_grant") {
          nasGrants.push({
            kind: "network-share",
            name: "media",
            service: args?.service ?? "jellyfin",
            mountTarget: "/mnt/media",
            hostPath: "/run/pockets-nas/proj/media",
            access: args?.access ?? "read-only",
            fsType: "cifs",
            shareUrl: "//192.168.1.50/Media",
            shareUsername: args?.username ?? null,
          });
          return Promise.resolve({
            grant: nasGrants[0],
            health: { state: "ready" },
          });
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
        services={[{ name: "jellyfin", state: "running", isEntrypoint: true }]}
        onUpdated={() => {}}
      />,
    );

    const storageDetails = container.querySelector(
      "details.creation-storage",
    ) as HTMLDetailsElement;
    storageDetails.open = true;
    fireEvent(storageDetails, new Event("toggle"));

    const addNasBtn = await screen.findByRole("button", {
      name: "+ Add a NAS share",
    });
    fireEvent.click(addNasBtn);

    fireEvent.change(screen.getByLabelText("SMB share path"), {
      target: { value: "smb://192.168.1.50/Media" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Grant" }));

    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("add_nas_storage_grant", {
        id: project.id,
        environment: "installed",
        service: "jellyfin",
        shareUrl: "smb://192.168.1.50/Media",
        access: "read-only",
      });
      expect(screen.getByText("//192.168.1.50/Media")).toBeTruthy();
    });
  });

  it("hides + Add a NAS share on native Linux Podman installs", async () => {
    const project = sampleProject({
      manifest: {
        apiVersion: "pockets.dev/v1alpha2",
        metadata: {
          id: "jellyfin-linux",
          name: "Jellyfin",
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
      runtimeBinding: {
        engine: "podman",
        provider: "podman-native",
      },
    });

    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "list_storage_slots") return Promise.resolve([]);
      if (cmd === "list_storage_grants") return Promise.resolve([]);
      if (cmd === "check_storage_health") return Promise.resolve([]);
      if (cmd === "project_backup_coverage") {
        return Promise.resolve({
          autoVolumes: ["config"],
          manualVolumes: [],
          excludedVolumes: [],
          externalFolders: [],
          hasDatabaseWorkload: false,
          notes: [],
        });
      }
      if (cmd === "detect_runtime_overview") {
        return Promise.resolve({
          engines: [
            {
              engine: "podman",
              state: "ready",
              capabilities: { vmIsolated: false, externalDrivesShared: null },
            },
          ],
        });
      }
      return Promise.resolve(null);
    });

    const { container } = render(
      <InstalledRuntimeControls
        project={project}
        running={true}
        runtimeReady={true}
        busy={false}
        services={[{ name: "jellyfin", state: "running", isEntrypoint: true }]}
        onUpdated={() => {}}
      />,
    );

    const storageDetails = container.querySelector(
      "details.creation-storage",
    ) as HTMLDetailsElement;
    storageDetails.open = true;
    fireEvent(storageDetails, new Event("toggle"));

    await screen.findByRole("button", { name: "+ Add a folder" });
    expect(
      screen.queryByRole("button", { name: "+ Add a NAS share" }),
    ).toBeNull();
  });

  it("clears a stale storage error when the user cancels or stops the Pocket", async () => {
    const project = sampleProject({
      manifest: {
        apiVersion: "pockets.dev/v1alpha2",
        metadata: {
          id: "jellyfin-err",
          name: "Jellyfin",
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
      runtimeBinding: {
        engine: "podman",
        provider: "podman-native",
      },
    });

    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "list_storage_slots") return Promise.resolve([]);
      if (cmd === "list_storage_grants") return Promise.resolve([]);
      if (cmd === "check_storage_health") return Promise.resolve([]);
      if (cmd === "project_backup_coverage") {
        return Promise.resolve({
          autoVolumes: ["config"],
          manualVolumes: [],
          excludedVolumes: [],
          externalFolders: [],
          hasDatabaseWorkload: false,
          notes: [],
        });
      }
      if (cmd === "pick_storage_folder") {
        return Promise.resolve("/mnt/plex/Movies");
      }
      if (cmd === "add_storage_grant") {
        return Promise.reject(new Error("Temporary mount failure"));
      }
      return Promise.resolve(null);
    });

    const { container } = render(
      <InstalledRuntimeControls
        project={project}
        running={true}
        runtimeReady={true}
        busy={false}
        services={[{ name: "jellyfin", state: "running", isEntrypoint: true }]}
        onUpdated={() => {}}
      />,
    );

    const storageDetails = container.querySelector(
      "details.creation-storage",
    ) as HTMLDetailsElement;
    storageDetails.open = true;
    fireEvent(storageDetails, new Event("toggle"));

    fireEvent.click(
      await screen.findByRole("button", { name: "+ Add a folder" }),
    );
    fireEvent.click(await screen.findByRole("button", { name: "Grant" }));
    await screen.findByText("Temporary mount failure");

    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    await waitFor(() => {
      expect(screen.queryByText("Temporary mount failure")).toBeNull();
    });
  });

  it("keeps inline storage errors visible until dismissed instead of timing out", async () => {
    const project = sampleProject({
      manifest: {
        apiVersion: "pockets.dev/v1alpha2",
        metadata: {
          id: "jellyfin-err-persist",
          name: "Jellyfin",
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
      runtimeBinding: {
        engine: "podman",
        provider: "podman-native",
      },
    });

    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "list_storage_slots") return Promise.resolve([]);
      if (cmd === "list_storage_grants") return Promise.resolve([]);
      if (cmd === "check_storage_health") return Promise.resolve([]);
      if (cmd === "project_backup_coverage") {
        return Promise.resolve({
          autoVolumes: ["config"],
          manualVolumes: [],
          excludedVolumes: [],
          externalFolders: [],
          hasDatabaseWorkload: false,
          notes: [],
        });
      }
      if (cmd === "pick_storage_folder") {
        return Promise.resolve("/mnt/plex/Movies");
      }
      if (cmd === "add_storage_grant") {
        return Promise.reject(new Error("Mount path is not readable"));
      }
      return Promise.resolve(null);
    });

    const { container } = render(
      <InstalledRuntimeControls
        project={project}
        running={true}
        runtimeReady={true}
        busy={false}
        services={[{ name: "jellyfin", state: "running", isEntrypoint: true }]}
        onUpdated={() => {}}
      />,
    );

    const storageDetails = container.querySelector(
      "details.creation-storage",
    ) as HTMLDetailsElement;
    storageDetails.open = true;
    fireEvent(storageDetails, new Event("toggle"));

    fireEvent.click(
      await screen.findByRole("button", { name: "+ Add a folder" }),
    );
    const grantButton = await screen.findByRole("button", { name: "Grant" });

    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    try {
      fireEvent.click(grantButton);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(0);
      });
      expect(screen.getByText("Mount path is not readable")).toBeTruthy();

      await act(async () => {
        await vi.advanceTimersByTimeAsync(60_000);
      });
      expect(screen.getByText("Mount path is not readable")).toBeTruthy();

      fireEvent.click(screen.getByRole("button", { name: "Dismiss" }));
      expect(screen.queryByText("Mount path is not readable")).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

  it("renders per-service memory dropdowns for multi-service Compose Pockets and sends service on update", async () => {
    const MIB = 1024 * 1024;
    const GIB = 1024 * 1024 * 1024;
    const project = sampleProject({
      developmentLinked: true,
      manifest: {
        apiVersion: "pockets.dev/v1alpha2",
        metadata: {
          id: "immich",
          name: "Immich",
          version: "1.0.0",
          description: "Photo library.",
        },
        runtime: {
          image: "ghcr.io/immich-app/immich-server:v1.132.0",
          architectures: ["arm64", "amd64"],
        },
        web: { port: 2283, healthcheck: "/api/server/ping" },
        storage: { name: "data", path: "/data" },
      },
      serviceCount: 4,
      defaultTotalMemoryLimitBytes: 8.5 * GIB,
      serviceDefaultMemoryLimits: {
        database: 2 * GIB,
        "immich-machine-learning": 4 * GIB,
        "immich-server": 2 * GIB,
        redis: 512 * MIB,
      },
      serviceMemoryLimits: {},
    });
    const onUpdated = vi.fn();

    invokeMock.mockImplementation(
      (cmd: string, args?: Record<string, unknown>) => {
        if (cmd === "set_project_memory_limit") {
          return Promise.resolve({
            ...project,
            serviceMemoryLimits: {
              [String(args?.service)]: args?.memoryBytes,
            },
          });
        }
        return Promise.resolve(null);
      },
    );

    render(
      <InstalledRuntimeControls
        project={project}
        running={true}
        runtimeReady={true}
        busy={false}
        onUpdated={onUpdated}
      />,
    );

    expect(screen.getByText("8.5 GiB total")).toBeTruthy();
    const mlSelect = screen.getByLabelText(
      "Memory limit for immich-machine-learning",
    ) as HTMLSelectElement;
    expect(mlSelect.value).toBe("");

    fireEvent.change(mlSelect, { target: { value: String(6 * GIB) } });

    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("set_project_memory_limit", {
        id: project.id,
        service: "immich-machine-learning",
        memoryBytes: 6 * GIB,
      });
    });
    expect(screen.getByText("10.5 GiB total · 1 custom")).toBeTruthy();
    expect(
      screen.getByText(/Local memory overrides apply only on this machine/i),
    ).toBeTruthy();
    expect(onUpdated).toHaveBeenCalledTimes(1);
  });

  it("keeps the memory restart banner visible across statusLoading pulses and invokes onRestart with the updated limit", async () => {
    const GIB = 1024 * 1024 * 1024;
    const project = sampleProject();
    const onUpdated = vi.fn();
    const onRestart = vi.fn();

    invokeMock.mockImplementation(
      (cmd: string, args?: Record<string, unknown>) => {
        if (cmd === "set_project_memory_limit") {
          return Promise.resolve({
            ...project,
            memoryLimitBytes: args?.memoryBytes ?? null,
          });
        }
        return Promise.resolve(null);
      },
    );

    const { rerender } = render(
      <InstalledRuntimeControls
        project={project}
        running={true}
        statusLoading={false}
        runtimeReady={true}
        busy={false}
        onUpdated={onUpdated}
        onRestart={onRestart}
      />,
    );

    const select = screen.getByLabelText("Memory limit for Notes Pocket");
    fireEvent.change(select, { target: { value: String(2 * GIB) } });

    await waitFor(() => {
      expect(
        screen.getByText(
          "Restart this Pocket to apply the updated memory limit.",
        ),
      ).toBeTruthy();
    });

    // A transient status refresh flips running -> false while statusLoading -> true;
    // the restart notice must remain visible.
    rerender(
      <InstalledRuntimeControls
        project={project}
        running={false}
        statusLoading={true}
        runtimeReady={true}
        busy={false}
        onUpdated={onUpdated}
        onRestart={onRestart}
      />,
    );
    expect(
      screen.getByText(
        "Restart this Pocket to apply the updated memory limit.",
      ),
    ).toBeTruthy();

    // Status settles back to running; inline Restart passes the new limit.
    rerender(
      <InstalledRuntimeControls
        project={{ ...project, memoryLimitBytes: 2 * GIB }}
        running={true}
        statusLoading={false}
        runtimeReady={true}
        busy={false}
        onUpdated={onUpdated}
        onRestart={onRestart}
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: "Restart" }));
    expect(onRestart).toHaveBeenCalledTimes(1);
    expect(onRestart).toHaveBeenCalledWith(
      expect.objectContaining({
        id: project.id,
        memoryLimitBytes: 2 * GIB,
      }),
    );

    // Once actually stopped (not statusLoading), the notice clears.
    rerender(
      <InstalledRuntimeControls
        project={{ ...project, memoryLimitBytes: 2 * GIB }}
        running={false}
        statusLoading={false}
        runtimeReady={true}
        busy={false}
        onUpdated={onUpdated}
        onRestart={onRestart}
      />,
    );
    expect(
      screen.queryByText(
        "Restart this Pocket to apply the updated memory limit.",
      ),
    ).toBeNull();
  });
});
