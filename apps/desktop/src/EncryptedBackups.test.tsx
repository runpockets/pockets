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
  type BackupSchedule,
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
    automatic: true,
  },
  {
    id: "lost",
    pocketId: GONE,
    pocketName: "Recipes",
    createdAtSeconds: 1720000000,
    bytes: 1024,
    automatic: false,
  },
];

const IDLE: BackupSchedule = {
  pockets: {},
  check: null,
  cleanUpProblem: null,
  running: null,
  needsAttention: false,
  problem: null,
};
const DAILY = {
  automatic: true,
  lastSuccessSeconds: 1730000000,
  problem: null,
  waiting: false,
};

function connected(
  changes: Partial<NonNullable<EncryptedBackupStatus["location"]>> = {},
  schedule: Partial<BackupSchedule> = {},
): EncryptedBackupStatus {
  return {
    problem: null,
    schedule: { ...IDLE, ...schedule },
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
  open = true,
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
  const onAttention = vi.fn();
  const view = (open: boolean, reloadKey = 0) => (
    <EncryptedBackups
      open={open}
      reloadKey={reloadKey}
      runtimeReady
      onRestored={onRestored}
      onAttention={onAttention}
    />
  );
  const { rerender } = render(view(open));
  return {
    onRestored,
    onAttention,
    show: () => rerender(view(true)),
    refresh: () => rerender(view(true, 1)),
  };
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
    let status: EncryptedBackupStatus = {
      location: null,
      problem: null,
      schedule: IDLE,
    };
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
    fireEvent.click(screen.getByRole("checkbox", { name: /stored it away/ }));
    await waitFor(() => expect(hide).toHaveProperty("disabled", false));
    fireEvent.click(hide);
    await waitFor(() => expect(screen.queryByText(KEY)).toBeNull());
  });

  it("asks for the key of a folder that already holds backups", async () => {
    setup(
      { location: null, problem: null, schedule: IDLE },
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
    setup({
      location: null,
      problem: "restic is missing.",
      schedule: IDLE,
    });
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

  it("offers repair for an older standalone upgrade and reloads its status", async () => {
    const status = {
      ...connected(),
      problem: "Missing restic",
      canRepairRestic: true,
    };
    setup(status, {
      repair_restic: () =>
        Object.assign(status, { problem: null, canRepairRestic: false }),
    });
    fireEvent.click(await button("Install restic"));
    await waitFor(() => expect(calls("repair_restic")).toHaveLength(1));
    await waitFor(() =>
      expect(
        screen.queryByRole("button", { name: "Install restic" }),
      ).toBeNull(),
    );
    expect(calls("apply_app_update")).toHaveLength(0);
  });

  it("requires a fresh confirmation if the Pocket appeared during restore", async () => {
    let present = false;
    const { refresh } = setup(connected(), {
      list_projects: () => (present ? [PROJECT] : []),
    });
    fireEvent.click(await button("Restore Notes"));
    fireEvent.click(await button("Bring back"));
    await screen.findByText(/Adds this Pocket with its data/);
    present = true;
    refresh();
    await button("Restore this");
    expect(screen.queryByText("Replace data")).toBeNull();
    expect(calls("restore_encrypted_backup")).toHaveLength(0);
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
    expect(calls("restore_encrypted_backup")[0][1]).toEqual({
      backupId: "new",
      pocketId: HERE,
      mode: "replace",
    });
    expect(calls("restore_encrypted_backup")[1][1]).toEqual({
      backupId: "lost",
      pocketId: GONE,
      mode: "add",
    });
    expect(onRestored).toHaveBeenCalledTimes(2);
  });

  it("says which data a restore could not bring back", async () => {
    setup(connected(), {
      restore_encrypted_backup: ({ backupId }) =>
        backupId === "new"
          ? { result: "data", value: { skippedVolumes: ["cache"] } }
          : {
              result: "added",
              value: { problem: null, recovered: { missingVolumes: ["db"] } },
            },
    });
    fireEvent.click(await button("Restore Notes"));
    fireEvent.click(await button("Restore this"));
    fireEvent.click(await button("Replace data"));
    await screen.findByText(/excluded cache\. That data stayed unchanged/);

    fireEvent.click(await button("Restore Recipes"));
    fireEvent.click(await button("Bring back"));
    fireEvent.click(await button("Bring back"));
    await screen.findByText(/no saved data for db, so that starts empty/);
  });

  it("says what backups leave out and how large they can be", async () => {
    setup(connected());
    await screen.findByText(/folders and network drives you connected/);
    await screen.findByText(/4 GiB/);
  });

  it("mentions missing data without calling it a failure", async () => {
    setup(connected(), {
      create_encrypted_backup: () => ({
        addedBytes: 1024,
        warning: null,
        note: "This Pocket has no saved data here yet.",
      }),
    });
    fireEvent.click(await button("Back up Notes now"));
    await screen.findByText(/is backed up.*no saved data here yet/);
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("turns daily backups on for one Pocket", async () => {
    let status = connected();
    setup(status, {
      encrypted_backup_status: () => status,
      set_automatic_encrypted_backup: () =>
        (status = connected({}, { pockets: { [HERE]: DAILY } })),
    });
    const daily = await screen.findByRole("checkbox", {
      name: "Back up Notes daily",
    });
    expect(daily).toHaveProperty("checked", false);
    // A Pocket that is only in the backups has nothing to back up.
    expect(screen.getAllByRole("checkbox")).toHaveLength(1);
    fireEvent.click(daily);
    await waitFor(() => expect(daily).toHaveProperty("checked", true));
    expect(calls("set_automatic_encrypted_backup")).toEqual([
      ["set_automatic_encrypted_backup", { id: HERE, automatic: true }],
    ]);
  });

  it("shows what failed, and warns even while closed", async () => {
    const { onAttention, show } = setup(
      connected(
        {},
        {
          needsAttention: true,
          pockets: { [HERE]: { ...DAILY, problem: "The drive is full." } },
          check: { atSeconds: 1730000000, problem: "Backups are damaged." },
          cleanUpProblem: "Old backups could not be cleaned up.",
        },
      ),
      {},
      false,
    );
    await waitFor(() => expect(onAttention).toHaveBeenCalledWith(true));
    expect(calls("list_encrypted_backups")).toHaveLength(0);
    show();
    await screen.findByText(/The drive is full/);
    await screen.findByText(/Backups are damaged/);
    await screen.findByText(/could not be cleaned up/);
  });

  it("says when a backup waits for its drive", async () => {
    setup(
      connected(
        { available: false },
        { pockets: { [HERE]: { ...DAILY, waiting: true } } },
      ),
    );
    await screen.findByText(/1 daily backup is waiting/);
  });

  it("can cancel an automatic backup, and updates when it ends", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      let running: BackupSchedule["running"] = {
        kind: "backUp",
        pocketId: HERE,
      };
      setup(connected(), {
        encrypted_backup_status: () =>
          connected({}, { running, pockets: { [HERE]: DAILY } }),
      });
      fireEvent.click(await button("Cancel backup"));
      expect(calls("cancel_export_project_data")).toHaveLength(1);
      fireEvent.click(await button("Restore Notes"));
      expect(await button("Restore this")).toHaveProperty("disabled", true);
      running = null;
      await vi.advanceTimersByTimeAsync(11_000);
      await button("Back up Notes now");
      await waitFor(() =>
        expect(calls("list_encrypted_backups")).toHaveLength(2),
      );
    } finally {
      vi.useRealTimers();
    }
  });

  it("lets the owner go before a clean-up", async () => {
    setup(connected({}, { running: { kind: "cleanUp" } }));
    await screen.findByText(/Removing old automatic backups/);
    expect(await button("Back up Notes now")).toHaveProperty("disabled", false);
  });

  it("lets the owner go before a full check", async () => {
    setup(connected({}, { running: { kind: "check" } }));
    await screen.findByText(/Checking every backup/);
    expect(await button("Back up Notes now")).toHaveProperty("disabled", false);
  });
});
