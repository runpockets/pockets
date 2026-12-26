import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "./api";
import { isBuilt, type Project } from "./CreationPanel";
import { formatBytes } from "./formatBytes";
import { formatSnapshotDate } from "./PreUpdateSnapshots";
import "./EncryptedBackups.css";

export interface EncryptedBackupStatus {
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
}

export interface EncryptedBackup {
  id: string;
  pocketId: string;
  pocketName: string;
  createdAtSeconds: number;
  bytes: number;
}

type SetUpResult =
  { result: "ready"; status: EncryptedBackupStatus } | { result: "keyNeeded" };

type RestoreResult =
  | { result: "added"; value: { problem: string | null } }
  | { result: "data"; value: { undoSaved?: boolean } };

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

function describeRestored(name: string, restored: RestoreResult): string {
  if (restored.result === "added") {
    return restored.value.problem
      ? `“${name}” was added, but it can't be started yet. ${restored.value.problem}`
      : `“${name}” is back. Start it when you're ready. If it used connected folders or network drives, connect them again first.`;
  }
  return [
    `“${name}” has its data from the backup.`,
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
}

/** Sets up encrypted backups to another folder or drive, and runs them. */
export function EncryptedBackups({
  open,
  runtimeReady,
  reloadKey,
  onRestored,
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

  const load = useCallback(async () => {
    const seq = ++loadSeq.current;
    try {
      const next = await invoke<EncryptedBackupStatus>(
        "encrypted_backup_status",
      );
      if (loadSeq.current !== seq) return;
      setStatus(next);
      if (!next.location?.available || next.problem) {
        setRows(null);
        return;
      }
      const [projects, backups] = await Promise.all([
        invoke<Project[]>("list_projects"),
        invoke<EncryptedBackup[]>("list_encrypted_backups"),
      ]);
      if (loadSeq.current === seq) setRows(pocketRows(projects, backups));
    } catch (err) {
      if (loadSeq.current === seq) setError(errorMessage(err));
    }
  }, []);

  useEffect(() => {
    if (!open) return;
    setError(null);
    void load();
  }, [open, reloadKey, load]);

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
      setStatus(outcome.status);
    });

  const chooseFolder = async () => {
    setError(null);
    const folder = await invoke<string | null>("pick_backup_folder");
    if (folder) await setUp(folder);
  };

  const backUp = (row: PocketRow) =>
    run(row.id, async () => {
      const made = await invoke<{ addedBytes: number; warning: string | null }>(
        "create_encrypted_backup",
        { id: row.id },
      );
      setNotice(
        `“${row.name}” is backed up. This added ${formatBytes(made.addedBytes)}.`,
      );
      if (made.warning) setError(made.warning);
    });

  const cancel = (row: PocketRow) => {
    setCancelling(true);
    void invoke("cancel_export_project_data", { id: row.id }).catch(() =>
      setCancelling(false),
    );
  };

  const restore = (row: PocketRow, backup: EncryptedBackup) =>
    run(backup.id, async () => {
      setConfirming(null);
      const restored = await invoke<RestoreResult>("restore_encrypted_backup", {
        backupId: backup.id,
      });
      setNotice(describeRestored(row.name, restored));
      onRestored();
    });

  if (!open) return null;
  const location = status?.location ?? null;
  const busy = working !== null;

  return (
    <section className="card encrypted-backups" aria-label="Encrypted backups">
      {status === null && !error && <p className="muted">Checking backups…</p>}
      {error && (
        <p className="error" role="alert">
          {error}
        </p>
      )}
      {status?.problem && <p className="error">{status.problem}</p>}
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
                  setStatus(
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
                  {working === row.id ? (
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
                        disabled={busy || !runtimeReady}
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
              {working === row.id && (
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
                        </span>
                        {working === backup.id ? (
                          <span role="status">Restoring…</span>
                        ) : (
                          confirming !== backup.id && (
                            <button
                              type="button"
                              disabled={busy || !runtimeReady}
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
                              disabled={busy || !runtimeReady}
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
