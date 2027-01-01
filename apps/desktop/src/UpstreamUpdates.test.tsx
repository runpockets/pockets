import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { invoke } from "./api";
import UpstreamUpdates, {
  buildAgentMergePrompt,
  buildAgentUpgradePrompt,
  buildCombinedUpgradePrompt,
  buildSourceUpgradePrompt,
  formatSourceDelta,
  formatUpstreamDelta,
  summarizeUpstreamStatus,
  type SourceUpstreamStatus,
  type UpstreamPullResult,
  type UpstreamStatus,
} from "./UpstreamUpdates";
import appStylesCss from "./styles.css?raw";
import upstreamCss from "./UpstreamUpdates.css?raw";

vi.mock("./api", () => ({ invoke: vi.fn() }));

const invokeMock = vi.mocked(invoke);

const UPDATE_AVAILABLE: UpstreamStatus = {
  state: "updateAvailable",
  repo: "runpockets/coinkiwi",
  repoUrl: "https://github.com/runpockets/coinkiwi",
  branch: "main",
  upstreamRef: "origin/main",
  localCommit: "abc1234",
  upstreamCommit: "def5678",
  ahead: 0,
  behind: 2,
  localDirty: false,
  currentVersion: "0.4.0",
  upstreamVersion: "0.5.0",
  notes: ["Add price alerts", "Fix CSV export"],
  fetchError: null,
};

beforeEach(() => {
  invokeMock.mockReset();
});

afterEach(() => {
  cleanup();
});

describe("UpstreamUpdates helpers", () => {
  it("formats version transitions when bumped and commit counts otherwise", () => {
    expect(formatUpstreamDelta(UPDATE_AVAILABLE)).toBe("v0.4.0 → v0.5.0");
    expect(
      formatUpstreamDelta({
        ...UPDATE_AVAILABLE,
        upstreamVersion: "0.4.0",
        behind: 1,
      }),
    ).toBe("1 new commit");
    expect(
      formatUpstreamDelta({
        ...UPDATE_AVAILABLE,
        upstreamVersion: "v0.4.0",
        behind: 3,
      }),
    ).toBe("3 new commits");
  });

  it("builds a clear agent merge prompt referencing the upstream ref", () => {
    expect(buildAgentMergePrompt(UPDATE_AVAILABLE)).toContain("origin/main");
  });

  it("formats watched upstream deltas and builds an AI upgrade prompt", () => {
    const watchedRelease: UpstreamStatus = {
      state: "updateAvailable",
      mode: "watch",
      repo: "jellyfin/jellyfin",
      repoUrl: "https://github.com/jellyfin/jellyfin",
      ahead: 0,
      behind: 1,
      localDirty: false,
      currentVersion: "1.0.0",
      baselineRef: "10.10.6",
      upstreamVersion: "v10.10.7",
      watchedRefKind: "release",
      latestRef: "v10.10.7",
      releaseUrl: "https://github.com/jellyfin/jellyfin/releases/tag/v10.10.7",
      notes: ["Fix transcoding"],
    };
    expect(formatUpstreamDelta(watchedRelease)).toBe("v10.10.6 → v10.10.7");
    // Without a baselineRef, never compare independent Pocket currentVersion against upstream.
    expect(formatUpstreamDelta({ ...watchedRelease, baselineRef: null })).toBe(
      "v10.10.7",
    );
    const prompt = buildAgentUpgradePrompt(watchedRelease);
    expect(prompt).toContain("jellyfin/jellyfin");
    expect(prompt).toContain("v10.10.7");
    expect(prompt).toContain("compose.yaml");
    expect(prompt).toContain("pockets validate");
  });
});

