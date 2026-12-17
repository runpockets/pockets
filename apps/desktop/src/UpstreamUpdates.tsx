import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "./api";
import { formatVersionTag } from "./formatVersion";
import { renderInlineMarkdown } from "./inlineMarkdown";
import "./UpstreamUpdates.css";

export type UpstreamMode = "git" | "watch";

export type WatchedRefKind = "release" | "tag" | "commit";

export type UpstreamState =
  "unlinked" | "noRemote" | "upToDate" | "updateAvailable" | "diverged";

export interface UpstreamStatus {
  state: UpstreamState;
  mode?: UpstreamMode | null;
  repo?: string | null;
  repoUrl?: string | null;
  branch?: string | null;
  upstreamRef?: string | null;
  localCommit?: string | null;
  upstreamCommit?: string | null;
  ahead: number;
  behind: number;
  localDirty: boolean;
  currentVersion?: string | null;
  upstreamVersion?: string | null;
  watchedRefKind?: WatchedRefKind | null;
  baselineRef?: string | null;
  latestRef?: string | null;
  releaseName?: string | null;
  releaseUrl?: string | null;
  notes?: string[];
  fetchError?: string | null;
}

export interface UpstreamPullResult {
  previousCommit: string;
  currentCommit: string;
  backupBranch?: string | null;
  updated: boolean;
}

export interface UpstreamSummary {
  state: UpstreamState;
  mode?: UpstreamMode | null;
  currentVersion?: string | null;
  upstreamVersion?: string | null;
  latestRef?: string | null;
  behind: number;
}

export interface UpstreamUpdatesProps {
  projectId: string;
  built: boolean;
  workingDigest: string;
  disabled?: boolean;
  onPulled?: () => void;
  onStatusChange?: (status: UpstreamStatus) => void;
}

function errorMessage(err: unknown): string {
  if (typeof err === "string") return err;
  if (err instanceof Error) return err.message;
  return "The request failed for an unknown reason.";
}

function normalizeBareVersion(version: string | null | undefined): string {
  if (!version) return "";
  const trimmed = version.trim();
  const bare = trimmed.replace(/^[vV]+/, "");
  return bare || trimmed;
}

export function formatUpstreamDelta(status: UpstreamStatus): string {
  if (status.mode === "watch") {
    if (status.watchedRefKind === "commit") {
      if (
        status.baselineRef &&
        status.latestRef &&
        status.baselineRef !== status.latestRef
      ) {
        return `${status.baselineRef} → ${status.latestRef}`;
      }
      return status.latestRef
        ? `Commit ${status.latestRef}`
        : "New upstream commits";
    }
    const baseRaw =
      status.baselineRef ??
      (status.currentVersion && status.currentVersion.trim() !== "0.1.0"
        ? status.currentVersion
        : null);
    const cur = normalizeBareVersion(baseRaw);
    const next = normalizeBareVersion(
      status.upstreamVersion ?? status.latestRef,
    );
    if (cur && next && cur !== next) {
      return `${formatVersionTag(cur)} → ${formatVersionTag(next)}`;
    }
    if (next) {
      return formatVersionTag(next);
    }
    return "New upstream update";
  }
  const cur = normalizeBareVersion(status.currentVersion);
  const next = normalizeBareVersion(status.upstreamVersion);
  if (cur && next && cur !== next) {
    return `${formatVersionTag(cur)} → ${formatVersionTag(next)}`;
  }
  const n = status.behind;
  return n === 1 ? "1 new commit" : `${n} new commits`;
}

function safeExternalUrl(raw?: string | null): string | null {
  if (!raw) return null;
  const trimmed = raw.trim();
  return /^https?:\/\//i.test(trimmed) ? trimmed : null;
}

