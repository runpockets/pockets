import { useCallback, useEffect, useRef, useState } from "react";
import {
  invoke,
  registerFolderPicker,
  type DirectoryListing,
  type FolderPickRequest,
} from "./api";
import { IconClose, IconFolderOpen } from "./Icons";
import { useOverlay } from "./OverlayContext";
import "./FolderPickerModal.css";

interface ActivePick {
  request: FolderPickRequest;
  opener: HTMLElement | null;
  resolve: (path: string | null) => void;
}

function splitDestinationPath(parent: string, child: string) {
  const separator = parent.includes("\\") && !parent.includes("/") ? "\\" : "/";
  const prefix = parent.endsWith(separator) ? parent.slice(0, -1) : parent;
  return { prefix, separator, child };
}

export default function FolderPickerModal({
  onManage,
  remoteHost,
}: {
  onManage?: (id: string) => void;
  remoteHost?: string;
}) {
  const { setOverlay } = useOverlay();
  const [active, setActive] = useState<ActivePick | null>(null);
  const [listing, setListing] = useState<DirectoryListing | null>(null);
  const [pathInput, setPathInput] = useState("");
  const [showHidden, setShowHidden] = useState(false);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const loadSeqRef = useRef(0);
  const inputRef = useRef<HTMLInputElement>(null);
  const dialogRef = useRef<HTMLDivElement>(null);
  const createSubfolder = active?.request.createSubfolder?.trim() || undefined;

  const loadPath = useCallback(
    async (target?: string, hidden = false) => {
      const seq = ++loadSeqRef.current;
      setListing(null);
      if (target !== undefined) setPathInput(target);
      setLoading(true);
      setError(null);
      try {
        const next = await invoke<DirectoryListing>("browse_directory", {
          path: target ?? null,
          showHidden: hidden,
          createSubfolder,
        });
        if (loadSeqRef.current !== seq) return;
        setListing(next);
        setPathInput(next.currentPath);
      } catch (failure) {
        if (loadSeqRef.current !== seq) return;
        setError(failure instanceof Error ? failure.message : String(failure));
      } finally {
        if (loadSeqRef.current === seq) {
          setLoading(false);
        }
      }
    },
    [createSubfolder],
  );

  useEffect(() => {
    if (active === null) return;
    setOverlay(true);
    return () => setOverlay(false);
  }, [active, setOverlay]);

  useEffect(() => {
    registerFolderPicker((request) => {
      return new Promise<string | null>((resolve) => {
        const opener =
          document.activeElement instanceof HTMLElement
            ? document.activeElement
            : null;
        setActive({ request, resolve, opener });
      });
    });
    return () => registerFolderPicker(null);
  }, []);

  useEffect(() => {
    if (active !== null) {
      inputRef.current?.focus();
      setShowHidden(false);
      setListing(null);
      setPathInput("");
      void loadPath(undefined, false);
    }
  }, [active, loadPath]);

  useEffect(() => {
    if (active === null) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Tab") {
        const controls = dialogRef.current?.querySelectorAll<HTMLElement>(
          "button:enabled,input:enabled",
        );
        if (!controls?.length) return;
        const first = controls[0],
          last = controls[controls.length - 1];
        if (
          !dialogRef.current?.contains(document.activeElement) ||
          document.activeElement === (event.shiftKey ? first : last)
        ) {
          event.preventDefault();
          (event.shiftKey ? last : first).focus();
        }
      }
      if (event.key === "Escape") {
        event.preventDefault();
        close(null);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [active]);

  if (active === null) return null;

  function close(result: string | null) {
    if (!active) return;
    ++loadSeqRef.current;
    const { resolve: resolver, opener } = active;
    setActive(null);
    resolver(result);
    // The form enables its submit button after the picker promise resolves.
    if (result === null)
      window.setTimeout(() => {
        if (!dialogRef.current && opener?.isConnected) opener.focus();
      }, 0);
  }

  const selectedParent = listing?.currentPath ?? "";
  const enclosing = listing?.enclosingPocket;
  const destination =
    createSubfolder && selectedParent !== ""
      ? splitDestinationPath(selectedParent, createSubfolder)
      : null;
  const conflictingEntry =
    createSubfolder && listing !== null
      ? listing.entries.find(
          (entry) => entry.name.toLowerCase() === createSubfolder.toLowerCase(),
        )
      : undefined;

  return (
    <div
      className="folder-picker-backdrop"
      role="presentation"
      onClick={(event) => {
        if (event.target === event.currentTarget) close(null);
      }}
    >
      <div
        ref={dialogRef}
        className="folder-picker-dialog"
        role="dialog"
        aria-modal="true"
        aria-labelledby="folder-picker-title"
      >
        <div className="folder-picker-header">
          <div className="folder-picker-header-top">
            <h2 id="folder-picker-title">{active.request.title}</h2>
            <button
              type="button"
              className="folder-picker-close"
              aria-label="Close"
              onClick={() => close(null)}
            >
              <IconClose size={14} />
            </button>
          </div>
          {remoteHost && (
            <p className="hint">
              Browsing folders on <strong>{remoteHost}</strong>
            </p>
          )}
          {active.request.description && (
            <p className="hint">{active.request.description}</p>
          )}
        </div>

        <form
          className="folder-picker-pathbar"
          onSubmit={(event) => {
            event.preventDefault();
            if (pathInput.trim() && !loading)
              void loadPath(pathInput, showHidden);
          }}
        >
          <input
            type="text"
            value={pathInput}
            ref={inputRef}
            aria-label="Folder path"
            onChange={(event) => {
              ++loadSeqRef.current;
              setLoading(false);
              setListing(null);
              setError(null);
              setPathInput(event.target.value);
            }}
            placeholder="/path/to/folder"
          />
          <button type="submit" disabled={loading || !pathInput.trim()}>
            Go
          </button>
          {listing?.parentPath && (
            <button
              type="button"
              disabled={loading}
              onClick={() => {
                inputRef.current?.focus();
                void loadPath(listing.parentPath ?? undefined, showHidden);
              }}
            >
              Up
            </button>
          )}
        </form>

        <div className="folder-picker-toolbar">
          <label className="folder-picker-hidden-toggle">
            <input
              type="checkbox"
              checked={showHidden}
              onChange={(event) => {
                const next = event.target.checked;
                setShowHidden(next);
                void loadPath(listing?.currentPath ?? pathInput, next);
              }}
            />
            Show hidden folders
          </label>
          {listing?.hasPocketYaml && (
            <span className="folder-picker-badge">Contains pocket.yaml</span>
          )}
        </div>

        {error && (
          <p role="alert" className="error folder-picker-error">
            {error}
          </p>
        )}

        {!listing && !loading && !error && (
          <p className="hint" role="status">
            Press Enter or choose Go to check this path.
          </p>
        )}
        {listing?.truncated && (
          <p className="hint" role="status">
            Showing the first {listing.entries.length} folders. Enter a full
            path to open another folder.
          </p>
        )}
        <div className="folder-picker-list" aria-busy={loading}>
          {loading && listing === null && (
            <p className="hint folder-picker-empty">Reading folders…</p>
          )}
          {!loading && listing !== null && listing.entries.length === 0 && (
            <p className="hint folder-picker-empty">
              No subfolders here. You can still choose this folder.
            </p>
          )}
          <ul>
            {listing?.entries.map((entry) => (
              <li key={entry.path}>
                <button
                  type="button"
                  className="folder-picker-row"
                  onClick={() => {
                    inputRef.current?.focus();
                    void loadPath(entry.path, showHidden);
                  }}
                >
                  <span className="folder-picker-row-main">
                    <IconFolderOpen
                      size={14}
                      className={
                        entry.hasPocketYaml
                          ? "folder-picker-icon folder-picker-icon-pocket"
                          : "folder-picker-icon"
                      }
                    />
                    <span className="folder-picker-name">{entry.name}</span>
                  </span>
                  {entry.hasPocketYaml && (
                    <span className="folder-picker-badge">pocket.yaml</span>
                  )}
                </button>
              </li>
            ))}
          </ul>
        </div>

        {enclosing && (
          <div className="folder-picker-destination folder-picker-destination-conflict">
            <p className="folder-picker-destination-warning" role="alert">
              {enclosing.exact ? (
                <>
                  This path is already linked to “{enclosing.name}”. Choose
                  another folder or manage the existing Pocket.
                </>
              ) : (
                <>
                  This folder is inside “{enclosing.name}”. A nested Pocket
                  would be included in its source snapshot. Choose a separate
                  folder.
                </>
              )}
            </p>
            {enclosing.exact && onManage && (
              <button
                type="button"
                onClick={() => {
                  close(null);
                  onManage(enclosing.id);
                }}
              >
                Manage existing Pocket
              </button>
            )}
            {!enclosing.exact && enclosing.siblingParent && (
              <button
                type="button"
                onClick={() => {
                  inputRef.current?.focus();
                  void loadPath(
                    enclosing.siblingParent ?? undefined,
                    showHidden,
                  );
                }}
              >
                Choose a sibling folder in {enclosing.siblingParent}
              </button>
            )}
          </div>
        )}
        {destination && !enclosing && (
          <div
            className={
              conflictingEntry
                ? "folder-picker-destination folder-picker-destination-conflict"
                : "folder-picker-destination"
            }
          >
            <div className="folder-picker-destination-row" aria-live="polite">
              <span className="folder-picker-destination-label">
                Will create
              </span>
              <code className="folder-picker-destination-path">
                <span className="folder-picker-destination-parent">
                  {destination.prefix}
                  {destination.separator}
                </span>
                <span className="folder-picker-destination-child">
                  {destination.child}
                </span>
              </code>
            </div>
            {conflictingEntry && (
              <p role="alert" className="folder-picker-destination-warning">
                A folder named “{conflictingEntry.name}” already exists here.
                Choose another parent folder.
              </p>
            )}
          </div>
        )}

        <div className="folder-picker-footer">
          <button type="button" onClick={() => close(null)}>
            Cancel
          </button>
          <button
            type="button"
            className="button-primary"
            disabled={
              loading ||
              Boolean(error) ||
              !selectedParent ||
              pathInput !== selectedParent ||
              Boolean(enclosing || conflictingEntry)
            }
            onClick={() => close(selectedParent)}
          >
            {active.request.confirmLabel}
          </button>
        </div>
      </div>
    </div>
  );
}