describe("UpstreamUpdates", () => {
  it("renders nothing for unlinked projects", async () => {
    invokeMock.mockResolvedValue({
      state: "unlinked",
      ahead: 0,
      behind: 0,
      localDirty: false,
    } satisfies UpstreamStatus);

    const { container } = render(
      <UpstreamUpdates projectId="p-1" built workingDigest="d-1" />,
    );
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("check_project_upstream", {
        id: "p-1",
        force: false,
      }),
    );
    expect(container.firstChild).toBeNull();
  });

  it("lets linked projects with no git remote watch a public GitHub repo", async () => {
    const watchedStatus: UpstreamStatus = {
      state: "updateAvailable",
      mode: "watch",
      repo: "jellyfin/jellyfin",
      repoUrl: "https://github.com/jellyfin/jellyfin",
      ahead: 0,
      behind: 1,
      localDirty: false,
      currentVersion: "10.10.6",
      upstreamVersion: "v10.10.7",
      watchedRefKind: "release",
      latestRef: "v10.10.7",
      releaseUrl: "https://github.com/jellyfin/jellyfin/releases/tag/v10.10.7",
      notes: ["Fix HLS playback"],
    };
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText },
      configurable: true,
    });

    invokeMock.mockImplementation(async (command) => {
      if (command === "check_project_upstream") {
        return {
          state: "noRemote",
          ahead: 0,
          behind: 0,
          localDirty: false,
        } satisfies UpstreamStatus;
      }
      if (command === "watch_project_upstream") {
        return watchedStatus;
      }
      if (command === "acknowledge_project_upstream") {
        return {
          ...watchedStatus,
          state: "upToDate",
          behind: 0,
          baselineRef: "v10.10.7",
          notes: [],
        } satisfies UpstreamStatus;
      }
      if (command === "unwatch_project_upstream") {
        return null;
      }
      throw new Error(`Unexpected command: ${command}`);
    });

    render(<UpstreamUpdates projectId="p-1" built workingDigest="d-1" />);

    const summary = await screen.findByText("Watch upstream");
    const details = summary.closest("details")!;
    expect(details.open).toBe(false);

    details.open = true;
    fireEvent(details, new Event("toggle"));

    const input = screen.getByLabelText("Upstream GitHub repository");
    fireEvent.change(input, { target: { value: "jellyfin/jellyfin" } });
    fireEvent.click(screen.getByRole("button", { name: "Watch repo" }));

    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("watch_project_upstream", {
        id: "p-1",
        source: "jellyfin/jellyfin",
      }),
    );

    const copyBtn = await screen.findByRole("button", {
      name: "Copy AI upgrade prompt",
    });
    expect(screen.getByText(/requires your coding tool/i)).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Pull update" })).toBeNull();
    fireEvent.click(copyBtn);
    await waitFor(() => expect(writeText).toHaveBeenCalledTimes(1));
    expect(writeText.mock.calls[0][0]).toContain("jellyfin/jellyfin");

    fireEvent.click(screen.getByRole("button", { name: "Mark as upgraded" }));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("acknowledge_project_upstream", {
        id: "p-1",
      }),
    );
    expect(await screen.findByText("Up to date")).toBeTruthy();
    expect(screen.getByText("jellyfin/jellyfin")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "Stop watching" }));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("unwatch_project_upstream", {
        id: "p-1",
      }),
    );
    expect(await screen.findByText("Watch upstream")).toBeTruthy();
  });

  it("auto-opens when an update is available and fast-forwards on Pull update", async () => {
    const onPulled = vi.fn();
    let pulled = false;
    invokeMock.mockImplementation(async (command) => {
      if (command === "check_project_upstream") {
        return pulled
          ? ({
              ...UPDATE_AVAILABLE,
              state: "upToDate",
              localCommit: "def5678",
              behind: 0,
              currentVersion: "0.5.0",
              notes: [],
            } satisfies UpstreamStatus)
          : UPDATE_AVAILABLE;
      }
      if (command === "pull_project_upstream") {
        pulled = true;
        return {
          previousCommit: "abc1234",
          currentCommit: "def5678",
          updated: true,
        } satisfies UpstreamPullResult;
      }
      throw new Error(`Unexpected command: ${command}`);
    });

    render(
      <UpstreamUpdates
        projectId="p-1"
        built
        workingDigest="d-1"
        onPulled={onPulled}
      />,
    );

    const pullButton = await screen.findByRole("button", {
      name: "Pull update",
    });
    expect(screen.getByText("v0.4.0 → v0.5.0")).toBeTruthy();
    const notesList = screen.getByRole("list", { name: "Incoming changes" });
    expect(
      within(notesList)
        .getAllByRole("listitem")
        .map((el) => el.textContent),
    ).toEqual(["Add price alerts", "Fix CSV export"]);

    fireEvent.click(pullButton);

    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("pull_project_upstream", {
        id: "p-1",
        mode: "fastForward",
        expectedRef: "origin/main",
      }),
    );
    expect(onPulled).toHaveBeenCalledTimes(1);
    expect(
      await screen.findByText(
        /Pulled latest changes \(def5678\)\. Choose Update above to make it live\./,
      ),
    ).toBeTruthy();
  });

  it("protects local commits on diverged repos and confirms Replace with upstream", async () => {
    const onPulled = vi.fn();
    const diverged: UpstreamStatus = {
      ...UPDATE_AVAILABLE,
      state: "diverged",
      ahead: 2,
      behind: 1,
      localDirty: false,
    };
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText },
      configurable: true,
    });

    let replaced = false;
    invokeMock.mockImplementation(async (command) => {
      if (command === "check_project_upstream") {
        return replaced
          ? ({
              ...diverged,
              state: "upToDate",
              ahead: 0,
              behind: 0,
              localCommit: "def5678",
              notes: [],
            } satisfies UpstreamStatus)
          : diverged;
      }
      if (command === "pull_project_upstream") {
        replaced = true;
        return {
          previousCommit: "abc1234",
          currentCommit: "def5678",
          backupBranch: "pockets-backup-abc1234",
          updated: true,
        } satisfies UpstreamPullResult;
      }
      throw new Error(`Unexpected command: ${command}`);
    });

    render(
      <UpstreamUpdates
        projectId="p-1"
        built
        workingDigest="d-1"
        onPulled={onPulled}
      />,
    );

    const copyBtn = await screen.findByRole("button", {
      name: "Copy merge prompt",
    });
    fireEvent.click(copyBtn);
    await waitFor(() => expect(writeText).toHaveBeenCalledTimes(1));

    fireEvent.click(
      screen.getByRole("button", { name: "Replace with upstream…" }),
    );
    const confirmBox = screen.getByRole("group", {
      name: "Confirm replace with upstream",
    });
    expect(confirmBox.textContent).toContain("pockets-backup-abc1234");

    fireEvent.click(
      within(confirmBox).getByRole("button", { name: "Replace with upstream" }),
    );
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("pull_project_upstream", {
        id: "p-1",
        mode: "replaceWithUpstream",
        expectedRef: "origin/main",
      }),
    );
    expect(onPulled).toHaveBeenCalledTimes(1);
    expect(await screen.findByText(/pockets-backup-abc1234/)).toBeTruthy();
  });

  it("hides Replace with upstream when the folder has uncommitted edits", async () => {
    invokeMock.mockResolvedValue({
      ...UPDATE_AVAILABLE,
      state: "diverged",
      ahead: 0,
      behind: 1,
      localDirty: true,
    } satisfies UpstreamStatus);

    render(<UpstreamUpdates projectId="p-1" built workingDigest="d-1" />);

    expect(
      await screen.findByRole("button", { name: "Copy merge prompt" }),
    ).toBeTruthy();
    expect(
      screen.queryByRole("button", { name: /Replace with upstream/ }),
    ).toBeNull();
    expect(
      screen.getByText(/Commit or stash your uncommitted edits first/),
    ).toBeTruthy();
  });

  it("stays collapsed when up to date and supports manual Check for updates", async () => {
    invokeMock.mockResolvedValue({
      ...UPDATE_AVAILABLE,
      state: "upToDate",
      behind: 0,
      notes: [],
    } satisfies UpstreamStatus);

    render(<UpstreamUpdates projectId="p-1" built workingDigest="d-1" />);

    const summary = await screen.findByText("Updates");
    const details = summary.closest("details")!;
    expect(details.open).toBe(false);

    details.open = true;
    fireEvent(details, new Event("toggle"));
    const checkBtn = screen.getByRole("button", { name: "Check for updates" });
    fireEvent.click(checkBtn);

    await waitFor(() =>
      expect(invokeMock).toHaveBeenLastCalledWith("check_project_upstream", {
        id: "p-1",
        force: true,
      }),
    );
  });

  it("shows a compact status badge instead of prefixing long repo names in the summary row", async () => {
    invokeMock.mockResolvedValue({
      ...UPDATE_AVAILABLE,
      state: "upToDate",
      repo: "example-org/a-very-long-upstream-repository-name",
      behind: 0,
      notes: [],
    } satisfies UpstreamStatus);

    const { container } = render(
      <UpstreamUpdates projectId="p-1" built workingDigest="d-1" />,
    );

    const badgeText = await screen.findByText("Up to date");
    expect(badgeText.className).toBe("upstream-badge-text");
    const badge = container.querySelector(".upstream-badge");
    expect(badge?.className).toContain("upstream-badge-ok");
    expect(badge?.getAttribute("title")).toBe(
      "example-org/a-very-long-upstream-repository-name · Up to date",
    );
    expect(appStylesCss).toMatch(
      /\.section-disclosure\s*\{[^}]*white-space:\s*nowrap;[^}]*overflow-wrap:\s*normal;/,
    );
    expect(upstreamCss).toMatch(
      /\.upstream-badge-text\s*\{[^}]*min-width:\s*0;[^}]*overflow:\s*hidden;[^}]*text-overflow:\s*ellipsis;[^}]*white-space:\s*nowrap;/,
    );
  });

  it("tailors fork merge prompts and hides Replace with upstream for non-Pocket upstream remotes", async () => {
    const forkDiverged: UpstreamStatus = {
      state: "diverged",
      mode: "git",
      repo: "ethstaker/staker-console",
      repoUrl: "https://github.com/ethstaker/staker-console",
      branch: "pockets",
      upstreamRef: "upstream/main",
      localCommit: "aaa1111",
      upstreamCommit: "bbb2222",
      ahead: 2,
      behind: 3,
      localDirty: false,
      currentVersion: "0.1.0",
      upstreamVersion: null,
      notes: ["Add batch consolidation"],
    };
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText },
      configurable: true,
    });
    invokeMock.mockResolvedValue(forkDiverged);

    render(<UpstreamUpdates projectId="p-1" built workingDigest="d-1" />);

    const copyBtn = await screen.findByRole("button", {
      name: "Copy merge prompt",
    });
    expect(
      screen.queryByRole("button", { name: /Replace with upstream/ }),
    ).toBeNull();
    fireEvent.click(copyBtn);
    await waitFor(() => expect(writeText).toHaveBeenCalledTimes(1));
    expect(writeText.mock.calls[0][0]).toContain("upstream/main");
    expect(writeText.mock.calls[0][0]).toContain("pockets");
    expect(writeText.mock.calls[0][0]).toContain("pockets validate");
  });

  it("lets a Git-tracked Pocket watch an upstream GitHub repo and restores Git tracking on unwatch", async () => {
    const gitUpToDate: UpstreamStatus = {
      ...UPDATE_AVAILABLE,
      mode: "git",
      state: "upToDate",
      behind: 0,
      notes: [],
    };
    const watchedStatus: UpstreamStatus = {
      state: "upToDate",
      mode: "watch",
      repo: "ethstaker/staker-console",
      repoUrl: "https://github.com/ethstaker/staker-console",
      ahead: 0,
      behind: 0,
      localDirty: false,
      currentVersion: "1.0.0",
      watchedRefKind: "release",
      latestRef: "v1.0.0",
      notes: [],
    };

    let watching = false;
    invokeMock.mockImplementation(async (command) => {
      if (command === "check_project_upstream") {
        return watching ? watchedStatus : gitUpToDate;
      }
      if (command === "watch_project_upstream") {
        watching = true;
        return watchedStatus;
      }
      if (command === "unwatch_project_upstream") {
        watching = false;
        return null;
      }
      throw new Error(`Unexpected command: ${command}`);
    });

    render(<UpstreamUpdates projectId="p-1" built workingDigest="d-1" />);

    const summary = await screen.findByText("Updates");
    const details = summary.closest("details")!;
    details.open = true;
    fireEvent(details, new Event("toggle"));

    fireEvent.click(
      screen.getByRole("button", { name: "Watch upstream repo…" }),
    );
    const input = screen.getByLabelText("Upstream GitHub repository");
    fireEvent.change(input, { target: { value: "ethstaker/staker-console" } });
    fireEvent.click(screen.getByRole("button", { name: "Watch repo" }));

    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("watch_project_upstream", {
        id: "p-1",
        source: "ethstaker/staker-console",
      }),
    );
    expect(await screen.findByText("ethstaker/staker-console")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "Stop watching" }));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("unwatch_project_upstream", {
        id: "p-1",
      }),
    );
    expect(await screen.findByText("runpockets/coinkiwi")).toBeTruthy();
  });

  it("links both the Pocket's own repo and the watched repo", async () => {
    const watched: UpstreamStatus = {
      state: "upToDate",
      mode: "watch",
      repo: "mealie-recipes/mealie",
      repoUrl: "https://github.com/mealie-recipes/mealie",
      originRepo: "someone/mealie-pocket",
      originRepoUrl: "https://github.com/someone/mealie-pocket",
      ahead: 0,
      behind: 0,
      localDirty: false,
    };
    invokeMock.mockResolvedValue(watched);
    const { unmount } = render(
      <UpstreamUpdates projectId="p1" built={false} workingDigest="digest" />,
    );
    fireEvent.click(await screen.findByText("Updates"));

    const own = await screen.findByRole("link", {
      name: "someone/mealie-pocket",
    });
    expect(own.getAttribute("href")).toBe(
      "https://github.com/someone/mealie-pocket",
    );
    expect(own.parentElement?.textContent).toBe(
      "Pocket repo: someone/mealie-pocket",
    );
    const upstream = screen.getByRole("link", {
      name: "mealie-recipes/mealie",
    });
    expect(upstream.getAttribute("href")).toBe(
      "https://github.com/mealie-recipes/mealie",
    );
    expect(upstream.parentElement?.textContent).toBe(
      "Watching: mealie-recipes/mealie",
    );
    unmount();

    invokeMock.mockResolvedValue({
      ...watched,
      originRepo: null,
      originRepoUrl: null,
    });
    render(
      <UpstreamUpdates projectId="p1" built={false} workingDigest="digest" />,
    );
    fireEvent.click(await screen.findByText("Updates"));
    await screen.findByRole("link", { name: "mealie-recipes/mealie" });
    expect(screen.queryByText(/Pocket repo/)).toBeNull();
  });

  it("formats inline Markdown in upstream release notes without raw markers", async () => {
    invokeMock.mockResolvedValueOnce({
      state: "updateAvailable",
      mode: "watch",
      repo: "open-webui/open-webui",
      repoUrl: "https://github.com/open-webui/open-webui",
      ahead: 0,
      behind: 1,
      localDirty: false,
      currentVersion: "0.1.0",
      watchedRefKind: "release",
      baselineRef: "v0.13.5",
      latestRef: "v0.14.1",
      releaseUrl:
        "https://github.com/open-webui/open-webui/releases/tag/v0.14.1",
      notes: [
        "**Saved artifacts.** Keep HTML previews in `Library > Artifacts` ([details](https://example.com/artifacts)).",
      ],
    } satisfies UpstreamStatus);

    render(<UpstreamUpdates projectId="p-1" built workingDigest="d-1" />);

    const notesList = await screen.findByRole("list", {
      name: "Incoming changes",
    });
    expect(notesList.querySelector("strong")?.textContent).toBe(
      "Saved artifacts.",
    );
    expect(notesList.querySelector("code")?.textContent).toBe(
      "Library > Artifacts",
    );
    const link = notesList.querySelector("a");
    expect(link?.textContent).toBe("details");
    expect(link?.getAttribute("href")).toBe("https://example.com/artifacts");
    expect(notesList.textContent).not.toContain("**");
    expect(notesList.textContent).not.toContain("`");
  });

  it("renders per-source badges, diff link, and tailored AI upgrade prompt alongside an up-to-date main repo", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText },
      configurable: true,
    });

    const backendSource: SourceUpstreamStatus = {
      name: "deposit-backend",
      repo: "ethstaker/deposit-backend",
      repoUrl: "https://github.com/ethstaker/deposit-backend",
      branch: "master",
      state: "updateAvailable",
      trackedKind: "commit",
      pinnedRef: "0462928",
      pinnedCommit: "0462928a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e",
      latestRef: "9988776",
      latestCommit: "99887766554433221100aabbccddeeff00112233",
      behind: 2,
      compareUrl:
        "https://github.com/ethstaker/deposit-backend/compare/0462928...master",
      buildArg: "DEPOSIT_BACKEND_COMMIT",
      notes: ["Add Pectra support", "Fix deposit validation"],
    };
    const uiSource: SourceUpstreamStatus = {
      name: "ui-kit",
      repo: "ethstaker/ui-kit",
      repoUrl: "https://github.com/ethstaker/ui-kit",
      state: "upToDate",
      trackedKind: "release",
      pinnedRef: "v1.2.0",
      latestRef: "v1.2.0",
      behind: 0,
    };

    const status: UpstreamStatus = {
      state: "upToDate",
      mode: "git",
      repo: "ethstaker/staker-console",
      repoUrl: "https://github.com/ethstaker/staker-console",
      branch: "main",
      upstreamRef: "origin/main",
      localCommit: "aaa1111",
      upstreamCommit: "aaa1111",
      ahead: 0,
      behind: 0,
      localDirty: false,
      currentVersion: "0.2.0",
      upstreamVersion: "0.2.0",
      sources: [backendSource, uiSource],
    };

    expect(formatSourceDelta(backendSource)).toBe("2 new commits");
    const summary = summarizeUpstreamStatus(status);
    expect(summary).toMatchObject({
      state: "updateAvailable",
      behind: 2,
      sourceUpdates: 1,
    });

    invokeMock.mockResolvedValueOnce(status);
    render(<UpstreamUpdates projectId="p-1" built workingDigest="d-1" />);

    // Auto-opens because a tracked source has updates and shows its delta in the header badge.
    expect(
      await screen.findByText("deposit-backend · 2 new commits"),
    ).toBeTruthy();
    expect(screen.getByText("Tracked repos (2)")).toBeTruthy();
    expect(screen.getByText("Add Pectra support")).toBeTruthy();

    const diffLink = screen.getByRole("link", { name: "View diff" });
    expect(diffLink.getAttribute("href")).toBe(backendSource.compareUrl);

    fireEvent.click(
      screen.getByRole("button", { name: "Copy AI upgrade prompt" }),
    );
    await waitFor(() =>
      expect(writeText).toHaveBeenCalledWith(
        buildSourceUpgradePrompt(backendSource),
      ),
    );
    expect(writeText.mock.calls[0][0]).toContain(
      "sources.deposit-backend.commit",
    );
    expect(writeText.mock.calls[0][0]).toContain("DEPOSIT_BACKEND_COMMIT");
  });

  it("preserves multi-service files in merge prompts and offers a combined prompt when 2+ repos have updates", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText },
      configurable: true,
    });

    const backendSource: SourceUpstreamStatus = {
      name: "deposit-backend",
      repo: "ethstaker/deposit-backend",
      repoUrl: "https://github.com/ethstaker/deposit-backend",
      branch: "master",
      state: "updateAvailable",
      trackedKind: "commit",
      pinnedRef: "0462928",
      pinnedCommit: "0462928a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e",
      latestRef: "9988776",
      latestCommit: "99887766554433221100aabbccddeeff00112233",
      behind: 2,
      compareUrl:
        "https://github.com/ethstaker/deposit-backend/compare/0462928...master",
      buildArg: "DEPOSIT_BACKEND_COMMIT",
      notes: ["Add Pectra support"],
    };

    const status: UpstreamStatus = {
      state: "diverged",
      mode: "git",
      repo: "ethstaker/staker-console",
      repoUrl: "https://github.com/ethstaker/staker-console",
      branch: "pockets",
      upstreamRef: "upstream/main",
      localCommit: "aaa1111",
      upstreamCommit: "bbb2222",
      ahead: 2,
      behind: 3,
      localDirty: false,
      currentVersion: "0.2.0",
      upstreamVersion: null,
      notes: ["Update validator table"],
      sources: [backendSource],
    };

    const mergePrompt = buildAgentMergePrompt(status);
    expect(mergePrompt).toContain("Containerfile(s)");
    expect(mergePrompt).toContain("`sources` pins in pocket.yaml");

    invokeMock.mockResolvedValueOnce(status);
    render(<UpstreamUpdates projectId="p-1" built workingDigest="d-1" />);

    const combinedBtn = await screen.findByRole("button", {
      name: "Copy all updates prompt",
    });
    fireEvent.click(combinedBtn);
    await waitFor(() =>
      expect(writeText).toHaveBeenCalledWith(
        buildCombinedUpgradePrompt(status),
      ),
    );
    const copied = writeText.mock.calls[0][0] as string;
    expect(copied).toContain("upstream/main into pockets");
    expect(copied).toContain("deposit-backend");
    expect(copied).toContain("sources.deposit-backend.commit");
    expect(copied).toContain("DEPOSIT_BACKEND_COMMIT");
    expect(copied).toContain("cross-repo compatibility");
    expect(copied).toContain("pockets validate");
  });
});