export function buildAgentMergePrompt(status: UpstreamStatus): string {
  const target = status.upstreamRef ?? "origin/main";
  const isNonPocketFork =
    Boolean(status.upstreamRef?.startsWith("upstream/")) &&
    !status.upstreamVersion;
  if (isNonPocketFork) {
    const branchClause = status.branch
      ? ` into ${status.branch}`
      : " into the current branch";
    return `Sync upstream updates from ${target}${branchClause} while preserving my Pocket files (pocket.yaml, Containerfile, POCKETS_README.md, POCKETS_CHANGES.md) and local customizations: fetch upstream, merge ${target}${branchClause}, resolve any conflicts carefully, bump metadata.version in pocket.yaml if appropriate, run \`pockets validate\` and tests, and add a one-line summary to POCKETS_CHANGES.md.`;
  }
  return `Merge ${target} into the current branch while preserving my local customizations, resolve any conflicts carefully, and run the tests.`;
}

export function buildAgentUpgradePrompt(status: UpstreamStatus): string {
  const repo = status.repo ?? "the upstream repository";
  const url =
    status.releaseUrl ??
    status.repoUrl ??
    (status.repo ? `https://github.com/${status.repo}` : "");
  const targetRef =
    status.latestRef ??
    status.upstreamVersion ??
    status.upstreamCommit ??
    "latest";
  const refClause = url ? `${url} (${targetRef})` : targetRef;
  return `Review the upstream update for ${repo} at ${refClause} and upgrade this Pocket: (1) check the upstream release notes and any Docker Compose, environment variable, volume, or breaking changes; (2) update the pinned container image tag(s) in compose.yaml (or adapt source/Containerfile if built from source) and set metadata.version in pocket.yaml to match; (3) preserve metadata.id, volumeBindings, and externalFolderBindings; (4) run \`pockets validate\` and add a one-line summary to POCKETS_CHANGES.md when done.`;
}

/**
 * Upstream update checker for linked Pockets:
 * - Git-tracked Pockets (Hub / `pockets add` / local git `origin`) support safe pulling.
 * - Wrapped / adapted Pockets can watch any public GitHub repository for new
 *   releases, tags, or commits, and generate an AI upgrade prompt for the user's
 *   coding tool.
 */
