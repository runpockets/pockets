import { useEffect } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
} from "@testing-library/react";
import ExternalWorkspace, {
  PLACEHOLDER_CONTAINERFILE_MARKER,
} from "./ExternalWorkspace";
import type { DevelopmentStatus } from "./DevelopmentPanel";
import type { PreviewApiAccess } from "./useProjectPreview";

let mockedDevStatus: DevelopmentStatus | null = null;

vi.mock("./DevelopmentPanel", () => ({
  default: ({
    onStatusChange,
  }: {
    onStatusChange?: (status: DevelopmentStatus | null) => void;
  }) => {
    useEffect(() => {
      onStatusChange?.(mockedDevStatus);
    }, [onStatusChange]);
    return <div data-testid="dev-panel" />;
  },
}));
let capturedRuntimeSettingsProps: Record<string, unknown> | null = null;

vi.mock("./RuntimeSettings", () => ({
  default: (props: Record<string, unknown>) => {
    capturedRuntimeSettingsProps = props;
    return <div data-testid="runtime-settings" />;
  },
}));
vi.mock("./PreviewNetworkSettings", () => ({
  default: () => <div data-testid="preview-network" />,
}));
vi.mock("./HubSubmissionPanel", () => ({
  PublishRelease: () => null,
  default: () => <div data-testid="hub-submission" />,
}));

const idleApiAccess: PreviewApiAccess = {
  review: null,
  busy: false,
  canEditHosts: true,
  error: null,
  decide: vi.fn(),
};

function renderWorkspace(faviconCacheKey?: string) {
  return render(
    <ExternalWorkspace
      projectId="proj-123"
      projectName="CoinKiwi"
      faviconCacheKey={faviconCacheKey}
      linked={false}
      previewApiAccess={idleApiAccess}
      building={false}
      sidebarCollapsed={false}
      previewCollapsed={false}
      onToggleSidebar={vi.fn()}
      onTogglePreview={vi.fn()}
      onSourceChanged={vi.fn()}
      controlsRef={vi.fn()}
    />,
  );
}

describe("ExternalWorkspace manage header favicon", () => {
  afterEach(cleanup);

  it("shows the favicon to the left of the Pocket title once loaded", () => {
    const { container } = renderWorkspace("abcdef123456-1");
    const title = screen.getByText("CoinKiwi");
    const img = container.querySelector<HTMLImageElement>(
      "img.external-workspace-favicon",
    );
    expect(img).not.toBeNull();
    expect(img?.getAttribute("src")).toBe(
      "/api/projects/proj-123/favicon?v=abcdef123456-1",
    );
    expect(img?.dataset.loaded).toBeUndefined();
    expect(
      img!.compareDocumentPosition(title) & Node.DOCUMENT_POSITION_FOLLOWING,
    ).not.toBe(0);

    fireEvent.load(img!);
    expect(img?.dataset.loaded).toBe("true");
  });

  it("removes the favicon entirely without a placeholder when the Pocket has none", () => {
    const { container } = renderWorkspace("abcdef123456-0");
    const img = container.querySelector<HTMLImageElement>(
      "img.external-workspace-favicon",
    );
    expect(img).not.toBeNull();

    fireEvent.error(img!);
    expect(
      container.querySelector("img.external-workspace-favicon"),
    ).toBeNull();
    expect(
      container.querySelector(".external-workspace-title")?.textContent,
    ).toBe("CoinKiwi");
  });

  it("retries loading when faviconCacheKey changes (e.g. after starting the Pocket)", () => {
    const { container, rerender } = renderWorkspace("abcdef123456-0");
    const initial = container.querySelector<HTMLImageElement>(
      "img.external-workspace-favicon",
    );
    fireEvent.error(initial!);
    expect(
      container.querySelector("img.external-workspace-favicon"),
    ).toBeNull();

    rerender(
      <ExternalWorkspace
        projectId="proj-123"
        projectName="CoinKiwi"
        faviconCacheKey="abcdef123456-1"
        linked={false}
        previewApiAccess={idleApiAccess}
        building={false}
        sidebarCollapsed={false}
        previewCollapsed={false}
        onToggleSidebar={vi.fn()}
        onTogglePreview={vi.fn()}
        onSourceChanged={vi.fn()}
        controlsRef={vi.fn()}
      />,
    );

    const retried = container.querySelector<HTMLImageElement>(
      "img.external-workspace-favicon",
    );
    expect(retried).not.toBeNull();
    expect(retried?.getAttribute("src")).toBe(
      "/api/projects/proj-123/favicon?v=abcdef123456-1",
    );
    fireEvent.load(retried!);
    expect(retried?.dataset.loaded).toBe("true");
  });

  it("stays visible when the browser serves a cached favicon synchronously", () => {
    const completeDescriptor = Object.getOwnPropertyDescriptor(
      HTMLImageElement.prototype,
      "complete",
    );
    const widthDescriptor = Object.getOwnPropertyDescriptor(
      HTMLImageElement.prototype,
      "naturalWidth",
    );
    Object.defineProperty(HTMLImageElement.prototype, "complete", {
      configurable: true,
      get: () => true,
    });
    Object.defineProperty(HTMLImageElement.prototype, "naturalWidth", {
      configurable: true,
      get: () => 32,
    });
    try {
      const { container } = renderWorkspace("abcdef123456-1");
      const img = container.querySelector<HTMLImageElement>(
        "img.external-workspace-favicon",
      );
      expect(img).not.toBeNull();
      expect(img?.dataset.loaded).toBe("true");
    } finally {
      if (completeDescriptor) {
        Object.defineProperty(
          HTMLImageElement.prototype,
          "complete",
          completeDescriptor,
        );
      }
      if (widthDescriptor) {
        Object.defineProperty(
          HTMLImageElement.prototype,
          "naturalWidth",
          widthDescriptor,
        );
      }
    }
  });
});

