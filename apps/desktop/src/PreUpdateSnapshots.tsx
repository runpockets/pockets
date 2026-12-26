import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "./api";
import type { PocketStatus } from "./CreationPanel";
import { formatBytes } from "./formatBytes";
import { formatVersionTag } from "./formatVersion";

export interface DataSnapshot {
  id: string;
  createdAtSeconds: number;
  bytes: number;
  version?: string | null;
  revisionId?: string | null;
  reason: string;
  /** Found on disk after the snapshot list was lost or damaged. */
  recovered?: boolean;
}

/** What happened to the automatic snapshot during the most recent update. */
export interface SnapshotAttempt {
  id: string;
  atSeconds: number;
  outcome: "saved" | "nothingToSave" | "skipped" | "failed";
  error?: string | null;
  /** The failure stopped the update, leaving the installed version as it was. */
  updateStopped?: boolean;
}

/** Describes a snapshot result; `update` is "this update" or "the last update". */
export function describeSnapshot(
  { outcome, error, updateStopped }: SnapshotAttempt,
  update: string,
): string {
  switch (outcome) {
    case "saved":
      return `A data snapshot was saved before ${update}.`;
    case "nothingToSave":
      return `There was nothing to save automatically before ${update}.`;
    case "skipped":
      return `No data snapshot was saved before ${update}, because you chose to go ahead without one.`;
    case "failed":
      if (updateStopped) {
        return `Pockets couldn't save a data snapshot, so it stopped ${update}. Your installed version and saved data were kept. ${error ?? ""}`.trim();
      }
      return `The data snapshot before ${update} failed, so changes that update made to saved data can't be undone. ${error ?? ""}`.trim();
  }
}

export interface RestoreSnapshotResult {
  fileName: string;
  status: PocketStatus;
  skippedVolumes?: string[];
}

function errorMessage(err: unknown): string {
  if (typeof err === "string") return err;
  if (err instanceof Error) return err.message;
  return "Something went wrong.";
}

function formatSnapshotDate(unixSeconds: number): string {
  if (!Number.isFinite(unixSeconds) || unixSeconds <= 0) return "Unknown time";
  const date = new Date(unixSeconds * 1000);
  return date.toLocaleString(undefined, {
    month: "short",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
  });
}

interface PreUpdateSnapshotsProps {
  projectId: string;
  open: boolean;
  installedDigest: string | null;
  lastSnapshot?: SnapshotAttempt | null;
  runtimeReady: boolean;
  busy: boolean;
  onRestored: (result: RestoreSnapshotResult) => void;
}

/**
 * Displays automatic pre-update data volume snapshots saved by Pockets before
 * container replacement and lets the user restore one with explicit confirmation.
 */
export function PreUpdateSnapshots({
  projectId,
  open,
  installedDigest,
  lastSnapshot,
  runtimeReady,
  busy,
  onRestored,
}: PreUpdateSnapshotsProps) {
  const [snapshots, setSnapshots] = useState<DataSnapshot[] | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [confirmId, setConfirmId] = useState<string | null>(null);
  const [restoringId, setRestoringId] = useState<string | null>(null);
  const loadSeqRef = useRef(0);

  useEffect(() => {
    loadSeqRef.current += 1;
    setSnapshots(null);
    setError(null);
    setConfirmId(null);
    setLoading(false);
  }, [projectId]);

  const loadSnapshots = useCallback(async () => {
    const seq = ++loadSeqRef.current;
    setLoading(true);
    setError(null);
    try {
      const items = await invoke<DataSnapshot[]>(
        "list_project_data_snapshots",
        {
          id: projectId,
        },
      );
      if (loadSeqRef.current !== seq) return;
      setSnapshots(items);
    } catch (err) {
      if (loadSeqRef.current !== seq) return;
      setError(errorMessage(err));
    } finally {
      if (loadSeqRef.current === seq) {
        setLoading(false);
      }
    }
  }, [projectId]);

  useEffect(() => {
    if (!open) return;
    void loadSnapshots();
  }, [open, installedDigest, loadSnapshots]);

  const handleConfirmRestore = useCallback(
    async (snapshotId: string) => {
      if (restoringId !== null || busy) return;
      setRestoringId(snapshotId);
      setError(null);
      try {
        const result = await invoke<RestoreSnapshotResult>(
          "restore_project_data_snapshot",
          {
            id: projectId,
            snapshotId,
          },
        );
        setConfirmId(null);
        onRestored(result);
      } catch (err) {
        setError(errorMessage(err));
      } finally {
        setRestoringId(null);
      }
    },
    [busy, onRestored, projectId, restoringId],
  );

  if (!open) return null;

  return (
    <div className="creation-snapshots">
      <div className="creation-snapshots-header">
        <span className="creation-snapshots-title">Pre-update snapshots</span>
        {loading && <span className="hint">Loading…</span>}
      </div>

      {lastSnapshot && (
        <p className={lastSnapshot.outcome === "failed" ? "error" : "hint"}>
          {describeSnapshot(lastSnapshot, "the last update")}
        </p>
      )}

      {error && (
        <p className="error" role="alert">
          {error}
        </p>
      )}

      {snapshots?.some((snap) => snap.recovered) && (
        <p className="hint">
          Pockets&apos; list of snapshots was damaged, so it looked for saved
          files. It keeps recovered snapshots until you delete this Pocket.
        </p>
      )}

      {snapshots !== null &&
        snapshots.length === 0 &&
        !error &&
        !lastSnapshot && (
          <p className="hint">
            Automatic pre-update data snapshots appear here after your first
            Update (up to 4 GiB, last 2 kept).
          </p>
        )}

      {snapshots !== null && snapshots.length > 0 && (
        <ul className="creation-snapshots-list">
          {snapshots.map((snap) => {
            const confirming = confirmId === snap.id;
            const restoring = restoringId === snap.id;
            return (
              <li key={snap.id} className="creation-snapshot-row">
                <div className="creation-snapshot-info">
                  <span className="creation-snapshot-label">
                    {snap.reason}
                    {snap.version ? ` (${formatVersionTag(snap.version)})` : ""}
                  </span>
                  <span className="hint">
                    {formatSnapshotDate(snap.createdAtSeconds)} ·{" "}
                    {formatBytes(snap.bytes)}
                  </span>
                  {confirming && (
                    <span className="hint">
                      Restore replaces eligible volumes in this snapshot.
                      Excluded volumes stay unchanged.
                    </span>
                  )}
                </div>
                {confirming ? (
                  <div className="creation-snapshot-confirm">
                    <button
                      type="button"
                      className="creation-delete"
                      disabled={busy || !runtimeReady || restoring}
                      onClick={() => void handleConfirmRestore(snap.id)}
                    >
                      {restoring ? "Restoring…" : "Confirm restore"}
                    </button>
                    <button
                      type="button"
                      disabled={restoring}
                      onClick={() => setConfirmId(null)}
                    >
                      Cancel
                    </button>
                  </div>
                ) : (
                  <button
                    type="button"
                    disabled={busy || !runtimeReady || restoringId !== null}
                    onClick={() => setConfirmId(snap.id)}
                  >
                    Restore…
                  </button>
                )}
              </li>
            );
          })}
        </ul>
      )}
    </div>
  );
}