export default function UpstreamUpdates({
  projectId,
  built,
  workingDigest,
  disabled = false,
  onPulled,
  onStatusChange,
}: UpstreamUpdatesProps) {
  const [status, setStatus] = useState<UpstreamStatus | null>(null);
  const [open, setOpen] = useState(false);
  const [checking, setChecking] = useState(false);
  const [pulling, setPulling] = useState(false);
  const [watchBusy, setWatchBusy] = useState(false);
  const [watchInput, setWatchInput] = useState("");
  const [showWatchForm, setShowWatchForm] = useState(false);
  const [confirmReplace, setConfirmReplace] = useState(false);
  const [copiedPrompt, setCopiedPrompt] = useState(false);
  const [outcome, setOutcome] = useState<{
    tone: "ok" | "error";
    message: string;
  } | null>(null);

  const seqRef = useRef(0);
  const autoOpenedProject = useRef<string | null>(null);
  const copiedTimer = useRef<number | null>(null);
  const onPulledRef = useRef(onPulled);
  const onStatusChangeRef = useRef(onStatusChange);
  useEffect(() => {
    onPulledRef.current = onPulled;
    onStatusChangeRef.current = onStatusChange;
  });

  const applyStatus = useCallback((next: UpstreamStatus) => {
    setStatus(next);
    onStatusChangeRef.current?.(next);
  }, []);

  useEffect(() => {
    setStatus(null);
    setOpen(false);
    setChecking(false);
    setPulling(false);
    setWatchBusy(false);
    setWatchInput("");
    setShowWatchForm(false);
    setConfirmReplace(false);
    setCopiedPrompt(false);
    setOutcome(null);
    autoOpenedProject.current = null;
    if (copiedTimer.current !== null) {
      window.clearTimeout(copiedTimer.current);
      copiedTimer.current = null;
    }
  }, [projectId]);

  useEffect(
    () => () => {
      seqRef.current += 1;
      if (copiedTimer.current !== null) {
        window.clearTimeout(copiedTimer.current);
      }
    },
    [],
  );

  const checkUpstream = useCallback(
    async (force: boolean) => {
      const seq = ++seqRef.current;
      if (force) {
        setChecking(true);
        setOutcome(null);
      }
      try {
        const next = await invoke<UpstreamStatus>("check_project_upstream", {
          id: projectId,
          force,
        });
        if (seq !== seqRef.current) return;
        applyStatus(next);
        if (
          (next.state === "updateAvailable" || next.state === "diverged") &&
          autoOpenedProject.current !== projectId
        ) {
          autoOpenedProject.current = projectId;
          setOpen(true);
        }
      } catch (err) {
        if (seq !== seqRef.current) return;
        if (force) {
          setOutcome({ tone: "error", message: errorMessage(err) });
        }
      } finally {
        if (seq === seqRef.current) {
          setChecking(false);
        }
      }
    },
    [projectId, applyStatus],
  );

  useEffect(() => {
    void checkUpstream(false);
  }, [checkUpstream, workingDigest]);

  async function pull(mode: "fastForward" | "replaceWithUpstream") {
    if (disabled || pulling || checking) return;
    const seq = ++seqRef.current;
    setPulling(true);
    setOutcome(null);
    try {
      const result = await invoke<UpstreamPullResult>("pull_project_upstream", {
        id: projectId,
        mode,
      });
      if (seq !== seqRef.current) return;
      setConfirmReplace(false);
      const nextStep = built
        ? "Choose Update above to make it live."
        : "Choose Build and start above to install it.";
      if (!result.updated) {
        setOutcome({ tone: "ok", message: "Already up to date." });
      } else if (result.backupBranch) {
        setOutcome({
          tone: "ok",
          message: `Replaced with upstream (${result.currentCommit}). Your local commits were saved on branch ${result.backupBranch}. ${nextStep}`,
        });
      } else {
        setOutcome({
          tone: "ok",
          message: `Pulled latest changes (${result.currentCommit}). ${nextStep}`,
        });
      }
      onPulledRef.current?.();
      const refreshed = await invoke<UpstreamStatus>("check_project_upstream", {
        id: projectId,
        force: false,
      }).catch(() => null);
      if (seq === seqRef.current && refreshed) {
        applyStatus(refreshed);
      }
    } catch (err) {
      if (seq !== seqRef.current) return;
      setConfirmReplace(false);
      setOutcome({ tone: "error", message: errorMessage(err) });
    } finally {
      if (seq === seqRef.current) setPulling(false);
    }
  }

  async function copyPrompt(text: string) {
    try {
      await navigator.clipboard.writeText(text);
      setCopiedPrompt(true);
      if (copiedTimer.current !== null) {
        window.clearTimeout(copiedTimer.current);
      }
      copiedTimer.current = window.setTimeout(() => {
        copiedTimer.current = null;
        setCopiedPrompt(false);
      }, 2000);
    } catch {
      setOutcome({
        tone: "error",
        message: "Could not copy to clipboard.",
      });
    }
  }

  async function watchRepo(event: React.FormEvent) {
    event.preventDefault();
    const trimmed = watchInput.trim();
    if (!trimmed || disabled || watchBusy || checking) return;
    const seq = ++seqRef.current;
    setWatchBusy(true);
    setOutcome(null);
    try {
      const next = await invoke<UpstreamStatus>("watch_project_upstream", {
        id: projectId,
        source: trimmed,
      });
      if (seq !== seqRef.current) return;
      applyStatus(next);
      setWatchInput("");
      setShowWatchForm(false);
      setOpen(true);
      setOutcome({
        tone: "ok",
        message: `Now watching ${next.repo ?? trimmed}.`,
      });
    } catch (err) {
      if (seq !== seqRef.current) return;
      setOutcome({ tone: "error", message: errorMessage(err) });
    } finally {
      if (seq === seqRef.current) setWatchBusy(false);
    }
  }

  async function acknowledgeWatch() {
    if (disabled || watchBusy || checking) return;
    const seq = ++seqRef.current;
    setWatchBusy(true);
    setOutcome(null);
    try {
      const next = await invoke<UpstreamStatus>(
        "acknowledge_project_upstream",
        { id: projectId },
      );
      if (seq !== seqRef.current) return;
      applyStatus(next);
      setOutcome({
        tone: "ok",
        message: "Marked current upstream release as applied.",
      });
    } catch (err) {
      if (seq !== seqRef.current) return;
      setOutcome({ tone: "error", message: errorMessage(err) });
    } finally {
      if (seq === seqRef.current) setWatchBusy(false);
    }
  }

  async function unwatchRepo() {
    if (disabled || watchBusy || checking) return;
    const seq = ++seqRef.current;
    setWatchBusy(true);
    setOutcome(null);
    try {
      await invoke("unwatch_project_upstream", { id: projectId });
      if (seq !== seqRef.current) return;
      const refreshed = await invoke<UpstreamStatus>("check_project_upstream", {
        id: projectId,
        force: false,
      }).catch(() => null);
      if (seq !== seqRef.current) return;
      applyStatus(
        refreshed ?? {
          state: "noRemote",
          ahead: 0,
          behind: 0,
          localDirty: false,
        },
      );
      setOutcome({
        tone: "ok",
        message: "Stopped watching upstream repository.",
      });
    } catch (err) {
      if (seq !== seqRef.current) return;
      setOutcome({ tone: "error", message: errorMessage(err) });
    } finally {
      if (seq === seqRef.current) setWatchBusy(false);
    }
  }

  if (!status || status.state === "unlinked") {
    return null;
  }

  const isWatch = status.mode === "watch";
  const isNoRemote = status.state === "noRemote";
  const isNonPocketFork =
    !isWatch &&
    Boolean(status.upstreamRef?.startsWith("upstream/")) &&
    !status.upstreamVersion;
  const canReplace = !status.localDirty && !isNonPocketFork;
  const hasUpdate =
    status.state === "updateAvailable" || status.state === "diverged";
  const sourceLabel = status.repo ?? status.upstreamRef ?? "origin";
  const notes = status.notes ?? [];
  const busy = disabled || pulling || checking || watchBusy;

  const isUpToDate = !isNoRemote && !hasUpdate;
  let summaryMeta: string;
  if (isNoRemote) {
    summaryMeta = "Watch upstream";
  } else if (status.state === "updateAvailable") {
    summaryMeta = formatUpstreamDelta(status);
  } else if (status.state === "diverged") {
    summaryMeta = `${formatUpstreamDelta(status)} · local changes`;
  } else if (status.ahead > 0) {
    summaryMeta = `Up to date · ${status.ahead} local`;
  } else {
    summaryMeta = "Up to date";
  }
  const summaryTitle = isNoRemote
    ? summaryMeta
    : `${sourceLabel} · ${summaryMeta}`;
  const badgeToneClass = hasUpdate
    ? "upstream-badge-update"
    : isUpToDate
      ? "upstream-badge-ok"
      : "";

  let divergedSummary = "";
  if (status.state === "diverged") {
    const commitWord = status.ahead === 1 ? "commit" : "commits";
    if (status.localDirty && status.ahead > 0) {
      divergedSummary = `Upstream has updates (${formatUpstreamDelta(status)}), and your folder has uncommitted edits and ${status.ahead} local ${commitWord}.`;
    } else if (status.localDirty) {
      divergedSummary = `Upstream has updates (${formatUpstreamDelta(status)}), and your folder has uncommitted edits.`;
    } else {
      divergedSummary = `Upstream has updates (${formatUpstreamDelta(status)}), and you have ${status.ahead} local ${commitWord} of your own.`;
    }
  }

  return (
    <details
      className="upstream"
      open={open}
      onToggle={(event) => setOpen(event.currentTarget.open)}
    >
      <summary className="section-disclosure">
        Updates
        <span
          className={
            badgeToneClass
              ? `upstream-badge ${badgeToneClass}`
              : "upstream-badge"
          }
          title={summaryTitle}
        >
          {hasUpdate && <span className="upstream-pip" aria-hidden="true" />}
          <span className="upstream-badge-text">{summaryMeta}</span>
        </span>
      </summary>
      {open && (
        <div
          className="upstream-body"
          aria-busy={pulling || checking || watchBusy}
        >
          {!isNoRemote && (
            <div className="upstream-source">
              {safeExternalUrl(status.repoUrl) ? (
                <a
                  href={safeExternalUrl(status.repoUrl)!}
                  target="_blank"
                  rel="noopener noreferrer"
                  className="upstream-repo-link"
                >
                  {sourceLabel}
                </a>
              ) : (
                <span>{sourceLabel}</span>
              )}
              {isWatch && status.latestRef && (
                <>
                  {" · "}
                  {safeExternalUrl(status.releaseUrl) ? (
                    <a
                      href={safeExternalUrl(status.releaseUrl)!}
                      target="_blank"
                      rel="noopener noreferrer"
                      className="upstream-repo-link"
                    >
                      {status.watchedRefKind === "commit" ? (
                        <code>{status.latestRef}</code>
                      ) : (
                        formatVersionTag(status.latestRef)
                      )}
                    </a>
                  ) : status.watchedRefKind === "commit" ? (
                    <code>{status.latestRef}</code>
                  ) : (
                    <span>{formatVersionTag(status.latestRef)}</span>
                  )}
                </>
              )}
              {!isWatch && status.localCommit && (
                <>
                  {" · "}
                  <code>{status.localCommit}</code>
                </>
              )}
              {status.currentVersion && (
                <>
                  {" · "}
                  <span>
                    {isWatch
                      ? `Pocket ${formatVersionTag(status.currentVersion)}`
                      : formatVersionTag(status.currentVersion)}
                  </span>
                </>
              )}
            </div>
          )}

          {status.fetchError && (
            <p className="hint">
              Could not reach remote ({status.fetchError}). Showing last fetched
              state.
            </p>
          )}

          {outcome && (
            <p
              className={outcome.tone === "error" ? "error" : "hint strong"}
              role={outcome.tone === "error" ? "alert" : "status"}
            >
              {outcome.message}
            </p>
          )}

          {isNoRemote && (
            <>
              <p className="hint">
                Watch a public GitHub repository for new releases or commits.
                Upgrading a watched repo requires your coding tool to review and
                apply changes.
              </p>
              <form
                className="upstream-watch-form"
                onSubmit={(event) => void watchRepo(event)}
              >
                <input
                  type="text"
                  aria-label="Upstream GitHub repository"
                  placeholder="owner/repo or https://github.com/owner/repo"
                  value={watchInput}
                  disabled={busy}
                  onChange={(event) => setWatchInput(event.target.value)}
                />
                <button
                  type="submit"
                  className="button-primary"
                  disabled={busy || watchInput.trim() === ""}
                >
                  {watchBusy ? "Saving…" : "Watch repo"}
                </button>
              </form>
            </>
          )}

          {isWatch && status.state === "updateAvailable" && (
            <>
              <p className="upstream-summary">
                New upstream{" "}
                {status.watchedRefKind === "commit" ? "changes" : "release"}{" "}
                available ({formatUpstreamDelta(status)}).
              </p>
              {notes.length > 0 && (
                <ul className="upstream-notes" aria-label="Incoming changes">
                  {notes.map((note, index) => (
                    <li key={`${index}-${note}`}>
                      {renderInlineMarkdown(note)}
                    </li>
                  ))}
                </ul>
              )}
              <p className="hint">
                Upgrading a watched upstream repository requires your coding
                tool to review and apply changes. Open this folder in your
                coding tool, paste the AI upgrade prompt, then{" "}
                {built
                  ? "choose Update above."
                  : "choose Build and start above."}
              </p>
              <div className="upstream-actions">
                <button
                  type="button"
                  className="button-primary"
                  disabled={busy}
                  onClick={() =>
                    void copyPrompt(buildAgentUpgradePrompt(status))
                  }
                >
                  {copiedPrompt ? "Prompt copied" : "Copy AI upgrade prompt"}
                </button>
                <button
                  type="button"
                  disabled={busy}
                  onClick={() => void acknowledgeWatch()}
                >
                  Mark as upgraded
                </button>
                <button
                  type="button"
                  disabled={busy}
                  onClick={() => void checkUpstream(true)}
                >
                  {checking ? "Checking…" : "Check again"}
                </button>
                <button
                  type="button"
                  disabled={busy}
                  onClick={() => void unwatchRepo()}
                >
                  Stop watching
                </button>
              </div>
            </>
          )}

          {isWatch && status.state === "upToDate" && (
            <>
              <p className="hint">
                Watching {sourceLabel} for new releases and commits. When an
                update appears, upgrading requires your coding tool to review
                and apply changes.
              </p>
              <div className="upstream-actions">
                <button
                  type="button"
                  disabled={busy}
                  onClick={() => void checkUpstream(true)}
                >
                  {checking ? "Checking…" : "Check for updates"}
                </button>
                <button
                  type="button"
                  disabled={busy}
                  onClick={() =>
                    void copyPrompt(buildAgentUpgradePrompt(status))
                  }
                >
                  {copiedPrompt ? "Prompt copied" : "Copy AI upgrade prompt"}
                </button>
                <button
                  type="button"
                  disabled={busy}
                  onClick={() => void unwatchRepo()}
                >
                  Stop watching
                </button>
              </div>
            </>
          )}

          {!isWatch && status.state === "updateAvailable" && (
            <>
              <p className="upstream-summary">
                New upstream changes available ({formatUpstreamDelta(status)}).
                Pulling updates your folder without restarting the live app.
              </p>
              {notes.length > 0 && (
                <ul className="upstream-notes" aria-label="Incoming changes">
                  {notes.map((note, index) => (
                    <li key={`${index}-${note}`}>
                      {renderInlineMarkdown(note)}
                    </li>
                  ))}
                </ul>
              )}
              <div className="upstream-actions">
                <button
                  type="button"
                  className="button-primary"
                  disabled={busy}
                  onClick={() => void pull("fastForward")}
                >
                  {pulling ? "Pulling…" : "Pull update"}
                </button>
                <button
                  type="button"
                  disabled={busy}
                  onClick={() => void checkUpstream(true)}
                >
                  {checking ? "Checking…" : "Check again"}
                </button>
              </div>
            </>
          )}

          {!isWatch && status.state === "diverged" && (
            <>
              <p className="upstream-summary">{divergedSummary}</p>
              {notes.length > 0 && (
                <ul className="upstream-notes" aria-label="Incoming changes">
                  {notes.map((note, index) => (
                    <li key={`${index}-${note}`}>
                      {renderInlineMarkdown(note)}
                    </li>
                  ))}
                </ul>
              )}
              <p className="hint">
                Pockets won&apos;t overwrite your customizations automatically.
                Open this folder in your coding tool to merge{" "}
                <code>{status.upstreamRef ?? "origin/main"}</code> while keeping
                your edits.
              </p>
              <div className="upstream-actions">
                <button
                  type="button"
                  disabled={busy}
                  onClick={() => void copyPrompt(buildAgentMergePrompt(status))}
                >
                  {copiedPrompt ? "Prompt copied" : "Copy merge prompt"}
                </button>
                {canReplace && (
                  <button
                    type="button"
                    disabled={busy}
                    onClick={() => {
                      setOutcome(null);
                      setConfirmReplace(true);
                    }}
                  >
                    Replace with upstream…
                  </button>
                )}
                <button
                  type="button"
                  disabled={busy}
                  onClick={() => void checkUpstream(true)}
                >
                  {checking ? "Checking…" : "Check again"}
                </button>
              </div>
              {status.localDirty && !isNonPocketFork && (
                <p className="hint">
                  Commit or stash your uncommitted edits first if you want to
                  replace your folder with upstream.
                </p>
              )}
              {confirmReplace && canReplace && (
                <div
                  className="upstream-confirm"
                  role="group"
                  aria-label="Confirm replace with upstream"
                >
                  <p className="hint">
                    Pockets will save your local commits to a backup git branch
                    (<code>pockets-backup-{status.localCommit ?? "local"}</code>
                    ) and reset the folder to{" "}
                    <code>{status.upstreamRef ?? "origin/main"}</code>.{" "}
                    {built
                      ? "Choose Update afterwards to make it live."
                      : "Choose Build and start afterwards to install it."}
                  </p>
                  <div className="upstream-confirm-actions">
                    <button
                      type="button"
                      disabled={pulling}
                      onClick={() => setConfirmReplace(false)}
                    >
                      Cancel
                    </button>
                    <button
                      type="button"
                      className="button-primary"
                      disabled={busy}
                      onClick={() => void pull("replaceWithUpstream")}
                    >
                      {pulling ? "Replacing…" : "Replace with upstream"}
                    </button>
                  </div>
                </div>
              )}
            </>
          )}

          {!isWatch && status.state === "upToDate" && (
            <>
              <p className="hint">
                {status.ahead > 0
                  ? `Up to date with ${status.upstreamRef ?? "origin"} (${status.ahead} local ${status.ahead === 1 ? "commit" : "commits"} ahead).`
                  : `Up to date with ${status.upstreamRef ?? "origin"}.`}
              </p>
              <div className="upstream-actions">
                <button
                  type="button"
                  disabled={busy}
                  onClick={() => void checkUpstream(true)}
                >
                  {checking ? "Checking…" : "Check for updates"}
                </button>
                {!showWatchForm && (
                  <button
                    type="button"
                    disabled={busy}
                    onClick={() => {
                      setOutcome(null);
                      setShowWatchForm(true);
                    }}
                  >
                    Watch upstream repo…
                  </button>
                )}
              </div>
              {showWatchForm && (
                <>
                  <p className="hint">
                    Watch a public GitHub repository for releases or commits
                    instead of tracking{" "}
                    <code>{status.upstreamRef ?? "origin"}</code> (useful for
                    wrapper Pockets you publish to your own GitHub repo).
                  </p>
                  <form
                    className="upstream-watch-form"
                    onSubmit={(event) => void watchRepo(event)}
                  >
                    <input
                      type="text"
                      aria-label="Upstream GitHub repository"
                      placeholder="owner/repo or https://github.com/owner/repo"
                      value={watchInput}
                      disabled={busy}
                      onChange={(event) => setWatchInput(event.target.value)}
                    />
                    <button
                      type="submit"
                      className="button-primary"
                      disabled={busy || watchInput.trim() === ""}
                    >
                      {watchBusy ? "Saving…" : "Watch repo"}
                    </button>
                    <button
                      type="button"
                      disabled={busy}
                      onClick={() => {
                        setShowWatchForm(false);
                        setWatchInput("");
                      }}
                    >
                      Cancel
                    </button>
                  </form>
                </>
              )}
            </>
          )}
        </div>
      )}
    </details>
  );
}
