import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { PreUpdateSnapshots } from "./PreUpdateSnapshots";

const invokeMock = vi.fn();

vi.mock("./api", () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
}));

describe("PreUpdateSnapshots", () => {
  beforeEach(() => {
    invokeMock.mockReset();
  });

  afterEach(() => {
    cleanup();
  });

  it("does not fetch while closed and lists snapshots once opened", async () => {
    invokeMock.mockResolvedValueOnce([
      {
        id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        createdAtSeconds: 1730000000,
        bytes: 4096,
        version: "0.2.0",
        reason: "Before update",
      },
    ]);

    const { rerender } = render(
      <PreUpdateSnapshots
        projectId="0123456789abcdef0123456789abcdef"
        open={false}
        installedDigest="digest-1"
        runtimeReady={true}
        busy={false}
        onRestored={() => {}}
      />,
    );
    expect(invokeMock).not.toHaveBeenCalled();

    rerender(
      <PreUpdateSnapshots
        projectId="0123456789abcdef0123456789abcdef"
        open={true}
        installedDigest="digest-1"
        runtimeReady={true}
        busy={false}
        onRestored={() => {}}
      />,
    );

    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("list_project_data_snapshots", {
        id: "0123456789abcdef0123456789abcdef",
      });
    });
    expect(screen.getByText("Before update (v0.2.0)")).toBeTruthy();
  });

  const SNAPSHOT = {
    id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    createdAtSeconds: 1730000000,
    bytes: 8192,
    version: "0.3.0",
    reason: "Before update",
  };
  const UNDO = {
    id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    createdAtSeconds: 1730000500,
    bytes: 4096,
    version: "0.4.0",
    reason: "Before restore",
    undo: true,
  };
  const PREVIEW = {
    snapshot: SNAPSHOT,
    installedVersion: "0.3.0",
    replaced: [],
    removed: [],
    unchanged: [],
  };
  const RESTORED = {
    fileName: "pre-update-aaaaaaaa.tar",
    status: {
      state: "stopped" as const,
      url: null,
      message: "Stopped.",
      ready: false,
    },
    undoSaved: true,
  };

  function answer(answers: Record<string, unknown>) {
    invokeMock.mockImplementation(async (cmd: string) => {
      const value = answers[cmd];
      if (value instanceof Error) throw value;
      return value;
    });
  }

  function open(onRestored = vi.fn()) {
    render(
      <PreUpdateSnapshots
        projectId="0123456789abcdef0123456789abcdef"
        open={true}
        installedDigest="digest-2"
        runtimeReady={true}
        busy={false}
        onRestored={onRestored}
      />,
    );
    return onRestored;
  }

  const restores = () =>
    invokeMock.mock.calls.filter(
      ([cmd]) => cmd === "restore_project_data_snapshot",
    );

  it("previews a restore and changes nothing until it is confirmed", async () => {
    answer({
      list_project_data_snapshots: [SNAPSHOT],
      preview_project_data_snapshot: {
        ...PREVIEW,
        installedVersion: "0.4.0",
        replaced: ["db", "files"],
        removed: ["search"],
        unchanged: ["cache"],
      },
      restore_project_data_snapshot: RESTORED,
    });
    const onRestored = open();
    fireEvent.click(await screen.findByRole("button", { name: "Restore…" }));

    const preview = await screen.findByRole("group", {
      name: "Before you restore",
    });
    expect(invokeMock).toHaveBeenCalledWith("preview_project_data_snapshot", {
      id: "0123456789abcdef0123456789abcdef",
      snapshotId: SNAPSHOT.id,
    });
    expect(preview.textContent).toMatch(/Replaces the data in db, files\./);
    expect(preview.textContent).toMatch(/Removes search/);
    expect(preview.textContent).toMatch(/Leaves cache as is\./);
    expect(preview.textContent).toMatch(/v0\.3\.0.*v0\.4\.0 is installed/);
    expect(preview.textContent).toMatch(/saves your current data first/);
    expect(restores()).toHaveLength(0);

    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect(screen.queryByRole("group")).toBeNull();
    expect(restores()).toHaveLength(0);

    fireEvent.click(screen.getByRole("button", { name: "Restore…" }));
    fireEvent.click(
      await screen.findByRole("button", { name: "Confirm restore" }),
    );
    await waitFor(() => expect(onRestored).toHaveBeenCalledWith(RESTORED));
    expect(restores()).toEqual([
      [
        "restore_project_data_snapshot",
        {
          id: "0123456789abcdef0123456789abcdef",
          snapshotId: SNAPSHOT.id,
        },
      ],
    ]);
  });

  it("offers no confirmation for a snapshot that fails its check", async () => {
    answer({
      list_project_data_snapshots: [SNAPSHOT],
      preview_project_data_snapshot: new Error("checksum mismatch"),
    });
    open();
    fireEvent.click(await screen.findByRole("button", { name: "Restore…" }));
    expect((await screen.findByRole("alert")).textContent).toContain(
      "checksum mismatch",
    );
    expect(
      screen.queryByRole("button", { name: "Confirm restore" }),
    ).toBeNull();
    expect(screen.getByRole("button", { name: "Restore…" })).toBeTruthy();
  });

  it("offers to undo the last restore and refreshes afterwards", async () => {
    answer({
      list_project_data_snapshots: [SNAPSHOT, UNDO],
      preview_project_data_snapshot: { ...PREVIEW, snapshot: UNDO },
      restore_project_data_snapshot: RESTORED,
    });
    const onRestored = open();
    expect(
      await screen.findByText("Your data before the last restore (v0.4.0)"),
    ).toBeTruthy();
    // The undo copy comes first, whatever order the list arrives in.
    expect(screen.getAllByRole("listitem")[0].textContent).toContain(
      "before the last restore",
    );
    fireEvent.click(screen.getByRole("button", { name: "Undo restore…" }));
    const preview = await screen.findByRole("group", {
      name: "Before you undo",
    });
    expect(preview.textContent).toMatch(
      /Replaces all of this Pocket's saved data\./,
    );
    const lists = () =>
      invokeMock.mock.calls.filter(
        ([cmd]) => cmd === "list_project_data_snapshots",
      ).length;
    const before = lists();
    fireEvent.click(screen.getByRole("button", { name: "Confirm undo" }));
    await waitFor(() => expect(onRestored).toHaveBeenCalled());
    expect(restores()[0][1]).toMatchObject({ snapshotId: UNDO.id });
    await waitFor(() => expect(lists()).toBe(before + 1));
  });

  it("marks snapshots whose update did not finish", async () => {
    answer({
      list_project_data_snapshots: [
        { ...SNAPSHOT, updatePending: true },
        { ...SNAPSHOT, id: "c".repeat(32) },
      ],
    });
    open();
    expect(await screen.findAllByText(/update didn't finish/)).toHaveLength(1);
  });

  it.each([
    ["saved", null, /data snapshot was saved before the last update/],
    [
      "nothingToSave",
      null,
      /nothing to save automatically before the last update/,
    ],
    [
      "failed",
      "no space left on device",
      /before the last update failed.*no space left on device/,
    ],
  ] as const)(
    "keeps showing a %s snapshot result from the last update",
    async (outcome, error, expected) => {
      invokeMock.mockResolvedValueOnce([]);
      render(
        <PreUpdateSnapshots
          projectId="0123456789abcdef0123456789abcdef"
          open={true}
          installedDigest="digest-1"
          lastSnapshot={{ id: "a1", atSeconds: 1730000000, outcome, error }}
          runtimeReady={true}
          busy={false}
          onRestored={() => {}}
        />,
      );
      expect((await screen.findByText(expected)).className).toContain(
        outcome === "failed" ? "error" : "hint",
      );
      // The first-update explainer would contradict a recorded result.
      await waitFor(() => expect(screen.queryByText("Loading…")).toBeNull());
      expect(screen.queryByText(/after your first Update/)).toBeNull();
    },
  );

  it("explains snapshots recovered after the list was damaged", async () => {
    invokeMock.mockResolvedValueOnce([
      {
        id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        createdAtSeconds: 1730000000,
        bytes: 4096,
        reason: "Recovered snapshot",
        recovered: true,
      },
    ]);
    render(
      <PreUpdateSnapshots
        projectId="0123456789abcdef0123456789abcdef"
        open={true}
        installedDigest="digest-1"
        runtimeReady={true}
        busy={false}
        onRestored={() => {}}
      />,
    );
    expect(await screen.findByText("Recovered snapshot")).toBeTruthy();
    expect(screen.getByText(/list of snapshots was damaged/)).toBeTruthy();
  });
});