describe("ExternalWorkspace pocketize handoff card", () => {
  afterEach(() => {
    mockedDevStatus = null;
    cleanup();
    vi.restoreAllMocks();
  });

  it("shows a copyable AI handoff prompt when a linked project has a placeholder Containerfile", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: { writeText },
    });

    render(
      <ExternalWorkspace
        projectId="proj-123"
        projectName="Budget Tracker"
        linked
        containerfile={`${PLACEHOLDER_CONTAINERFILE_MARKER}\nFROM node:24-alpine\n`}
        projectFiles={["requirements.txt", "Dockerfile", "pocket.yaml"]}
        previewApiAccess={idleApiAccess}
        building={false}
        sidebarCollapsed={false}
        previewCollapsed={false}
        onToggleSidebar={vi.fn()}
        onTogglePreview={vi.fn()}
        onSourceChanged={vi.fn()}
        controlsRef={vi.fn()}
      />,
    );

    const card = screen.getByRole("region", { name: "Finish setup" });
    expect(card.textContent).toContain("Budget Tracker (Python)");
    expect(card.textContent).toContain("adapting the existing Dockerfile");

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Copy AI prompt" }));
    });
    expect(writeText).toHaveBeenCalledWith(
      expect.stringContaining("Read AGENTS.md and POCKETS.md"),
    );
    expect(writeText).toHaveBeenCalledWith(
      expect.stringContaining("previewApis"),
    );
    expect(writeText).toHaveBeenCalledWith(
      expect.stringContaining("pockets-brand/"),
    );
    expect(writeText).toHaveBeenCalledWith(
      expect.stringContaining("pockets validate"),
    );
    expect(screen.getByText("Copied prompt")).toBeTruthy();
  });

  it("shows a dismissible clean-room recreation prompt when pocketized from an existing folder", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    const onDismiss = vi.fn();
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: { writeText },
    });

    render(
      <ExternalWorkspace
        projectId="proj-123"
        projectName="Dabn"
        linked
        pocketizeSource={{
          folderPath: "~/Code/personal/dabn",
          folderName: "dabn",
          detectedStack: "Rust",
        }}
        onDismissPocketizeSource={onDismiss}
        previewApiAccess={idleApiAccess}
        building={false}
        sidebarCollapsed={false}
        previewCollapsed={false}
        onToggleSidebar={vi.fn()}
        onTogglePreview={vi.fn()}
        onSourceChanged={vi.fn()}
        controlsRef={vi.fn()}
      />,
    );

    const card = screen.getByRole("region", { name: "Finish setup" });
    expect(card.textContent).toContain("~/Code/personal/dabn (Rust)");
    expect(card.textContent).toContain("without touching the original project");

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Copy AI prompt" }));
    });
    expect(writeText).toHaveBeenCalledWith(
      expect.stringContaining(
        "recreate the Dabn app from ~/Code/personal/dabn",
      ),
    );

    fireEvent.click(
      screen.getByRole("button", { name: "Dismiss setup prompt" }),
    );
    expect(onDismiss).toHaveBeenCalledTimes(1);
  });

  it("starts the guided example independently of clipboard access", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    const onStartWalkthrough = vi.fn();
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: { writeText },
    });

    render(
      <ExternalWorkspace
        projectId="proj-todo-1"
        projectName="My todo list"
        linked
        pocketizeSource={{
          kind: "example",
          folderPath: "",
          folderName: "my-todo-list",
        }}
        onStartWalkthrough={onStartWalkthrough}
        previewApiAccess={idleApiAccess}
        building={false}
        sidebarCollapsed={false}
        previewCollapsed={false}
        onToggleSidebar={vi.fn()}
        onTogglePreview={vi.fn()}
        onSourceChanged={vi.fn()}
        controlsRef={vi.fn()}
      />,
    );

    const card = screen.getByRole("region", { name: "Next steps" });
    expect(card.textContent).toContain("Example Pocket created");
    expect(card.textContent).toContain("claudex");

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Copy AI prompt" }));
    });
    expect(writeText).toHaveBeenCalledWith(
      expect.stringContaining("My todo list"),
    );
    expect(onStartWalkthrough).not.toHaveBeenCalled();
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: undefined,
    });
    fireEvent.click(screen.getByRole("button", { name: "Start walkthrough" }));
    expect(onStartWalkthrough).toHaveBeenCalledTimes(1);
  });

  it("tailors the recreation prompt when the pocket folder lives inside the selected project", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: { writeText },
    });

    render(
      <ExternalWorkspace
        projectId="proj-123"
        projectName="Dabn"
        linked
        pocketizeSource={{
          folderPath: "~/Code/personal/dabn",
          folderName: "dabn",
          detectedStack: "Rust",
          targetSubfolder: "pocket",
        }}
        previewApiAccess={idleApiAccess}
        building={false}
        sidebarCollapsed={false}
        previewCollapsed={false}
        onToggleSidebar={vi.fn()}
        onTogglePreview={vi.fn()}
        onSourceChanged={vi.fn()}
        controlsRef={vi.fn()}
      />,
    );

    const card = screen.getByRole("region", { name: "Finish setup" });
    expect(card.textContent).toContain("pocket/AGENTS.md");
    expect(card.textContent).toContain("without touching your existing files");

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Copy AI prompt" }));
    });
    expect(writeText).toHaveBeenCalledWith(
      expect.stringContaining("recreate Dabn (Rust) inside pocket/"),
    );
    expect(writeText).toHaveBeenCalledWith(
      expect.stringContaining("pocket/pockets-brand/"),
    );
    expect(writeText).toHaveBeenCalledWith(
      expect.stringContaining("pockets validate"),
    );
    expect(writeText).toHaveBeenCalledWith(
      expect.stringContaining(
        "v1alpha1 (single container / Live Preview) vs v1alpha2",
      ),
    );
  });

  it("tailors the clean-room prompt for a local Compose folder using v1alpha2 guidance", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: { writeText },
    });

    render(
      <ExternalWorkspace
        projectId="proj-compose-local"
        projectName="Media Stack"
        linked
        pocketizeSource={{
          folderPath: "~/Code/personal/media-stack",
          folderName: "media-stack",
          detectedStack: "Compose",
          targetSubfolder: "pocket",
        }}
        previewApiAccess={idleApiAccess}
        building={false}
        sidebarCollapsed={false}
        previewCollapsed={false}
        onToggleSidebar={vi.fn()}
        onTogglePreview={vi.fn()}
        onSourceChanged={vi.fn()}
        controlsRef={vi.fn()}
      />,
    );

    const card = screen.getByRole("region", { name: "Finish setup" });
    expect(card.textContent).toContain("pocket/AGENTS.md");
    expect(card.textContent).toContain("pocket/compose.yaml");
    expect(card.textContent).toContain("pockets.dev/v1alpha2");
    expect(card.textContent).toContain(
      "Compose Pockets run directly rather than through Live Preview",
    );

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Copy AI prompt" }));
    });
    expect(writeText).toHaveBeenCalledWith(
      expect.stringContaining(
        "recreating Media Stack (Compose) inside pocket/",
      ),
    );
    expect(writeText).toHaveBeenCalledWith(
      expect.stringContaining("compose.volumeBindings"),
    );
    expect(writeText).toHaveBeenCalledWith(
      expect.stringContaining("pockets validate"),
    );
  });

  it("hides the handoff card once Containerfile has been adapted", () => {
    render(
      <ExternalWorkspace
        projectId="proj-123"
        projectName="Budget Tracker"
        linked
        containerfile="FROM python:3.12-slim\nUSER app\n"
        projectFiles={["requirements.txt", "pocket.yaml", "Containerfile"]}
        previewApiAccess={idleApiAccess}
        building={false}
        sidebarCollapsed={false}
        previewCollapsed={false}
        onToggleSidebar={vi.fn()}
        onTogglePreview={vi.fn()}
        onSourceChanged={vi.fn()}
        controlsRef={vi.fn()}
      />,
    );

    expect(screen.queryByRole("region", { name: "Finish setup" })).toBeNull();
  });

  it("allows dismissing the in-place placeholder setup card and hides it when dismissed or already adapted on disk", () => {
    const onDismiss = vi.fn();
    const { rerender } = render(
      <ExternalWorkspace
        projectId="proj-init"
        projectName="Staker Console"
        linked
        readyToBuild={false}
        placeholderContainerfile
        containerfile={`${PLACEHOLDER_CONTAINERFILE_MARKER}\nFROM node:24-alpine\n`}
        projectFiles={["package.json", "Dockerfile", "pocket.yaml"]}
        onDismissPocketizeSource={onDismiss}
        previewApiAccess={idleApiAccess}
        building={false}
        sidebarCollapsed={false}
        previewCollapsed={false}
        onToggleSidebar={vi.fn()}
        onTogglePreview={vi.fn()}
        onSourceChanged={vi.fn()}
        controlsRef={vi.fn()}
      />,
    );

    expect(screen.getByRole("region", { name: "Finish setup" })).toBeTruthy();
    fireEvent.click(
      screen.getByRole("button", { name: "Dismiss setup prompt" }),
    );
    expect(onDismiss).toHaveBeenCalledTimes(1);

    rerender(
      <ExternalWorkspace
        projectId="proj-init"
        projectName="Staker Console"
        linked
        readyToBuild={false}
        placeholderContainerfile
        setupPromptDismissed
        containerfile={`${PLACEHOLDER_CONTAINERFILE_MARKER}\nFROM node:24-alpine\n`}
        projectFiles={["package.json", "Dockerfile", "pocket.yaml"]}
        onDismissPocketizeSource={onDismiss}
        previewApiAccess={idleApiAccess}
        building={false}
        sidebarCollapsed={false}
        previewCollapsed={false}
        onToggleSidebar={vi.fn()}
        onTogglePreview={vi.fn()}
        onSourceChanged={vi.fn()}
        controlsRef={vi.fn()}
      />,
    );
    expect(screen.queryByRole("region", { name: "Finish setup" })).toBeNull();

    // Even before dismissing, once the live linked Containerfile is adapted
    // (placeholderContainerfile=false), the card disappears despite the stale snapshot.
    rerender(
      <ExternalWorkspace
        projectId="proj-init"
        projectName="Staker Console"
        linked
        readyToBuild
        placeholderContainerfile={false}
        setupPromptDismissed={false}
        containerfile={`${PLACEHOLDER_CONTAINERFILE_MARKER}\nFROM node:24-alpine\n`}
        projectFiles={["package.json", "Dockerfile", "pocket.yaml"]}
        onDismissPocketizeSource={onDismiss}
        previewApiAccess={idleApiAccess}
        building={false}
        sidebarCollapsed={false}
        previewCollapsed={false}
        onToggleSidebar={vi.fn()}
        onTogglePreview={vi.fn()}
        onSourceChanged={vi.fn()}
        controlsRef={vi.fn()}
      />,
    );
    expect(screen.queryByRole("region", { name: "Finish setup" })).toBeNull();
  });

  it("renders Compose v1alpha2 AI prompt handoff and hides preview-only settings for v1alpha2 Pockets", () => {
    mockedDevStatus = {
      linked: true,
      folder: "~/Code/pockets/audiobookshelf",
      fullPath: "/home/user/Code/pockets/audiobookshelf",
      available: true,
      error: null,
    };
    render(
      <ExternalWorkspace
        projectId="abs-1"
        projectName="Audiobookshelf"
        linked
        isV2
        pocketizeSource={{
          folderPath: "advplyr/audiobookshelf",
          folderName: "audiobookshelf",
          detectedStack: "Compose",
          githubRepo: "advplyr/audiobookshelf",
          importMode: "compose_config",
          composeFile: "docker-compose.yml",
          aiPrompt:
            "Read POCKETS.md and walk me through adapting Audiobookshelf as a pockets.dev/v1alpha2 Pocket.",
        }}
        previewApiAccess={idleApiAccess}
        building={false}
        sidebarCollapsed={false}
        previewCollapsed
        onToggleSidebar={vi.fn()}
        onTogglePreview={vi.fn()}
        onSourceChanged={vi.fn()}
        controlsRef={vi.fn()}
      />,
    );

    const card = screen.getByRole("region", { name: "Finish setup" });
    expect(card.textContent).toContain(
      "Open ~/Code/pockets/audiobookshelf in your coding tool",
    );
    expect(card.textContent).toContain("adapt compose.yaml and pocket.yaml");
    expect(card.textContent).toContain("pockets.dev/v1alpha2");
    expect(card.textContent).toContain(
      "Compose Pockets run directly rather than through Live Preview",
    );
    expect(screen.getByText("Runtime configuration")).toBeTruthy();
    expect(screen.queryByText("Preview logs")).toBeNull();
  });

  it("shows a dismissible starter next-steps card with copyable AI prompt for newly created Pockets", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    const onDismiss = vi.fn();
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: { writeText },
    });

    render(
      <ExternalWorkspace
        projectId="proj-new"
        projectName="Habit Tracker"
        linked
        pocketizeSource={{
          kind: "starter",
          folderPath: "",
          folderName: "habit-tracker",
        }}
        onDismissPocketizeSource={onDismiss}
        previewApiAccess={idleApiAccess}
        building={false}
        sidebarCollapsed={false}
        previewCollapsed={false}
        onToggleSidebar={vi.fn()}
        onTogglePreview={vi.fn()}
        onSourceChanged={vi.fn()}
        controlsRef={vi.fn()}
      />,
    );

    const card = screen.getByRole("region", { name: "Next steps" });
    expect(card.getAttribute("data-tone")).toBe("starter");
    expect(card.textContent).toContain("Starter Pocket created");
    expect(card.textContent).toContain("Starter ready");
    expect(card.textContent).toContain("AGENTS.md");
    expect(card.textContent).toContain("POCKETS.md");
    expect(card.textContent).toContain("Open folder");

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Copy AI prompt" }));
    });
    expect(writeText).toHaveBeenCalledWith(
      expect.stringContaining(
        "Read AGENTS.md and POCKETS.md in this folder first so you know Pockets' runtime contract, security rules, and when to use v1alpha1 (single container / Live Preview) vs v1alpha2 (multi-service / Compose). Then help me plan and build Habit Tracker here.",
      ),
    );
    expect(writeText).not.toHaveBeenCalledWith(
      expect.stringContaining("Pockets Edition"),
    );
    expect(screen.getByText("Copied prompt")).toBeTruthy();

    fireEvent.click(
      screen.getByRole("button", { name: "Dismiss setup prompt" }),
    );
    expect(onDismiss).toHaveBeenCalledTimes(1);
  });

  it.each(["missing", "denied"])(
    "selects the prompt when clipboard access is %s",
    async (mode) => {
      Object.defineProperty(navigator, "clipboard", {
        configurable: true,
        value:
          mode === "missing"
            ? undefined
            : { writeText: vi.fn().mockRejectedValue(new Error("denied")) },
      });
      render(
        <ExternalWorkspace
          projectId="p"
          projectName="Notes"
          linked
          pocketizeSource={{
            kind: "starter",
            folderPath: "",
            folderName: "notes",
          }}
          previewApiAccess={idleApiAccess}
          building={false}
          sidebarCollapsed={false}
          previewCollapsed={false}
          onToggleSidebar={vi.fn()}
          onTogglePreview={vi.fn()}
          onSourceChanged={vi.fn()}
          controlsRef={vi.fn()}
        />,
      );
      await act(async () => {
        fireEvent.click(screen.getByRole("button", { name: "Copy AI prompt" }));
      });
      expect(screen.getByRole("alert").textContent).toContain("manually");
      expect(window.getSelection()?.toString()).toContain("build Notes here");
      expect(screen.queryByText("Copied prompt")).toBeNull();
    },
  );

  it("tailors starter next steps for remote hosts with SSH guidance", () => {
    mockedDevStatus = {
      linked: true,
      folder: "~/pockets/habit-tracker",
      fullPath: "/home/alex/pockets/habit-tracker",
      available: true,
      error: null,
      remoteHost: true,
      sshTarget: "alex@minipc",
    };

    render(
      <ExternalWorkspace
        projectId="proj-new"
        projectName="Habit Tracker"
        linked
        pocketizeSource={{
          kind: "starter",
          folderPath: "",
          folderName: "habit-tracker",
        }}
        previewApiAccess={idleApiAccess}
        building={false}
        sidebarCollapsed={false}
        previewCollapsed={false}
        onToggleSidebar={vi.fn()}
        onTogglePreview={vi.fn()}
        onSourceChanged={vi.fn()}
        controlsRef={vi.fn()}
      />,
    );

    const card = screen.getByRole("region", { name: "Next steps" });
    expect(card.textContent).toContain("alex@minipc");
    expect(card.textContent).toContain("SSH or Remote-SSH");
    expect(card.textContent).not.toContain("Open folder");
  });
});