it("changes the update channel without pulling or rebuilding", async () => {
  invokeMock
    .mockResolvedValueOnce({
      ...UPDATE_AVAILABLE,
      channel: "stable",
      latestRef: "v0.5.0",
    })
    .mockResolvedValueOnce(null)
    .mockResolvedValueOnce({ ...UPDATE_AVAILABLE, channel: "commits" });
  render(<UpstreamUpdates projectId="p1" workingDigest="abc" built />);
  const select = (await screen.findByLabelText(
    "Update channel",
  )) as HTMLSelectElement;
  expect(select.value).toBe("stable");
  expect(screen.queryByLabelText("Upstream branch")).toBeNull();
  fireEvent.change(select, { target: { value: "commits" } });
  await waitFor(() => expect(select.value).toBe("commits"));
  expect(invokeMock).toHaveBeenCalledWith("set_update_channel", {
    id: "p1",
    channel: "commits",
  });
  expect(invokeMock).toHaveBeenLastCalledWith("check_project_upstream", {
    id: "p1",
    force: true,
  });
  expect(invokeMock).toHaveBeenCalledTimes(3);
});

describe("Upstream branch picker", () => {
  const automatic = {
    ...UPDATE_AVAILABLE,
    mode: "git",
    remote: "origin",
    channel: "commits",
  } satisfies UpstreamStatus;

  it("previews a branch without pulling, then pulls the displayed ref", async () => {
    const preview = {
      ...automatic,
      updateBranch: "feature/preview",
      upstreamRef: "origin/feature/preview",
      notes: ["Preview feature"],
    };
    invokeMock
      .mockResolvedValueOnce(automatic)
      .mockResolvedValueOnce(["feature/preview", "main"])
      .mockResolvedValueOnce(null)
      .mockResolvedValueOnce(preview)
      .mockResolvedValueOnce({ updated: true, currentCommit: "ff7" })
      .mockResolvedValueOnce({ ...preview, state: "upToDate", behind: 0 });
    render(<UpstreamUpdates projectId="p1" built workingDigest="abc" />);
    const option = await screen.findByRole("option", {
      name: "origin/feature/preview",
    });
    const picker = screen.getByLabelText(
      "Upstream branch",
    ) as HTMLSelectElement;
    expect(picker.selectedOptions[0].textContent).toBe(
      "Automatic (origin/main)",
    );
    expect(invokeMock).toHaveBeenCalledWith("list_update_branches", {
      id: "p1",
      remote: "origin",
    });
    fireEvent.change(picker, {
      target: { value: (option as HTMLOptionElement).value },
    });
    await screen.findByText("Preview feature");
    expect(picker.value).toBe("feature/preview");
    expect(invokeMock).toHaveBeenCalledWith("set_update_branch", {
      id: "p1",
      remote: "origin",
      branch: "feature/preview",
    });
    expect(invokeMock).toHaveBeenCalledTimes(4);
    fireEvent.click(screen.getByRole("button", { name: "Pull update" }));
    await screen.findByText("Up to date with origin/feature/preview.");
    expect(invokeMock).toHaveBeenCalledWith("pull_project_upstream", {
      id: "p1",
      mode: "fastForward",
      expectedRef: "origin/feature/preview",
    });
  });

  it("can reset a deleted fork branch to automatic and clears replace confirmation", async () => {
    invokeMock
      .mockResolvedValueOnce({
        ...UPDATE_AVAILABLE,
        state: "diverged",
        ahead: 1,
        remote: "upstream",
        upstreamRef: "upstream/preview",
        updateBranch: "preview",
      })
      .mockResolvedValueOnce(["main"])
      .mockResolvedValueOnce(null)
      .mockResolvedValueOnce({
        ...UPDATE_AVAILABLE,
        remote: "upstream",
        upstreamRef: "upstream/main",
      });
    render(<UpstreamUpdates projectId="p1" built workingDigest="abc" />);
    await screen.findByText(/no longer on the remote/);
    const picker = screen.getByLabelText(
      "Upstream branch",
    ) as HTMLSelectElement;
    expect(picker.value).toBe("preview");
    fireEvent.click(
      screen.getByRole("button", { name: "Replace with upstream…" }),
    );
    expect(
      screen.getByRole("group", { name: "Confirm replace with upstream" }),
    ).toBeTruthy();
    fireEvent.change(picker, { target: { value: "" } });
    await screen.findByText("Automatic (upstream/main)");
    expect(invokeMock).toHaveBeenCalledWith("set_update_branch", {
      id: "p1",
      remote: "upstream",
      branch: null,
    });
    expect(
      screen.queryByRole("group", { name: "Confirm replace with upstream" }),
    ).toBeNull();
  });

  it("retries listing on check and keeps the last selection after a failed fetch", async () => {
    invokeMock
      .mockResolvedValueOnce(automatic)
      .mockRejectedValueOnce(new Error("offline"))
      .mockResolvedValueOnce(automatic)
      .mockResolvedValueOnce(["beta", "main"])
      .mockRejectedValueOnce(new Error("branch was deleted"));
    render(<UpstreamUpdates projectId="p1" built workingDigest="abc" />);
    await screen.findByText(/Could not list branches/);
    fireEvent.click(screen.getByRole("button", { name: "Check again" }));
    await screen.findByRole("option", { name: "origin/beta" });
    const picker = screen.getByLabelText(
      "Upstream branch",
    ) as HTMLSelectElement;
    fireEvent.change(picker, { target: { value: "beta" } });
    await screen.findByText("branch was deleted");
    expect(picker.value).toBe("");
    expect(picker.disabled).toBe(false);
  });
});
