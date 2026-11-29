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
});
