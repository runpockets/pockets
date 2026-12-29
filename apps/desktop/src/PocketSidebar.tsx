import { useEffect, useRef, useState, type ReactNode } from "react";
import { invoke } from "./api";
import type { AppUpdateStatus } from "./AppUpdateModal";
import { hasLocalUpdate, type PocketCatalog } from "./CreationPanel";
import type { UpstreamSummary } from "./UpstreamUpdates";
import { formatVersionTag } from "./formatVersion";
import {
  formatBytes,
  formatCoreUsage,
  formatMemoryCap,
  formatPercent,
  normalizeCpuPercent,
} from "./formatBytes";
import { groupByLineage } from "./projectLineage";
import {
  IconChevronDown,
  IconDraft,
  IconGrid,
  IconMoon,
  IconPanelLeft,
  IconPlus,
  IconSun,
} from "./Icons";
import { IconButton, Spinner, StatusPip, type PipTone } from "./Status";
import { ProjectLogo } from "./PocketLogo";
import { TitleBar } from "./TitleBar";
import { useScrollFade } from "./useScrollFade";
import "./PocketSidebar.css";

/**
 * One persisted project, derived from the catalog that CreationPanel owns so
 * the sidebar never redeclares (and drifts from) the native record shape.
 */
type Project = PocketCatalog["projects"][number];

/** One project's lifecycle read: not yet asked, being asked, failed, or known. */
type StatusEntry = PocketCatalog["statuses"][string];

export interface PocketSidebarProps {
  catalog: PocketCatalog;
  selectedProjectId: string | null;
  onSelectProject: (id: string) => void;
  onNewPocket: () => void;
  /** The routed page; marks the matching section row `aria-current="page"`.
   *  The list heading itself is the static word "Pockets" (v3 §3.3) — the
   *  page title moved to the main column's header. */
  page: "workspace" | "live" | "drafts";
  onShowLive: () => void;
  onShowDrafts: () => void;
  /** Collapse the column: the toggle now lives in this column's title row,
   *  because the AppNav rail is gone (v3 §1.2, §3). */
  onToggleCollapsed: () => void;
  /** Currently applied theme ("light" | "dark") and quick toggle handler for
   *  the sun/moon icon button in the sidebar footer. */
  resolvedTheme?: "light" | "dark";
  onToggleTheme?: () => void;
  /** The footer's host word (v3 §3.5), App-supplied like the count below. */
  hostLabel: string;
  /** Trustworthy running-pocket count moved here from App unchanged; `null`
   *  when no lifecycle status is known, and the footer shows the host alone. */
  runningCount: number | null;
  /** Number of virtual CPU cores available to Podman (from `detect_runtime`),
   *  used to contextualize the sidebar CPU percentage tooltip. */
  cpuCores?: number | null;
  /** Logical CPU count on the host computer (from `detect_runtime`), used
   *  alongside `cpuCores` when Podman runs in a VM with fewer cores. */
  hostCpuCores?: number | null;
  /** Total RAM in bytes available to the active container engine(s), used to
   *  contextualize the sidebar Memory meter with a denominator and fill bar. */
  memoryLimitBytes?: number | null;
  /** Human-readable scope for `memoryLimitBytes` in the Memory tooltip (e.g.
   *  "Podman", "Docker", or "Podman + Docker"). */
  memoryLimitScope?: string | null;
  /** Whether the container runtime has settled to ready (`false` renders
   *  "Runtime not ready" instead of "Checking" for installed Pockets). */
  runtimeReady?: boolean;
  /** True while the initial runtime probe or automatic startup recovery poll
   *  is actively running; surfaces a compact spinner in the sidebar footer. */
  runtimeLoading?: boolean;
  /** Optional listener receiving the latest `resource_snapshot` from this
   *  column's existing poll so other views can reuse per-Pocket metrics
   *  without issuing duplicate native `podman stats` calls. */
  onResourceSnapshot?: (snapshot: ResourceSnapshot) => void;
  /** Optional Pockets app version / update check state surfaced in the
   *  sidebar footer so users see available updates and can open the modal. */
  appUpdate?: AppUpdateStatus | null;
  onOpenAppUpdate?: () => void;
  /** Optional background upstream update summaries keyed by project ID so
   *  Pockets with available upstream updates surface a quiet cue. */
  upstreamByProject?: Record<string, UpstreamSummary>;
}

