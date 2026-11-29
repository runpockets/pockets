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

  it("requires explicit confirmation before restoring a pre-update snapshot", async () => {
    const onRestored = vi.fn();
    const restoreResult = {
      fileName: "pre-update-aaaaaaaa.tar",
      status: {
        state: "stopped" as const,
        url: null,
        message: "Stopped.",
        ready: false,
      },
    };
    invokeMock
      .mockResolvedValueOnce([
        {
          id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
          createdAtSeconds: 1730000000,
          bytes: 8192,
          version: "0.3.0",
          reason: "Before update",
        },
      ])
      .mockResolvedValueOnce(restoreResult);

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

    const restoreButton = await screen.findByRole("button", {
      name: "Restore…",
    });
    fireEvent.click(restoreButton);

    const confirmButton = screen.getByRole("button", {
      name: "Confirm restore",
    });
    fireEvent.click(confirmButton);

    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("restore_project_data_snapshot", {
        id: "0123456789abcdef0123456789abcdef",
        snapshotId: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      });
    });
    expect(onRestored).toHaveBeenCalledWith(restoreResult);
  });
});
