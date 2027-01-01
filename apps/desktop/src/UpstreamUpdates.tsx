import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "./api";
import { formatVersionTag } from "./formatVersion";
import { renderInlineMarkdown } from "./inlineMarkdown";
import "./UpstreamUpdates.css";

export type UpstreamMode = "git" | "watch";

export type WatchedRefKind = "release" | "tag" | "commit";

export type UpstreamState =
  "unlinked" | "noRemote" | "upToDate" | "updateAvailable" | "diverged";

export interface SourceUpstreamStatus {
  name: string;
  repo: string;
  repoUrl: string;
  branch?: string | null;
  state: UpstreamState;
  trackedKind?: WatchedRefKind | null;
  pinnedRef?: string | null;
  pinnedCommit?: string | null;
  latestRef?: string | null;
  latestCommit?: string | null;
  behind: number;
  compareUrl?: string | null;
  releaseName?: string | null;
  releaseUrl?: string | null;
  buildArg?: string | null;
  notes?: string[];
  fetchError?: string | null;
}

export interface UpstreamStatus {
  channel?: "stable" | "commits";
  remote?: string | null;
  updateBranch?: string | null;
  state: UpstreamState;
  mode?: UpstreamMode | null;
  repo?: string | null;
  repoUrl?: string | null;
  /** The Pocket's own GitHub origin, when it differs from the watched repo. */
  originRepo?: string | null;
  originRepoUrl?: string | null;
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
  sources?: SourceUpstreamStatus[];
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
  sourceUpdates?: number;
}