/** Per-Pocket usage record returned by `resource_snapshot`. */
export interface PocketUsage {
  id: string;
  name: string;
  state: "running" | "stopped" | "unavailable";
  cpuPercent: number | null;
  memoryBytes: number | null;
  memoryLimitBytes?: number | null;
  engine?: "podman" | "docker";
}

/**
 * The exact part of the `resource_snapshot` reply the shell may read:
 * camelCase wire fields per `src-tauri/src/resource_monitor.rs`, where a
 * total is `null` whenever the sum could not be honestly computed.
 */
interface ResourceTotals {
  cpuPercent: number | null;
  memoryBytes: number | null;
}

export interface ResourceSnapshot {
  pockets?: PocketUsage[];
  totals?: ResourceTotals;
}

/** Same cadence as the ResourceMonitor's poll. */
const REFRESH_MS = 5000;

/** Row status: a dot + capitalized word (v2 §4) plus any honest
    extra detail the status record itself carried. */
interface StatusView {
  tone: PipTone;
  word: string;
  detail: string | null;
}

/**
 * The single honest status mapping (the v1 truth rules, re-worded for v2:
 * pip + capitalized word, never a text glyph). An unresolved or failed read
 * is rendered as such ("Checking", "Status unavailable") — the sidebar
 * never guesses a lifecycle state it did not receive, and the manifest's
 * container port and the status URL are never surfaced as a host address.
 */
function statusView(
  project: Project,
  entry: StatusEntry | undefined,
  building: boolean,
  runtimeReady: boolean,
): StatusView {
  if (building) {
    return { tone: "warn", word: "Building", detail: null };
  }
  if (project.phase === "draft") {
    return { tone: "stopped", word: "Draft", detail: null };
  }
  if (entry === undefined) {
    return runtimeReady
      ? { tone: "warn", word: "Checking", detail: null }
      : { tone: "warn", word: "Runtime not ready", detail: null };
  }
  if (entry.status === "loading") {
    return { tone: "warn", word: "Checking", detail: null };
  }
  if (entry.status === "error") {
    return {
      tone: "warn",
      word: "Status unavailable",
      detail: entry.message,
    };
  }
  if (entry.value.state === "running") {
    if (entry.value.ready) {
      return { tone: "ok", word: "Running", detail: null };
    }
    const rawDetail = entry.value.message?.trim() || "";
    const redundantRunningCopy =
      /^running\b/i.test(rawDetail) || /\bis running\.?$/i.test(rawDetail);
    return {
      tone: "warn",
      word: "Starting",
      detail: rawDetail && !redundantRunningCopy ? rawDetail : null,
    };
  }
  if (entry.value.state === "degraded") {
    return {
      tone: "warn",
      word: "Degraded",
      detail: entry.value.message || null,
    };
  }
  return { tone: "stopped", word: "Stopped", detail: null };
}

/** A number the backend actually measured; anything else renders nothing. */
function usableValue(value: number | null | undefined): number | null {
  return typeof value === "number" && Number.isFinite(value) && value >= 0
    ? value
    : null;
}

/** Positive integer core count, or `null` when unknown/unusable. */
function usableCoreCount(value: number | null | undefined): number | null {
  return typeof value === "number" && Number.isInteger(value) && value >= 1
    ? value
    : null;
}

/**
 * Plain-language tooltip explaining the sidebar CPU percentage and how many
 * cores the container runtime (and host) have available.
 */
