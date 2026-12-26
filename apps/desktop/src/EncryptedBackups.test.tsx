import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  EncryptedBackups,
  type EncryptedBackup,
  type EncryptedBackupStatus,
} from "./EncryptedBackups";

const invokeMock = vi.fn();

vi.mock("./api", () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
}));

const HERE = "a".repeat(32);
const GONE = "b".repeat(32);
const KEY = "ABCD-EFGH-JKLM-NPQR-STUV-WXYZ-2345-6789";
const PROJECT = {
  id: HERE,
  builtImageId: "sha256:1",
  manifest: { metadata: { name: "Notes" } },
};
const BACKUPS: EncryptedBackup[] = [
  {
    id: "new",
    pocketId: HERE,
    pocketName: "Notes",
    createdAtSeconds: 1730000000,
    bytes: 2048,
  },
  {
    id: "lost",
    pocketId: GONE,
    pocketName: "Recipes",
    createdAtSeconds: 1720000000,
    bytes: 1024,
  },
];

function connected(
  changes: Partial<NonNullable<EncryptedBackupStatus["location"]>> = {},
): EncryptedBackupStatus {
  return {
    problem: null,
    location: {
      path: "/Volumes/Drive/Pockets Backups",
      available: true,
      sameDisk: false,
      recoveryKey: null,
      ...changes,
    },
  };
}

function setup(
  status: EncryptedBackupStatus,
  handlers: Record<string, (args: Record<string, unknown>) => unknown> = {},
) {
  invokeMock.mockImplementation(
    async (command: string, args: Record<string, unknown> = {}) => {
      if (handlers[command]) return handlers[command](args);
      if (command === "encrypted_backup_status") return status;
      if (command === "list_projects") return [PROJECT];
      if (command === "list_encrypted_backups") return BACKUPS;
      return null;
    },
  );
  const onRestored = vi.fn();
  render(<EncryptedBackups open runtimeReady onRestored={onRestored} />);
  return { onRestored };
}

const calls = (command: string) =>
  invokeMock.mock.calls.filter(([name]) => name === command);
const button = (name: string | RegExp) => screen.findByRole("button", { name });

describe("EncryptedBackups", () => {
  beforeEach(() => {
    invokeMock.mockReset();
  });
  afterEach(cleanup);

  it("shows the recovery key until its owner says it is stored", async () => {
    let status: EncryptedBackupStatus = { location: null, problem: null };
    setup(status, {
      encrypted_backup_status: () => status,
      pick_backup_folder: () => "/Volumes/Drive",
      set_up_encrypted_backups: () => {
        status = connected({ recoveryKey: KEY });
        return { result: "ready", status };
      },
      confirm_encrypted_backup_key: () => (status = connected()),
    });
    fireEvent.click(await button("Choose folder…"));
    await screen.findByText(KEY);
    expect(calls("set_up_encrypted_backups")).toEqual([
      ["set_up_encrypted_backups", { folder: "/Volumes/Drive" }],
    ]);
    const hide = await button("Hide the key");
    expect(hide).toHaveProperty("disabled", true);
    expect(screen.queryByText("Use a different location…")).toBeNull();
    fireEvent.click(screen.getByRole("checkbox"));
    await waitFor(() => expect(hide).toHaveProperty("disabled", false));
    fireEvent.click(hide);
    await waitFor(() => expect(screen.queryByText(KEY)).toBeNull());
  });

  it("asks for the key of a folder that already holds backups", async () => {
    setup(
      { location: null, problem: null },
      {
        pick_backup_folder: () => "/Volumes/Drive",
        set_up_encrypted_backups: ({ key }) => {
          if (!key) return { result: "keyNeeded" };
          throw new Error("That recovery key does not open the backups.");
        },
      },
    );
    fireEvent.click(await button("Choose folder…"));
    const input = await screen.findByRole("textbox");
    fireEvent.change(input, { target: { value: KEY } });
    fireEvent.click(await button("Open backups"));
    expect((await screen.findByRole("alert")).textContent).toContain(
      "does not open",
    );
    expect(calls("set_up_encrypted_backups")[1][1]).toEqual({
      folder: "/Volumes/Drive",
      key: KEY,
    });
    expect(screen.getByRole("textbox")).toHaveProperty("value", KEY);
  });

  it("explains a missing drive or restic instead of listing backups", async () => {
    setup(connected({ available: false }));
    await screen.findByText(/Connect the drive/);
    expect(calls("list_encrypted_backups")).toHaveLength(0);
    cleanup();
    setup({ location: null, problem: "restic is missing." });
    await screen.findByText("restic is missing.");
    expect(await button("Choose folder…")).toHaveProperty("disabled", true);
  });

  it("warns when both copies share a disk", async () => {
    setup(connected({ sameDisk: true }));
    await screen.findByText(/same disk/);
  });

  it("backs up a Pocket, and can cancel", async () => {
    let finish: (value: unknown) => void = () => {};
    setup(connected(), {
      create_encrypted_backup: () =>
        new Promise((resolve) => {
          finish = resolve;
        }),
    });
    fireEvent.click(await button("Back up Notes now"));
    fireEvent.click(await button("Restore Notes"));
    expect(await button("Restore this")).toHaveProperty("disabled", true);
    fireEvent.click(await button("Cancel backup"));
    expect(calls("cancel_export_project_data")).toEqual([
      ["cancel_export_project_data", { id: HERE }],
    ]);
    finish({ addedBytes: 1024, warning: "It could not be started again." });
    await screen.findByText(/“Notes” is backed up/);
    await screen.findByText("It could not be started again.");
    await waitFor(() =>
      expect(calls("list_encrypted_backups")).toHaveLength(2),
    );
  });

  it("confirms before replacing data, and brings back a missing Pocket", async () => {
    const { onRestored } = setup(connected(), {
      restore_encrypted_backup: ({ backupId }) =>
        backupId === "new"
          ? { result: "data", value: { undoSaved: true } }
          : { result: "added", value: { problem: null } },
    });
    fireEvent.click(await button("Restore Notes"));
    fireEvent.click(await button("Restore this"));
    await screen.findByText(/Replaces this Pocket's saved data/);
    expect(calls("restore_encrypted_backup")).toHaveLength(0);
    fireEvent.click(await button("Replace data"));
    await screen.findByText(/you can undo this/);

    expect(
      screen.queryByRole("button", { name: /Back up Recipes/ }),
    ).toBeNull();
    fireEvent.click(await button("Restore Recipes"));
    fireEvent.click(await button("Bring back"));
    fireEvent.click(await button("Bring back"));
    await screen.findByText(/“Recipes” is back/);
    expect(calls("restore_encrypted_backup")[1][1]).toEqual({
      backupId: "lost",
    });
    expect(onRestored).toHaveBeenCalledTimes(2);
  });
});
