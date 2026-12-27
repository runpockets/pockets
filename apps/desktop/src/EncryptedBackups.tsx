import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "./api";
import { isBuilt, type Project } from "./CreationPanel";
import { formatBytes } from "./formatBytes";
import { formatSnapshotDate } from "./PreUpdateSnapshots";
import "./EncryptedBackups.css";

/** What daily backups did last, and what is happening now. */
export interface BackupSchedule {
  pockets: Record<
    string,
    {
      automatic: boolean;
      lastSuccessSeconds: number | null;
      problem: string | null;
      /** A backup is due, but its drive is not connected. */
      waiting: boolean;
    }
  >;
  /** The last time every backup was read back in full. */
  check: { atSeconds: number; problem: string | null } | null;
  cleanUpProblem: string | null;
  running:
    | { kind: "backUp"; pocketId: string }
    | { kind: "restore" | "cleanUp" | "check" }
    | null;
  needsAttention: boolean;
  /** Why the choices could not be read. */
  problem: string | null;
}

export interface EncryptedBackupStatus {
  canRepairRestic?: boolean;
  location: {
    path: string;
    /** False while its drive is not connected. */
    available: boolean;
    sameDisk: boolean;
    /** Shown until the owner confirms having stored it. */
    recoveryKey: string | null;
  } | null;
  /** Why backups can't run on this computer. */
  problem: string | null;
  schedule: BackupSchedule;
}

export interface EncryptedBackup {
  id: string;
  pocketId: string;
  pocketName: string;
  createdAtSeconds: number;
  bytes: number;
  /** Made by the schedule, which also removes it one day. */
  automatic: boolean;
}

/** How often to look for work the schedule started, and for new problems. */
const POLL_OPEN_MS = 10_000;
const POLL_CLOSED_MS = 5 * 60_000;

type SetUpResult =
  { result: "ready"; status: EncryptedBackupStatus } | { result: "keyNeeded" };

type RestoreResult =
  | {
      result: "added";
      value: { problem: string | null; recovered?: LeftOut | null };
    }
  | { result: "data"; value: LeftOut & { undoSaved?: boolean } };

/** Volumes a restore had no data for, or did not put back. */
interface LeftOut {
  missingVolumes?: string[];
  skippedVolumes?: string[];
}

interface PocketRow {
  id: string;
  name: string;
  /** Only installed Pockets have anything to back up. */
  installed: boolean;
  here: boolean;
  backups: EncryptedBackup[];
}

function errorMessage(err: unknown): string {
  if (typeof err === "string") return err;
  if (err instanceof Error) return err.message;
  return "Something went wrong.";
}

function pocketRows(
  projects: Project[],
  backups: EncryptedBackup[],
): PocketRow[] {
  const rows: PocketRow[] = projects.map((project) => ({
    id: project.id,
    name: project.manifest.metadata.name,
    installed: isBuilt(project),
    here: true,
    backups: [],
  }));
  for (const backup of backups) {
    let row = rows.find(({ id }) => id === backup.pocketId);
    if (!row) {
      row = {
        id: backup.pocketId,
        name: backup.pocketName,
        installed: false,
        here: false,
        backups: [],
      };
      rows.push(row);
    }
    row.backups.push(backup);
  }
  return rows.filter((row) => row.installed || row.backups.length > 0);
}

function describeLeftOut(result: LeftOut | null | undefined): string {
  const missing = result?.missingVolumes ?? [];
  const skipped = result?.skippedVolumes ?? [];
  return [
    missing.length > 0 &&
      `The backup had no saved data for ${missing.join(", ")}, so that starts empty.`,
    skipped.length > 0 &&
      `The current backup policy excluded ${skipped.join(", ")}. That data stayed unchanged.`,
  ]
    .filter(Boolean)
    .join(" ");
}

function describeRestored(name: string, restored: RestoreResult): string {
  if (restored.result === "added") {
    if (restored.value.problem) {
      return `“${name}” was added, but it can't be started yet. ${restored.value.problem}`;
    }
    return [
      `“${name}” is back.`,
      describeLeftOut(restored.value.recovered),
      "Start it when you're ready. If it used connected folders or network drives, connect them again first.",
    ]
      .filter(Boolean)
      .join(" ");
  }
  return [
    `“${name}” has its data from the backup.`,
    describeLeftOut(restored.value),
    restored.value.undoSaved &&
      "The data it replaced was saved, so you can undo this under Data snapshots.",
    "Start it when you're ready.",
  ]
    .filter(Boolean)
    .join(" ");
}

