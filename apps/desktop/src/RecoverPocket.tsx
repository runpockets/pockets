import { useCallback, useEffect, useState } from "react";
import { invoke } from "./api";
import { formatBytes } from "./formatBytes";
import { formatVersionTag } from "./formatVersion";
import {
  formatSnapshotDate,
  type DataSnapshot,
  type RestoreSnapshotResult,
} from "./PreUpdateSnapshots";

/** Whether a Pocket must be recovered before it can be used here. */
export interface RecoveryCheck {
  needed: boolean;
  engine: string;
  data: "found" | "missing" | "none";
  snapshots: DataSnapshot[];
}

function errorMessage(err: unknown): string {
  if (typeof err === "string") return err;
  if (err instanceof Error) return err.message;
  return "Something went wrong.";
}

/** Says what a finished recovery did, including any data it had to leave out. */
export function describeRecovery(result: RestoreSnapshotResult): string {
  const parts = [
    result.fileName
      ? `Pocket recovered with the data from ${result.fileName}.`
      : "Pocket recovered.",
  ];
  if (result.missingVolumes?.length) {
    parts.push(
      `There was no saved data for ${result.missingVolumes.join(", ")}, so that starts empty.`,
    );
  }
  if (result.skippedVolumes?.length) {
    parts.push(
      `The current backup policy excluded ${result.skippedVolumes.join(", ")}.`,
    );
  }
  if (result.undoSaved) {
    parts.push(
      "The data it replaced was saved, so you can undo this under Data snapshots.",
    );
  }
  parts.push("Start it when you're ready.");
  return parts.join(" ");
}

interface RecoverPocketProps {
  projectId: string;
  busy: boolean;
  onRunningChange: (running: boolean) => void;
  onRecovered: (result: RestoreSnapshotResult) => void;
}

/**
 * Offers to move a Pocket that was installed on another computer or container
 * engine onto this one. Renders nothing for any other status problem.
 */
export function RecoverPocket({
  projectId,
  busy,
  onRunningChange,
  onRecovered,
}: RecoverPocketProps) {
  const [check, setCheck] = useState<RecoveryCheck | null>(null);
  const [running, setRunning] = useState(false);
  const [confirmingEmpty, setConfirmingEmpty] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [step, setStep] = useState<string | null>(null);

  const load = useCallback(async () => {
    try {
      return await invoke<RecoveryCheck>("check_project_recovery", {
        id: projectId,
      });
    } catch {
      // The card already explains why the Pocket's status is unavailable.
      return null;
    }
  }, [projectId]);

  useEffect(() => {
    let current = true;
    void load().then((value) => {
      if (current) setCheck(value);
    });
    return () => {
      current = false;
    };
  }, [load]);

  useEffect(() => {
    if (!running) return;
    const timer = window.setInterval(() => {
      void invoke<{ step?: string | null }>("project_build_status", {
        id: projectId,
      })
        .then((status) => setStep(status.step ?? null))
        .catch(() => {});
    }, 1000);
    return () => window.clearInterval(timer);
  }, [projectId, running]);

  const recover = async (args: Record<string, unknown>) => {
    if (running || busy) return;
    setRunning(true);
    onRunningChange(true);
    setError(null);
    setStep(null);
    setConfirmingEmpty(false);
    try {
      const result = await invoke<RestoreSnapshotResult | null>(
        "recover_project",
        { id: projectId, ...args },
      );
      // Null means the file picker was closed without choosing a backup.
      if (result) onRecovered(result);
    } catch (err) {
      setError(errorMessage(err));
      setCheck((await load()) ?? check);
    } finally {
      setRunning(false);
      onRunningChange(false);
    }
  };

  if (!check?.needed) return null;
  const disabled = busy || running;

  return (
    <section className="creation-recovery" aria-label="Recover this Pocket">
      <p>
        <strong>Recover this Pocket.</strong> It was installed on another
        computer or {check.engine} setup. Pockets can rebuild it here and put
        its data back. This may download container images.
      </p>
      <p className="hint">
        If the original {check.engine} setup is still on this computer, switch
        back to it instead. Recovering doesn&apos;t change the data there.
      </p>
      {error && (
        <p className="error" role="alert">
          {error}
        </p>
      )}
      {running ? (
        <p role="status">Recovering… {step}</p>
      ) : (
        <>
          <div className="creation-recovery-actions">
            {check.data === "found" && (
              <button
                type="button"
                disabled={disabled}
                onClick={() => void recover({})}
              >
                Use the data already here
              </button>
            )}
            {check.data === "none" ? (
              <button
                type="button"
                disabled={disabled}
                onClick={() => void recover({})}
              >
                Recover
              </button>
            ) : (
              <button
                type="button"
                disabled={disabled}
                onClick={() => void recover({ upload: true })}
              >
                Recover from a backup file…
              </button>
            )}
          </div>
          {check.snapshots.length > 0 && (
            <ul className="creation-snapshots-list">
              {check.snapshots.map((snap) => (
                <li key={snap.id} className="creation-snapshot-row">
                  <div className="creation-snapshot-info">
                    <span className="creation-snapshot-label">
                      {snap.undo
                        ? "Your data before the last restore"
                        : snap.reason}
                      {snap.version
                        ? ` (${formatVersionTag(snap.version)})`
                        : ""}
                    </span>
                    <span className="hint">
                      {formatSnapshotDate(snap.createdAtSeconds)} ·{" "}
                      {formatBytes(snap.bytes)}
                    </span>
                  </div>
                  <button
                    type="button"
                    disabled={disabled}
                    onClick={() => void recover({ snapshotId: snap.id })}
                  >
                    Recover from this
                  </button>
                </li>
              ))}
            </ul>
          )}
          {check.data === "missing" &&
            (confirmingEmpty ? (
              <>
                <p>
                  This Pocket will start with no saved data. You can still
                  restore a backup later.
                </p>
                <div className="creation-recovery-actions">
                  <button
                    type="button"
                    className="creation-delete"
                    disabled={disabled}
                    onClick={() => void recover({ allowEmpty: true })}
                  >
                    Start with no data
                  </button>
                  <button
                    type="button"
                    onClick={() => setConfirmingEmpty(false)}
                  >
                    Cancel
                  </button>
                </div>
              </>
            ) : (
              <div className="creation-recovery-actions">
                <button
                  type="button"
                  disabled={disabled}
                  onClick={() => setConfirmingEmpty(true)}
                >
                  I don&apos;t have a backup…
                </button>
              </div>
            ))}
        </>
      )}
    </section>
  );
}
