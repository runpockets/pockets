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
  /** The update after this snapshot failed, stopped or is still running. */
  updatePending?: boolean;
  /** The data the last restore replaced, kept so it can be undone. */
  undo?: boolean;
}

/** What restoring one snapshot would change, worked out before it runs. */
export interface RestorePreview {
  snapshot: DataSnapshot;
  installedVersion: string;
  /** Empty when the Pocket's single data folder is replaced as a whole. */
  replaced: string[];
  removed: string[];
  unchanged: string[];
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
  /** Volumes a recovered Pocket has no data for, which start out empty. */
  missingVolumes?: string[];
  /** The replaced data was kept, so this restore can be undone. */
  undoSaved?: boolean;
}

function errorMessage(err: unknown): string {
  if (typeof err === "string") return err;
  if (err instanceof Error) return err.message;
  return "Something went wrong.";
}

export function formatSnapshotDate(unixSeconds: number): string {
  if (!Number.isFinite(unixSeconds) || unixSeconds <= 0) return "Unknown time";
  const date = new Date(unixSeconds * 1000);
  return date.toLocaleString(undefined, {
    month: "short",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
  });
}

/** Says in plain words what confirming this restore will do. */
function describeRestore(
  { snapshot, installedVersion, replaced, removed, unchanged }: RestorePreview,
  undoCopy: DataSnapshot | undefined,
): string[] {
  const lines = [
    replaced.length > 0
      ? `Replaces the data in ${replaced.join(", ")}.`
      : "Replaces all of this Pocket's saved data.",
  ];
  if (removed.length > 0) {
    lines.push(
      `Removes ${removed.join(", ")}, which didn't exist when this was saved.`,
    );
  }
  if (unchanged.length > 0) {
    lines.push(`Leaves ${unchanged.join(", ")} as is.`);
  }
  if (snapshot.version && snapshot.version !== installedVersion) {
    lines.push(
      `This data was saved by ${formatVersionTag(snapshot.version)}, but ${formatVersionTag(installedVersion)} is installed. The app may not be able to read it.`,
    );
  }
  lines.push(
    undoCopy
      ? `Pockets saves your current data first so you can undo this. It replaces the undo copy from ${formatSnapshotDate(undoCopy.createdAtSeconds)}.`
      : "Pockets saves your current data first so you can undo this.",
    "The Pocket stops if it is running, and stays stopped until you start it.",
  );
  return lines;
}

interface PreUpdateSnapshotsProps {
  projectId: string;
  open: boolean;
  installedDigest: string | null;
  lastSnapshot?: SnapshotAttempt | null;
  runtimeReady: boolean;
  busy: boolean;
  /** Changes when data was restored elsewhere, so the list is loaded again. */
  reloadKey?: number;
  onRestored: (result: RestoreSnapshotResult) => void;
}

/**
 * Displays the data snapshots Pockets saved before updates, and the copy it
 * saved before the last restore. Restoring either one shows what will change
 * and asks for confirmation first.
 */
export function PreUpdateSnapshots({
  projectId,
  open,
  installedDigest,
  lastSnapshot,
  runtimeReady,
  busy,
  reloadKey,
  onRestored,
}: PreUpdateSnapshotsProps) {
  const [snapshots, setSnapshots] = useState<DataSnapshot[] | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [checkingId, setCheckingId] = useState<string | null>(null);
  const [preview, setPreview] = useState<RestorePreview | null>(null);
  const [restoringId, setRestoringId] = useState<string | null>(null);
  const loadSeqRef = useRef(0);
  const previewSeqRef = useRef(0);

  const closePreview = useCallback(() => {
    previewSeqRef.current += 1;
    setCheckingId(null);
    setPreview(null);
  }, []);

  useEffect(() => {
    loadSeqRef.current += 1;
    setSnapshots(null);
    setError(null);
    closePreview();
    setLoading(false);
  }, [projectId, closePreview]);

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
  }, [open, installedDigest, lastSnapshot?.id, reloadKey, loadSnapshots]);

  const handlePreview = useCallback(
    async (snapshotId: string) => {
      closePreview();
      const seq = previewSeqRef.current;
      setCheckingId(snapshotId);
      setError(null);
      try {
        const result = await invoke<RestorePreview>(
          "preview_project_data_snapshot",
          { id: projectId, snapshotId },
        );
        if (previewSeqRef.current === seq) setPreview(result);
      } catch (err) {
        if (previewSeqRef.current === seq) setError(errorMessage(err));
      } finally {
        if (previewSeqRef.current === seq) setCheckingId(null);
      }
    },
    [closePreview, projectId],
  );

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
        closePreview();
        onRestored(result);
        void loadSnapshots();
      } catch (err) {
        setError(errorMessage(err));
      } finally {
        setRestoringId(null);
      }
    },
    [busy, closePreview, loadSnapshots, onRestored, projectId, restoringId],
  );

  if (!open) return null;

  const undoCopy = snapshots?.find((snap) => snap.undo);
  const rows = snapshots && [
    ...snapshots.filter((snap) => snap.undo),
    ...snapshots.filter((snap) => !snap.undo),
  ];

  return (
    <div className="creation-snapshots">
      <div className="creation-snapshots-header">
        <span className="creation-snapshots-title">Data snapshots</span>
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

      {rows !== null && rows.length > 0 && (
        <ul className="creation-snapshots-list">
          {rows.map((snap) => {
            const confirming = preview?.snapshot.id === snap.id;
            const checking = checkingId === snap.id;
            const restoring = restoringId === snap.id;
            const label = snap.undo
              ? "Your data before the last restore"
              : snap.reason;
            return (
              <li key={snap.id} className="creation-snapshot-row">
                <div className="creation-snapshot-info">
                  <span className="creation-snapshot-label">
                    {label}
                    {snap.version ? ` (${formatVersionTag(snap.version)})` : ""}
                  </span>
                  <span className="hint">
                    {formatSnapshotDate(snap.createdAtSeconds)} ·{" "}
                    {formatBytes(snap.bytes)}
                    {snap.updatePending && !busy
                      ? " · update didn't finish"
                      : ""}
                  </span>
                </div>
                {confirming ? (
                  <>
                    <div
                      role="group"
                      aria-label={
                        snap.undo ? "Before you undo" : "Before you restore"
                      }
                      className="creation-snapshot-preview hint"
                    >
                      <ul>
                        {describeRestore(preview, undoCopy).map((line) => (
                          <li key={line}>{line}</li>
                        ))}
                      </ul>
                    </div>
                    <div className="creation-snapshot-confirm">
                      <button
                        type="button"
                        className="creation-delete"
                        disabled={busy || !runtimeReady || restoring}
                        onClick={() => void handleConfirmRestore(snap.id)}
                      >
                        {restoring
                          ? "Restoring…"
                          : snap.undo
                            ? "Confirm undo"
                            : "Confirm restore"}
                      </button>
                      <button
                        type="button"
                        disabled={restoring}
                        onClick={closePreview}
                      >
                        Cancel
                      </button>
                    </div>
                  </>
                ) : (
                  <button
                    type="button"
                    disabled={
                      busy ||
                      !runtimeReady ||
                      checkingId !== null ||
                      restoringId !== null
                    }
                    onClick={() => void handlePreview(snap.id)}
                  >
                    {checking
                      ? "Checking…"
                      : snap.undo
                        ? "Undo restore…"
                        : "Restore…"}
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