interface EncryptedBackupsProps {
  open: boolean;
  runtimeReady: boolean;
  /** Changes when Pockets were added, removed or updated elsewhere. */
  reloadKey?: number;
  onRestored: () => void;
  /** Hears about failed or missing backups, even while this is closed. */
  onAttention?: (needed: boolean) => void;
}

/** Sets up encrypted backups to another folder or drive, and runs them. */
export function EncryptedBackups({
  open,
  runtimeReady,
  reloadKey,
  onRestored,
  onAttention,
}: EncryptedBackupsProps) {
  const [status, setStatus] = useState<EncryptedBackupStatus | null>(null);
  const [rows, setRows] = useState<PocketRow[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  /** What is running: a Pocket or backup id, or the name of a setup step. */
  const [working, setWorking] = useState<string | null>(null);
  const [cancelling, setCancelling] = useState(false);
  const [joinFolder, setJoinFolder] = useState<string | null>(null);
  const [typedKey, setTypedKey] = useState("");
  const [keyStored, setKeyStored] = useState(false);
  const [expanded, setExpanded] = useState<string | null>(null);
  const [confirming, setConfirming] = useState<string | null>(null);
  const [disconnecting, setDisconnecting] = useState(false);
  const loadSeq = useRef(0);
  /** What the page last knew, to notice when scheduled work ends. */
  const seen = useRef("");

  const show = useCallback(
    (next: EncryptedBackupStatus) => {
      seen.current = JSON.stringify([next.schedule.running, next.location]);
      setStatus(next);
      onAttention?.(next.schedule.needsAttention);
    },
    [onAttention],
  );

  const load = useCallback(async () => {
    const seq = ++loadSeq.current;
    try {
      const next = await invoke<EncryptedBackupStatus>(
        "encrypted_backup_status",
      );
      if (loadSeq.current !== seq) return;
      show(next);
      if (!next.location?.available || next.problem) {
        setRows(null);
        return;
      }
      const [projects, backups] = await Promise.all([
        invoke<Project[]>("list_projects"),
        invoke<EncryptedBackup[]>("list_encrypted_backups"),
      ]);
      if (loadSeq.current === seq) {
        // A refresh may have changed an add into a replacement.
        setConfirming(null);
        setRows(pocketRows(projects, backups));
      }
    } catch (err) {
      if (loadSeq.current === seq) setError(errorMessage(err));
    }
  }, [show]);

  useEffect(() => {
    if (!open) return;
    setError(null);
    void load();
  }, [open, reloadKey, load]);

  const idle = working === null;
  useEffect(() => {
    if (open && !idle) return;
    let stopped = false;
    const poll = async () => {
      const seq = loadSeq.current;
      const before = seen.current;
      try {
        const next = await invoke<EncryptedBackupStatus>(
          "encrypted_backup_status",
        );
        if (stopped || loadSeq.current !== seq) return;
        show(next);
        if (open && seen.current !== before) await load();
      } catch {
        // Opening this section reports what is wrong.
      }
    };
    if (!open) void poll();
    const timer = window.setInterval(
      () => void poll(),
      open ? POLL_OPEN_MS : POLL_CLOSED_MS,
    );
    return () => {
      stopped = true;
      window.clearInterval(timer);
    };
  }, [open, idle, load, show]);

  const run = async (what: string, work: () => Promise<void>) => {
    if (working !== null) return;
    setWorking(what);
    setError(null);
    setNotice(null);
    try {
      await work();
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setWorking(null);
      setCancelling(false);
    }
    await load();
  };

  const setUp = (folder: string, key?: string) =>
    run("setup", async () => {
      const outcome = await invoke<SetUpResult>("set_up_encrypted_backups", {
        folder,
        ...(key ? { key } : {}),
      });
      if (outcome.result === "keyNeeded") {
        setJoinFolder(folder);
        return;
      }
      setJoinFolder(null);
      setTypedKey("");
      show(outcome.status);
    });

  const chooseFolder = async () => {
    setError(null);
    const folder = await invoke<string | null>("pick_backup_folder");
    if (folder) await setUp(folder);
  };

  const backUp = (row: PocketRow) =>
    run(row.id, async () => {
      const made = await invoke<{
        addedBytes: number;
        warning: string | null;
        note?: string | null;
      }>("create_encrypted_backup", { id: row.id });
      setNotice(
        `“${row.name}” is backed up. This added ${formatBytes(made.addedBytes)}. ${made.note ?? ""}`.trim(),
      );
      if (made.warning) setError(made.warning);
    });

  const cancel = (row: PocketRow) => {
    setCancelling(true);
    void invoke("cancel_export_project_data", { id: row.id }).catch(() =>
      setCancelling(false),
    );
  };

  const setDaily = (row: PocketRow, automatic: boolean) =>
    run(`daily:${row.id}`, async () => {
      show(
        await invoke<EncryptedBackupStatus>("set_automatic_encrypted_backup", {
          id: row.id,
          automatic,
        }),
      );
    });

  const restore = (row: PocketRow, backup: EncryptedBackup) =>
    run(backup.id, async () => {
      setConfirming(null);
      const restored = await invoke<RestoreResult>("restore_encrypted_backup", {
        backupId: backup.id,
        pocketId: row.id,
        mode: row.here ? "replace" : "add",
      });
      setNotice(describeRestored(row.name, restored));
      onRestored();
    });

  if (!open) return null;
  const location = status?.location ?? null;
  const schedule = status?.schedule;
  const running = schedule?.running ?? null;
  const busy = working !== null;
  // A full check gives way to anything its owner asks for.
  const occupied =
    busy ||
    (running !== null &&
      running.kind !== "check" &&
      running.kind !== "cleanUp");
  const isBackingUp = (row: PocketRow) =>
    working === row.id ||
    (running?.kind === "backUp" && running.pocketId === row.id);
  const waiting = Object.values(schedule?.pockets ?? {}).filter(
    (pocket) => pocket.waiting,
  ).length;

  return (
    <section className="card encrypted-backups" aria-label="Encrypted backups">
      {status === null && !error && <p className="muted">Checking backups…</p>}
      {error && (
        <p className="error" role="alert">
          {error}
        </p>
      )}
      {status?.problem && !status.canRepairRestic && (
        <p className="error">{status.problem}</p>
      )}
      {status?.canRepairRestic && (
        <div>
          <p>
            Older standalone updaters skipped restic. Download it from your
            current Pockets release without restarting Pockets.
          </p>
          <button
            type="button"
            disabled={busy}
            onClick={() =>
              void run("repair", async () => {
                await invoke("repair_restic");
              })
            }
          >
            {working === "repair" ? "Installing restic…" : "Install restic"}
          </button>
        </div>
      )}
      {schedule?.problem && <p className="error">{schedule.problem}</p>}
      {schedule?.check?.problem && (
        <p className="error">
          The last full check failed. {schedule.check.problem}
        </p>
      )}
      {schedule?.cleanUpProblem && (
        <p className="error">{schedule.cleanUpProblem}</p>
      )}
      {notice && <p role="status">{notice}</p>}

      {status !== null && location === null && (
        <>
          <p>
            Keep encrypted copies of whole Pockets, with their data, settings
            and secrets, on an external drive or in another folder. Only what
            changed is added each time.
          </p>
          {joinFolder === null ? (
            <div className="encrypted-backups-actions">
              <button
                type="button"
                disabled={busy || status.problem !== null}
                onClick={() => void chooseFolder()}
              >
                {working === "setup" ? "Setting up…" : "Choose folder…"}
              </button>
            </div>
          ) : (
            <form
              onSubmit={(event) => {
                event.preventDefault();
                void setUp(joinFolder, typedKey);
              }}
            >
              <label>
                This folder already holds encrypted backups. Enter their
                recovery key to use them here.
                <input
                  type="text"
                  value={typedKey}
                  autoComplete="off"
                  autoCapitalize="characters"
                  spellCheck={false}
                  placeholder="XXXX-XXXX-XXXX-XXXX-XXXX-XXXX-XXXX-XXXX"
                  onChange={(event) => setTypedKey(event.target.value)}
                />
              </label>
              <div className="encrypted-backups-actions">
                <button type="submit" disabled={busy || typedKey.trim() === ""}>
                  {working === "setup" ? "Opening…" : "Open backups"}
                </button>
                <button
                  type="button"
                  disabled={busy}
                  onClick={() => {
                    setJoinFolder(null);
                    setTypedKey("");
                    setError(null);
                  }}
                >
                  Cancel
                </button>
              </div>
            </form>
          )}
        </>
      )}

      {location?.recoveryKey && (
        <div className="encrypted-backups-key" role="group" aria-label="Key">
          <p>
            <strong>Store this recovery key somewhere else,</strong> such as a
            password manager. If you lose this computer, nothing else can open
            your backups.
          </p>
          <code>{location.recoveryKey}</code>
          <label className="encrypted-backups-stored">
            <input
              type="checkbox"
              checked={keyStored}
              onChange={(event) => setKeyStored(event.target.checked)}
            />
            I&apos;ve stored it away from this computer
          </label>
          <div className="encrypted-backups-actions">
            <button
              type="button"
              disabled={busy || !keyStored}
              onClick={() =>
                void run("key", async () => {
                  show(
                    await invoke<EncryptedBackupStatus>(
                      "confirm_encrypted_backup_key",
                    ),
                  );
                  setKeyStored(false);
                })
              }
            >
              Hide the key
            </button>
          </div>
        </div>
      )}

      {location && (
        <>
          <p className="encrypted-backups-location">
            Backups go to <code>{location.path}</code>
          </p>
          {!location.available && (
            <div className="error-row">
              <p className="error">
                This location isn&apos;t available. Connect the drive it is on.
                {waiting > 0 &&
                  ` ${waiting} daily ${waiting === 1 ? "backup is" : "backups are"} waiting for it.`}
              </p>
              <button
                type="button"
                onClick={() => void run("check", async () => {})}
              >
                Check again
              </button>
            </div>
          )}
          {location.sameDisk && (
            <p className="hint">
              This folder is on the same disk as your Pockets, so a disk failure
              would take both. An external drive is safer.
            </p>
          )}
        </>
      )}

      {rows?.length === 0 && (
        <p className="hint">There are no installed Pockets to back up yet.</p>
      )}
      {rows?.some((row) => row.installed) && (
        <p className="hint">
          A daily backup stops its Pocket for a moment, once a day while this
          computer is on. Pockets keeps a daily backup for 7 days, a weekly one
          for 4 weeks and a monthly one for 6 months, and never removes backups
          you make yourself.
        </p>
      )}
      {location && (
        <p className="hint">
          Not included: folders and network drives you connected, data snapshots
          and older versions. A Pocket with more than 4 GiB of data can&apos;t
          be backed up here.
        </p>
      )}
      {running?.kind === "check" ? (
        <p className="hint" role="status">
          Checking every backup… You can still back up and restore.
        </p>
      ) : running?.kind === "cleanUp" ? (
        <p className="hint" role="status">
          Removing old automatic backups… You can still back up and restore.
        </p>
      ) : (
        schedule?.check &&
        !schedule.check.problem && (
          <p className="hint">
            Every backup was read back without problems on{" "}
            {formatSnapshotDate(schedule.check.atSeconds)}. This happens once a
            month.
          </p>
        )
      )}
      {rows !== null && rows.length > 0 && (
        <ul className="encrypted-backups-list">
          {rows.map((row) => (
            <li key={row.id}>
              <div className="encrypted-backups-row">
                <div>
                  <span>{row.name}</span>
                  <span className="hint">
                    {row.backups.length > 0
                      ? `Last backup ${formatSnapshotDate(row.backups[0].createdAtSeconds)}`
                      : "Not backed up yet"}
                    {row.here ? "" : " · not on this computer"}
                  </span>
                </div>
                <div className="encrypted-backups-actions">
                  {isBackingUp(row) ? (
                    <button
                      type="button"
                      disabled={cancelling}
                      onClick={() => cancel(row)}
                    >
                      {cancelling ? "Cancelling…" : "Cancel backup"}
                    </button>
                  ) : (
                    row.installed && (
                      <button
                        type="button"
                        aria-label={`Back up ${row.name} now`}
                        disabled={occupied || !runtimeReady}
                        onClick={() => void backUp(row)}
                      >
                        Back up now
                      </button>
                    )
                  )}
                  {row.backups.length > 0 && (
                    <button
                      type="button"
                      aria-label={`Restore ${row.name}`}
                      aria-expanded={expanded === row.id}
                      onClick={() => {
                        setConfirming(null);
                        setExpanded(expanded === row.id ? null : row.id);
                      }}
                    >
                      Restore…
                    </button>
                  )}
                </div>
              </div>
              {row.installed && (
                <label className="encrypted-backups-stored">
                  <input
                    type="checkbox"
                    aria-label={`Back up ${row.name} daily`}
                    checked={schedule?.pockets[row.id]?.automatic ?? false}
                    disabled={busy}
                    onChange={(event) =>
                      void setDaily(row, event.target.checked)
                    }
                  />
                  Back up daily
                </label>
              )}
              {schedule?.pockets[row.id]?.problem && !isBackingUp(row) && (
                <p className="error">{schedule.pockets[row.id].problem}</p>
              )}
              {isBackingUp(row) && (
                <p className="hint" role="status">
                  Backing up… The Pocket stops briefly while its data is copied.
                </p>
              )}
              {expanded === row.id && (
                <ul className="encrypted-backups-versions">
                  {row.backups.map((backup) => (
                    <li key={backup.id}>
                      <div className="encrypted-backups-row">
                        <span>
                          {formatSnapshotDate(backup.createdAtSeconds)} ·{" "}
                          {formatBytes(backup.bytes)}
                          {backup.automatic && " · automatic"}
                        </span>
                        {working === backup.id ? (
                          <span role="status">Restoring…</span>
                        ) : (
                          confirming !== backup.id && (
                            <button
                              type="button"
                              disabled={occupied || !runtimeReady}
                              onClick={() => setConfirming(backup.id)}
                            >
                              {row.here ? "Restore this" : "Bring back"}
                            </button>
                          )
                        )}
                      </div>
                      {confirming === backup.id && (
                        <div
                          className="encrypted-backups-confirm"
                          role="group"
                          aria-label="Before you restore"
                        >
                          <p className="hint">
                            {row.here
                              ? "Replaces this Pocket's saved data, and saves the current data first so you can undo it. Its app version and settings stay as they are. The Pocket stops, and stays stopped until you start it."
                              : "Adds this Pocket with its data, settings and secrets, and rebuilds it. This may download container images. It stays stopped until you start it."}
                          </p>
                          <div className="encrypted-backups-actions">
                            <button
                              type="button"
                              disabled={occupied || !runtimeReady}
                              onClick={() => void restore(row, backup)}
                            >
                              {row.here ? "Replace data" : "Bring back"}
                            </button>
                            <button
                              type="button"
                              onClick={() => setConfirming(null)}
                            >
                              Cancel
                            </button>
                          </div>
                        </div>
                      )}
                    </li>
                  ))}
                </ul>
              )}
            </li>
          ))}
        </ul>
      )}

      {location && !location.recoveryKey && (
        <div className="encrypted-backups-disconnect">
          {disconnecting ? (
            <>
              <p className="hint">
                Pockets forgets this location and its key. The backups stay
                there, and you&apos;ll need the recovery key to open them again.
              </p>
              <div className="encrypted-backups-actions">
                <button
                  type="button"
                  className="creation-delete"
                  disabled={busy}
                  onClick={() =>
                    void run("disconnect", async () => {
                      await invoke("disconnect_encrypted_backups");
                      setDisconnecting(false);
                      setExpanded(null);
                    })
                  }
                >
                  Disconnect
                </button>
                <button type="button" onClick={() => setDisconnecting(false)}>
                  Cancel
                </button>
              </div>
            </>
          ) : (
            <button
              type="button"
              disabled={busy}
              onClick={() => setDisconnecting(true)}
            >
              Use a different location…
            </button>
          )}
        </div>
      )}
    </section>
  );
}