function cpuTooltipCopy(
  rawCpu: number,
  podmanCores: number | null,
  hostCores: number | null,
): { scale: string; capacity: string } {
  if (podmanCores !== null && hostCores !== null && podmanCores < hostCores) {
    return {
      scale: `Share of ${podmanCores} available cores (${formatCoreUsage(rawCpu)} / ${podmanCores} cores).`,
      capacity: `Runtime uses ${podmanCores} of ${hostCores} host cores (${formatPercent(rawCpu / podmanCores)} of runtime, ${formatPercent(rawCpu / hostCores)} of host).`,
    };
  }
  if (podmanCores !== null) {
    return {
      scale:
        podmanCores === 1
          ? "Share of 1 available core (100% = 1 full core)."
          : `Share of ${podmanCores} available cores (${formatCoreUsage(rawCpu)} / ${podmanCores} cores).`,
      capacity:
        podmanCores === 1
          ? "1 core available to the container runtime."
          : `${podmanCores} cores available (${formatPercent(rawCpu)} of 1 core).`,
    };
  }
  if (hostCores !== null) {
    return {
      scale: "Percentage of 1 core (100% = 1 full core).",
      capacity:
        hostCores === 1
          ? "1 core on this computer."
          : `${hostCores} cores on this computer.`,
    };
  }
  return {
    scale: "Percentage of 1 core (100% = 1 full core).",
    capacity: "Multi-core workloads can exceed 100%.",
  };
}

/** The CPU bar's fill: the real percentage, clamped to the bar's geometry
    — a multi-core total prints its number, the track only holds 100%. */
function barWidth(value: number): number {
  return Math.min(100, Math.max(0, Math.round(value * 10) / 10));
}

/**
 * The 248px pockets column of the v3 shell (pockets-design-update-v3.md §3):
 * a shared `TitleBar` row (sidebar toggle leading, New pocket trailing — the
 * 40px body button is gone), the two management section rows that replace
 * the deleted AppNav rail, the static "Pockets" label over one two-line
 * button per pocket, and a footer carrying the host label plus the
 * trustworthy running count and, inside Tauri with a real sample, the
 * honest resource meters. All management (build, start, stop, delete,
 * settings) stays in CreationPanel. The column never collapses onto the
 * chat: the title row's toggle hides it outright.
 */
