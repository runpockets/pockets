import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { describeRecovery, RecoverPocket } from "./RecoverPocket";

const invokeMock = vi.fn();

vi.mock("./api", () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
}));

const ID = "0123456789abcdef0123456789abcdef";
const SNAPSHOT = {
  id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
  createdAtSeconds: 1730000000,
  bytes: 8192,
  version: "0.3.0",
  reason: "Before update",
};
const RESULT = {
  fileName: "",
  status: { state: "stopped", ready: false, url: null, message: "stopped" },
  undoSaved: false,
};

function setup(
  check: Record<string, unknown>,
  recover: () => Promise<unknown> = async () => RESULT,
) {
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === "check_project_recovery") {
      return {
        needed: true,
        engine: "Podman",
        data: "missing",
        snapshots: [],
        ...check,
      };
    }
    if (cmd === "recover_project") return recover();
    return {};
  });
  const onRecovered = vi.fn();
  const onRunningChange = vi.fn();
  render(
    <RecoverPocket
      projectId={ID}
      busy={false}
      onRunningChange={onRunningChange}
      onRecovered={onRecovered}
    />,
  );
  return { onRecovered, onRunningChange };
}

const recoverCalls = () =>
  invokeMock.mock.calls.filter(([cmd]) => cmd === "recover_project");

describe("RecoverPocket", () => {
  beforeEach(() => {
    invokeMock.mockReset();
  });
  afterEach(cleanup);

  it("stays out of the way when recovery isn't the problem", async () => {
    setup({ needed: false });
    await waitFor(() => expect(invokeMock).toHaveBeenCalled());
    expect(screen.queryByLabelText("Recover this Pocket")).toBeNull();
  });

  it("starts empty only after a second, explicit choice", async () => {
    const { onRecovered } = setup({});
    fireEvent.click(await screen.findByText("I don't have a backup…"));
    expect(recoverCalls()).toHaveLength(0);
    fireEvent.click(screen.getByText("Start with no data"));
    await waitFor(() => expect(onRecovered).toHaveBeenCalledWith(RESULT));
    expect(recoverCalls()).toEqual([
      ["recover_project", { id: ID, allowEmpty: true }],
    ]);
  });

  it("offers data that is already here without offering an empty start", async () => {
    setup({ data: "found" });
    fireEvent.click(await screen.findByText("Use the data already here"));
    await waitFor(() => expect(recoverCalls()).toHaveLength(1));
    expect(recoverCalls()[0][1]).toEqual({ id: ID });
    expect(screen.queryByText("I don't have a backup…")).toBeNull();
  });

  it("recovers from a stored snapshot or a chosen file", async () => {
    setup({ snapshots: [SNAPSHOT] });
    fireEvent.click(await screen.findByText("Recover from this"));
    await waitFor(() => expect(recoverCalls()).toHaveLength(1));
    expect(recoverCalls()[0][1]).toEqual({ id: ID, snapshotId: SNAPSHOT.id });
    fireEvent.click(await screen.findByText("Recover from a backup file…"));
    await waitFor(() => expect(recoverCalls()).toHaveLength(2));
    expect(recoverCalls()[1][1]).toEqual({ id: ID, upload: true });
  });

  it("keeps its choices after a failure or a closed file picker", async () => {
    const recover = vi
      .fn()
      .mockRejectedValueOnce(new Error("No network"))
      .mockResolvedValueOnce(null);
    const { onRecovered, onRunningChange } = setup({}, recover);
    fireEvent.click(await screen.findByText("Recover from a backup file…"));
    expect((await screen.findByRole("alert")).textContent).toBe("No network");
    fireEvent.click(await screen.findByText("Recover from a backup file…"));
    await waitFor(() => expect(recover).toHaveBeenCalledTimes(2));
    await screen.findByText("Recover from a backup file…");
    expect(onRecovered).not.toHaveBeenCalled();
    expect(onRunningChange).toHaveBeenLastCalledWith(false);
  });

  it("names data that could not be brought back", () => {
    const text = describeRecovery({
      ...RESULT,
      fileName: "notes.tar",
      missingVolumes: ["uploads"],
    } as never);
    expect(text).toContain("with the data from notes.tar");
    expect(text).toContain("no saved data for uploads, so that starts empty");
  });
});