describe("ExternalWorkspace RuntimeSettings default environment", () => {
  afterEach(() => {
    capturedRuntimeSettingsProps = null;
    cleanup();
  });

  function renderForEnv(overrides: {
    linked?: boolean;
    isV2?: boolean;
    installedBuilt?: boolean;
    installedRunning?: boolean;
    previewRunning?: boolean;
  }) {
    render(
      <ExternalWorkspace
        projectId="coinkiwi"
        projectName="CoinKiwi"
        linked={overrides.linked ?? true}
        isV2={overrides.isV2 ?? false}
        installedBuilt={overrides.installedBuilt ?? false}
        installedRunning={overrides.installedRunning ?? false}
        previewRunning={overrides.previewRunning ?? false}
        previewApiAccess={idleApiAccess}
        building={false}
        sidebarCollapsed={false}
        previewCollapsed={false}
        onToggleSidebar={vi.fn()}
        onTogglePreview={vi.fn()}
        onSourceChanged={vi.fn()}
        controlsRef={vi.fn()}
      />,
    );
    return capturedRuntimeSettingsProps;
  }

  it("defaults to installed for a linked built Pocket when preview is not running", () => {
    expect(renderForEnv({ linked: true, installedBuilt: true })).toMatchObject({
      defaultEnvironment: "installed",
      showPreview: true,
    });
  });

  it("defaults to installed for a linked running Pocket when preview is not running", () => {
    expect(
      renderForEnv({ linked: true, installedRunning: true }),
    ).toMatchObject({
      defaultEnvironment: "installed",
      showPreview: true,
    });
  });

  it("defaults to preview when live preview is actively running", () => {
    expect(
      renderForEnv({
        linked: true,
        installedBuilt: true,
        installedRunning: true,
        previewRunning: true,
      }),
    ).toMatchObject({
      defaultEnvironment: "preview",
      showPreview: true,
    });
  });

  it("defaults to preview for an unbuilt linked draft", () => {
    expect(
      renderForEnv({
        linked: true,
        installedBuilt: false,
        installedRunning: false,
        previewRunning: false,
      }),
    ).toMatchObject({
      defaultEnvironment: "preview",
      showPreview: true,
    });
  });

  it("defaults to installed and hides preview tab for v2 Pockets", () => {
    expect(
      renderForEnv({ linked: true, isV2: true, previewRunning: true }),
    ).toMatchObject({
      defaultEnvironment: "installed",
      showPreview: false,
    });
  });

  it("hides preview controls and defaults to installed when previewUnavailable is set on a v1alpha1 Pocket", () => {
    render(
      <ExternalWorkspace
        projectId="0123456789abcdef0123456789abcdef"
        projectName="Pocketwatch"
        linked
        isV2={false}
        previewUnavailable
        installedBuilt={false}
        installedRunning={false}
        previewRunning={false}
        previewApiAccess={idleApiAccess}
        building={false}
        sidebarCollapsed={false}
        previewCollapsed={false}
        onToggleSidebar={vi.fn()}
        onTogglePreview={vi.fn()}
        onSourceChanged={vi.fn()}
        controlsRef={vi.fn()}
      />,
    );
    expect(screen.getByText("Runtime configuration")).toBeTruthy();
    expect(screen.queryByText("Preview logs")).toBeNull();
    expect(capturedRuntimeSettingsProps).toMatchObject({
      defaultEnvironment: "installed",
      showPreview: false,
    });
  });
});