export default function PocketSidebar({
  catalog,
  selectedProjectId,
  onSelectProject,
  onNewPocket,
  page,
  onShowLive,
  onShowDrafts,
  onToggleCollapsed,
  resolvedTheme,
  onToggleTheme,
  hostLabel,
  runningCount,
  cpuCores,
  hostCpuCores,
  memoryLimitBytes,
  memoryLimitScope = null,
  runtimeReady = true,
  runtimeLoading = false,
  onResourceSnapshot,
  appUpdate,
  onOpenAppUpdate,
  upstreamByProject,
}: PocketSidebarProps) {
  const [totals, setTotals] = useState<ResourceTotals | null>(null);
  const onSnapshotRef = useRef(onResourceSnapshot);
  useEffect(() => {
    onSnapshotRef.current = onResourceSnapshot;
  });
  const projects = catalog.projects;
  const total = projects.length;

  // The same Tauri test App uses: outside the native webview there is no
  // `resource_snapshot` command, so no request is made and the meters do not
  // render at all — no zeros, no spinner that can never finish.
  const inTauri = true;

  useEffect(() => {
    if (!inTauri) return;
    // Self-rescheduling poll with one request in flight, same as the
    // ResourceMonitor: the next sample is armed in the previous reply's
    // finally, polling pauses while the page is hidden and stops for good
    // on unmount. A failed read stays invisible — with no trustworthy
    // sample the meters simply stay absent; a previous real sample stays.
    let active = true;
    let timer: number | null = null;
    let inFlight = false;

    const schedule = () => {
      if (timer !== null) {
        window.clearTimeout(timer);
        timer = null;
      }
      if (document.visibilityState === "hidden") return;
      timer = window.setTimeout(() => void sample(), REFRESH_MS);
    };

    const sample = async () => {
      if (!active || inFlight || document.visibilityState === "hidden") {
        return;
      }
      inFlight = true;
      try {
        const value = await invoke<ResourceSnapshot>("resource_snapshot");
        if (active) {
          setTotals(value.totals ?? null);
          onSnapshotRef.current?.(value);
        }
      } catch {
        // Deliberately silent: the meters show nothing rather than a value
        // that was not measured.
      } finally {
        inFlight = false;
        if (active) schedule();
      }
    };

    const onVisibility = () => {
      if (document.visibilityState === "hidden") {
        if (timer !== null) {
          window.clearTimeout(timer);
          timer = null;
        }
      } else {
        void sample();
      }
    };

    document.addEventListener("visibilitychange", onVisibility);
    void sample();

    return () => {
      active = false;
      if (timer !== null) window.clearTimeout(timer);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [inTauri]);

  const rawCpu = usableValue(totals?.cpuPercent);
  const memory = usableValue(totals?.memoryBytes);
  const podmanCores = usableCoreCount(cpuCores);
  const hostCores = usableCoreCount(hostCpuCores);
  const cpu = rawCpu !== null ? normalizeCpuPercent(rawCpu, podmanCores) : null;
  const cpuTooltip =
    rawCpu !== null ? cpuTooltipCopy(rawCpu, podmanCores, hostCores) : null;

  // Section-row counts (v3 §3.1): a plain tally of the persisted `phase`
  // over the same catalog the list renders — two honest numbers from the
  // records themselves, no second data source to drift from.
  const liveCount = projects.filter((p) => p.phase === "installed").length;
  const draftCount = projects.filter((p) => p.phase === "draft").length;

  // Lineage grouping from persisted `editedFrom` only (see
  // projectLineage.ts): an installed parent carries its imported drafts as
  // children; everything else renders exactly as a flat row. Running pockets
  // always sort to the top while preserving catalog order within each group.
  const isRunningProject = (project: Project): boolean => {
    if (project.phase !== "installed") return false;
    const entry = catalog.statuses[project.id];
    return entry?.status === "ready" && entry.value.state === "running";
  };
  const groups = groupByLineage(projects).sort((a, b) => {
    const aRunning = isRunningProject(a.project) ? 0 : 1;
    const bRunning = isRunningProject(b.project) ? 0 : 1;
    return aRunning - bRunning;
  });

  // Which parents have their drafts shown. Unset means "follow the
  // selection": a group opens by itself while one of its drafts is the
  // selected pocket, and stays folded otherwise.
  const [openGroups, setOpenGroups] = useState<Record<string, boolean>>({});
  const listScrollRef = useScrollFade<HTMLUListElement>([
    projects.length,
    openGroups,
  ]);

  const displayName = (project: Project) => {
    const name = project.manifest.metadata.name.trim();
    return name === "" ? project.id : name;
  };

  // The two-line row button for one pocket, shared by top-level rows and
  // lineage children so both carry identical markup, names and
  // `aria-current` behavior — the only difference is where the row sits.
  const rowButton = (
    project: Project,
    options: { label?: string; draftCount?: number } = {},
  ) => {
    const selected = project.id === selectedProjectId;
    const entry = catalog.statuses[project.id];
    const isBuilding = catalog.buildingProjectId === project.id;
    const view = statusView(project, entry, isBuilding, runtimeReady);
    const name = project.manifest.metadata.name.trim();
    const upstream = upstreamByProject?.[project.id];
    const hasUpstreamUpdate =
      upstream?.state === "updateAvailable" || upstream?.state === "diverged";
    const showLocalUpdate = !isBuilding && hasLocalUpdate(project);
    const hasUpdateBlocker =
      !isBuilding &&
      project.phase === "installed" &&
      project.readyToBuild === false;
    const blockerTitle = hasUpdateBlocker
      ? project.buildBlockers && project.buildBlockers.length > 0
        ? `Update blocked: ${project.buildBlockers[0]}`
        : "Update blocked by linked folder validation errors"
      : undefined;
    const upstreamTitle = hasUpstreamUpdate
      ? upstream.upstreamVersion
        ? `Upstream update available (${formatVersionTag(upstream.upstreamVersion)})`
        : upstream.state === "diverged"
          ? "Upstream update available (local changes)"
          : upstream.sourceUpdates && upstream.sourceUpdates > 0
            ? `Upstream update available (${upstream.sourceUpdates} tracked ${upstream.sourceUpdates === 1 ? "repo has" : "repos have"} updates)`
            : upstream.behind > 0
              ? `Upstream update available (${upstream.behind} new ${upstream.behind === 1 ? "commit" : "commits"})`
              : "Upstream update available"
      : undefined;
    const localTitle = showLocalUpdate
      ? project.unsyncedChanges === true
        ? "Local update ready (unsynced folder changes)"
        : project.imageUpdatePending === true
          ? "Local update ready (image version changed)"
          : "Local update ready (saved source changes)"
      : undefined;
    const updateCue = catalog.queuedProjectIds?.includes(project.id)
      ? {
          label: "· queued",
          toneClass: "pocket-sidebar-update--local",
          title: "Waiting for another Pocket to finish updating",
        }
      : hasUpdateBlocker
        ? {
            label: "· update blocked",
            toneClass: "pocket-sidebar-update--local",
            title: blockerTitle,
          }
        : showLocalUpdate && hasUpstreamUpdate
          ? {
              label: "· local & upstream",
              toneClass: "pocket-sidebar-update--local",
              title: `${localTitle} · ${upstreamTitle}`,
            }
          : showLocalUpdate
            ? {
                label: "· local update",
                toneClass: "pocket-sidebar-update--local",
                title: localTitle,
              }
            : hasUpstreamUpdate
              ? {
                  label: "· upstream update",
                  toneClass: "pocket-sidebar-update--upstream",
                  title: upstreamTitle,
                }
              : null;
    return (
      <button
        type="button"
        className="pocket-sidebar-item"
        aria-current={selected ? "true" : undefined}
        onClick={() => onSelectProject(project.id)}
      >
        <ProjectLogo
          project={project}
          running={entry?.status === "ready" && entry.value.state === "running"}
        />
        <span className="pocket-sidebar-name">
          {options.label ?? (name === "" ? project.id : name)}
        </span>
        <span className="pocket-sidebar-state" title={view.detail ?? undefined}>
          <StatusPip tone={view.tone} word={view.word} />
          {view.detail !== null && (
            <span className="pocket-sidebar-detail">{`· ${view.detail}`}</span>
          )}
          {updateCue !== null && (
            <span
              className={`pocket-sidebar-update ${updateCue.toneClass}`}
              title={updateCue.title}
            >
              {updateCue.label}
            </span>
          )}
          {options.draftCount !== undefined && (
            <span className="pocket-sidebar-detail">
              {`· ${options.draftCount} ${options.draftCount === 1 ? "draft" : "drafts"}`}
            </span>
          )}
        </span>
      </button>
    );
  };

  // One top-level section row: icon, label and optional count on a single
  // line, styled like a pocket row so section rows and pocket rows read as
  // the same row type. `aria-current="page"` marks the open page.
  const sectionRow = (
    label: string,
    icon: ReactNode,
    count: number | null,
    current: boolean,
    onClick: () => void,
    shortcutTitle?: string,
  ) => (
    <button
      type="button"
      className="pocket-sidebar-section"
      aria-current={current ? "page" : undefined}
      title={shortcutTitle}
      onClick={onClick}
    >
      {icon}
      <span className="pocket-sidebar-section-label">{label}</span>
      {count !== null && (
        <span className="pocket-sidebar-section-count">{count}</span>
      )}
    </button>
  );

  return (
    <nav
      className="pocket-sidebar"
      aria-label="Pockets"
      data-testid="pocket-sidebar"
      data-loading={String(catalog.loading)}
    >
      {/* This column is only mounted while the sidebar is open, so it is
          then the window's leftmost column and its row reserves the
          traffic lights (v3 §1.5). The §3 Search control is deliberately
          omitted: no search feature exists, and an icon that opens nothing
          is a lie. */}
      <TitleBar
        ariaLabel="Sidebar"
        className="pocket-sidebar-titlebar"
        reserveTrafficLights
        leading={
          <IconButton
            label="Toggle sidebar"
            title="Toggle sidebar ⌘B"
            pressed
            onClick={onToggleCollapsed}
          >
            <IconPanelLeft />
          </IconButton>
        }
        title={
          <span className="pocket-sidebar-brand">
            <span className="pocket-sidebar-brand-name">Pockets</span>
          </span>
        }
      />

      <div className="pocket-sidebar-body">
        {sectionRow(
          "New pocket",
          <IconPlus />,
          null,
          page === "workspace" && selectedProjectId === null,
          onNewPocket,
          "New pocket ⌘N",
        )}
        {sectionRow(
          "Live pockets",
          <IconGrid />,
          liveCount,
          page === "live",
          onShowLive,
          "Live pockets ⌘2",
        )}
        {sectionRow(
          "Drafts",
          <IconDraft />,
          draftCount,
          page === "drafts",
          onShowDrafts,
          "Drafts ⌘3",
        )}

        <div className="pocket-sidebar-divider" aria-hidden="true" />

        <ul ref={listScrollRef} className="pocket-sidebar-list scroll-fade">
          {catalog.error !== null && (
            <li className="pocket-sidebar-note pocket-sidebar-tone-warn">
              {`Could not load pockets: ${catalog.error}`}
            </li>
          )}
          {catalog.error === null && total === 0 && (
            <li className="pocket-sidebar-note">
              {catalog.loading ? (
                <>
                  <Spinner />
                  {"Loading pockets…"}
                </>
              ) : (
                "None yet — create or link a pocket"
              )}
            </li>
          )}
          {groups.map(({ project, drafts }) =>
            drafts.length === 0 ? (
              <li key={project.id}>{rowButton(project)}</li>
            ) : (
              // A parent with lineage drafts: the wrapper `<li>` is the
              // nesting marker (and the CSS indent hook), the nested `<ul>`
              // holds only the recorded children. No invented status word
              // marks the relationship — placement is the whole claim, and
              // it exists only because native persisted `editedFrom`.
              //
              // The drafts fold under the parent: the parent row says how
              // many there are, and a chevron beside it shows them. Each
              // child keeps its own name when it was renamed; one that
              // still carries the parent's name reads "Edited copy" (and a
              // number when there are several) instead of repeating it.
              <GroupRows
                key={project.id}
                parent={project}
                drafts={drafts}
                open={
                  openGroups[project.id] ??
                  drafts.some((draft) => draft.id === selectedProjectId)
                }
                onToggle={(open) =>
                  setOpenGroups((current) => ({
                    ...current,
                    [project.id]: open,
                  }))
                }
                parentName={displayName(project)}
                childLabel={(draft, index) =>
                  displayName(draft) === displayName(project)
                    ? drafts.length === 1
                      ? "Edited copy"
                      : `Edited copy ${index + 1}`
                    : displayName(draft)
                }
                rowButton={rowButton}
              />
            ),
          )}
        </ul>
      </div>

      {/* The host row (§3.5) is static, App-supplied text plus the one
          trustworthy count moved from App unchanged, so it renders whenever
          the column does. What stays honest-only is the meters block below:
          the CPU and Memory meters can show nothing but `resource_snapshot`
          totals — no storage meter and no host disk percentage (the backend
          deliberately samples no host data, resource_monitor.rs); a memory
          percentage and bar only when App supplies the engine's real memory
          limit as the denominator (otherwise absolute bytes only); and no
          ":port" text anywhere — manifest.rs
          documents that a manifest never supplies a host port. Without a
          trustworthy sample (or outside Tauri) the meters stay absent. */}
      <div className="pocket-sidebar-footer">
        <div className="pocket-sidebar-host">
          <span className="pocket-sidebar-host-label">{hostLabel}</span>
          {/* Background re-checks keep the last known count on screen; the
              quiet pulse only shows while there is nothing to show yet (or
              the runtime itself is starting). */}
          {runtimeLoading &&
          (runningCount === null || runtimeReady === false) ? (
            <span
              className="pocket-sidebar-host-loading"
              role="status"
              aria-label={
                runtimeReady === false
                  ? "Starting runtime…"
                  : "Checking runtime…"
              }
            >
              <span className="working-dot" aria-hidden="true" />
              {runtimeReady === false ? "Starting…" : "Checking…"}
            </span>
          ) : runningCount !== null && runningCount > 0 ? (
            <StatusPip tone="ok" word={`${runningCount} running`} />
          ) : runningCount === 0 ? (
            <span className="status-line-item">0 running</span>
          ) : null}
        </div>

        {inTauri && (cpu !== null || memory !== null) && (
          <div className="pocket-sidebar-meters">
            {cpu !== null && cpuTooltip !== null && (
              <div
                className="pocket-sidebar-meter pocket-sidebar-meter-cpu"
                tabIndex={0}
                aria-describedby="pocket-sidebar-cpu-tooltip"
              >
                <div className="pocket-sidebar-meter-row">
                  <span className="pocket-sidebar-meter-label">CPU</span>
                  <span className="pocket-sidebar-meter-value">
                    {formatPercent(cpu)}
                  </span>
                </div>
                <div className="pocket-sidebar-meter-bar" aria-hidden="true">
                  <span
                    className="pocket-sidebar-meter-fill"
                    style={{ width: `${barWidth(cpu)}%` }}
                  />
                </div>
                <div
                  id="pocket-sidebar-cpu-tooltip"
                  role="tooltip"
                  className="pocket-sidebar-tooltip"
                >
                  <span>{cpuTooltip.scale}</span>
                  <span className="pocket-sidebar-tooltip-detail">
                    {cpuTooltip.capacity}
                  </span>
                </div>
              </div>
            )}
            {memory !== null &&
              (() => {
                const totalMem =
                  typeof memoryLimitBytes === "number" &&
                  Number.isFinite(memoryLimitBytes) &&
                  memoryLimitBytes > 0
                    ? memoryLimitBytes
                    : null;
                const memPercent =
                  totalMem !== null ? (memory / totalMem) * 100 : null;
                return (
                  <div
                    className={
                      totalMem !== null
                        ? "pocket-sidebar-meter pocket-sidebar-meter-memory"
                        : "pocket-sidebar-meter"
                    }
                    tabIndex={totalMem !== null ? 0 : undefined}
                    aria-describedby={
                      totalMem !== null
                        ? "pocket-sidebar-memory-tooltip"
                        : undefined
                    }
                  >
                    <div className="pocket-sidebar-meter-row">
                      <span className="pocket-sidebar-meter-label">Memory</span>
                      <span className="pocket-sidebar-meter-value">
                        {memPercent !== null
                          ? formatPercent(memPercent)
                          : formatBytes(memory)}
                      </span>
                    </div>
                    {memPercent !== null && totalMem !== null && (
                      <>
                        <div
                          className="pocket-sidebar-meter-bar"
                          aria-hidden="true"
                        >
                          <span
                            className="pocket-sidebar-meter-fill"
                            style={{ width: `${barWidth(memPercent)}%` }}
                          />
                        </div>
                        <span className="pocket-sidebar-meter-detail">
                          {`${formatBytes(memory)} / ${formatMemoryCap(totalMem)}`}
                        </span>
                      </>
                    )}
                    {totalMem !== null && memPercent !== null && (
                      <div
                        id="pocket-sidebar-memory-tooltip"
                        role="tooltip"
                        className="pocket-sidebar-tooltip"
                      >
                        <span>
                          {`${formatBytes(memory)} used by Pockets (${formatPercent(memPercent)}).`}
                        </span>
                        <span className="pocket-sidebar-tooltip-detail">
                          {`${formatMemoryCap(totalMem)} total available to ${memoryLimitScope ?? "the container runtime"}.`}
                        </span>
                      </div>
                    )}
                  </div>
                );
              })()}
          </div>
        )}

        {((appUpdate && onOpenAppUpdate) || onToggleTheme) && (
          <div className="pocket-sidebar-bottom">
            {appUpdate && onOpenAppUpdate && (
              <button
                type="button"
                className="pocket-sidebar-version"
                data-update={appUpdate.updateAvailable ? "true" : undefined}
                data-version-state={
                  !appUpdate.updateAvailable && !appUpdate.error
                    ? "current"
                    : "update"
                }
                aria-label={
                  appUpdate.updateAvailable && appUpdate.latestVersion
                    ? `Pockets v${appUpdate.currentVersion} — update to v${appUpdate.latestVersion} available`
                    : `Pockets v${appUpdate.currentVersion} — check for updates`
                }
                title={
                  appUpdate.updateAvailable && appUpdate.latestVersion
                    ? `Update to v${appUpdate.latestVersion} available`
                    : "Check for Pockets updates"
                }
                onClick={onOpenAppUpdate}
              >
                <span className="pocket-sidebar-version-label">Version</span>
                <span className="pocket-sidebar-version-value">
                  {`v${appUpdate.currentVersion}`}
                  {appUpdate.updateAvailable && (
                    <span className="pocket-sidebar-version-badge">
                      (update)
                    </span>
                  )}
                </span>
              </button>
            )}
            {onToggleTheme && (
              <button
                type="button"
                className="pocket-sidebar-theme-toggle"
                aria-label={
                  resolvedTheme === "light"
                    ? "Switch to dark mode"
                    : "Switch to light mode"
                }
                title={
                  resolvedTheme === "light"
                    ? "Switch to dark mode"
                    : "Switch to light mode"
                }
                onClick={onToggleTheme}
              >
                {resolvedTheme === "light" ? (
                  <IconMoon size={14} />
                ) : (
                  <IconSun size={14} />
                )}
              </button>
            )}
          </div>
        )}
      </div>
    </nav>
  );
}

/** One installed parent with its lineage drafts folded beneath it. */
function GroupRows({
  parent,
  drafts,
  open,
  onToggle,
  parentName,
  childLabel,
  rowButton,
}: {
  parent: Project;
  drafts: Project[];
  open: boolean;
  onToggle: (open: boolean) => void;
  parentName: string;
  childLabel: (draft: Project, index: number) => string;
  rowButton: (
    project: Project,
    options?: { label?: string; draftCount?: number },
  ) => ReactNode;
}) {
  const listId = `pocket-sidebar-drafts-${parent.id}`;
  return (
    <li className="pocket-sidebar-group">
      <div className="pocket-sidebar-row">
        {rowButton(parent, { draftCount: drafts.length })}
        <button
          type="button"
          className="pocket-sidebar-disclosure"
          aria-expanded={open}
          aria-controls={listId}
          aria-label={`${open ? "Hide" : "Show"} drafts of ${parentName}`}
          title={open ? "Hide drafts" : "Show drafts"}
          onClick={() => onToggle(!open)}
        >
          <IconChevronDown size={14} />
        </button>
      </div>
      {open && (
        <ul id={listId} className="pocket-sidebar-children">
          {drafts.map((draft, index) => (
            <li key={draft.id}>
              {rowButton(draft, { label: childLabel(draft, index) })}
            </li>
          ))}
        </ul>
      )}
    </li>
  );
}