export function summarizeUpstreamStatus(
  status: UpstreamStatus,
): UpstreamSummary | null {
  const sources = status.sources ?? [];
  if (
    (status.state === "unlinked" || status.state === "noRemote") &&
    sources.length === 0
  ) {
    return null;
  }
  const updatedSources = sources.filter((s) => s.state === "updateAvailable");
  const primaryHasUpdate =
    status.state === "updateAvailable" || status.state === "diverged";
  let state: UpstreamState = status.state;
  if (!primaryHasUpdate) {
    if (updatedSources.length > 0) {
      state = "updateAvailable";
    } else if (
      (status.state === "unlinked" || status.state === "noRemote") &&
      sources.length > 0
    ) {
      state = "upToDate";
    }
  }
  const behind = primaryHasUpdate
    ? status.behind
    : updatedSources.reduce((acc, s) => acc + (s.behind || 0), 0);
  return {
    state,
    mode: status.mode,
    currentVersion: status.currentVersion,
    upstreamVersion: status.upstreamVersion,
    latestRef: status.latestRef,
    behind,
    sourceUpdates:
      updatedSources.length > 0 ? updatedSources.length : undefined,
  };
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
    const cur = normalizeBareVersion(status.baselineRef);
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

export function formatSourceDelta(source: SourceUpstreamStatus): string {
  if (source.trackedKind === "commit") {
    if (source.behind > 0) {
      return source.behind === 1
        ? "1 new commit"
        : `${source.behind} new commits`;
    }
    if (
      source.pinnedRef &&
      source.latestRef &&
      source.pinnedRef !== source.latestRef
    ) {
      return `${source.pinnedRef} → ${source.latestRef}`;
    }
    return "New upstream commits";
  }
  const cur = normalizeBareVersion(source.pinnedRef);
  const next = normalizeBareVersion(source.latestRef);
  if (cur && next && cur !== next) {
    return `${formatVersionTag(cur)} → ${formatVersionTag(next)}`;
  }
  if (next) {
    return formatVersionTag(next);
  }
  return "New upstream update";
}

export function buildSourceUpgradePrompt(source: SourceUpstreamStatus): string {
  const targetRef = source.latestCommit ?? source.latestRef ?? "latest";
  const fromRef = source.pinnedCommit ?? source.pinnedRef;
  const diffUrl =
    safeExternalUrl(source.compareUrl) ??
    safeExternalUrl(source.releaseUrl) ??
    safeExternalUrl(source.repoUrl);
  const refTransition = fromRef
    ? `from ${fromRef} to ${targetRef}`
    : `to ${targetRef}`;
  const diffClause = diffUrl ? ` (${diffUrl})` : "";
  const pinField =
    source.trackedKind === "commit" || source.pinnedCommit
      ? `sources.${source.name}.commit`
      : `sources.${source.name}.tag`;
  const buildArgClause = source.buildArg
    ? ` (which automatically passes --build-arg ${source.buildArg})`
    : " and any matching ref in your Containerfile or compose.yaml";
  return `Review the upstream update for source "${source.name}" (${source.repo}) ${refTransition}${diffClause}: (1) inspect the upstream diff for breaking changes, dependency updates, or config/API changes; (2) update ${pinField} in pocket.yaml to ${targetRef}${buildArgClause}, adapting Containerfile/service config if needed; (3) preserve metadata.id and storage settings; (4) run \`pockets validate\` and tests, and add a one-line summary to POCKETS_CHANGES.md when done.`;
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
  const hasSources = (status.sources?.length ?? 0) > 0;
  if (isNonPocketFork) {
    const branchClause = status.branch
      ? ` into ${status.branch}`
      : " into the current branch";
    const sourcesClause = hasSources
      ? ", and declared `sources` pins in pocket.yaml"
      : "";
    return `Sync upstream updates from ${target}${branchClause} while preserving my Pocket files (pocket.yaml, Containerfile(s), compose.yaml if present, POCKETS_README.md, POCKETS_CHANGES.md${sourcesClause}) and local customizations: fetch upstream, merge ${target}${branchClause}, resolve any conflicts carefully, never edit upstream's own version files (package.json, Cargo.toml, pyproject.toml), keep metadata.version in pocket.yaml independent (only bump when cutting a Pocket release), run \`pockets validate\` and tests, and add a one-line summary to POCKETS_CHANGES.md.`;
  }
  return `Merge ${target} into the current branch while preserving my local customizations${hasSources ? " and `sources` pins in pocket.yaml" : ""}, resolve any conflicts carefully, and run the tests.`;
}

export function buildCombinedUpgradePrompt(status: UpstreamStatus): string {
  const updatedSources = (status.sources ?? []).filter(
    (s) => s.state === "updateAvailable",
  );
  const primaryHasUpdate =
    status.state === "updateAvailable" || status.state === "diverged";
  const steps: string[] = [];

  if (primaryHasUpdate) {
    if (status.mode === "watch") {
      const repo = status.repo ?? "the primary upstream repository";
      const url =
        safeExternalUrl(status.releaseUrl) ??
        safeExternalUrl(status.repoUrl) ??
        (status.repo ? `https://github.com/${status.repo}` : "");
      const targetRef =
        status.latestRef ??
        status.upstreamVersion ??
        status.upstreamCommit ??
        "latest";
      const refClause = url ? `${url} (${targetRef})` : targetRef;
      steps.push(
        `review and apply upstream updates for ${repo} at ${refClause}`,
      );
    } else {
      const target = status.upstreamRef ?? "origin/main";
      const branchClause = status.branch
        ? ` into ${status.branch}`
        : " into the current branch";
      steps.push(
        `fetch and merge ${target}${branchClause} (preserving pocket.yaml, Containerfile(s), compose.yaml if present, POCKETS_README.md, POCKETS_CHANGES.md, and local customizations)`,
      );
    }
  }

  for (const src of updatedSources) {
    const targetRef = src.latestCommit ?? src.latestRef ?? "latest";
    const fromRef = src.pinnedCommit ?? src.pinnedRef;
    const diffUrl =
      safeExternalUrl(src.compareUrl) ??
      safeExternalUrl(src.releaseUrl) ??
      safeExternalUrl(src.repoUrl);
    const refTransition = fromRef
      ? `from ${fromRef} to ${targetRef}`
      : `to ${targetRef}`;
    const diffClause = diffUrl ? ` (${diffUrl})` : "";
    const pinField =
      src.trackedKind === "commit" || src.pinnedCommit
        ? `sources.${src.name}.commit`
        : `sources.${src.name}.tag`;
    const buildArgClause = src.buildArg
      ? ` (auto-passed as --build-arg ${src.buildArg})`
      : " and any matching ref in Containerfile/compose.yaml";
    steps.push(
      `review source "${src.name}" (${src.repo}) ${refTransition}${diffClause} and update ${pinField} in pocket.yaml to ${targetRef}${buildArgClause}`,
    );
  }

  const numbered = steps.map((step, i) => `(${i + 1}) ${step}`).join("; ");
  const finalStepNum = steps.length + 1;
  return `Sync all pending upstream updates for this multi-repo Pocket together: ${numbered}; (${finalStepNum}) check cross-repo compatibility and breaking changes across services, preserve metadata.id and storage settings, bump metadata.version in pocket.yaml if appropriate, run \`pockets validate\` and tests, and add a one-line summary to POCKETS_CHANGES.md when done.`;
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
  return `Review the upstream update for ${repo} at ${refClause} and upgrade this Pocket: (1) check the upstream release notes and any Docker Compose, environment variable, volume, or breaking changes; (2) update the pinned container image tag(s) in compose.yaml (or adapt source/Containerfile if built from source) and bump the Pocket’s own metadata.version in pocket.yaml independently of the upstream version; (3) preserve metadata.id, volumeBindings, and externalFolderBindings; (4) run \`pockets validate\` and add a one-line summary to POCKETS_CHANGES.md when done.`;
}

function UpdateBranchPicker({
  projectId,
  remote,
  selected,
  upstreamRef,
  disabled,
  refresh,
  onChange,
}: {
  projectId: string;
  remote: string;
  selected?: string | null;
  upstreamRef?: string | null;
  disabled: boolean;
  refresh: number;
  onChange: (branch: string | null) => void;
}) {
  const [branches, setBranches] = useState<string[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    setLoading(true);
    setError(null);
    invoke<string[]>("list_update_branches", { id: projectId, remote })
      .then((names) => {
        if (!cancelled) setBranches(names);
      })
      .catch((err) => {
        if (!cancelled) setError(errorMessage(err));
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [projectId, remote, refresh]);

  const missing = selected && !branches.includes(selected);
  return (
    <>
      <label className="upstream-channel">
        Upstream branch
        <select
          value={selected ?? ""}
          disabled={disabled || loading || (!selected && !branches.length)}
          title={upstreamRef ?? undefined}
          onChange={(e) => onChange(e.currentTarget.value || null)}
        >
          <option value="">
            {!selected && upstreamRef
              ? `Automatic (${upstreamRef})`
              : "Automatic"}
          </option>
          {missing && (
            <option value={selected}>
              {remote}/{selected}
            </option>
          )}
          {branches.map((name) => (
            <option key={name} value={name}>
              {remote}/{name}
            </option>
          ))}
        </select>
      </label>
      {loading ? (
        <p className="hint" role="status">
          Loading branches…
        </p>
      ) : error ? (
        <p className="hint" role="status">
          Could not list branches. {error} Check for updates to retry.
        </p>
      ) : missing ? (
        <p className="hint" role="status">
          This branch is no longer on the remote. Choose another branch.
        </p>
      ) : !branches.length ? (
        <p className="hint">No remote branches found.</p>
      ) : null}
    </>
  );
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
  const [branchRefresh, setBranchRefresh] = useState(0);
  const [pulling, setPulling] = useState(false);
  const [watchBusy, setWatchBusy] = useState(false);
  const [watchInput, setWatchInput] = useState("");
  const [showWatchForm, setShowWatchForm] = useState(false);
  const [confirmReplace, setConfirmReplace] = useState(false);
  const [copiedPromptKey, setCopiedPromptKey] = useState<string | null>(null);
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
    setCopiedPromptKey(null);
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
    async (force: boolean, reportErrors = force) => {
      const seq = ++seqRef.current;
      if (force) {
        setBranchRefresh((value) => value + 1);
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
        const hasSourceUpdates = (next.sources ?? []).some(
          (s) => s.state === "updateAvailable",
        );
        if (
          (next.state === "updateAvailable" ||
            next.state === "diverged" ||
            hasSourceUpdates) &&
          autoOpenedProject.current !== projectId
        ) {
          autoOpenedProject.current = projectId;
          setOpen(true);
        }
      } catch (err) {
        if (seq !== seqRef.current) return;
        if (reportErrors) {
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

  async function changeUpdateSource(
    change: { channel: string } | { remote: string; branch: string | null },
  ) {
    const seq = ++seqRef.current;
    setChecking(true);
    setOutcome(null);
    setConfirmReplace(false);
    try {
      const channelChange = "channel" in change;
      await invoke(channelChange ? "set_update_channel" : "set_update_branch", {
        id: projectId,
        ...change,
      });
      // A branch change already fetched its target before saving it.
      if (seq === seqRef.current) {
        setCopiedPromptKey(null);
        await checkUpstream(channelChange, true);
      }
    } catch (err) {
      if (seq === seqRef.current) {
        setOutcome({ tone: "error", message: errorMessage(err) });
        setChecking(false);
      }
    }
  }

  async function pull(mode: "fastForward" | "replaceWithUpstream") {
    if (disabled || pulling || checking) return;
    const seq = ++seqRef.current;
    setPulling(true);
    setOutcome(null);
    try {
      const result = await invoke<UpstreamPullResult>("pull_project_upstream", {
        id: projectId,
        mode,
        expectedRef: status?.upstreamRef,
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

  async function copyPrompt(text: string, key = "primary") {
    try {
      await navigator.clipboard.writeText(text);
      setCopiedPromptKey(key);
      if (copiedTimer.current !== null) {
        window.clearTimeout(copiedTimer.current);
      }
      copiedTimer.current = window.setTimeout(() => {
        copiedTimer.current = null;
        setCopiedPromptKey(null);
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

  const sources = status?.sources ?? [];
  if (!status || (status.state === "unlinked" && sources.length === 0)) {
    return null;
  }

  const isWatch = status.mode === "watch";
  const isStable = status.channel === "stable";
  const branchRemote = !isWatch && !isStable && status.remote;
  const isUnlinked = status.state === "unlinked";
  const isNoRemote = status.state === "noRemote";
  const isNonPocketFork =
    !isWatch &&
    Boolean(status.upstreamRef?.startsWith("upstream/")) &&
    !status.upstreamVersion;
  const canReplace = !status.localDirty && !isNonPocketFork;
  const primaryHasUpdate =
    status.state === "updateAvailable" || status.state === "diverged";
  const updatedSources = sources.filter((s) => s.state === "updateAvailable");
  const hasUpdate = primaryHasUpdate || updatedSources.length > 0;
  const sourceLabel = status.repo ?? status.upstreamRef ?? "origin";
  const notes = status.notes ?? [];
  const busy = disabled || pulling || checking || watchBusy;
  const copiedPrompt = copiedPromptKey === "primary";

  const hasPrimarySource = !isNoRemote && !isUnlinked;
  const isUpToDate =
    (hasPrimarySource || sources.length > 0) &&
    !hasUpdate &&
    !status.fetchError;
  let summaryMeta: string;
  if (!hasPrimarySource && sources.length === 0) {
    summaryMeta = "Watch upstream";
  } else if (primaryHasUpdate && updatedSources.length > 0) {
    const suffix =
      updatedSources.length === 1
        ? "1 source"
        : `${updatedSources.length} sources`;
    summaryMeta = `${formatUpstreamDelta(status)} + ${suffix}`;
  } else if (status.state === "updateAvailable") {
    summaryMeta = formatUpstreamDelta(status);
  } else if (status.state === "diverged") {
    summaryMeta = `${formatUpstreamDelta(status)} · local changes`;
  } else if (updatedSources.length === 1) {
    summaryMeta = `${updatedSources[0].name} · ${formatSourceDelta(updatedSources[0])}`;
  } else if (updatedSources.length > 1) {
    summaryMeta = `${updatedSources.length} sources have updates`;
  } else if (status.fetchError) {
    summaryMeta = "Check failed";
  } else if (isStable) {
    summaryMeta = status.ahead > 0 ? "Ahead of stable" : "Stable · Up to date";
  } else if (hasPrimarySource && status.ahead > 0) {
    summaryMeta = `Up to date · ${status.ahead} local`;
  } else {
    summaryMeta = "Up to date";
  }
  const summaryTitle =
    !hasPrimarySource && sources.length === 0
      ? summaryMeta
      : hasPrimarySource
        ? `${sourceLabel} · ${summaryMeta}`
        : `${sources.map((s) => s.repo).join(", ")} · ${summaryMeta}`;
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
          {isWatch && status.originRepo && (
            <div className="upstream-source">
              Pocket repo:{" "}
              {safeExternalUrl(status.originRepoUrl) ? (
                <a
                  href={safeExternalUrl(status.originRepoUrl)!}
                  target="_blank"
                  rel="noopener noreferrer"
                  className="upstream-repo-link"
                >
                  {status.originRepo}
                </a>
              ) : (
                <span>{status.originRepo}</span>
              )}
            </div>
          )}
          {hasPrimarySource && (
            <div className="upstream-source">
              {isWatch && "Watching: "}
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
              {(isWatch || isStable) && status.latestRef && (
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
              {!isWatch && !isStable && status.localCommit && (
                <>
                  {" · "}
                  <code>{status.localCommit}</code>
                </>
              )}
              {status.currentVersion && (!isStable || primaryHasUpdate) && (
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

          {status.channel && (
            <label className="upstream-channel">
              Update channel
              <select
                value={status.channel}
                disabled={busy}
                onChange={(e) =>
                  void changeUpdateSource({ channel: e.currentTarget.value })
                }
              >
                <option value="stable">Stable releases</option>
                <option value="commits">Latest commits</option>
              </select>
            </label>
          )}
          {isStable && (
            <p className="hint">
              Switch to Latest commits to choose an upstream branch.
            </p>
          )}
          {branchRemote && (
            <UpdateBranchPicker
              key={`${projectId}:${branchRemote}`}
              projectId={projectId}
              remote={branchRemote}
              selected={status.updateBranch}
              upstreamRef={status.upstreamRef}
              disabled={busy}
              refresh={branchRefresh}
              onChange={(branch) =>
                void changeUpdateSource({ remote: branchRemote, branch })
              }
            />
          )}
          {status.fetchError && (
            <p className="hint">
              {isStable || (!status.upstreamRef && !isWatch)
                ? status.fetchError
                : `Could not reach remote (${status.fetchError}). Showing last fetched state.`}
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

          {isNoRemote && sources.length === 0 && (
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
                {isStable
                  ? "New stable release available"
                  : "New upstream changes available"}{" "}
                ({formatUpstreamDelta(status)}).{" "}
                {status.updateBranch && status.branch ? (
                  <>
                    Pulling updates <code>{status.branch}</code> from{" "}
                    <code>{status.upstreamRef}</code> without restarting the
                    live app.
                  </>
                ) : (
                  "Pulling updates your folder without restarting the live app."
                )}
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
              {!status.fetchError && (
                <p className="hint">
                  {isStable
                    ? status.ahead > 0
                      ? "Your folder is ahead of the latest release. Pockets will wait for a newer release without rolling back your changes."
                      : "You have the latest stable release."
                    : status.ahead > 0
                      ? `Up to date with ${status.upstreamRef ?? "origin"} (${status.ahead} local ${status.ahead === 1 ? "commit" : "commits"} ahead).`
                      : `Up to date with ${status.upstreamRef ?? "origin"}.`}
                </p>
              )}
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
          {sources.length > 0 && (
            <div
              className="upstream-sources"
              aria-label="Tracked source repositories"
            >
              <div className="upstream-sources-header">
                <span className="upstream-sources-title">
                  Tracked repos ({sources.length})
                </span>
                <div className="upstream-sources-header-actions">
                  {(primaryHasUpdate ? 1 : 0) + updatedSources.length >= 2 && (
                    <button
                      type="button"
                      className="upstream-sources-check"
                      disabled={busy}
                      onClick={() =>
                        void copyPrompt(
                          buildCombinedUpgradePrompt(status),
                          "combined",
                        )
                      }
                    >
                      {copiedPromptKey === "combined"
                        ? "All-updates prompt copied"
                        : "Copy all updates prompt"}
                    </button>
                  )}
                  {!hasPrimarySource && (
                    <button
                      type="button"
                      className="upstream-sources-check"
                      disabled={busy}
                      onClick={() => void checkUpstream(true)}
                    >
                      {checking ? "Checking…" : "Check for updates"}
                    </button>
                  )}
                </div>
              </div>
              {sources.map((src) => {
                const srcHasUpdate = src.state === "updateAvailable";
                const srcNotes = src.notes ?? [];
                const diffHref =
                  safeExternalUrl(src.compareUrl) ??
                  safeExternalUrl(src.releaseUrl);
                const promptKey = `source:${src.name}`;
                const srcCopied = copiedPromptKey === promptKey;
                const srcBadgeText = srcHasUpdate
                  ? formatSourceDelta(src)
                  : "Up to date";
                return (
                  <div key={src.name} className="upstream-source-card">
                    <div className="upstream-source-card-top">
                      <span className="upstream-source-name">{src.name}</span>
                      <span
                        className={`upstream-badge ${
                          srcHasUpdate
                            ? "upstream-badge-update"
                            : "upstream-badge-ok"
                        }`}
                      >
                        {srcHasUpdate && (
                          <span className="upstream-pip" aria-hidden="true" />
                        )}
                        <span className="upstream-badge-text">
                          {srcBadgeText}
                        </span>
                      </span>
                    </div>
                    <div className="upstream-source">
                      {safeExternalUrl(src.repoUrl) ? (
                        <a
                          href={safeExternalUrl(src.repoUrl)!}
                          target="_blank"
                          rel="noopener noreferrer"
                          className="upstream-repo-link"
                        >
                          {src.repo}
                        </a>
                      ) : (
                        <span>{src.repo}</span>
                      )}
                      {src.branch && (
                        <>
                          {" · "}
                          <span>{src.branch}</span>
                        </>
                      )}
                      {src.pinnedRef && (
                        <>
                          {" · "}
                          {src.trackedKind === "commit" || src.pinnedCommit ? (
                            <code>{src.pinnedRef}</code>
                          ) : (
                            <span>{formatVersionTag(src.pinnedRef)}</span>
                          )}
                        </>
                      )}
                      {srcHasUpdate &&
                        src.latestRef &&
                        src.latestRef !== src.pinnedRef && (
                          <>
                            {" → "}
                            {src.trackedKind === "commit" ||
                            src.latestCommit ? (
                              <code>{src.latestRef}</code>
                            ) : (
                              <span>{formatVersionTag(src.latestRef)}</span>
                            )}
                          </>
                        )}
                    </div>
                    {src.fetchError && (
                      <p className="hint">
                        Could not check {src.repo} ({src.fetchError}).
                      </p>
                    )}
                    {srcHasUpdate && srcNotes.length > 0 && (
                      <ul
                        className="upstream-notes"
                        aria-label={`Incoming changes for ${src.name}`}
                      >
                        {srcNotes.map((note, index) => (
                          <li key={`${src.name}-${index}-${note}`}>
                            {renderInlineMarkdown(note)}
                          </li>
                        ))}
                      </ul>
                    )}
                    {srcHasUpdate && (
                      <div className="upstream-actions">
                        {diffHref && (
                          <a
                            href={diffHref}
                            target="_blank"
                            rel="noopener noreferrer"
                            className="upstream-diff-link"
                          >
                            View diff
                          </a>
                        )}
                        <button
                          type="button"
                          disabled={busy}
                          onClick={() =>
                            void copyPrompt(
                              buildSourceUpgradePrompt(src),
                              promptKey,
                            )
                          }
                        >
                          {srcCopied
                            ? "Prompt copied"
                            : "Copy AI upgrade prompt"}
                        </button>
                      </div>
                    )}
                  </div>
                );
              })}
            </div>
          )}
        </div>
      )}
    </details>
  );
}
