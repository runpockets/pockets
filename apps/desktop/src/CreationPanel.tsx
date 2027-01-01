import {
  useCallback,
  useEffect,
  useRef,
  useState,
  type KeyboardEvent as ReactKeyboardEvent,
} from "react";
import { invoke, listen } from "./api";
import { LanShare, useLanShares } from "./LanShare";
import { createPortal } from "react-dom";
import RevisionHistory from "./RevisionHistory";
import UpstreamUpdates, {
  type UpstreamStatus,
  type UpstreamSummary,
} from "./UpstreamUpdates";
import Versions from "./Versions";
import { formatVersionTag } from "./formatVersion";
import {
  formatBytes,
  formatCoreUsage,
  formatMemoryCap,
  formatPercent,
  normalizeCpuPercent,
} from "./formatBytes";
import { useOverlay } from "./OverlayContext";
import type { PocketUsage } from "./PocketSidebar";
import { Spinner, type PipTone } from "./Status";
import {
  IconArrowUpRight,
  IconExternalLink,
  IconHardDrive,
  IconMemory,
  IconNetwork,
  IconPlus,
  IconReload,
  IconSearch,
} from "./Icons";
import { ProjectLogo } from "./PocketLogo";
import { FileIcon } from "./FileIcon";
import { InstalledRuntimeControls } from "./InstalledRuntimeControls";
import {
  evaluateStartMemoryWarning,
  type MemoryRuntimeOverview,
  type StartMemoryWarning,
} from "./memoryBudget";
import { MemoryWarningModal } from "./MemoryWarningModal";
import {
  describeSnapshot,
  PreUpdateSnapshots,
  type RestoreSnapshotResult,
  type SnapshotAttempt,
} from "./PreUpdateSnapshots";
import { describeRecovery, RecoverPocket } from "./RecoverPocket";
import {
  QrCodeSvg,
  type TailscaleReport,
  type TailscaleShare,
} from "./TailscaleShare";
import "./CreationPanel.css";
import "./LivePockets.css";

/** Per-volume disk usage inside one Pocket's managed container storage. */
export interface VolumeStorageUsage {
  name: string;
  label: string;
  bytes: number | null;
}

/** Disk footprint of one installed Pocket returned by `storage_snapshot`. */
export interface PocketStorageUsage {
  id: string;
  dataBytes: number | null;
  imageBytes: number | null;
  imageCount: number;
  backupsBytes: number;
  backupCount: number;
  totalBytes: number | null;
  volumes?: VolumeStorageUsage[];
}

/** Read-only storage snapshot returned by the native `storage_snapshot` command. */
export interface StorageSnapshot {
  sampledAtMs: number;
  pockets: PocketStorageUsage[];
  warnings: string[];
}

/** Source-controlled preview API declaration from `pocket.yaml`. */
export interface PreviewApi {
  host: string;
  name: string;
  purpose: string;
}

export interface RuntimeVariable {
  name: string;
  kind: "plain" | "secret";
  purpose: string;
  required?: boolean;
  autoGenerate?: boolean;
}

/** Manifest embedded in a persisted project record. */
export interface ProjectManifest {
  apiVersion?: string;
  metadata: {
    id: string;
    name: string;
    version: string;
    description: string;
  };
  runtime: {
    image: string;
    architectures: string[];
  };
  web: {
    port: number;
    healthcheck: string;
  };
  storage: {
    name: string;
    path: string;
  };
  previewApis?: PreviewApi[];
  runtimeVariables?: RuntimeVariable[];
  sources?: Record<
    string,
    {
      repo: string;
      branch?: string;
      commit?: string;
      tag?: string;
      buildArg?: string;
    }
  >;
  v2?: {
    compatibility?: {
      architectures?: string[];
      runtimePreference?: string;
      requiredRuntime?: string;
    };
    compose?: {
      file: string;
    };
  };
}

/**
 * Persisted project record returned by the native `list_projects` command,
 * by `import_project`, and by `build_project`. `containerfile` and `files`
 * describe the imported source snapshot, not the user's live folder.
 *
 * `manifest`, `sourceDigest` and `files` are the *editable working* source:
 * chat writes revise it in place. `installed` pins the *runtime* separately
 * — what is actually built and running. When `installed.sourceDigest` differs
 * from `sourceDigest`, the working source has pending changes and the card
 * offers Update (which rebuilds and replaces the same Pocket's installed
 * version; the data volume is never reverted). Legacy records built before
 * the pin exist without `installed`: their snapshot is assumed current until
 * native stamps a pin. `builtImageId` remains the legacy image mirror.
 */
export interface Project {
  id: string;
  developmentLinked?: boolean;
  /** True when the linked development folder on disk differs from Pockets'
   *  saved snapshot (and therefore from the current installed build). */
  unsyncedChanges?: boolean;
  imageUpdatePending?: boolean;
  /** True when the Pocket passes local validation and has no unadapted
   *  placeholder files blocking Build & start. */
  readyToBuild?: boolean;
  /** True when the live Containerfile (linked folder when available, else
   *  stored snapshot) still contains Pockets' unadapted placeholder header. */
  placeholderContainerfile?: boolean;
  /** Validation errors blocking Build & start when `readyToBuild` is false. */
  buildBlockers?: string[];
  /** Non-null when Live Preview is unsupported for this Pocket (e.g. Compose /
   *  v1alpha2, non-root-server.js stack, or package.json dependencies). */
  previewUnavailableReason?: string | null;
  /** Whether the most recent update saved a data snapshot first. */
  lastSnapshot?: SnapshotAttempt | null;
  manifest: ProjectManifest;
  phase: "draft" | "installed";
  /** Parent lineage, stamped natively only when this draft was imported as
   *  a copy of an installed/built pocket: that parent record's id. Absent
   *  on ordinary drafts, never present on installed records. */
  editedFrom?: string | null;
  builtImageId: string | null;
  /** The pinned installed runtime, or null/undefined on drafts and legacy
   *  records that predate the pin. */
  installed?: {
    imageId: string;
    manifest: ProjectManifest;
    sourceDigest: string;
    revisionId?: string | null;
    builtAtSeconds?: number | null;
  } | null;
  files: string[];
  totalBytes: number;
  containerfile: string;
  sourceDigest: string;
  networkMode?: "standard" | "offline";
  desiredRunning?: boolean;
  runtimeBinding?: {
    engine: "podman" | "docker";
    instanceId?: string | null;
    provider?: string | null;
    context?: string | null;
  } | null;
  memoryLimitBytes?: number | null;
  serviceMemoryLimits?: Record<string, number>;
  defaultMemoryLimitBytes?: number | null;
  defaultMemoryLimitMaxBytes?: number | null;
  defaultTotalMemoryLimitBytes?: number | null;
  serviceCount?: number | null;
  serviceDefaultMemoryLimits?: Record<string, number>;
}

/** True when a record has an installed runtime: the new `installed` pin or
 *  the legacy `builtImageId` mirror. Drafts have neither. */
export function isBuilt(project: Project): boolean {
  return project.installed != null || project.builtImageId !== null;
}

/**
 * True when the working source moved past the installed snapshot (chat
 * edited it since the last build/Update). A built record with no `installed`
 * pin is treated as current until the backend stamps one, so legacy fixtures
 * never show a phantom pending state. Unbuilt records are never "pending" —
 * their action is the first Build.
 */
function hasPendingChanges(project: Project): boolean {
  if (!isBuilt(project) || project.installed == null) return false;
  return project.installed.sourceDigest !== project.sourceDigest;
}

/**
 * True when an installed Pocket has local changes waiting to be applied via
 * Update: saved source edits since the last build, unsynced linked-folder
 * edits, or an image tag change in runtime settings.
 */
export function hasLocalUpdate(project: Project): boolean {
  if (!isBuilt(project)) return false;
  return (
    hasPendingChanges(project) ||
    project.unsyncedChanges === true ||
    project.imageUpdatePending === true
  );
}

/** The image the Pocket currently runs from: the pin first, legacy mirror
 *  as fallback. Null when nothing is built. */
function installedImageId(project: Project): string | null {
  return project.installed?.imageId ?? project.builtImageId;
}

interface PullProgress {
  image: string;
  service?: string | null;
  totalLayers?: number | null;
  startedLayers?: number;
  downloadedLayers: number;
  completedLayers: number;
  finalizing?: boolean;
  totalBytes?: number | null;
  downloadedBytes?: number | null;
  lastStatus?: string | null;
}

interface ImagePullEstimate {
  image: string;
  service?: string | null;
  cached: boolean;
  downloadBytes?: number | null;
  layerCount?: number | null;
}

interface ProjectPullEstimate {
  images: ImagePullEstimate[];
  uncachedCount: number;
  totalDownloadBytes?: number | null;
  complete: boolean;
}

/**
 * Build progress returned by the native `project_build_status` command. The
 * log is native-owned, already truncated when oversized, and rendered as
 * escaped text only.
 */
interface BuildStatus {
  state: "idle" | "running" | "succeeded" | "failed";
  log: string;
  truncated: boolean;
  error: string | null;
  step?: string | null;
  elapsedSecs?: number | null;
  pull?: PullProgress | null;
}

function formatElapsedSecs(secs: number): string {
  const whole = Math.max(0, Math.floor(secs));
  if (whole < 60) return `${whole}s`;
  const mins = Math.floor(whole / 60);
  const rem = whole % 60;
  return `${mins}m ${rem}s`;
}

function formatPullSummary(pull: PullProgress): string {
  const parts: string[] = [];
  if (typeof pull.totalBytes === "number" && pull.totalBytes > 0) {
    if (typeof pull.downloadedBytes === "number" && pull.downloadedBytes > 0) {
      parts.push(
        `${formatBytes(pull.downloadedBytes)} / ${formatBytes(pull.totalBytes)}`,
      );
    } else {
      parts.push(`~${formatBytes(pull.totalBytes)}`);
    }
  }
  const startedLayers = pull.startedLayers ?? 0;
  if (typeof pull.totalLayers === "number" && pull.totalLayers > 0) {
    if (pull.downloadedLayers > pull.completedLayers) {
      parts.push(
        `${pull.completedLayers}/${pull.totalLayers} layers complete (${pull.downloadedLayers} downloaded)`,
      );
    } else if (pull.completedLayers > 0 || startedLayers === 0) {
      parts.push(`${pull.completedLayers}/${pull.totalLayers} layers complete`);
    } else {
      parts.push(`Copying ${startedLayers}/${pull.totalLayers} layers`);
    }
  } else if (pull.completedLayers > 0) {
    parts.push(
      `${pull.completedLayers} ${pull.completedLayers === 1 ? "layer" : "layers"} copied`,
    );
  } else if (startedLayers > 0) {
    parts.push(
      `Copying ${startedLayers} ${startedLayers === 1 ? "layer" : "layers"}`,
    );
  }
  if (pull.finalizing) {
    parts.push("Finalizing image…");
  }
  if (parts.length > 0) {
    return parts.join(" · ");
  }
  return "Downloading image…";
}

/** Panel-local view state for the one build operation allowed at a time. */
interface ActiveBuild {
  id: string;
  running: boolean;
  status: BuildStatus | null;
  error: string | null;
  /** The snapshot result on record before this build, to spot a new one. */
  previousSnapshotId?: string;
}

function LiveUpdateProgress({ status }: { status: BuildStatus | null }) {
  const active = status?.state === "running";
  const pull = active ? status.pull : null;
  const phase =
    !status || status.state === "idle"
      ? "Preparing update…"
      : active
        ? "Updating…"
        : "Finishing update…";
  const detail = pull ? formatPullSummary(pull) : active && status.step;
  return (
    <LiveProgress
      phase={phase}
      elapsedSecs={status?.elapsedSecs}
      detail={detail}
      title={pull && detail ? `${pull.image} · ${detail}` : undefined}
    />
  );
}

/** Spinner, what is happening, how long it has taken, and one quiet detail. */
function LiveProgress({
  phase,
  elapsedSecs,
  detail,
  title,
}: {
  phase: string;
  elapsedSecs?: number | null;
  detail?: string | false | null;
  title?: string;
}) {
  return (
    <div className="live-update-progress">
      <Spinner />
      <span role="status">{phase}</span>
      {typeof elapsedSecs === "number" && (
        <span className="live-update-elapsed">
          {formatElapsedSecs(elapsedSecs)}
        </span>
      )}
      {detail && (
        <span className="live-update-detail" title={title ?? detail}>
          {detail}
        </span>
      )}
    </div>
  );
}

/** A backup being exported from this page. */
interface BackupRun {
  id: string;
  startedAt: number;
  /** The Pocket's status when it began: the copy itself stops the Pocket. */
  status: LoadState<PocketStatus> | undefined;
  cancelling: boolean;
}

function goesOffline(run: BackupRun): boolean {
  return !(
    run.status?.status === "ready" && run.status.value.state === "stopped"
  );
}

/** The engine reports no steps for a backup, so the time is counted here. */
function BackupProgress({ run, detail }: { run: BackupRun; detail?: string }) {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const timer = window.setInterval(() => setNow(Date.now()), 1000);
    return () => window.clearInterval(timer);
  }, []);
  return (
    <LiveProgress
      phase={run.cancelling ? "Cancelling backup…" : "Backing up…"}
      elapsedSecs={(now - run.startedAt) / 1000}
      detail={detail}
    />
  );
}

/** How a data action ended, shown on the Pocket it ran for. */
interface DataFeedback {
  tone: "ok" | "error";
  message: string;
  /** A finished backup names its file, so it stays until dismissed. */
  keep?: boolean;
}

function DataFeedbackNote({
  feedback,
  onDismiss,
}: {
  feedback: DataFeedback;
  onDismiss: () => void;
}) {
  if (feedback.tone === "ok" && !feedback.keep) {
    return (
      <p className="hint" role="status">
        {feedback.message}
      </p>
    );
  }
  const failed = feedback.tone === "error";
  return (
    <div className="error-row">
      <p
        className={failed ? "error" : "creation-backup-saved"}
        role={failed ? "alert" : "status"}
      >
        {feedback.message}
      </p>
      <button type="button" className="error-dismiss" onClick={onDismiss}>
        Dismiss
      </button>
    </div>
  );
}

/** A build waiting for the one build slot. */
interface QueuedBuild {
  project: Project;
  openAfter: boolean;
  withoutSnapshot: boolean;
}

const lowerFirst = (text: string) => text[0].toLowerCase() + text.slice(1);

function QueuedNotice({
  name,
  kind,
  waitingFor,
  onCancel,
}: {
  name: string;
  kind: "update" | "build";
  waitingFor: string | null;
  onCancel: () => void;
}) {
  const text = waitingFor
    ? `Queued · waiting for ${waitingFor} to finish`
    : "Queued";
  return (
    <div className="creation-queued">
      <span className="creation-queued-text" role="status" title={text}>
        {text}
      </span>
      <button
        type="button"
        aria-label={`Cancel queued ${kind} for ${name}`}
        onClick={onCancel}
      >
        Cancel
      </button>
    </div>
  );
}

export interface ServiceStatusView {
  name: string;
  state:
    | "running"
    | "starting"
    | "stopped"
    | "completed"
    | "unhealthy"
    | "restarting";
  health?: string | null;
  isEntrypoint: boolean;
}

/**
 * Lifecycle status returned by `project_status`, `start_project` and
 * `stop_project`. `url` is the installed Pocket's local site address.
 * Navigation goes through the native `open_project` command.
 */
export interface PocketStatus {
  state: "stopped" | "running" | "degraded";
  url: string | null;
  message: string;
  ready: boolean;
  tailscale?: TailscaleShare | null;
  services?: ServiceStatusView[];
}

type TailscaleReportState =
  | { status: "idle" }
  | { status: "loading" }
  | { status: "error"; message: string }
  | { status: "ready"; value: TailscaleReport };

/** User-initiated lifecycle operations; one across the panel at a time. */
type LifecycleOperation = "starting" | "opening" | "stopping" | "restarting";

const LIFECYCLE_LABELS: Record<LifecycleOperation, string> = {
  starting: "Starting…",
  opening: "Opening…",
  stopping: "Stopping…",
  restarting: "Restarting…",
};

/**
 * The same word with the Pocket's name inside it — `Starting Notes Pocket…` —
 * for the one panel-level line (see `panelLifecycle`). Derived from
 * {@link LIFECYCLE_LABELS} rather than a second list of words, so the card's
 * label and the panel's line can never drift apart.
 */
function namedLifecycle(operation: LifecycleOperation, name: string): string {
  return `${LIFECYCLE_LABELS[operation].replace(/…$/, "")} ${name}…`;
}

/** Why starting takes a moment, said once in one set of words: the card's
 *  per-card label and the panel-level line both append it. */
const STARTING_NOTE =
  " — waiting for the Pocket's HTTP health check, which can take about 30 seconds.";

export type LoadState<T> =
  | { status: "loading" }
  | { status: "error"; message: string }
  | { status: "ready"; value: T };

/**
 * Truthful catalog snapshot published through `onCatalogChange` whenever the
 * panel's catalog state moves. Nothing here is invented: `projects` is the
 * latest `list_projects` result (empty while loading or on error), `statuses`
 * only holds entries for projects that exist and have been built (drafts
 * never have one), `buildingProjectId` is the id of the one running build,
 * and `loading`/`error` mirror the list request itself. The panel owns the
 * data; consumers (the App's pocket-selection sidebar) only read this.
 */
export interface PocketCatalog {
  projects: Project[];
  statuses: Record<string, LoadState<PocketStatus>>;
  loading: boolean;
  error: string | null;
  buildingProjectId: string | null;
  /** Pockets waiting for their turn to build, in order. */
  queuedProjectIds?: string[];
}

function restoreMessage(result: RestoreSnapshotResult): string {
  const skipped = result.skippedVolumes;
  const notice = skipped?.length
    ? ` The current backup policy excluded ${skipped.join(", ")}. That data stayed unchanged.`
    : "";
  const undo = result.undoSaved
    ? " The data it replaced was saved, so you can undo this under Data snapshots."
    : "";
  return `Backup restored from ${result.fileName}.${notice}${undo} Start this Pocket to use the restored data.`;
}

function errorMessage(err: unknown): string {
  if (typeof err === "string") return err;
  if (err instanceof Error) return err.message;
  return "The request failed for an unknown reason.";
}

const FOCUSABLE_SELECTOR =
  'button:not(:disabled), [href], input:not(:disabled), select:not(:disabled), textarea:not(:disabled), [tabindex]:not([tabindex="-1"])';

/** Keeps Tab / Shift+Tab cycling inside an open modal dialog. */
function trapModalFocus(event: ReactKeyboardEvent<HTMLElement>) {
  if (event.key !== "Tab") return;
  const focusable = Array.from(
    event.currentTarget.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR),
  );
  if (focusable.length === 0) return;
  const first = focusable[0];
  const last = focusable[focusable.length - 1];
  if (event.shiftKey && document.activeElement === first) {
    event.preventDefault();
    last.focus();
  } else if (!event.shiftKey && document.activeElement === last) {
    event.preventDefault();
    first.focus();
  }
}

/** Shortens a content digest for display; the full value stays in storage. */
function shortDigest(digest: string): string {
  return digest.replace(/^sha256:/, "").slice(0, 12);
}

/** Shortens an image id for the technical-details line; the full id stays in
 *  native storage and a user can still copy it from there. */
function shortImageId(imageId: string): string {
  const bare = imageId.replace(/^sha256:/, "");
  return bare.length <= 12 ? bare : `${bare.slice(0, 12)}…`;
}

/**
 * The card caption for a stored capture: when the picture is from, at the
 * precision a glance needs ("Captured 3h ago", "Captured 18 Nov"). The full
 * moment rides on the element's `title` (see `formatCapturedFull`).
 * A capture stamped in the future (clock skew) reads as "just now".
 */
export function formatCapturedAt(capturedAt: number, now = Date.now()): string {
  const seconds = Math.max(0, Math.round((now - capturedAt) / 1000));
  if (seconds < 60) return "Captured just now";
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `Captured ${minutes} min ago`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `Captured ${hours}h ago`;
  if (hours < 48) return "Captured yesterday";
  const date = new Date(capturedAt);
  const sameYear = date.getFullYear() === new Date(now).getFullYear();
  return `Captured ${date.toLocaleDateString(undefined, {
    day: "numeric",
    month: "short",
    ...(sameYear ? {} : { year: "numeric" }),
  })}`;
}

/** The exact capture moment to the minute, for the tooltip and the
 *  enlarged view ("21 Nov 2026, 5:14 pm"). */
export function formatCapturedFull(capturedAt: number): string {
  return new Date(capturedAt).toLocaleString(undefined, {
    dateStyle: "medium",
    timeStyle: "short",
  });
}

/** CPU above this share of total available CPU is called out in amber next to the status. */
const HIGH_CPU_PERCENT = 50;

/** Share of a Pocket's memory limit at which its bar turns amber, then red. */
const HIGH_MEMORY_SHARE = 0.8;
const CRITICAL_MEMORY_SHARE = 0.95;

/** A Pocket address without the scheme: "pocket-x.localhost:18788". */
export function displayAddress(url: string): string {
  return url.replace(/^https?:\/\//, "").replace(/\/$/, "");
}

/** Splits an address so a tight card shortens the middle of the name and
 *  always shows the port: ["pillage-first-ask-questions", "-later.localhost:18805"]. */
export function splitAddress(address: string): [string, string] {
  const end = address.search(/\.localhost(:\d+)?$/);
  const cut = end < 0 ? address.length : Math.max(0, end - 6);
  return [address.slice(0, cut), address.slice(cut)];
}

function IconCopy() {
  return (
    <svg
      width="14"
      height="14"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="2"
      aria-hidden="true"
    >
      <rect x="9" y="9" width="11" height="11" />
      <path d="M5 15V4h11" />
    </svg>
  );
}

function IconCheckSmall() {
  return (
    <svg
      width="14"
      height="14"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="2.5"
      aria-hidden="true"
    >
      <path d="M5 12l5 5L19 7" />
    </svg>
  );
}

/** Three small squares: the card's ⋯ menu. */
function IconMore() {
  return (
    <svg
      width="16"
      height="16"
      viewBox="0 0 24 24"
      fill="currentColor"
      aria-hidden="true"
    >
      <rect x="4" y="11" width="3" height="3" />
      <rect x="10.5" y="11" width="3" height="3" />
      <rect x="17" y="11" width="3" height="3" />
    </svg>
  );
}

/** Formats the installed pin's real build timestamp (local date + time)
 *  for the meta row. */
export function formatBuiltDate(seconds: number): string {
  return new Date(seconds * 1000).toLocaleString(undefined, {
    dateStyle: "short",
    timeStyle: "short",
  });
}

/** The stored card thumbnail as `pocket_thumb` returns it: an inline PNG
 *  data URL plus the moment it was captured — native reads that from the
 *  stored file's own mtime, so it names when the picture is *from* and a
 *  thumb written minutes ago cannot claim to be now. */
interface ThumbInfo {
  dataUrl: string;
  capturedAt: number;
}

/** The card thumbnail frozen for the enlarge overlay. Opening the overlay
 *  is a view of one specific stored capture, so it carries that capture's
 *  bytes and timestamp rather than tracking the live `thumbs` map — if a
 *  refresh lands a newer capture while the overlay is open, the overlay
 *  keeps showing (and dating) the picture it was opened with. */
interface EnlargedCapture {
  projectId: string;
  name: string;
  dataUrl: string;
  capturedAt: number;
}

/** Only accepts what a card may render honestly: a PNG data URL (no other
 *  scheme ever lands in `src`, mirroring the CSP that already allows just
 *  `self` and `data:`) and a real timestamp. A missing thumb, a failed
 *  command, or a malformed answer all collapse to "no thumb", which draws
 *  no figure at all — absence is the only honest fallback. */
function isThumbInfo(value: unknown): value is ThumbInfo {
  if (typeof value !== "object" || value === null) return false;
  const thumb = value as ThumbInfo;
  return (
    typeof thumb.dataUrl === "string" &&
    thumb.dataUrl.startsWith("data:image/png;base64,") &&
    Number.isFinite(thumb.capturedAt) &&
    Number.isFinite(new Date(thumb.capturedAt).getTime())
  );
}

function measuredMemory(usage?: PocketUsage | null) {
  const bytes = usage?.memoryBytes;
  return usage?.state === "running" &&
    typeof bytes === "number" &&
    Number.isFinite(bytes) &&
    bytes >= 0
    ? bytes
    : null;
}

type LiveGroup = "running" | "other" | "stopped";

function liveGroup(
  entry: LoadState<PocketStatus> | undefined,
  runtimeReady: boolean,
): LiveGroup {
  if (!runtimeReady || entry?.status !== "ready") return "other";
  if (entry.value.state === "stopped") return "stopped";
  return entry.value.state === "running" && entry.value.ready
    ? "running"
    : "other";
}

export interface CreationPanelProps {
  /** Catalog search and bulk actions share the shell's title bar. */
  toolbarHost?: HTMLDivElement | null;
  runtimeReady: boolean;
  /**
   * Which management page this panel is: "live" lists the installed
   * records, "drafts" lists the draft records and closes the grid with the
   * dashed new-pocket cell. The two pages are separate routes with their
   * own AppNav entries; a record can only ever appear on the one its
   * persisted `phase` names, so the split shows no more and no less than
   * the catalog holds.
   */
  page: "live" | "drafts";
  /**
   * Receives a fresh {@link PocketCatalog} whenever the catalog state moves
   * (list load, lifecycle statuses, build start/finish). Published from an
   * effect, never during render, and only when the content actually changed,
   * so an unstable callback identity can never cause a loop.
   */
  onCatalogChange?: (catalog: PocketCatalog) => void;
  /**
   * When provided, every card renders a "Manage" action that calls this
   * with the card's project id (App switches the workspace onto that Pocket).
   */
  onSelectProject?: (id: string) => void;
  /**
   * When provided, the header's primary New pocket button and — on the
   * Drafts page — the dashed new-pocket cell both render; the cell stays
   * last even when the page holds no draft records (the grid keeps the
   * new-pocket cell, v2 §8). A new pocket becomes a draft, so the cell
   * belongs to the Drafts page only. These view actions call back without arguments and
   * never invoke native. Omit the prop and neither renders.
   */
  onNewPocket?: () => void;
  /**
   * Bump to refetch the catalog without remounting the panel — in-flight
   * builds, status polling and open dialogs survive. Used after chat-side
   * writes (a finished generation lands a new Draft) where a `key` remount
   * would destroy active state.
   */
  refreshKey?: number;
  /** Latest measured per-Pocket resource usage keyed by project id, fed from
   *  the shell's shared `resource_snapshot` poll. Absent entries render no
   *  metrics — never fabricated zeros. */
  usageByProject?: Record<string, PocketUsage>;
  /** Latest measured per-Pocket disk usage keyed by project id, fed from
   *  the shell's `storage_snapshot` poll. Absent entries stay hidden. */
  storageByProject?: Record<string, PocketStorageUsage>;
  /** True while a `storage_snapshot` refresh is in flight. */
  storageRefreshing?: boolean;
  /** Triggers a fresh `storage_snapshot` measurement (e.g. after data
   *  reset/restore or from the Data section's Refresh button). */
  onRefreshStorage?: () => void;
  /** Number of virtual CPU cores available to the container runtime, used to
   *  normalize per-Pocket CPU into a 0–100% share of total capacity. */
  cpuCores?: number | null;
  /** Detected container engines and memory capacities, used to warn before
   *  starting a Pocket whose memory budget exceeds available runtime RAM. */
  runtimeOverview?: MemoryRuntimeOverview | null;
  /** Called after the user resizes Podman VM memory from a pre-start warning. */
  onRuntimeOverviewUpdated?: (overview?: MemoryRuntimeOverview) => void;
  /** Background upstream update summaries keyed by project id so Pocket cards
   *  can surface an update icon when an upstream release or commit is waiting. */
  upstreamByProject?: Record<string, UpstreamSummary>;
  /** Called whenever a Pocket's UpstreamUpdates panel resolves a fresh status,
   *  keeping sidebar and card update cues immediately in sync. */
  onUpstreamStatusChange?: (projectId: string, status: UpstreamStatus) => void;
  workspace?: { project: Project; host: HTMLElement };
}

/**
 * A Pocket management page (pockets-design-update-v2.md §8), in a straight
 * Add → Build → Open line: import a source snapshot, build it with one
 * click (native packages it and records it as installed), then run the
 * managed Visit/Stop workflow. The `page` prop picks which half of the
 * catalog this route shows — "live" lists the installed records, "drafts"
 * lists the draft records and ends with the new-pocket cell — each in its
 * own responsive card grid in catalog order; search is intentionally not
 * shipped yet. With `onNewPocket` the header
 * gains its primary button and the Drafts grid always ends in the dashed
 * new-pocket cell. A draft whose persisted `editedFrom` names an installed
 * record in this catalog says so in one muted caption on its card ("Edited
 * from <parent name>"); nothing resolves, nothing is claimed. The
 * destructive delete keeps its typed-name confirmation for installed
 * pockets; a draft confirms with the Delete Pocket button alone. Update applies the
 * edited working source to the same Pocket's installed version (data is
 * never reverted); settings and uninstall remain out of scope by design.
 *
 * The panel is the single owner of catalog state and stays mounted while the
 * App hides its page; it publishes {@link PocketCatalog} snapshots through
 * `onCatalogChange` for the pocket-selection sidebar to read.
 */
export default function CreationPanel({
  toolbarHost,
  runtimeReady,
  page,
  onCatalogChange,
  onSelectProject,
  onNewPocket,
  refreshKey = 0,
  usageByProject,
  storageByProject,
  storageRefreshing = false,
  onRefreshStorage,
  cpuCores,
  runtimeOverview,
  onRuntimeOverviewUpdated,
  upstreamByProject,
  onUpstreamStatusChange,
  workspace,
}: CreationPanelProps) {
  const { setOverlay } = useOverlay();
  const [projects, setProjects] = useState<LoadState<Project[]>>({
    status: "loading",
  });
  const [filterQuery, setFilterQuery] = useState("");
  const [listing, setListing] = useState(true);
  const [activeBuild, setActiveBuild] = useState<ActiveBuild | null>(null);
  // Each card keeps its last result once another Pocket starts building.
  const [settledBuilds, setSettledBuilds] = useState<
    Record<string, ActiveBuild>
  >({});
  // A run lasts from its click until its follow-up work (refetch, chained
  // open) settles. The refs mirror the state so two clicks in one tick can
  // never start two runs.
  const [buildRun, setBuildRun] = useState<{ id: string; name: string } | null>(
    null,
  );
  const buildRunRef = useRef(false);
  const [buildQueue, setBuildQueue] = useState<QueuedBuild[]>([]);
  const buildQueueRef = useRef<QueuedBuild[]>([]);
  // Lifecycle status per built project, plus the one lifecycle operation
  // allowed across the panel at a time and its error.
  const [statuses, setStatuses] = useState<
    Record<string, LoadState<PocketStatus>>
  >({});
  // The pocket's display `name` rides along so the operation can be stated
  // in words even after its card has left this page — a fresh draft's card is
  // gone the moment its build promotes the record, and the chained start still
  // has to be said somewhere (see `panelLifecycle`).
  const [lifecycle, setLifecycle] = useState<{
    id: string;
    name: string;
    operation: LifecycleOperation;
    openAfterStart?: boolean;
  } | null>(null);
  const [lifecycleError, setLifecycleError] = useState<{
    id: string;
    /** Display name, carried for the panel-level line (see
     *  `panelLifecycleError`); it never crosses to native. */
    name: string;
    operation: LifecycleOperation;
    message: string;
    /** True when the failed operation is the chained open after this page's
     *  own successful build, which is the one case that may say the Pocket is
     *  already built and installed. */
    afterBuild?: boolean;
  } | null>(null);
  // Destructive delete with a confirmation whose strength follows the
  // persisted phase: an installed pocket follows the GitHub-repo pattern
  // (the exact name must be typed), a draft confirms with the Delete Pocket
  // button alone — the typed gate guards the pocket a user depends on, not
  // the drafts page's working material. The targeted record, what the user
  // has typed, and the state of the one delete allowed at a time. Opening
  // the modal invokes nothing — only an explicit confirm ever reaches native.
  const [deleteTarget, setDeleteTarget] = useState<Project | null>(null);
  const [deleteConfirm, setDeleteConfirm] = useState("");
  const [deleting, setDeleting] = useState(false);
  const [deleteError, setDeleteError] = useState<string | null>(null);
  const [resetTarget, setResetTarget] = useState<Project | null>(null);
  const [resetting, setResetting] = useState(false);
  const [resetError, setResetError] = useState<string | null>(null);
  const [restoreTarget, setRestoreTarget] = useState<Project | null>(null);
  const [restoringData, setRestoringData] = useState(false);
  const [restoreDataError, setRestoreDataError] = useState<string | null>(null);
  const [exportTarget, setExportTarget] = useState<{
    project: Project;
    whole: boolean;
  } | null>(null);
  const [skipSnapshotTarget, setSkipSnapshotTarget] = useState<Project | null>(
    null,
  );
  const skipSnapshotReturnFocusRef = useRef<HTMLElement | null>(null);
  const exportReturnFocusRef = useRef<HTMLElement | null>(null);
  const [backupRun, setBackupRun] = useState<BackupRun | null>(null);
  const exportingDataId = backupRun?.id ?? null;
  const [restoreCount, setRestoreCount] = useState(0);
  // Kept per Pocket, so one Pocket's result never hides another's.
  const [dataFeedback, setDataFeedback] = useState<
    Record<string, DataFeedback>
  >({});
  const showDataFeedback = useCallback(
    (id: string, feedback: DataFeedback | null) =>
      setDataFeedback((current) => {
        const { [id]: _previous, ...rest } = current;
        return feedback ? { ...rest, [id]: feedback } : rest;
      }),
    [],
  );
  const lan = useLanShares(
    projects.status === "ready" && projects.value.length > 0,
    lifecycle !== null,
  );
  const [tailscaleBusyId, setTailscaleBusyId] = useState<string | null>(null);
  const [tailscaleError, setTailscaleError] = useState<{
    id: string;
    message: string;
  } | null>(null);
  const [tailscaleReport, setTailscaleReport] = useState<TailscaleReportState>({
    status: "idle",
  });
  const [qrTarget, setQrTarget] = useState<{
    name: string;
    url: string;
  } | null>(null);
  const [qrCopied, setQrCopied] = useState(false);
  const [memoryWarning, setMemoryWarning] = useState<{
    warning: StartMemoryWarning;
    actionLabel: "start" | "build & start" | "restart";
    proceed: () => void;
    onCancel?: () => void;
  } | null>(null);
  const [stoppingAllIds, setStoppingAllIds] = useState<string[]>([]);
  const [stopAllError, setStopAllError] = useState<string | null>(null);
  // The confirmation's strength follows the record's persisted phase: only
  // an installed pocket pays the typed-name gate; a draft's confirmation is
  // satisfied by the Delete Pocket button alone. Read by the confirm guard
  // and the dialog alike, so the button can never unlock a gate that is not
  // being asked for.
  const deleteNeedsName =
    deleteTarget !== null && deleteTarget.phase !== "draft";
  // An unbuilt draft has never had a container or a data volume, so the
  // warning names only what actually dies with it: the record and its
  // snapshot. A legacy built draft keeps the full warning — it can own a
  // volume like any built Pocket.
  const deleteIsUnbuiltDraft =
    deleteTarget !== null &&
    deleteTarget.phase === "draft" &&
    !isBuilt(deleteTarget);

  // Monotonic run token: every new build (and unmount) invalidates the
  // previous run's in-flight status reads and settle handlers, so a late
  // response can never overwrite — or regress — fresher progress.
  const buildSeqRef = useRef(0);
  const buildTimerRef = useRef<number | null>(null);
  // Same idea for lifecycle statuses: bumped by every authoritative write and
  // bulk load so older bulk results cannot clobber fresher command results.
  // Kept per Pocket: a build and a Start or Stop can run side by side, and one
  // Pocket's result must not discard another's read.
  const statusSeqRef = useRef<Record<string, number>>({});

  const buildRunning = activeBuild?.running === true;
  const stoppingAll = stoppingAllIds.length > 0;
  const lifecycleRunning = lifecycle !== null || stoppingAll;
  // Blocks everything, builds included.
  const dataBusy =
    listing ||
    deleting ||
    resetting ||
    restoringData ||
    exportingDataId !== null ||
    tailscaleBusyId !== null;
  // Native keeps Start and Stop responsive during a build, so a build blocks
  // them only on the Pocket being built.
  const lifecycleBusy = dataBusy || lifecycleRunning;
  // Everything else (backups, settings, source changes, delete) also waits for
  // builds, including queued ones.
  const busy = lifecycleBusy || buildRunning || buildQueue.length > 0;

  // Lets a build's chained open wait for a Start or Stop on another Pocket.
  const lifecycleRunningRef = useRef(false);
  const lifecycleWaitersRef = useRef<(() => void)[]>([]);
  useEffect(() => {
    lifecycleRunningRef.current = lifecycleRunning;
    if (lifecycleRunning) return;
    for (const resume of lifecycleWaitersRef.current.splice(0)) resume();
  }, [lifecycleRunning]);

  const stopPolling = useCallback(() => {
    if (buildTimerRef.current !== null) {
      window.clearInterval(buildTimerRef.current);
      buildTimerRef.current = null;
    }
  }, []);

  // Card thumbnails keyed by project id; null means nothing honest to
  // show — never fetched, absent, failed, or malformed are all the same
  // quiet no-figure card. `pocket_thumb` is fire-safe and read-only, so
  // one batch per list load is enough: the caption carries the stored
  // file's own mtime, which keeps an older picture truthful until the
  // next capture replaces it.
  const [thumbs, setThumbs] = useState<Record<string, ThumbInfo | null>>({});
  // The capture currently enlarged in the overlay (see
  // `EnlargedCapture`), or null when no overlay is mounted. Display data
  // frozen at click time — closing is local state only, and nothing about
  // opening or closing ever talks to native.
  const [enlarged, setEnlarged] = useState<EnlargedCapture | null>(null);
  // Same monotonic-guard idiom as statuses: a superseded batch drops whole,
  // it never merges into (or regresses) fresher state.
  const thumbSeqRef = useRef(0);

  function pickFresherThumb(
    current: ThumbInfo | null | undefined,
    incoming: ThumbInfo | null,
  ): ThumbInfo | null {
    if (incoming === null) return null;
    if (current && current.capturedAt > incoming.capturedAt) return current;
    return incoming;
  }

  const loadThumbs = useCallback(async (list: Project[]) => {
    const seq = ++thumbSeqRef.current;
    // allSettled by design: one project's failed read must not blank the
    // thumbs the other reads returned, and a rejecting mock or command is
    // just that project's "no thumb".
    const settled = await Promise.allSettled(
      list.map((project) =>
        invoke<ThumbInfo | null>("pocket_thumb", { projectId: project.id }),
      ),
    );
    if (seq !== thumbSeqRef.current) return;
    setThumbs((prev) => {
      const next: Record<string, ThumbInfo | null> = {};
      settled.forEach((entry, index) => {
        const id = list[index].id;
        const value = entry.status === "fulfilled" ? entry.value : null;
        next[id] = pickFresherThumb(
          prev[id],
          isThumbInfo(value) ? value : null,
        );
      });
      return next;
    });
  }, []);

  // Live thumbnail push from native captures (start, visit, update, preview):
  // those captures run asynchronously after a command returns, so pushing the
  // stored file when it finishes updates cards immediately without polling.
  useEffect(() => {
    if (typeof window === "undefined" || !("__TAURI_INTERNALS__" in window)) {
      return;
    }
    let active = true;
    let unlisten: (() => void) | null = null;
    void listen<{ projectId?: unknown; thumb?: unknown }>(
      "pocket-thumb-updated",
      (event) => {
        if (!active) return;
        const projectId = event.payload?.projectId;
        const thumb = event.payload?.thumb;
        if (typeof projectId !== "string" || !isThumbInfo(thumb)) return;
        setThumbs((prev) => ({
          ...prev,
          [projectId]: pickFresherThumb(prev[projectId], thumb),
        }));
      },
    )
      .then((stop) => {
        if (active) unlisten = stop;
        else stop();
      })
      .catch(() => {
        // Advisory push only; catalog refreshes still read the stored thumb.
      });
    return () => {
      active = false;
      unlisten?.();
    };
  }, []);

  const listSeqRef = useRef(0);
  const listingSeqRef = useRef(0);

  const refresh = useCallback(
    async (silent = false) => {
      const seq = ++listSeqRef.current;
      // Tracked apart from `seq`: a silent refetch may supersede this one, and
      // must not leave the panel listing forever.
      const listingSeq = silent ? null : ++listingSeqRef.current;
      if (!silent) setListing(true);
      try {
        const value = await invoke<Project[]>("list_projects");
        if (listSeqRef.current !== seq) return;
        setProjects({ status: "ready", value });
        // Thumbs ride the catalog refresh: every path that re-reads the list
        // (mount, refreshKey, explicit Refresh, a finished build) re-reads
        // them too, so a fresh capture shows up without inventing its own
        // polling loop. Never awaited on — a slow thumb read must not hold
        // up the list that is already on screen.
        void loadThumbs(value);
      } catch (err) {
        if (listSeqRef.current !== seq) return;
        if (!silent) {
          setProjects({ status: "error", message: errorMessage(err) });
        }
      } finally {
        if (listingSeqRef.current === listingSeq) setListing(false);
      }
    },
    [loadThumbs],
  );

  // Only mounted inside the in-Tauri branch of App, so invoke always works.
  // Bumping `refreshKey` refetches in place — a remount is not needed for
  // chat-side writes to show up, so active builds and dialogs survive.
  useEffect(() => {
    void refresh();
  }, [refresh, refreshKey]);

  // Publish the catalog whenever its content moves. The callback lives
  // outside the dependency set (kept in a ref) and the effect short-circuits
  // on an unchanged content signature, so neither an unstable callback nor
  // the 1s build polling can publish duplicates or loop.
  const onCatalogChangeRef = useRef(onCatalogChange);
  useEffect(() => {
    onCatalogChangeRef.current = onCatalogChange;
  });
  const publishedSignatureRef = useRef<string | null>(null);
  useEffect(() => {
    const ready = projects.status === "ready" ? projects.value : [];
    // Truthful by construction: statuses only ship for projects that still
    // exist, so a deleted Pocket never lingers in the published view.
    const publishedStatuses: Record<string, LoadState<PocketStatus>> = {};
    for (const project of ready) {
      const entry = statuses[project.id];
      if (entry !== undefined) publishedStatuses[project.id] = entry;
    }
    const catalog: PocketCatalog = {
      projects: ready,
      statuses: publishedStatuses,
      loading: listing,
      error: projects.status === "error" ? projects.message : null,
      buildingProjectId: activeBuild?.running === true ? activeBuild.id : null,
      ...(buildQueue.length > 0 && {
        queuedProjectIds: buildQueue.map((entry) => entry.project.id),
      }),
    };
    const signature = JSON.stringify(catalog);
    if (signature === publishedSignatureRef.current) return;
    publishedSignatureRef.current = signature;
    onCatalogChangeRef.current?.(catalog);
  }, [projects, statuses, listing, activeBuild, buildQueue]);

  // Unmount: invalidate any in-flight build and stop the build-log interval.
  useEffect(
    () => () => {
      buildSeqRef.current += 1;
      stopPolling();
    },
    [stopPolling],
  );

  const bumpStatusSeq = useCallback((id: string) => {
    const seq = (statusSeqRef.current[id] ?? 0) + 1;
    statusSeqRef.current[id] = seq;
    return seq;
  }, []);

  /** Authoritative status write that invalidates older bulk reads. */
  const applyStatus = useCallback(
    (id: string, entry: LoadState<PocketStatus>) => {
      bumpStatusSeq(id);
      setStatuses((current) => ({ ...current, [id]: entry }));
    },
    [bumpStatusSeq],
  );

  const loadStatus = useCallback(
    async (id: string) => {
      try {
        const value = await invoke<PocketStatus>("project_status", { id });
        applyStatus(id, { status: "ready", value });
      } catch (err) {
        applyStatus(id, { status: "error", message: errorMessage(err) });
      }
    },
    [applyStatus],
  );

  /** Bulk status refresh for built projects; each record fails on its own. */
  const refreshStatuses = useCallback(
    async (ids: string[], silent = false) => {
      if (ids.length === 0) return;
      const seqs = ids.map(bumpStatusSeq);
      if (!silent) {
        setStatuses((current) => {
          const next = { ...current };
          for (const id of ids) next[id] = { status: "loading" };
          return next;
        });
      }
      const results = await Promise.allSettled(
        ids.map((id) => invoke<PocketStatus>("project_status", { id })),
      );
      // Skip any Pocket that a command result (or newer load) superseded.
      const fresh = ids.map(
        (id, index) => statusSeqRef.current[id] === seqs[index],
      );
      setStatuses((current) => {
        const next = { ...current };
        results.forEach((result, index) => {
          if (!fresh[index]) return;
          next[ids[index]] =
            result.status === "fulfilled"
              ? { status: "ready", value: result.value }
              : { status: "error", message: errorMessage(result.reason) };
        });
        return next;
      });
    },
    [bumpStatusSeq],
  );

  /**
   * Open as one action: `start_project` starts if needed and waits for the
   * HTTP health check, then `open_project` has native re-validate health and
   * open the system browser. The webview sends only the project ID.
   *
   * The one implementation behind both the card's Open button and the chained
   * open a fresh draft's Build and start runs, so the two paths cannot drift:
   * same commands, same busy/progress, same re-read on failure. `name` is
   * display data only — it lets the panel state the operation while this page
   * no longer renders the record as a card (see `panelLifecycle`) — and
   * `afterBuild` marks the chained case, the one place allowed to say the
   * Pocket is already built and installed.
   */
  const startAndOpen = useCallback(
    async (id: string, name: string, afterBuild = false) => {
      setLifecycle({ id, name, operation: "starting", openAfterStart: true });
      setLifecycleError(null);
      let operation: LifecycleOperation = "starting";
      try {
        const started = await invoke<PocketStatus>("start_project", { id });
        applyStatus(id, { status: "ready", value: started });
        operation = "opening";
        setLifecycle({ id, name, operation, openAfterStart: true });
        await invoke<void>("open_project", { id });
        setLifecycle(null);
        // Refetch the persisted record, then re-read the live status, so the
        // card reflects the native state of record after the round trip.
        await refresh();
        await refreshStatuses([id]);
      } catch (err) {
        setLifecycle(null);
        setLifecycleError({
          id,
          name,
          operation,
          message: errorMessage(err),
          afterBuild,
        });
        // Re-read the real status so a started-but-unhealthy Pocket can
        // still be stopped after a failed operation.
        await loadStatus(id);
      }
    },
    [applyStatus, loadStatus, refresh, refreshStatuses],
  );

  /**
   * Opens a Pocket that is already running and ready without flashing
   * `Starting…` or running a redundant `start_project` round trip. If native
   * reports the Pocket stopped or became unreachable since the last poll,
   * falls back to the full `startAndOpen` sequence so one click still opens it.
   */
  const openReadyProject = useCallback(
    async (id: string, name: string) => {
      setLifecycle({ id, name, operation: "opening", openAfterStart: true });
      setLifecycleError(null);
      try {
        await invoke<void>("open_project", { id });
        setLifecycle(null);
        // Refetch the persisted record, then re-read the live status, so the
        // card reflects the native state of record after the round trip.
        await refresh();
        await refreshStatuses([id]);
      } catch (err) {
        const message = errorMessage(err);
        if (/not reachable yet/i.test(message)) {
          await startAndOpen(id, name);
          return;
        }
        setLifecycle(null);
        setLifecycleError({
          id,
          name,
          operation: "opening",
          message,
          afterBuild: false,
        });
        await loadStatus(id);
      }
    },
    [loadStatus, refresh, refreshStatuses, startAndOpen],
  );

  const getOtherRunningContext = useCallback(() => {
    const allProjects =
      projects.status === "ready" ? projects.value : undefined;
    const runningIds: string[] = [];
    for (const [id, entry] of Object.entries(statuses)) {
      if (entry.status === "ready" && entry.value.state === "running") {
        runningIds.push(id);
      }
    }
    return { projects: allProjects, runningProjectIds: runningIds };
  }, [projects, statuses]);

  /**
   * The card's Visit / Open button: opens directly when the Pocket is already
   * running and ready, otherwise checks memory headroom and runs the
   * start-then-open sequence.
   */
  const handleOpen = useCallback(
    (project: Project) => {
      const entry = statuses[project.id];
      const alreadyReady =
        entry?.status === "ready" &&
        entry.value.state === "running" &&
        entry.value.ready === true;
      if (alreadyReady) {
        return openReadyProject(project.id, project.manifest.metadata.name);
      }
      const warning = evaluateStartMemoryWarning(
        project,
        runtimeOverview,
        usageByProject,
        undefined,
        getOtherRunningContext(),
      );
      if (warning) {
        setMemoryWarning({
          warning,
          actionLabel: "start",
          proceed: () => {
            setMemoryWarning(null);
            void startAndOpen(project.id, project.manifest.metadata.name);
          },
        });
        return;
      }
      return startAndOpen(project.id, project.manifest.metadata.name);
    },
    [
      getOtherRunningContext,
      openReadyProject,
      runtimeOverview,
      startAndOpen,
      statuses,
      usageByProject,
    ],
  );

  /** Starts a stopped Pocket without opening it in a browser tab. */
  const runStart = useCallback(
    async (project: Project) => {
      const id = project.id;
      setLifecycle({
        id,
        name: project.manifest.metadata.name,
        operation: "starting",
        openAfterStart: false,
      });
      setLifecycleError(null);
      try {
        const value = await invoke<PocketStatus>("start_project", { id });
        applyStatus(id, { status: "ready", value });
      } catch (err) {
        setLifecycleError({
          id,
          name: project.manifest.metadata.name,
          operation: "starting",
          message: errorMessage(err),
        });
        await loadStatus(id);
      } finally {
        setLifecycle(null);
      }
    },
    [applyStatus, loadStatus],
  );

  const handleStart = useCallback(
    (project: Project) => {
      const warning = evaluateStartMemoryWarning(
        project,
        runtimeOverview,
        usageByProject,
        undefined,
        getOtherRunningContext(),
      );
      if (warning) {
        setMemoryWarning({
          warning,
          actionLabel: "start",
          proceed: () => {
            setMemoryWarning(null);
            void runStart(project);
          },
        });
        return;
      }
      void runStart(project);
    },
    [getOtherRunningContext, runStart, runtimeOverview, usageByProject],
  );

  /**
   * Starts the one build operation allowed at a time — the same command
   * serves a fresh draft's Build and start and a built Pocket's Update. The
   * webview sends only the project id; native packages the current working
   * source with Podman, owns the build, and resolves with the persisted
   * installed record — a resolve is always a success and a rejection always a
   * failure. An Update replaces the same Pocket's installed image and its
   * pin; the data volume is untouched. Progress comes from independent 1s
   * `project_build_status` polling, not from this promise.
   *
   * `openAfter` is what makes a fresh draft one action instead of two: on
   * success it runs the same open sequence the card's Open button uses, so one
   * click builds, installs, starts and opens. Native build only installs, so
   * the start is this frontend chaining its own existing commands — ids still
   * the only thing that crosses. An Update passes false: applying a new
   * version to a Pocket the user is looking at must not hijack their browser.
   */
  const runBuild = useCallback(
    async (project: Project, openAfter: boolean, withoutSnapshot = false) => {
      const seq = ++buildSeqRef.current;
      stopPolling();
      setLifecycleError((current) =>
        current && current.id === project.id ? null : current,
      );
      setSettledBuilds(({ [project.id]: _retried, ...others }) => others);
      setActiveBuild({
        id: project.id,
        running: true,
        status: null,
        error: null,
        previousSnapshotId: project.lastSnapshot?.id,
      });

      // Only one status read is ever in flight, so responses arrive in order
      // and the displayed log cannot regress within a run.
      let inFlight = false;
      // Polling keeps running for as long as the build promise is pending.
      // Until this run has been seen idle or running, a terminal snapshot
      // may still be the previous run's status — native keeps it until the
      // new build actually starts — so it is neither displayed nor treated
      // as the end of polling. The settle-time one-shot read is what freezes
      // the final log.
      let observedActive = false;
      const poll = async () => {
        if (inFlight || seq !== buildSeqRef.current) return;
        inFlight = true;
        try {
          const status = await invoke<BuildStatus>("project_build_status", {
            id: project.id,
          });
          if (seq !== buildSeqRef.current) return;
          if (status.state === "idle" || status.state === "running") {
            observedActive = true;
          } else if (!observedActive) {
            // Stale terminal status from an earlier run: keep polling and
            // wait for this run's idle/running progress instead of showing
            // an old failure as if it were the new one.
            return;
          }
          // Ignore anything after the run settles so the final progress
          // stays final.
          setActiveBuild((current) =>
            current && current.id === project.id && current.running
              ? { ...current, status }
              : current,
          );
        } catch {
          // A transient status-read failure is not a build failure; the next
          // tick simply retries.
        } finally {
          inFlight = false;
        }
      };
      buildTimerRef.current = window.setInterval(() => void poll(), 1000);
      void poll();

      // Terminal helper: stop polling, take one last status read (freshest
      // log, never stale), then freeze the panel at that progress.
      const finish = async (error: string | null) => {
        stopPolling();
        if (seq !== buildSeqRef.current) return;
        let status: BuildStatus | null = null;
        try {
          status = await invoke<BuildStatus>("project_build_status", {
            id: project.id,
          });
        } catch {
          // Keep the last polled progress if the final read fails.
        }
        if (seq !== buildSeqRef.current) return;
        setActiveBuild((current) =>
          current && current.id === project.id
            ? {
                ...current,
                running: false,
                status: status ?? current.status,
                error,
              }
            : current,
        );
        setSettledBuilds((current) => ({
          ...current,
          [project.id]: {
            id: project.id,
            running: false,
            status,
            error,
            previousSnapshotId: project.lastSnapshot?.id,
          },
        }));
      };

      try {
        const builtProject = await invoke<Project>("build_project", {
          id: project.id,
          ...(withoutSnapshot && { withoutSnapshot }),
        });
        await finish(null);
        // The record is persisted as installed; refetch so the summary and
        // the catalog pages reflect the native state of record.
        if (seq === buildSeqRef.current) await refresh();
        // One action, one button: a fresh draft's click keeps going and opens
        // what it just installed. The refetch above already moved the record
        // to the installed page, so the shared sequence's own status writes
        // are what the Live card shows, and the panel-level line covers this
        // page in the meantime. A settled-or-superseded run never opens: a
        // failed build or a newer operation leaves the record where it is.
        if (openAfter && lifecycleRunningRef.current) {
          await new Promise<void>((resume) =>
            lifecycleWaitersRef.current.push(resume),
          );
        }
        if (openAfter && seq === buildSeqRef.current) {
          await startAndOpen(
            project.id,
            builtProject?.manifest?.metadata?.name ??
              project.manifest.metadata.name,
            true,
          );
        } else if (runtimeReady && seq === buildSeqRef.current) {
          // An Update does not change `builtKey`, so re-read the Pocket's
          // live container status explicitly in case the runtime state moved.
          await loadStatus(project.id);
        }
      } catch (err) {
        await finish(errorMessage(err));
        // A failed update may still have tried to save a snapshot.
        if (isBuilt(project) && seq === buildSeqRef.current) {
          await refresh(true);
        }
        if (isBuilt(project) && runtimeReady && seq === buildSeqRef.current) {
          await loadStatus(project.id);
        }
      }
    },
    [loadStatus, refresh, runtimeReady, startAndOpen, stopPolling],
  );

  const updateQueue = useCallback(
    (change: (queue: QueuedBuild[]) => QueuedBuild[]) => {
      buildQueueRef.current = change(buildQueueRef.current);
      setBuildQueue(buildQueueRef.current);
    },
    [],
  );

  const cancelQueuedBuild = useCallback(
    (id: string) =>
      updateQueue((queue) => queue.filter((entry) => entry.project.id !== id)),
    [updateQueue],
  );

  /** Holds the one build slot while `work` runs. */
  const withBuildSlot = useCallback(
    async (project: Project, work: () => Promise<void>) => {
      buildRunRef.current = true;
      setBuildRun({ id: project.id, name: project.manifest.metadata.name });
      try {
        await work();
      } finally {
        buildRunRef.current = false;
        setBuildRun(null);
      }
    },
    [],
  );

  /** Builds now, or queues behind the build that is already running. */
  const requestBuild = useCallback(
    (project: Project, openAfter: boolean, withoutSnapshot = false) => {
      if (buildRunRef.current || buildQueueRef.current.length > 0) {
        updateQueue((queue) =>
          queue.some((entry) => entry.project.id === project.id)
            ? queue
            : [...queue, { project, openAfter, withoutSnapshot }],
        );
        return;
      }
      void withBuildSlot(project, () =>
        runBuild(project, openAfter, withoutSnapshot),
      );
    },
    [runBuild, updateQueue, withBuildSlot],
  );

  /** Starts the queue's first build, unless it no longer applies. */
  const startQueuedBuild = useCallback(
    (entry: QueuedBuild) =>
      withBuildSlot(entry.project, async () => {
        const { id } = entry.project;
        const seq = buildSeqRef.current;
        let project: Project | undefined = entry.project;
        try {
          const latest = await invoke<Project[]>("list_projects");
          project = latest.find((candidate) => candidate.id === id);
        } catch {
          // Native validates the build again, so the queued record will do.
        }
        // Unmounted, or cancelled while re-reading.
        if (seq !== buildSeqRef.current) return;
        if (!buildQueueRef.current.includes(entry)) return;
        cancelQueuedBuild(id);
        if (
          project === undefined ||
          project.readyToBuild === false ||
          (isBuilt(project) &&
            !entry.withoutSnapshot &&
            !hasPendingChanges(project) &&
            project.unsyncedChanges !== true &&
            project.imageUpdatePending !== true)
        ) {
          // Deleted, blocked or already up to date: the card says which.
          await refresh(true);
          return;
        }
        await runBuild(
          project,
          entry.openAfter && !isBuilt(project),
          entry.withoutSnapshot,
        );
      }),
    [cancelQueuedBuild, refresh, runBuild, withBuildSlot],
  );

  // Advance the queue whenever the slot is free. It holds while something that
  // replaces or copies data is running or being confirmed, and while the next
  // Pocket is starting or stopping.
  const nextBuild = buildQueue[0];
  const queueHeld =
    !runtimeReady ||
    deleting ||
    resetting ||
    restoringData ||
    exportingDataId !== null ||
    deleteTarget !== null ||
    resetTarget !== null ||
    restoreTarget !== null ||
    exportTarget !== null ||
    (nextBuild !== undefined &&
      (lifecycle?.id === nextBuild.project.id ||
        stoppingAllIds.includes(nextBuild.project.id)));
  useEffect(() => {
    if (nextBuild === undefined || buildRun !== null || queueHeld) return;
    if (buildRunRef.current) return;
    void startQueuedBuild(nextBuild);
  }, [nextBuild, buildRun, queueHeld, startQueuedBuild]);

  const handleBuild = useCallback(
    (project: Project, openAfter: boolean) => {
      if (openAfter) {
        const warning = evaluateStartMemoryWarning(
          project,
          runtimeOverview,
          usageByProject,
          undefined,
          getOtherRunningContext(),
        );
        if (warning) {
          setMemoryWarning({
            warning,
            actionLabel: "build & start",
            proceed: () => {
              setMemoryWarning(null);
              requestBuild(project, true);
            },
          });
          return;
        }
      }
      requestBuild(project, openAfter);
    },
    [getOtherRunningContext, requestBuild, runtimeOverview, usageByProject],
  );

  const runRestart = useCallback(
    async (project: Project): Promise<boolean> => {
      const id = project.id;
      setLifecycle({
        id,
        name: project.manifest.metadata.name,
        operation: "restarting",
        openAfterStart: false,
      });
      setLifecycleError(null);
      try {
        const stopped = await invoke<PocketStatus>("stop_project", { id });
        applyStatus(id, { status: "ready", value: stopped });
        const started = await invoke<PocketStatus>("start_project", { id });
        applyStatus(id, { status: "ready", value: started });
        return true;
      } catch (err) {
        setLifecycleError({
          id,
          name: project.manifest.metadata.name,
          operation: "restarting",
          message: errorMessage(err),
        });
        await loadStatus(id);
        return false;
      } finally {
        setLifecycle(null);
      }
    },
    [applyStatus, loadStatus],
  );

  const handleRestart = useCallback(
    (project: Project): Promise<boolean> => {
      const warning = evaluateStartMemoryWarning(
        project,
        runtimeOverview,
        usageByProject,
        undefined,
        getOtherRunningContext(),
      );
      if (warning) {
        return new Promise<boolean>((resolve) => {
          setMemoryWarning({
            warning,
            actionLabel: "restart",
            onCancel: () => resolve(false),
            proceed: () => {
              setMemoryWarning(null);
              void runRestart(project).then(resolve);
            },
          });
        });
      }
      return runRestart(project);
    },
    [getOtherRunningContext, runRestart, runtimeOverview, usageByProject],
  );

  const handleStop = useCallback(
    async (project: Project) => {
      const id = project.id;
      setLifecycle({
        id,
        name: project.manifest.metadata.name,
        operation: "stopping",
      });
      setLifecycleError(null);
      try {
        const value = await invoke<PocketStatus>("stop_project", { id });
        applyStatus(id, { status: "ready", value });
      } catch (err) {
        setLifecycleError({
          id,
          name: project.manifest.metadata.name,
          operation: "stopping",
          message: errorMessage(err),
        });
        await loadStatus(id);
      } finally {
        setLifecycle(null);
      }
    },
    [applyStatus, loadStatus],
  );

  const deleteReturnFocusRef = useRef<HTMLElement | null>(null);
  const resetReturnFocusRef = useRef<HTMLElement | null>(null);
  const restoreReturnFocusRef = useRef<HTMLElement | null>(null);
  const enlargeReturnFocusRef = useRef<HTMLElement | null>(null);
  const qrReturnFocusRef = useRef<HTMLElement | null>(null);

  // Reset catalog search when switching between Live pockets and Drafts.
  useEffect(() => {
    setFilterQuery("");
  }, [page]);

  // Clear stale lifecycle errors as soon as the Pocket reaches the state the
  // user wanted (e.g. a "not reachable yet" error after Start/Open once polling
  // reports the Pocket running & ready, or a Stop error once it is stopped).
  useEffect(() => {
    if (!lifecycleError) return;
    const entry = statuses[lifecycleError.id];
    if (entry?.status !== "ready") return;
    const progressed =
      ((lifecycleError.operation === "starting" ||
        lifecycleError.operation === "opening" ||
        lifecycleError.operation === "restarting") &&
        entry.value.state === "running" &&
        entry.value.ready) ||
      (lifecycleError.operation === "stopping" &&
        entry.value.state === "stopped");
    if (progressed) {
      setLifecycleError(null);
    }
  }, [lifecycleError, statuses]);

  // Clear passing notes (e.g. "Backup export cancelled.") after a short delay.
  // Errors and finished backups stay until dismissed, so there is always time
  // to read and copy them.
  useEffect(() => {
    const passing = ([, feedback]: [string, DataFeedback]) =>
      feedback.tone === "ok" && !feedback.keep;
    if (!Object.entries(dataFeedback).some(passing)) return;
    const timer = window.setTimeout(() => {
      setDataFeedback((current) =>
        Object.fromEntries(
          Object.entries(current).filter((entry) => !passing(entry)),
        ),
      );
    }, 12_000);
    return () => window.clearTimeout(timer);
  }, [dataFeedback]);

  // Step the native preview pane aside while any modal dialog is open (e.g.,
  // deleting, restoring, resetting, or showing a Tailscale QR code).
  const modalOpen =
    deleteTarget !== null ||
    resetTarget !== null ||
    restoreTarget !== null ||
    exportTarget !== null ||
    skipSnapshotTarget !== null ||
    enlarged !== null ||
    qrTarget !== null;
  useEffect(() => {
    if (!modalOpen) return;
    setOverlay(true);
    return () => setOverlay(false);
  }, [modalOpen, setOverlay]);

  /**
   * Opens the delete confirmation. Nothing is invoked here: the destructive
   * command runs only after an explicit confirm — the typed Pocket name for
   * an installed record, the Delete Pocket button alone for a draft.
   */
  const handleAskDelete = useCallback((project: Project) => {
    deleteReturnFocusRef.current =
      document.activeElement instanceof HTMLElement
        ? document.activeElement
        : null;
    setDeleteTarget(project);
    setDeleteConfirm("");
    setDeleteError(null);
  }, []);

  /** Closes the confirmation — but never mid-delete, when native has already
   *  begun tearing the Pocket down and the outcome must be seen. */
  const handleCloseDelete = useCallback(() => {
    if (deleting) return;
    setDeleteTarget(null);
    setDeleteConfirm("");
    setDeleteError(null);
    const opener = deleteReturnFocusRef.current;
    deleteReturnFocusRef.current = null;
    if (opener && opener.isConnected) opener.focus();
  }, [deleting]);

  /**
   * Permanently deletes the confirmed Pocket. Only the id crosses to native,
   * which stops and removes the container, removes the data volume with all
   * the data the Pocket stored, and deletes the record and source snapshot.
   * A Pocket folder imported from elsewhere on the computer is never
   * touched — the snapshot inside Pockets is what dies here.
   */
  const handleConfirmDelete = useCallback(async () => {
    if (deleteTarget === null || deleting) return;
    if (
      deleteNeedsName &&
      deleteConfirm.trim() !== deleteTarget.manifest.metadata.name
    ) {
      return;
    }
    setDeleting(true);
    setDeleteError(null);
    try {
      await invoke("delete_project", { id: deleteTarget.id });
      setDeleteTarget(null);
      setDeleteConfirm("");
      // The card disappearing comes from the refetched list, never from an
      // optimistic splice: native is the only source of what exists.
      await refresh();
    } catch (err) {
      setDeleteError(errorMessage(err));
    } finally {
      setDeleting(false);
    }
  }, [deleteConfirm, deleteNeedsName, deleteTarget, deleting, refresh]);

  // Escape closes the confirmation like Cancel does; mid-delete, neither can
  // dismiss what is already happening natively.
  useEffect(() => {
    if (deleteTarget === null) return;
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape") handleCloseDelete();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [deleteTarget, handleCloseDelete]);

  const handleExportData = useCallback(
    async (project: Project, whole = false) => {
      setBackupRun({
        id: project.id,
        startedAt: Date.now(),
        status: statuses[project.id],
        cancelling: false,
      });
      showDataFeedback(project.id, null);
      try {
        const savedName = await invoke<string | null>("export_project_data", {
          id: project.id,
          ...(whole ? { contents: "whole" } : {}),
        });
        showDataFeedback(
          project.id,
          savedName === null
            ? { tone: "ok", message: "Backup export cancelled." }
            : {
                tone: "ok",
                keep: true,
                message: whole
                  ? `Whole Pocket saved to ${savedName}. It contains your secrets, so keep it somewhere private.`
                  : `Backup saved to ${savedName}.`,
              },
        );
      } catch (err) {
        showDataFeedback(project.id, {
          tone: "error",
          message: errorMessage(err),
        });
      } finally {
        // A read during the copy saw the Pocket stopped, so always ask again.
        await loadStatus(project.id);
        setBackupRun(null);
      }
    },
    [loadStatus, showDataFeedback, statuses],
  );

  const isStopped = (id: string) => {
    const status = statuses[id];
    return status?.status === "ready" && status.value.state === "stopped";
  };

  // Exporting stops the Pocket for the copy, so ask first unless it is known
  // to be stopped already. A whole-Pocket backup holds secrets: always ask.
  const handleAskExportData = useCallback(
    (project: Project, whole = false) => {
      const status = statuses[project.id];
      if (
        !whole &&
        status?.status === "ready" &&
        status.value.state === "stopped"
      ) {
        void handleExportData(project);
        return;
      }
      exportReturnFocusRef.current =
        document.activeElement instanceof HTMLElement
          ? document.activeElement
          : null;
      setExportTarget({ project, whole });
    },
    [handleExportData, statuses],
  );

  const handleCloseExportData = useCallback(() => {
    setExportTarget(null);
    const opener = exportReturnFocusRef.current;
    exportReturnFocusRef.current = null;
    if (opener && opener.isConnected) opener.focus();
  }, []);

  useEffect(() => {
    if (exportTarget === null) return;
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape") handleCloseExportData();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [exportTarget, handleCloseExportData]);

  const handleAskSkipSnapshot = useCallback((project: Project) => {
    skipSnapshotReturnFocusRef.current =
      document.activeElement instanceof HTMLElement
        ? document.activeElement
        : null;
    setSkipSnapshotTarget(project);
  }, []);

  const handleCloseSkipSnapshot = useCallback(() => {
    setSkipSnapshotTarget(null);
    const opener = skipSnapshotReturnFocusRef.current;
    skipSnapshotReturnFocusRef.current = null;
    if (opener && opener.isConnected) opener.focus();
  }, []);

  useEffect(() => {
    if (skipSnapshotTarget === null) return;
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape") handleCloseSkipSnapshot();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [skipSnapshotTarget, handleCloseSkipSnapshot]);

  const handleCancelExportData = useCallback(
    async (project: Project) => {
      if (backupRun?.id !== project.id || backupRun.cancelling) return;
      setBackupRun({ ...backupRun, cancelling: true });
      try {
        await invoke("cancel_export_project_data", { id: project.id });
      } catch {
        // Best effort: the export call itself reports any real failure.
      }
    },
    [backupRun],
  );

  const handleAskResetData = useCallback((project: Project) => {
    resetReturnFocusRef.current =
      document.activeElement instanceof HTMLElement
        ? document.activeElement
        : null;
    setResetTarget(project);
    setResetError(null);
  }, []);

  const handleCloseResetData = useCallback(() => {
    if (resetting) return;
    setResetTarget(null);
    setResetError(null);
    const opener = resetReturnFocusRef.current;
    resetReturnFocusRef.current = null;
    if (opener && opener.isConnected) opener.focus();
  }, [resetting]);

  const handleConfirmResetData = useCallback(async () => {
    if (resetTarget === null || resetting) return;
    const target = resetTarget;
    setResetting(true);
    setResetError(null);
    showDataFeedback(target.id, null);
    try {
      const status = await invoke<PocketStatus>("reset_project_data", {
        id: target.id,
      });
      applyStatus(target.id, { status: "ready", value: status });
      setResetTarget(null);
      showDataFeedback(target.id, {
        tone: "ok",
        message:
          "Data reset. A fresh volume will be created the next time this Pocket starts.",
      });
      onRefreshStorage?.();
      const opener = resetReturnFocusRef.current;
      resetReturnFocusRef.current = null;
      if (opener && opener.isConnected) opener.focus();
    } catch (err) {
      setResetError(errorMessage(err));
      await loadStatus(target.id);
    } finally {
      setResetting(false);
    }
  }, [
    applyStatus,
    loadStatus,
    onRefreshStorage,
    resetTarget,
    resetting,
    showDataFeedback,
  ]);

  useEffect(() => {
    if (resetTarget === null) return;
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape") handleCloseResetData();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [resetTarget, handleCloseResetData]);

  const handleAskRestoreData = useCallback((project: Project) => {
    restoreReturnFocusRef.current =
      document.activeElement instanceof HTMLElement
        ? document.activeElement
        : null;
    setRestoreTarget(project);
    setRestoreDataError(null);
  }, []);

  const handleCloseRestoreData = useCallback(() => {
    if (restoringData) return;
    setRestoreTarget(null);
    setRestoreDataError(null);
    const opener = restoreReturnFocusRef.current;
    restoreReturnFocusRef.current = null;
    if (opener && opener.isConnected) opener.focus();
  }, [restoringData]);

  const handleConfirmRestoreData = useCallback(async () => {
    if (restoreTarget === null || restoringData) return;
    const target = restoreTarget;
    setRestoringData(true);
    setRestoreDataError(null);
    showDataFeedback(target.id, null);
    try {
      const result = await invoke<RestoreSnapshotResult | null>(
        "restore_project_data",
        {
          id: target.id,
        },
      );
      if (result === null) {
        // User cancelled the native file picker; keep the dialog closed cleanly.
        setRestoreTarget(null);
        const opener = restoreReturnFocusRef.current;
        restoreReturnFocusRef.current = null;
        if (opener && opener.isConnected) opener.focus();
        return;
      }
      applyStatus(target.id, { status: "ready", value: result.status });
      setRestoreCount((count) => count + 1);
      setRestoreTarget(null);
      showDataFeedback(target.id, {
        tone: "ok",
        message: restoreMessage(result),
      });
      onRefreshStorage?.();
      const opener = restoreReturnFocusRef.current;
      restoreReturnFocusRef.current = null;
      if (opener && opener.isConnected) opener.focus();
    } catch (err) {
      setRestoreDataError(errorMessage(err));
      await loadStatus(target.id);
    } finally {
      setRestoringData(false);
    }
  }, [
    applyStatus,
    loadStatus,
    onRefreshStorage,
    restoreTarget,
    restoringData,
    showDataFeedback,
  ]);

  useEffect(() => {
    if (restoreTarget === null) return;
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape") handleCloseRestoreData();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [restoreTarget, handleCloseRestoreData]);

  // Closing the enlarge overlay is pure local state: one click (or Escape,
  // same idiom as the delete confirmation) and the card view returns; the
  // frozen capture it was showing goes with it.
  const handleCloseEnlarge = useCallback(() => {
    setEnlarged(null);
    const opener = enlargeReturnFocusRef.current;
    enlargeReturnFocusRef.current = null;
    if (opener && opener.isConnected) opener.focus();
  }, []);
  useEffect(() => {
    if (enlarged === null) return;
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape") handleCloseEnlarge();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [enlarged, handleCloseEnlarge]);

  const handleCheckTailscale = useCallback(async () => {
    setTailscaleReport({ status: "loading" });
    try {
      const value = await invoke<TailscaleReport>("detect_tailscale");
      setTailscaleReport({ status: "ready", value });
    } catch (err) {
      setTailscaleReport({ status: "error", message: errorMessage(err) });
    }
  }, []);

  const handleToggleTailscale = useCallback(
    async (project: Project, enabled: boolean) => {
      setTailscaleBusyId(project.id);
      setTailscaleError(null);
      try {
        const value = await invoke<PocketStatus>("set_project_tailscale", {
          id: project.id,
          enabled,
        });
        applyStatus(project.id, { status: "ready", value });
      } catch (err) {
        setTailscaleError({ id: project.id, message: errorMessage(err) });
        await loadStatus(project.id);
      } finally {
        setTailscaleBusyId(null);
      }
    },
    [applyStatus, loadStatus],
  );

  const handleShowTailscaleQr = useCallback((project: Project, url: string) => {
    qrReturnFocusRef.current =
      document.activeElement instanceof HTMLElement
        ? document.activeElement
        : null;
    setQrCopied(false);
    setQrTarget({ name: project.manifest.metadata.name, url });
  }, []);

  const handleCloseQr = useCallback(() => {
    setQrTarget(null);
    setQrCopied(false);
    const opener = qrReturnFocusRef.current;
    qrReturnFocusRef.current = null;
    if (opener && opener.isConnected) opener.focus();
  }, []);

  useEffect(() => {
    if (qrTarget === null) return;
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape") handleCloseQr();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [qrTarget, handleCloseQr]);

  useEffect(() => {
    if (!qrCopied) return;
    const timer = window.setTimeout(() => setQrCopied(false), 1500);
    return () => window.clearTimeout(timer);
  }, [qrCopied]);

  const allProjects = projects.status === "ready" ? projects.value : [];
  // The two pages split the catalog on the persisted phase, the only
  // lifecycle axis known for every record. Keep catalog order within
  // each live status group and throughout Drafts.
  const installedProjects = allProjects.filter(
    (project) => project.phase === "installed",
  );
  const draftProjects = allProjects.filter(
    (project) => project.phase === "draft",
  );
  const pageProjects = page === "live" ? installedProjects : draftProjects;
  const stoppableProjects = installedProjects.filter((project) => {
    const entry = statuses[project.id];
    return (
      entry?.status === "ready" &&
      (entry.value.state === "running" || entry.value.state === "degraded")
    );
  });
  // The one operation this page has to narrate in its own voice: a lifecycle
  // op on a record it does not render as a card. That is the normal shape of
  // a fresh draft's Build and start — the build promotes the record, its card
  // moves to the Live pockets page, and the chained start/open still has to be
  // said somewhere — and the `some` guard is what keeps this line from ever
  // duplicating the card's own label on the page that does render it.
  const panelLifecycle =
    lifecycle !== null && !pageProjects.some((p) => p.id === lifecycle.id)
      ? lifecycle
      : null;
  // The same guard for the operation's failure, limited to the chained open
  // (the only one that may say the Pocket is already installed): a card that
  // is on this page reports its own error.
  const panelLifecycleError =
    lifecycleError !== null &&
    lifecycleError.afterBuild === true &&
    !pageProjects.some((p) => p.id === lifecycleError.id)
      ? lifecycleError
      : null;
  // Eager honest capture: a running-and-ready installed Pocket whose thumb
  // read came back empty has a rendered UI behind its mapped port right
  // now — the same fact a Start or Visit capture rests on — so ask native
  // for exactly that one capture (the command re-checks the fact before
  // building a webview). One attempt per project per mount: a refusal —
  // busy claim, non-macOS build, stopped since the read — leaves the quiet
  // no-figure card and the next real capture moment, never a retry loop.
  // Drafts are never asked: their UI exists only inside a live preview
  // session, which the native refresh hook captures on its own.
  const thumbAttemptsRef = useRef(new Set<string>());
  useEffect(() => {
    if (page !== "live") return;
    for (const project of installedProjects) {
      // `null` means the read answered "no thumb"; `undefined` means no
      // read has landed yet, and the card simply waits.
      if (thumbs[project.id] !== null) continue;
      if (thumbAttemptsRef.current.has(project.id)) continue;
      const entry = statuses[project.id];
      if (
        entry?.status !== "ready" ||
        entry.value.state !== "running" ||
        !entry.value.ready
      ) {
        continue;
      }
      thumbAttemptsRef.current.add(project.id);
      void invoke<ThumbInfo | null>("pocket_thumb_capture", {
        projectId: project.id,
      })
        .then((value) => {
          if (isThumbInfo(value)) {
            setThumbs((prev) => ({ ...prev, [project.id]: value }));
          }
        })
        .catch(() => {
          // A failed capture is the same quiet outcome as no capture ever
          // happening: the card stays plain and nothing is re-asked.
        });
    }
  }, [page, installedProjects, statuses, thumbs]);
  // Quietly re-probe installed Pockets that are running their container(s) but
  // haven't passed their HTTP health check yet (`Starting`), so both the card
  // and sidebar flip to `Running` automatically without a manual page refresh.
  const startingIdsKey = installedProjects
    .filter((project) => {
      const entry = statuses[project.id];
      return (
        entry?.status === "ready" &&
        entry.value.state === "running" &&
        !entry.value.ready
      );
    })
    .map((project) => project.id)
    .join(",");

  useEffect(() => {
    if (!runtimeReady || lifecycleRunning || !startingIdsKey) return;
    const ids = startingIdsKey.split(",");
    let cancelled = false;
    let timer: number | null = null;
    let attempts = 0;
    const MAX_ATTEMPTS = 45;

    const schedule = () => {
      if (cancelled || attempts >= MAX_ATTEMPTS) return;
      if (
        typeof document !== "undefined" &&
        document.visibilityState === "hidden"
      ) {
        return;
      }
      timer = window.setTimeout(() => void poll(), 2000);
    };

    const poll = async () => {
      if (cancelled) return;
      attempts += 1;
      const seqs = ids.map((id) => statusSeqRef.current[id]);
      const results = await Promise.allSettled(
        ids.map((id) => invoke<PocketStatus>("project_status", { id })),
      );
      if (cancelled) return;
      const fresh = ids.map(
        (id, index) => statusSeqRef.current[id] === seqs[index],
      );
      // A superseded read says nothing, so that Pocket is asked again.
      const stillStarting = results.some(
        (result, index) =>
          !fresh[index] ||
          result.status === "rejected" ||
          (result.value.state === "running" && !result.value.ready),
      );
      setStatuses((current) => {
        const next = { ...current };
        results.forEach((result, index) => {
          if (fresh[index] && result.status === "fulfilled") {
            next[ids[index]] = { status: "ready", value: result.value };
          }
        });
        return next;
      });
      if (stillStarting) {
        schedule();
      }
    };

    const onVisibility = () => {
      if (
        !cancelled &&
        document.visibilityState === "visible" &&
        timer === null
      ) {
        schedule();
      }
    };
    document.addEventListener("visibilitychange", onVisibility);
    schedule();

    return () => {
      cancelled = true;
      if (timer !== null) window.clearTimeout(timer);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [runtimeReady, lifecycleRunning, startingIdsKey]);

  // Subtitle honesty (v2 §8): counts come only from what this component
  // actually knows — the loaded list plus trustworthy `project_status`
  // reads. The live page counts the installed records and their running
  // part (shown only once at least one read landed); the drafts page
  // counts drafts and nothing else, because drafts are never read and
  // never counted as anything. "pockets.local" elsewhere in the shell is a
  // static label, nothing measured, so no host claim rides this line.
  let trustworthyReads = 0;
  let runningCount = 0;
  for (const project of allProjects) {
    const entry = statuses[project.id];
    if (entry?.status === "ready") {
      trustworthyReads += 1;
      if (entry.value.state === "running" && entry.value.ready) {
        runningCount += 1;
      }
    }
  }
  const subtitle =
    projects.status !== "ready" || pageProjects.length === 0
      ? null
      : page === "live"
        ? `${pageProjects.length} pocket${
            pageProjects.length === 1 ? "" : "s"
          }${trustworthyReads > 0 ? `, ${runningCount} running` : ""}`
        : `${pageProjects.length} draft${pageProjects.length === 1 ? "" : "s"}`;
  // Lineage caption resolution: the persisted names of this catalog's
  // installed records, keyed by id. A draft may claim a parent only through
  // its recorded `editedFrom` (see the `Project` docs); an id missing here —
  // a deleted parent — or one naming a draft resolves to nothing, and the
  // card then claims nothing. Matching is by recorded id only, never by
  // name or "looks like a copy" (same honesty rule as projectLineage.ts).
  const installedNames = new Map(
    installedProjects.map((project) => [
      project.id,
      project.manifest.metadata.name,
    ]),
  );
  const editedFromName = (project: Project): string | undefined => {
    if (project.phase !== "draft") return undefined;
    const parentId = project.editedFrom;
    if (parentId === undefined || parentId === null) return undefined;
    return installedNames.get(parentId);
  };
  // Only built records have a container lifecycle; unbuilt snapshots must not
  // trigger status commands.
  const builtKey =
    projects.status === "ready"
      ? projects.value
          .filter((project) => isBuilt(project))
          .map((project) => project.id)
          .join(",")
      : "";

  // Fetch statuses when the runtime becomes ready and whenever the built
  // set changes; each card shows its own busy, error, or not-ready state.
  useEffect(() => {
    if (!runtimeReady || builtKey === "") return;
    void refreshStatuses(builtKey.split(","));
  }, [runtimeReady, builtKey, refreshStatuses]);

  // Also silently re-read statuses when the shell bumps `refreshKey` (e.g.
  // after starting/restarting an installed Pocket from PreviewPanel or
  // RuntimeSettings) without flickering cards back to "Checking…".
  const lastRefreshKeyRef = useRef(refreshKey);
  useEffect(() => {
    if (refreshKey === lastRefreshKeyRef.current) return;
    lastRefreshKeyRef.current = refreshKey;
    if (!runtimeReady || builtKey === "" || lifecycleRunning || buildRunning) {
      return;
    }
    void refreshStatuses(builtKey.split(","), true);
  }, [
    refreshKey,
    runtimeReady,
    builtKey,
    lifecycleRunning,
    buildRunning,
    refreshStatuses,
  ]);

  // Re-check linked folders and live container statuses silently when the
  // window regains focus or tab becomes visible (e.g. switching back from an
  // external editor, terminal, or SSH session) so unsynced local edits and
  // external container stops/starts surface right away without flickering.
  useEffect(() => {
    if (typeof window === "undefined") {
      return;
    }
    const resync = () => {
      void refresh(true);
      if (
        runtimeReady &&
        builtKey !== "" &&
        !lifecycleRunning &&
        !buildRunning
      ) {
        void refreshStatuses(builtKey.split(","), true);
      }
    };
    const onVisibility = () => {
      if (document.visibilityState === "visible") {
        resync();
      }
    };
    window.addEventListener("focus", resync);
    window.addEventListener("pockets-image-selection", resync);
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      window.removeEventListener("focus", resync);
      window.removeEventListener("pockets-image-selection", resync);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [
    refresh,
    refreshStatuses,
    runtimeReady,
    builtKey,
    lifecycleRunning,
    buildRunning,
  ]);

  // Reconcile stale card statuses if the periodic `resource_snapshot` poll
  // observes a container stopping or starting outside this panel.
  const lastUsageStateRef = useRef<Record<string, string>>({});
  useEffect(() => {
    if (!runtimeReady || lifecycleRunning || buildRunning || !usageByProject) {
      return;
    }
    const drifted: string[] = [];
    for (const project of installedProjects) {
      const usage = usageByProject[project.id];
      if (!usage) continue;
      const prevUsageState = lastUsageStateRef.current[project.id];
      lastUsageStateRef.current[project.id] = usage.state;
      if (prevUsageState === usage.state) continue;
      const entry = statuses[project.id];
      if (entry?.status !== "ready") continue;
      const statusState = entry.value.state;
      const mismatch =
        (usage.state === "stopped" && statusState === "running") ||
        (usage.state === "running" && statusState === "stopped");
      if (mismatch) {
        drifted.push(project.id);
      }
    }
    if (drifted.length > 0) {
      void refreshStatuses(drifted, true);
    }
  }, [
    runtimeReady,
    lifecycleRunning,
    buildRunning,
    usageByProject,
    installedProjects,
    statuses,
    refreshStatuses,
  ]);

  const handleRefreshAll = useCallback(() => {
    void refresh();
    if (runtimeReady && builtKey !== "") {
      void refreshStatuses(builtKey.split(","), true);
    }
  }, [refresh, refreshStatuses, runtimeReady, builtKey]);

  const handleStopAll = useCallback(async () => {
    if (stoppableProjects.length === 0 || stoppingAll) return;
    const targets = stoppableProjects;
    setStoppingAllIds(targets.map((project) => project.id));
    setStopAllError(null);
    setLifecycleError(null);
    try {
      const failures: string[] = [];
      await Promise.allSettled(
        targets.map(async (project) => {
          try {
            const value = await invoke<PocketStatus>("stop_project", {
              id: project.id,
            });
            applyStatus(project.id, { status: "ready", value });
          } catch (err) {
            failures.push(
              `${project.manifest.metadata.name}: ${errorMessage(err)}`,
            );
            await loadStatus(project.id);
          } finally {
            setStoppingAllIds((current) =>
              current.filter((id) => id !== project.id),
            );
          }
        }),
      );
      if (failures.length > 0) {
        setStopAllError(`Could not stop all Pockets. ${failures.join(" · ")}`);
      }
    } finally {
      setStoppingAllIds([]);
    }
  }, [applyStatus, loadStatus, stoppableProjects, stoppingAll]);

  const normalizedFilter = filterQuery.trim().toLowerCase();
  const visiblePageProjects =
    normalizedFilter === ""
      ? pageProjects
      : pageProjects.filter((project) => {
          const name = project.manifest.metadata.name.toLowerCase();
          const desc = project.manifest.metadata.description.toLowerCase();
          return (
            name.includes(normalizedFilter) || desc.includes(normalizedFilter)
          );
        });

  // Keep the cards in one keyed list so moving between sections preserves
  // focus, local state and in-flight work. Never count an unknown status as stopped.
  // The copy stops the Pocket for a moment. Its card stays where it was.
  const shownStatus = (id: string) =>
    backupRun?.id === id ? backupRun.status : statuses[id];
  const groups: Record<LiveGroup, Project[]> = {
    running: [],
    other: [],
    stopped: [],
  };
  if (page === "live") {
    for (const project of visiblePageProjects) {
      groups[liveGroup(shownStatus(project.id), runtimeReady)].push(project);
    }
  }
  const memoryTotal = groups.running.reduce<number | null>((sum, project) => {
    const bytes = measuredMemory(usageByProject?.[project.id]);
    return sum === null || bytes === null ? null : sum + bytes;
  }, 0);

  const projectName = (id: string | null) =>
    allProjects.find((project) => project.id === id)?.manifest.metadata.name ??
    "another Pocket";
  /** Why this Pocket's blocked actions are unavailable, when it can be named. */
  const blockedReason = (id?: string): string | null => {
    const buildingId = buildRunning ? activeBuild.id : null;
    if (buildingId !== null || buildQueue.length > 0) {
      if (buildQueue.length > 0) {
        return "Available when all queued updates finish";
      }
      return buildingId === id
        ? "Available when this update finishes"
        : `Available when ${projectName(buildingId)} finishes updating`;
    }
    if (exportingDataId !== null) {
      return exportingDataId === id
        ? "Available when this backup finishes"
        : `Available when ${projectName(exportingDataId)} finishes backing up`;
    }
    return null;
  };
  /** The same, for the buttons in Data, which wait for more than builds. */
  const dataBlockedReason = (id: string): string | null => {
    if (!runtimeReady) return "Available when the container runtime is ready";
    const reason = blockedReason(id);
    if (reason !== null) return reason;
    if (stoppingAll) return "Available when all Pockets have stopped";
    if (lifecycle !== null) {
      const name =
        lifecycle.id === id ? "this Pocket" : projectName(lifecycle.id);
      return `Available when ${name} finishes ${lifecycle.operation}`;
    }
    if (tailscaleBusyId !== null) {
      return "Available when the Tailscale change finishes";
    }
    return null;
  };
  const queueInfo = (id: string): { waitingFor: string | null } | null => {
    const index = buildQueue.findIndex((entry) => entry.project.id === id);
    if (index === -1) return null;
    if (index > 0) {
      return {
        waitingFor: buildQueue[index - 1].project.manifest.metadata.name,
      };
    }
    return {
      waitingFor:
        buildRun !== null && buildRun.id !== id ? buildRun.name : null,
    };
  };

  // The one card renderer, used on both catalog pages and in the workspace
  // portal. In the workspace it focuses on Installed app lifecycle, history,
  // technical details, and delete without duplicating the project title.
  const card = (project: Project, inWorkspace = false) => {
    const queued = queueInfo(project.id);
    return (
      <ProjectCard
        project={project}
        inWorkspace={inWorkspace}
        thumb={inWorkspace ? null : (thumbs[project.id] ?? null)}
        onEnlargeThumb={
          thumbs[project.id] === null
            ? undefined
            : () => {
                enlargeReturnFocusRef.current =
                  document.activeElement instanceof HTMLElement
                    ? document.activeElement
                    : null;
                setEnlarged({
                  projectId: project.id,
                  name: project.manifest.metadata.name,
                  dataUrl: thumbs[project.id]!.dataUrl,
                  capturedAt: thumbs[project.id]!.capturedAt,
                });
              }
        }
        editedFromName={editedFromName(project)}
        build={
          // A queued retry replaces the last result.
          queued
            ? null
            : activeBuild && activeBuild.id === project.id
              ? activeBuild
              : (settledBuilds[project.id] ?? null)
        }
        queued={queued}
        onCancelQueued={cancelQueuedBuild}
        status={shownStatus(project.id)}
        usage={usageByProject?.[project.id] ?? null}
        usageByProject={usageByProject}
        storage={storageByProject?.[project.id] ?? null}
        storageRefreshing={storageRefreshing}
        onRefreshStorage={onRefreshStorage}
        otherRunningContext={getOtherRunningContext()}
        runtimeOverview={runtimeOverview}
        cpuCores={cpuCores ?? null}
        operation={
          lifecycle && lifecycle.id === project.id
            ? lifecycle.operation
            : stoppingAllIds.includes(project.id)
              ? "stopping"
              : null
        }
        startingOnly={
          lifecycle !== null &&
          lifecycle.id === project.id &&
          lifecycle.operation === "starting" &&
          !lifecycle.openAfterStart
        }
        operationError={
          lifecycleError && lifecycleError.id === project.id
            ? lifecycleError
            : null
        }
        onDismissOperationError={() =>
          setLifecycleError((current) =>
            current && current.id === project.id ? null : current,
          )
        }
        busy={busy}
        lifecycleBusy={
          lifecycleBusy || (buildRunning && activeBuild.id === project.id)
        }
        buildBusy={
          dataBusy ||
          buildRun?.id === project.id ||
          lifecycle?.id === project.id ||
          stoppingAllIds.includes(project.id)
        }
        blockedReason={blockedReason(project.id)}
        runtimeReady={runtimeReady}
        onBuild={handleBuild}
        onSkipSnapshot={handleAskSkipSnapshot}
        onOpen={handleOpen}
        onStart={handleStart}
        onStop={handleStop}
        onRestart={handleRestart}
        onAskDelete={handleAskDelete}
        onExportData={handleAskExportData}
        onCancelExportData={handleCancelExportData}
        onAskRestoreData={handleAskRestoreData}
        onAskResetData={handleAskResetData}
        backup={backupRun?.id === project.id ? backupRun : null}
        dataBlockedReason={dataBlockedReason(project.id)}
        restoreCount={restoreCount}
        dataFeedback={dataFeedback[project.id] ?? null}
        onDismissDataFeedback={() => showDataFeedback(project.id, null)}
        lan={lan}
        tailscaleBusy={tailscaleBusyId === project.id}
        tailscaleError={
          tailscaleError && tailscaleError.id === project.id
            ? tailscaleError.message
            : null
        }
        onDismissTailscaleError={() =>
          setTailscaleError((current) =>
            current && current.id === project.id ? null : current,
          )
        }
        tailscaleReport={tailscaleReport}
        onCheckTailscale={() => void handleCheckTailscale()}
        onToggleTailscale={(target, enabled) =>
          void handleToggleTailscale(target, enabled)
        }
        onShowTailscaleQr={handleShowTailscaleQr}
        onSelectProject={inWorkspace ? undefined : onSelectProject}
        // A successful source restore lands new working digests: refetch the
        // catalog and statuses in place (no remount, so in-flight builds and
        // dialogs survive) and the card's Update affordance reappears from the
        // fresh data.
        onRestored={handleRefreshAll}
        upstream={upstreamByProject?.[project.id] ?? null}
        onUpstreamStatusChange={onUpstreamStatusChange}
        onRecovered={(projectId, result) => {
          applyStatus(projectId, { status: "ready", value: result.status });
          onRefreshStorage?.();
          // The rebuilt images and new engine are part of the record.
          void refresh(true);
        }}
        onSnapshotRestored={(projectId, result) => {
          applyStatus(projectId, { status: "ready", value: result.status });
          showDataFeedback(projectId, {
            tone: "ok",
            message: restoreMessage(result),
          });
          onRefreshStorage?.();
        }}
      />
    );
  };

  const controls = (pageProjects.length > 0 || filterQuery !== "") && (
    <div className="catalog-tools">
      <label className="creation-search-field">
        <IconSearch size={15} />
        <input
          type="search"
          className="creation-search"
          aria-label={page === "live" ? "Filter live pockets" : "Filter drafts"}
          placeholder="Search"
          value={filterQuery}
          onChange={(event) => setFilterQuery(event.currentTarget.value)}
        />
      </label>
      {page === "live" && pageProjects.length > 0 && (
        <button
          type="button"
          className="creation-stop-all"
          aria-label={stoppingAll ? "Stopping all…" : "Stop all pockets"}
          disabled={busy || !runtimeReady || stoppableProjects.length === 0}
          title={
            blockedReason() ??
            (stoppableProjects.length === 0
              ? "No running Pockets to stop"
              : `Stop all ${stoppableProjects.length} running Pocket${
                  stoppableProjects.length === 1 ? "" : "s"
                }`)
          }
          onClick={() => void handleStopAll()}
        >
          <span className="creation-stop-icon" aria-hidden="true" />
          <span>{stoppingAll ? "Stopping all…" : "Stop all"}</span>
        </button>
      )}
    </div>
  );

  return (
    <section
      data-page={page}
      className="card creation-panel"
      aria-labelledby="creation-heading"
      aria-busy={busy}
    >
      {workspace &&
        createPortal(
          card(workspace.project, true),
          workspace.host,
          workspace.project.id,
        )}
      <div className="creation-header">
        <div
          className={
            page === "live"
              ? "creation-heading-block visually-hidden"
              : "creation-heading-block"
          }
        >
          {/* v3 §5: the page name leads the shell's title row (App renders
              it), so this is the page's only visible text now — the h1
              stays, hidden, because the delete dialog and the grid are
              labelled by it, and hidden-with-clip keeps it in the
              accessibility tree (a `hidden` attribute would remove the
              label). */}
          <h2 id="creation-heading" className="creation-title visually-hidden">
            {page === "live" ? "Live pockets" : "Drafts"}
          </h2>
          {subtitle !== null && <p className="creation-subtitle">{subtitle}</p>}
        </div>
        {toolbarHost ? createPortal(controls, toolbarHost) : controls}
      </div>

      {/* Page-level build note stated once for the drafts page instead of
          repeated on every unbuilt card. */}
      {page === "drafts" && pageProjects.some((p) => !isBuilt(p)) && (
        <p className="hint creation-page-note">
          Build and start runs your draft in a local container. It may download
          dependencies and leaves your original files unchanged.
        </p>
      )}

      <div className="creation-status" aria-live="polite">
        {projects.status === "loading" && (
          <p className="muted">Loading your created Pockets…</p>
        )}
        {projects.status === "error" && (
          <p className="error">
            Could not load your created Pockets. {projects.message}
          </p>
        )}
        {/* A Build and start outlives its own card here: the build promotes the
            record, so the card is on the Live pockets page while this page is
            still starting and opening it. Said once, at panel level, and only
            while no card on this page carries it (see `panelLifecycle`). */}
        {panelLifecycle !== null && (
          <p className="hint strong">
            {namedLifecycle(panelLifecycle.operation, panelLifecycle.name)}
            {(panelLifecycle.operation === "starting" ||
              panelLifecycle.operation === "restarting") &&
              STARTING_NOTE}
          </p>
        )}
        {page === "live" &&
          stoppableProjects.length > 0 &&
          blockedReason() !== null && (
            <p className="hint creation-stop-all-note">
              Stop all: {lowerFirst(blockedReason() ?? "")}.
            </p>
          )}
        {stopAllError !== null && (
          <div className="error-row">
            <p className="error">{stopAllError}</p>
            <button
              type="button"
              className="error-dismiss"
              onClick={() => setStopAllError(null)}
            >
              Dismiss
            </button>
          </div>
        )}
        {panelLifecycleError !== null && (
          <>
            <div className="error-row">
              <p className="error">
                {panelLifecycleError.name} is built and installed, but it did
                not open. {panelLifecycleError.message}
              </p>
              <button
                type="button"
                className="error-dismiss"
                onClick={() => setLifecycleError(null)}
              >
                Dismiss
              </button>
            </div>
            <p className="hint">
              Nothing needs rebuilding — open it from the Live pockets page,
              where its card re-reads the status.
            </p>
          </>
        )}
      </div>

      {/* The page's one honest empty state. The live page is empty exactly
          when the catalog holds no installed record, and building is the
          real action that creates one; the drafts page keeps the handoff's
          fixed copy, with the dashed new-pocket cell as its way out too. */}
      {projects.status === "ready" &&
        pageProjects.length === 0 &&
        (page === "live" ? (
          <p className="muted creation-empty">
            No live Pockets yet. Build a Pocket to see it here.
          </p>
        ) : (
          <p className="muted creation-empty">
            No drafts yet. Create a new Pocket to get started.
          </p>
        ))}

      {projects.status === "ready" &&
        pageProjects.length > 0 &&
        visiblePageProjects.length === 0 && (
          <div className="creation-filter-empty">
            <p className="muted">No Pockets match “{filterQuery.trim()}”.</p>
            <button type="button" onClick={() => setFilterQuery("")}>
              Clear filter
            </button>
          </div>
        )}

      {(visiblePageProjects.length > 0 ||
        (page === "drafts" &&
          normalizedFilter === "" &&
          onNewPocket !== undefined)) && (
        <ul className="creation-grid" aria-labelledby="creation-heading">
          {page === "live"
            ? (["running", "other", "stopped"] as const).flatMap((group) => {
                const items = groups[group];
                if (!items.length) return [];
                const label =
                  group === "running"
                    ? "Running"
                    : group === "stopped"
                      ? "Stopped"
                      : "Other statuses";
                return [
                  <li
                    role="presentation"
                    key={`section-${group}`}
                    className="live-heading"
                    data-section={group}
                  >
                    <h3>
                      {label} <span className="live-count">{items.length}</span>
                    </h3>
                    {group === "running" && memoryTotal !== null && (
                      <span className="live-total">
                        <IconMemory />
                        <span>{formatBytes(memoryTotal)}</span> in use
                      </span>
                    )}
                  </li>,
                  ...items.map((project) => (
                    <li key={`pocket-${project.id}`} data-live-group={group}>
                      {card(project)}
                    </li>
                  )),
                ];
              })
            : visiblePageProjects.map((project) => (
                <li key={project.id}>{card(project)}</li>
              ))}
          {page === "drafts" &&
            normalizedFilter === "" &&
            onNewPocket !== undefined && (
              <li>
                <button
                  type="button"
                  className="creation-new"
                  onClick={onNewPocket}
                >
                  <span className="creation-new-plus" aria-hidden="true">
                    <IconPlus />
                  </span>
                  <span className="creation-new-title">New pocket</span>
                  <span className="creation-new-description">
                    Start with a local source folder and a runnable starter.
                  </span>
                </button>
              </li>
            )}
        </ul>
      )}
      {deleteTarget &&
        createPortal(
          <div
            className="creation-modal-backdrop"
            onClick={(event) => {
              if (event.target === event.currentTarget) handleCloseDelete();
            }}
          >
            <div
              className="creation-modal"
              role="dialog"
              aria-modal="true"
              aria-labelledby="creation-delete-title"
              onKeyDown={trapModalFocus}
            >
              <h3 id="creation-delete-title" className="creation-modal-title">
                Delete “{deleteTarget.manifest.metadata.name}”
                {deleteTarget.phase === "draft" ? " draft" : ""}?
              </h3>
              <p className="creation-modal-warning">
                {deleteIsUnbuiltDraft
                  ? "This permanently removes the draft from Pockets: its record and its source snapshot. Source folders imported from elsewhere on your computer are never touched."
                  : "This permanently removes the Pocket from Pockets: its record, build snapshot, container, and data volume — including any data the Pocket saved while it ran. Source folders imported from elsewhere on your computer are never touched."}
              </p>
              {/* The typed-name gate is asked only of installed records; a
                  draft's confirmation is the button below. Focus lands on Cancel
                  there — never on the destructive action, so Enter in a dialog
                  with nothing to type cannot delete anything. */}
              {deleteNeedsName && (
                <>
                  <label
                    className="creation-modal-label"
                    htmlFor="creation-delete-confirm"
                  >
                    Type the Pocket’s name to confirm:{" "}
                    <code>{deleteTarget.manifest.metadata.name}</code>
                  </label>
                  <input
                    id="creation-delete-confirm"
                    type="text"
                    autoComplete="off"
                    value={deleteConfirm}
                    onChange={(event) => setDeleteConfirm(event.target.value)}
                    disabled={deleting}
                    autoFocus
                  />
                </>
              )}
              {deleteError && <p className="error">{deleteError}</p>}
              <div className="creation-modal-actions">
                <button
                  type="button"
                  onClick={handleCloseDelete}
                  disabled={deleting}
                  autoFocus={!deleteNeedsName}
                >
                  Cancel
                </button>
                <button
                  type="button"
                  className="creation-delete"
                  disabled={
                    deleting ||
                    (deleteNeedsName &&
                      deleteConfirm.trim() !==
                        deleteTarget.manifest.metadata.name)
                  }
                  onClick={() => void handleConfirmDelete()}
                >
                  {deleting ? "Deleting…" : "Delete Pocket"}
                </button>
              </div>
            </div>
          </div>,
          document.body,
        )}
      {resetTarget &&
        createPortal(
          <div
            className="creation-modal-backdrop"
            onClick={(event) => {
              if (event.target === event.currentTarget) handleCloseResetData();
            }}
          >
            <div
              className="creation-modal"
              role="dialog"
              aria-modal="true"
              aria-labelledby="creation-reset-title"
              onKeyDown={trapModalFocus}
            >
              <h3 id="creation-reset-title" className="creation-modal-title">
                Reset data for “{resetTarget.manifest.metadata.name}”?
              </h3>
              <p className="creation-modal-warning">
                This stops the Pocket if it is running and permanently deletes
                all data stored in its container volume. The Pocket app and your
                source folder are not touched.
              </p>
              {resetError && <p className="error">{resetError}</p>}
              <div className="creation-modal-actions">
                <button
                  type="button"
                  onClick={handleCloseResetData}
                  disabled={resetting}
                  autoFocus
                >
                  Cancel
                </button>
                <button
                  type="button"
                  className="creation-delete"
                  disabled={resetting}
                  onClick={() => void handleConfirmResetData()}
                >
                  {resetting ? "Resetting…" : "Reset data"}
                </button>
              </div>
            </div>
          </div>,
          document.body,
        )}
      {exportTarget &&
        createPortal(
          <div
            className="creation-modal-backdrop"
            onClick={(event) => {
              if (event.target === event.currentTarget) handleCloseExportData();
            }}
          >
            <div
              className="creation-modal"
              role="dialog"
              aria-modal="true"
              aria-labelledby="creation-export-title"
              onKeyDown={trapModalFocus}
            >
              <h3 id="creation-export-title" className="creation-modal-title">
                {exportTarget.whole ? "Back up all of" : "Export backup for"} “
                {exportTarget.project.manifest.metadata.name}”?
              </h3>
              {exportTarget.whole && (
                <>
                  <p>
                    Saves its data, settings, secrets and source in one file.
                    You can bring the Pocket back from it on another computer
                    with Pockets and{" "}
                    {exportTarget.project.runtimeBinding?.engine === "docker"
                      ? "Docker"
                      : "Podman"}
                    .
                  </p>
                  <p className="creation-modal-warning">
                    <strong>The file is not encrypted.</strong> Anyone who opens
                    it can read this Pocket&apos;s passwords, keys and data.
                    Keep it somewhere private.
                  </p>
                  <p className="hint">
                    Not included: folders and network drives you connected, data
                    snapshots and older versions.
                  </p>
                </>
              )}
              {!(exportTarget.whole && isStopped(exportTarget.project.id)) && (
                <p className="creation-modal-warning">
                  This Pocket goes offline while its data is copied, then starts
                  again. Anyone using it will be interrupted. Larger Pockets
                  take longer.
                </p>
              )}
              <div className="creation-modal-actions">
                <button type="button" onClick={handleCloseExportData} autoFocus>
                  Cancel
                </button>
                <button
                  type="button"
                  className="button-primary"
                  onClick={() => {
                    handleCloseExportData();
                    void handleExportData(
                      exportTarget.project,
                      exportTarget.whole,
                    );
                  }}
                >
                  {exportTarget.whole
                    ? isStopped(exportTarget.project.id)
                      ? "Back up"
                      : "Stop and back up"
                    : "Stop and export"}
                </button>
              </div>
            </div>
          </div>,
          document.body,
        )}
      {skipSnapshotTarget &&
        createPortal(
          <div
            className="creation-modal-backdrop"
            onClick={(event) => {
              if (event.target === event.currentTarget)
                handleCloseSkipSnapshot();
            }}
          >
            <div
              className="creation-modal"
              role="dialog"
              aria-modal="true"
              aria-labelledby="creation-skip-snapshot-title"
              onKeyDown={trapModalFocus}
            >
              <h3
                id="creation-skip-snapshot-title"
                className="creation-modal-title"
              >
                Update “{skipSnapshotTarget.manifest.metadata.name}” without a
                snapshot?
              </h3>
              <p className="creation-modal-warning">
                If the new version changes or damages your saved data, Pockets
                won&apos;t be able to undo it. This applies to this update only.
              </p>
              <div className="creation-modal-actions">
                <button
                  type="button"
                  onClick={handleCloseSkipSnapshot}
                  autoFocus
                >
                  Cancel
                </button>
                <button
                  type="button"
                  className="creation-delete"
                  disabled={dataBusy || !runtimeReady}
                  onClick={() => {
                    handleCloseSkipSnapshot();
                    requestBuild(skipSnapshotTarget, false, true);
                  }}
                >
                  Update without a snapshot
                </button>
              </div>
            </div>
          </div>,
          document.body,
        )}
      {restoreTarget &&
        createPortal(
          <div
            className="creation-modal-backdrop"
            onClick={(event) => {
              if (event.target === event.currentTarget)
                handleCloseRestoreData();
            }}
          >
            <div
              className="creation-modal"
              role="dialog"
              aria-modal="true"
              aria-labelledby="creation-restore-title"
              onKeyDown={trapModalFocus}
            >
              <h3 id="creation-restore-title" className="creation-modal-title">
                Restore backup for “{restoreTarget.manifest.metadata.name}”?
              </h3>
              <p className="creation-modal-warning">
                Choosing a backup stops the Pocket if it is running and replaces
                data in the eligible volumes in the archive. Excluded volumes,
                the Pocket app and your source folder stay unchanged. Your
                current data is saved first so you can undo this.
              </p>
              {restoreDataError && <p className="error">{restoreDataError}</p>}
              <div className="creation-modal-actions">
                <button
                  type="button"
                  onClick={handleCloseRestoreData}
                  disabled={restoringData}
                  autoFocus
                >
                  Cancel
                </button>
                <button
                  type="button"
                  className="button-primary"
                  disabled={restoringData}
                  onClick={() => void handleConfirmRestoreData()}
                >
                  {restoringData ? "Restoring…" : "Choose backup…"}
                </button>
              </div>
            </div>
          </div>,
          document.body,
        )}
      {enlarged !== null && (
        <div
          className="creation-modal-backdrop"
          onClick={(event) => {
            if (event.target === event.currentTarget) handleCloseEnlarge();
          }}
        >
          <div
            className="creation-lightbox"
            role="dialog"
            aria-modal="true"
            aria-label={`Enlarged capture of ${enlarged.name}`}
            onKeyDown={trapModalFocus}
          >
            <button
              type="button"
              className="creation-lightbox-close"
              aria-label="Close enlarged capture"
              autoFocus
              onClick={handleCloseEnlarge}
            >
              Close
            </button>
            <img
              className="creation-lightbox-image"
              src={enlarged.dataUrl}
              alt={`Captured view of ${enlarged.name}`}
            />
            <p className="creation-lightbox-caption">
              {enlarged.name} — captured{" "}
              {formatCapturedFull(enlarged.capturedAt)}
            </p>
          </div>
        </div>
      )}
      {qrTarget !== null &&
        createPortal(
          <div
            className="creation-modal-backdrop"
            onClick={(event) => {
              if (event.target === event.currentTarget) handleCloseQr();
            }}
          >
            <div
              className="creation-qr-modal"
              role="dialog"
              aria-modal="true"
              aria-labelledby="creation-qr-title"
              onKeyDown={trapModalFocus}
            >
              <h3 id="creation-qr-title" className="creation-modal-title">
                {qrTarget.name} on Tailscale
              </h3>
              <div className="creation-qr-modal-frame">
                <QrCodeSvg
                  value={qrTarget.url}
                  label={`QR code for ${qrTarget.name} Tailscale URL`}
                  size={220}
                />
              </div>
              <code className="creation-qr-modal-url">{qrTarget.url}</code>
              <p className="hint">
                Scan from another device connected to your Tailscale network.
              </p>
              <div className="creation-qr-modal-actions">
                <button
                  type="button"
                  onClick={() => {
                    void navigator.clipboard
                      ?.writeText(qrTarget.url)
                      .then(() => setQrCopied(true))
                      .catch(() => {});
                  }}
                >
                  {qrCopied ? "Copied" : "Copy URL"}
                </button>
                <button
                  type="button"
                  className="button-primary"
                  autoFocus
                  onClick={handleCloseQr}
                >
                  Close
                </button>
              </div>
            </div>
          </div>,
          document.body,
        )}
      {memoryWarning !== null && (
        <MemoryWarningModal
          warning={memoryWarning.warning}
          actionLabel={memoryWarning.actionLabel}
          onCancel={() => {
            memoryWarning.onCancel?.();
            setMemoryWarning(null);
          }}
          onProceed={memoryWarning.proceed}
          onRuntimeOverviewUpdated={onRuntimeOverviewUpdated}
        />
      )}
    </section>
  );
}

function ProjectCard({
  project,
  inWorkspace,
  thumb,
  onEnlargeThumb,
  editedFromName,
  build,
  queued,
  onCancelQueued,
  status,
  usage,
  usageByProject,
  storage,
  storageRefreshing,
  onRefreshStorage,
  otherRunningContext,
  runtimeOverview,
  cpuCores,
  operation,
  startingOnly,
  operationError,
  onDismissOperationError,
  busy,
  lifecycleBusy,
  buildBusy,
  blockedReason,
  runtimeReady,
  onBuild,
  onSkipSnapshot,
  onOpen,
  onStart,
  onStop,
  onRestart,
  onAskDelete,
  onExportData,
  onCancelExportData,
  onAskRestoreData,
  onAskResetData,
  backup,
  dataBlockedReason,
  dataFeedback,
  restoreCount,
  onDismissDataFeedback,
  tailscaleBusy,
  tailscaleError,
  onDismissTailscaleError,
  tailscaleReport,
  onCheckTailscale,
  lan,
  onToggleTailscale,
  onShowTailscaleQr,
  onSelectProject,
  onRestored,
  upstream,
  onUpstreamStatusChange,
  onSnapshotRestored,
  onRecovered,
}: {
  project: Project;
  inWorkspace: boolean;
  /**
   * The project's stored card thumbnail, or null when there is nothing
   * honest to show. `capturedAt` is the stored file's mtime and is only
   * ever rendered as the caption's "as of" moment — the card never
   * converts it into a present-tense claim.
   */
  thumb: ThumbInfo | null;
  /**
   * Opens the enlarge overlay for this card's capture. Passed only when a
   * thumb exists — the card already renders no figure otherwise — so the
   * card never has to wonder what clicking would do.
   */
  onEnlargeThumb?: () => void;
  /**
   * Resolved parent name for a draft whose recorded `editedFrom` names an
   * installed record in the current catalog (see the panel's
   * `editedFromName`). The panel passes it only when the persisted lineage
   * resolves here; the card then states it verbatim. Absent means no claim:
   * no caption is rendered, never a raw id and never a guess.
   */
  editedFromName?: string;
  build: ActiveBuild | null;
  /** Set while this Pocket waits for the build slot. */
  queued: { waitingFor: string | null } | null;
  onCancelQueued: (id: string) => void;
  status: LoadState<PocketStatus> | undefined;
  usage: PocketUsage | null;
  usageByProject?: Record<string, PocketUsage>;
  storage: PocketStorageUsage | null;
  storageRefreshing: boolean;
  onRefreshStorage?: () => void;
  otherRunningContext?: { projects?: Project[]; runningProjectIds?: string[] };
  runtimeOverview?: MemoryRuntimeOverview | null;
  cpuCores: number | null;
  operation: LifecycleOperation | null;
  startingOnly: boolean;
  operationError: {
    id: string;
    operation: LifecycleOperation;
    message: string;
  } | null;
  onDismissOperationError: () => void;
  /** Blocks backups, settings, source changes and delete. */
  busy: boolean;
  /** Blocks Open, Start and Stop. */
  lifecycleBusy: boolean;
  /** Blocks starting or queueing this Pocket's build. */
  buildBusy: boolean;
  /** Says when actions blocked by `busy` return, if it is worth saying. */
  blockedReason: string | null;
  runtimeReady: boolean;
  /**
   * Runs the build for this card. `openAfter` is what the card decides, not
   * the panel: true only for a fresh draft (no installed record to disturb),
   * where one click means build *and* start; false for an Update, which applies
   * a new version to a Pocket the user may be using and must not hijack their
   * browser.
   */
  onBuild: (project: Project, openAfter: boolean) => void;
  /** Asks before updating without a snapshot, once the last update stopped. */
  onSkipSnapshot: (project: Project) => void;
  onOpen: (project: Project) => void;
  onStart: (project: Project) => void;
  onStop: (project: Project) => void;
  onRestart: (project: Project) => Promise<boolean>;
  onAskDelete?: (project: Project) => void;
  onExportData: (project: Project, whole?: boolean) => void;
  onCancelExportData: (project: Project) => void;
  onAskRestoreData: (project: Project) => void;
  onAskResetData: (project: Project) => void;
  /** This Pocket's backup, while it is being exported. */
  backup: BackupRun | null;
  /** Why the buttons in Data are off, when it can be named. */
  dataBlockedReason: string | null;
  dataFeedback: DataFeedback | null;
  /** Counts restores from a backup file, which add an undo copy. */
  restoreCount: number;
  onDismissDataFeedback: () => void;
  tailscaleBusy: boolean;
  tailscaleError: string | null;
  onDismissTailscaleError: () => void;
  tailscaleReport: TailscaleReportState;
  onCheckTailscale: () => void;
  lan: ReturnType<typeof useLanShares>;
  onToggleTailscale: (project: Project, enabled: boolean) => void;
  onShowTailscaleQr: (project: Project, url: string) => void;
  onSelectProject?: (id: string) => void;
  onRestored: () => void;
  upstream: UpstreamSummary | null;
  onUpstreamStatusChange?: (projectId: string, status: UpstreamStatus) => void;
  onSnapshotRestored: (
    projectId: string,
    result: RestoreSnapshotResult,
  ) => void;
  onRecovered: (projectId: string, result: RestoreSnapshotResult) => void;
}) {
  const [expanded, setExpanded] = useState(false);
  const [dataOpen, setDataOpen] = useState(false);
  const [recovering, setRecovering] = useState(false);
  const [recoveryNote, setRecoveryNote] = useState<string | null>(null);
  const [pullEstimate, setPullEstimate] = useState<ProjectPullEstimate | null>(
    null,
  );
  // The ⋯ menu (rarely needed and destructive actions live there, so the
  // main action row never wraps) and the address copy confirmation.
  const [menuOpen, setMenuOpen] = useState(false);
  const [copied, setCopied] = useState(false);
  const [tailscaleCopied, setTailscaleCopied] = useState(false);
  const [tailscaleDirectCopied, setTailscaleDirectCopied] = useState(false);
  const menuRef = useRef<HTMLDivElement | null>(null);
  useEffect(() => {
    if (!menuOpen) return;
    const onPointer = (event: MouseEvent) => {
      if (!menuRef.current?.contains(event.target as Node)) setMenuOpen(false);
    };
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        setMenuOpen(false);
        menuRef.current
          ?.querySelector<HTMLButtonElement>(".creation-menu-button")
          ?.focus();
      }
    };
    document.addEventListener("mousedown", onPointer);
    document.addEventListener("keydown", onKey);
    return () => {
      document.removeEventListener("mousedown", onPointer);
      document.removeEventListener("keydown", onKey);
    };
  }, [menuOpen]);
  useEffect(() => {
    if (!copied) return;
    const timer = window.setTimeout(() => setCopied(false), 1500);
    return () => window.clearTimeout(timer);
  }, [copied]);
  useEffect(() => {
    if (!tailscaleCopied) return;
    const timer = window.setTimeout(() => setTailscaleCopied(false), 1500);
    return () => window.clearTimeout(timer);
  }, [tailscaleCopied]);
  useEffect(() => {
    if (!tailscaleDirectCopied) return;
    const timer = window.setTimeout(
      () => setTailscaleDirectCopied(false),
      1500,
    );
    return () => window.clearTimeout(timer);
  }, [tailscaleDirectCopied]);
  const copyAddress = (url: string) => {
    void navigator.clipboard
      ?.writeText(url)
      .then(() => setCopied(true))
      .catch(() => {
        /* nothing copied, nothing claimed */
      });
  };
  const copyTailscaleUrl = (url: string) => {
    void navigator.clipboard
      ?.writeText(url)
      .then(() => setTailscaleCopied(true))
      .catch(() => {
        /* nothing copied, nothing claimed */
      });
  };
  const copyTailscaleDirectUrl = (url: string) => {
    void navigator.clipboard
      ?.writeText(url)
      .then(() => setTailscaleDirectCopied(true))
      .catch(() => {
        /* nothing copied, nothing claimed */
      });
  };
  const buildLogRef = useRef<HTMLPreElement | null>(null);
  const stickBuildLogToBottomRef = useRef(true);
  useEffect(() => {
    if (build?.running) {
      stickBuildLogToBottomRef.current = true;
    }
  }, [build?.running]);
  useEffect(() => {
    const el = buildLogRef.current;
    if (!el || !stickBuildLogToBottomRef.current) return;
    el.scrollTop = el.scrollHeight;
  }, [build?.status?.log, expanded]);
  const id = inWorkspace ? `workspace-${project.id}` : project.id;
  const nameId = `creation-name-${id}`;
  const detailsId = `creation-details-${id}`;
  // One Pocket, two digests: the working source (editable, chat revises it)
  // and the installed pin (what actually runs). The primary action is Build
  // and start for a first install — one click that also runs the new Pocket —
  // and Update when the installed pin trails the working source; an up-to-date
  // build shows neither — the code is already applied.
  const built = isBuilt(project);
  const live = !inWorkspace && project.phase === "installed";
  const liveUpdate = live && build?.running ? build : null;
  const compact = live && liveGroup(status, runtimeReady) === "stopped";
  const pending = hasPendingChanges(project);
  const unsynced = project.unsyncedChanges === true;
  const imageChanged = project.imageUpdatePending === true;
  const hasChanges = pending || unsynced || imageChanged;
  // In the development workspace, a linked installed Pocket can be updated
  // directly from its live folder (build_project syncs it automatically).
  const canSyncUpdate =
    inWorkspace && built && project.developmentLinked === true;
  const canBuild = !built || hasChanges || canSyncUpdate;
  const canEstimatePull =
    inWorkspace && canBuild && runtimeReady && build?.running !== true;

  useEffect(() => {
    if (!canEstimatePull) {
      setPullEstimate(null);
      return;
    }
    let cancelled = false;
    void invoke<ProjectPullEstimate>("estimate_project_pull_size", {
      id: project.id,
    })
      .then((res) => {
        if (!cancelled && res && Array.isArray(res.images)) {
          setPullEstimate(res);
        }
      })
      .catch(() => {
        if (!cancelled) setPullEstimate(null);
      });
    return () => {
      cancelled = true;
    };
  }, [canEstimatePull, project.id, project.sourceDigest]);
  const buildPrimary = !built || hasChanges;
  const builtImage = installedImageId(project);
  // Legacy built records have no pin yet: assume the installed snapshot is
  // the current source until native stamps `installed`.
  const installedDigest =
    project.installed?.sourceDigest ?? (built ? project.sourceDigest : null);
  const failed =
    build !== null &&
    !build.running &&
    (build.error !== null || build.status?.state === "failed");
  // The build promise only resolves with the persisted installed record, so
  // a settled, non-failed run is a success.
  const succeeded = build !== null && !build.running && !failed;
  const updateSnapshot =
    build !== null &&
    !build.running &&
    project.lastSnapshot &&
    project.lastSnapshot.id !== build.previousSnapshotId
      ? project.lastSnapshot
      : null;
  // Survives a reload, so the owner can still decide what to do next.
  const stoppedUpdate =
    built &&
    canBuild &&
    queued === null &&
    build?.running !== true &&
    project.lastSnapshot?.updateStopped
      ? project.lastSnapshot
      : null;
  const statusValue = status?.status === "ready" ? status.value : null;
  const running = statusValue?.state === "running";
  const degraded = statusValue?.state === "degraded";
  const stopped = statusValue?.state === "stopped";
  // Open needs a trustworthy status like the Hello Pocket controls; native
  // Start/Open validate readiness themselves.
  const canOpen = !lifecycleBusy && runtimeReady && statusValue !== null;
  const canStart = !lifecycleBusy && runtimeReady && stopped;
  const showStart = stopped || startingOnly;
  // Native Stop validates container ownership itself, so it stays available
  // even when status inspection failed (e.g. an unsafe or missing port
  // mapping) and the container is known to be Pockets-owned.
  const canStop =
    !lifecycleBusy &&
    runtimeReady &&
    (running === true || degraded === true || status?.status === "error");
  // Live cards show update progress in the footer. The header still
  // describes the installed container while the replacement builds.
  const building = build?.running && !live;
  const header: { word: string; tone: PipTone } = building
    ? { word: "Building", tone: "warn" }
    : backup
      ? { word: "Backing up", tone: "warn" }
      : !built
        ? { word: "Draft", tone: "stopped" }
        : !runtimeReady
          ? { word: "Runtime not ready", tone: "warn" }
          : statusValue === null
            ? status?.status === "error"
              ? { word: "Status unavailable", tone: "warn" }
              : { word: "Checking…", tone: "warn" }
            : running
              ? statusValue.ready
                ? { word: "Running", tone: "ok" }
                : { word: "Starting", tone: "warn" }
              : degraded
                ? { word: "Degraded", tone: "warn" }
                : { word: "Stopped", tone: "stopped" };
  // Meta row: only fields this record really carries. No port, no usage
  // counts, no storage figure — the catalog reports none of those.
  const meta: string[] = [];
  const builtAt = project.installed?.builtAtSeconds;
  const builtDate =
    built && typeof builtAt === "number" ? formatBuiltDate(builtAt) : null;
  if (builtDate !== null) {
    meta.push(`Built ${builtDate}`);
  }
  // Installed cards show changes in the action row. The workspace
  // keeps this context next to the full build timestamp.
  const updateInBanner = !inWorkspace && built;
  if (unsynced && !updateInBanner) {
    meta.push("Unsynced changes");
  } else if (built && pending && !updateInBanner) {
    meta.push("Waiting on update");
  }
  // `Visit` opens an already-ready Pocket directly (`open_project`, falling
  // back to `start_project` only if it stopped in the meantime). Otherwise it
  // runs `start_project` then `open_project`: `Start` on a stopped live row,
  // `Open` elsewhere. So the word describes what the click actually does.
  const visitBusy =
    (operation === "starting" && !startingOnly) || operation === "opening";
  const visitWord =
    running && statusValue?.ready === true
      ? "Visit"
      : compact
        ? "Start"
        : "Open";
  const [addressHead, addressTail] = splitAddress(
    displayAddress(statusValue?.url ?? ""),
  );
  const usageRunning = running && usage?.state === "running";
  const rawUsageCpu =
    usageRunning &&
    typeof usage.cpuPercent === "number" &&
    Number.isFinite(usage.cpuPercent) &&
    usage.cpuPercent >= 0
      ? usage.cpuPercent
      : null;
  const usableCpuCores =
    typeof cpuCores === "number" && Number.isFinite(cpuCores) && cpuCores > 0
      ? Math.round(cpuCores)
      : null;
  const usageCpu =
    rawUsageCpu !== null
      ? normalizeCpuPercent(rawUsageCpu, usableCpuCores)
      : null;
  const usageMemory = running ? measuredMemory(usage) : null;
  const usageMemoryLimit =
    usageRunning &&
    typeof usage.memoryLimitBytes === "number" &&
    Number.isFinite(usage.memoryLimitBytes) &&
    usage.memoryLimitBytes > 0
      ? usage.memoryLimitBytes
      : null;
  const memoryShare =
    usageMemory !== null && usageMemoryLimit !== null
      ? usageMemory / usageMemoryLimit
      : null;
  const memoryLevel =
    memoryShare === null || memoryShare < HIGH_MEMORY_SHARE
      ? undefined
      : memoryShare < CRITICAL_MEMORY_SHARE
        ? "high"
        : "critical";
  const memoryFigure =
    usageMemory !== null
      ? usageMemoryLimit !== null
        ? `${formatBytes(usageMemory)} / ${formatMemoryCap(usageMemoryLimit)}`
        : formatBytes(usageMemory)
      : null;

  const storageTotal =
    built &&
    typeof storage?.totalBytes === "number" &&
    Number.isFinite(storage.totalBytes) &&
    storage.totalBytes >= 0
      ? storage.totalBytes
      : null;
  const storageData =
    built &&
    typeof storage?.dataBytes === "number" &&
    Number.isFinite(storage.dataBytes) &&
    storage.dataBytes >= 0
      ? storage.dataBytes
      : null;
  const storageImage =
    built &&
    typeof storage?.imageBytes === "number" &&
    Number.isFinite(storage.imageBytes) &&
    storage.imageBytes >= 0
      ? storage.imageBytes
      : null;
  const storageBackups =
    built &&
    typeof storage?.backupsBytes === "number" &&
    Number.isFinite(storage.backupsBytes) &&
    storage.backupsBytes >= 0
      ? storage.backupsBytes
      : null;

  const highCpu = usageCpu !== null && usageCpu >= HIGH_CPU_PERCENT;
  const hasUsage =
    usageCpu !== null || usageMemory !== null || storageTotal !== null;
  const usageId = `creation-usage-${id}`;
  const tailscale = statusValue?.tailscale ?? null;
  const tailscaleEnabled = tailscale?.enabled === true;
  const tailscaleActive =
    tailscale?.active === true && typeof tailscale.url === "string";
  const tailscaleUrl = tailscaleActive ? tailscale!.url! : null;
  const tailscaleDirectUrl =
    tailscaleActive &&
    typeof tailscale?.directUrl === "string" &&
    tailscale.directUrl !== tailscaleUrl
      ? tailscale.directUrl
      : null;
  const tailscaleQrUrl = tailscaleDirectUrl ?? tailscaleUrl;
  const tailscaleNeedsReconnect =
    tailscaleEnabled &&
    !tailscaleActive &&
    running === true &&
    statusValue?.ready === true;
  const tailscaleMeta = tailscaleActive
    ? "Shared"
    : tailscaleNeedsReconnect
      ? "Needs reconnect"
      : tailscaleEnabled
        ? "Paused"
        : "Off";
  const tailscaleReady =
    tailscaleReport.status !== "ready" ||
    tailscaleReport.value.state === "ready";
  const hasUpstreamUpdate =
    upstream?.state === "updateAvailable" || upstream?.state === "diverged";
  const hasLocalUpdate = built && hasChanges;
  const hasWaitingUpdate =
    !inWorkspace && (hasUpstreamUpdate || hasLocalUpdate);
  const upstreamUpdateDetail = hasUpstreamUpdate
    ? upstream.upstreamVersion
      ? `Upstream update available (${formatVersionTag(upstream.upstreamVersion)})`
      : upstream.state === "diverged"
        ? "Upstream update available (local changes)"
        : upstream.behind > 0
          ? `Upstream update available (${upstream.behind} new ${
              upstream.behind === 1 ? "commit" : "commits"
            })`
          : "Upstream update available"
    : null;
  const localUpdateDetail = hasLocalUpdate
    ? unsynced
      ? "Unsynced folder changes waiting on update"
      : imageChanged
        ? "Image version changed in runtime settings"
        : "Saved source changes waiting on update"
    : null;
  const waitingUpdateTooltip = [upstreamUpdateDetail, localUpdateDetail]
    .filter((part): part is string => part !== null)
    .join(" · ");
  // Grid cards gather a waiting update into one banner beside the actions:
  // what is waiting, plus the button that applies it. A local change is
  // applied by the card's own Update; an upstream-only update is reviewed
  // under Manage.
  const showUpdateBanner =
    hasWaitingUpdate && !liveUpdate && queued === null && !(live && backup);
  const showInstalledActions = built && !liveUpdate;
  const showPullEstimate =
    canEstimatePull &&
    pullEstimate !== null &&
    pullEstimate.uncachedCount > 0 &&
    typeof pullEstimate.totalDownloadBytes === "number" &&
    pullEstimate.totalDownloadBytes > 0;
  const showBuildSection =
    !liveUpdate &&
    ((inWorkspace && hasChanges && built) ||
      build !== null ||
      stoppedUpdate !== null ||
      (canBuild && !runtimeReady) ||
      showPullEstimate);
  const bannerHostsBuild = showUpdateBanner && hasLocalUpdate && canBuild;
  // Same colours as the sidebar: blue for a new version upstream, amber once
  // the user's own changes are waiting, alone or alongside one.
  const updateKind = hasLocalUpdate ? "local" : "upstream";
  const updateBannerText = [
    hasLocalUpdate
      ? unsynced
        ? "Unsynced changes"
        : imageChanged
          ? "Image version changed"
          : "Local changes"
      : null,
    upstreamUpdateDetail,
  ]
    .filter((part): part is string => part !== null)
    .join(" · ");
  const renderBuildButton = (className: string) => (
    <button
      type="button"
      className={className}
      disabled={
        buildBusy ||
        !runtimeReady ||
        project.readyToBuild === false ||
        (built && !hasChanges)
      }
      title={
        project.readyToBuild === false
          ? (project.buildBlockers?.[0] ??
            (built
              ? "Update blocked by linked folder validation errors"
              : "Not ready to build"))
          : built && !hasChanges
            ? "No source changes to update"
            : undefined
      }
      onClick={() => onBuild(project, !built)}
    >
      {live && <IconReload size={14} />}
      {build?.running
        ? build.status?.state === "running"
          ? "Building…"
          : "Packaging…"
        : failed
          ? built
            ? "Retry update"
            : "Retry build"
          : built
            ? "Update"
            : "Build and start"}
    </button>
  );

  const shareShortcut = tailscaleQrUrl && (
    <button
      type="button"
      className="creation-address-tailscale"
      aria-label={`Show Tailscale QR code for ${project.manifest.metadata.name}`}
      title="Shared on Tailscale — show QR code"
      onClick={() => onShowTailscaleQr(project, tailscaleQrUrl)}
    >
      {live ? (
        <IconNetwork size={14} />
      ) : (
        <span className="status-pip" data-tone="ok" aria-hidden="true" />
      )}
      Tailscale
    </button>
  );
  const menu = (live || onAskDelete || (running && statusValue?.url)) && (
    <div className="creation-menu" ref={menuRef}>
      <button
        type="button"
        className="creation-menu-button"
        aria-label="More actions"
        title="More actions"
        aria-haspopup="menu"
        aria-expanded={menuOpen}
        onClick={() => setMenuOpen((open) => !open)}
      >
        <IconMore />
      </button>
      {menuOpen && (
        <div className="creation-menu-list" role="menu">
          {live && onSelectProject && (
            <button
              type="button"
              className="creation-menu-item"
              role="menuitem"
              onClick={() => {
                setMenuOpen(false);
                onSelectProject(project.id);
              }}
            >
              Manage
            </button>
          )}
          {compact && (
            <button
              type="button"
              className="creation-menu-item"
              role="menuitem"
              disabled={!canStart}
              onClick={() => {
                setMenuOpen(false);
                onStart(project);
              }}
            >
              Start without opening
            </button>
          )}
          {running && statusValue?.url && (
            <button
              type="button"
              role="menuitem"
              className="creation-menu-item"
              onClick={() => {
                setMenuOpen(false);
                copyAddress(statusValue.url!);
              }}
            >
              Copy address
            </button>
          )}
          {tailscaleUrl && (
            <>
              <button
                type="button"
                role="menuitem"
                className="creation-menu-item"
                onClick={() => {
                  setMenuOpen(false);
                  copyTailscaleUrl(tailscaleUrl);
                }}
              >
                Copy Tailscale URL
              </button>
              <button
                type="button"
                role="menuitem"
                className="creation-menu-item"
                onClick={() => {
                  setMenuOpen(false);
                  onShowTailscaleQr(project, tailscaleQrUrl!);
                }}
              >
                Show Tailscale QR code…
              </button>
            </>
          )}
          {onAskDelete && (
            <>
              {(live || (running && statusValue?.url)) && (
                <div className="creation-menu-divider" role="separator" />
              )}
              <button
                type="button"
                role="menuitem"
                className="creation-menu-item creation-menu-danger"
                disabled={busy}
                onClick={() => {
                  setMenuOpen(false);
                  onAskDelete(project);
                }}
              >
                Delete pocket…
              </button>
              {blockedReason && (
                <p className="creation-menu-note">{blockedReason}</p>
              )}
            </>
          )}
        </div>
      )}
    </div>
  );
  const capture = thumb !== null && (
    <figure className="creation-thumb">
      {/* Enlarge the exact stored capture, preserving its original timestamp. */}
      <button
        type="button"
        className="creation-thumb-button"
        title={formatCapturedFull(thumb.capturedAt)}
        aria-label={`Enlarge the captured view of ${project.manifest.metadata.name}, ${formatCapturedAt(thumb.capturedAt)}`}
        onClick={onEnlargeThumb}
      >
        <img className="creation-thumb-image" src={thumb.dataUrl} alt="" />
      </button>
      <figcaption
        className="creation-thumb-caption"
        title={formatCapturedFull(thumb.capturedAt)}
      >
        <time dateTime={new Date(thumb.capturedAt).toISOString()}>
          {formatCapturedAt(thumb.capturedAt)}
        </time>
      </figcaption>
    </figure>
  );
  const metadata = project.manifest.metadata;
  const description = (
    <p className="creation-description" title={metadata.description}>
      {metadata.description}
    </p>
  );

  return (
    <article className="creation-card" aria-labelledby={nameId}>
      {!live && capture}
      <div
        className={
          inWorkspace
            ? "creation-card-top"
            : "creation-card-top creation-card-top-stacked"
        }
      >
        {inWorkspace ? (
          <h3 id={nameId} className="creation-name">
            Installed app
          </h3>
        ) : (
          <div className="creation-card-title-group">
            <ProjectLogo project={project} running={running} />
            <div className="creation-identity">
              <h3 className="creation-name" aria-labelledby={nameId}>
                {live && onSelectProject ? (
                  <button
                    type="button"
                    className="live-manage"
                    onClick={() => onSelectProject(project.id)}
                    title={`Manage ${metadata.name}`}
                    aria-label={`Manage ${metadata.name}`}
                  >
                    <span id={nameId}>{metadata.name}</span>
                  </button>
                ) : (
                  <span id={nameId}>{metadata.name}</span>
                )}
              </h3>
              {compact && description}
            </div>
            {live && !compact && (
              <>
                {capture}
                {menu}
              </>
            )}
          </div>
        )}
        {live && !compact && description}
        <div className={inWorkspace ? undefined : "creation-card-status-row"}>
          {/* Usage rides on the status instead of its own line: memory in
              grey while things are calm, CPU in amber once it passes
              HIGH_CPU_PERCENT, and both exact figures in a panel on hover or
              keyboard focus. A stopped Pocket shows no figures at all. */}
          <span
            className="creation-card-status"
            tabIndex={hasUsage ? 0 : undefined}
            aria-describedby={hasUsage ? usageId : undefined}
          >
            <span
              className={
                live && (header.tone !== "warn" || backup)
                  ? "visually-hidden"
                  : "creation-state-label"
              }
            >
              <span
                className="status-pip"
                data-tone={header.tone}
                aria-hidden="true"
              />
              <span className="creation-card-status-word">{header.word}</span>
            </span>
            {lan.shares[project.id]?.active && (
              <span
                className="lan-indicator"
                title="Shared on the local network"
              >
                LAN
              </span>
            )}
            {live && memoryShare !== null && !highCpu && (
              <span
                className="live-meter"
                data-level={memoryLevel}
                aria-hidden="true"
              >
                <span
                  style={{ width: `${Math.min(100, memoryShare * 100)}%` }}
                />
              </span>
            )}
            {usageCpu !== null &&
            (highCpu || (live && memoryFigure === null)) ? (
              <span
                className="creation-card-status-figure"
                data-tone={highCpu ? "warn" : undefined}
              >
                {`${live ? "" : "· "}CPU ${formatPercent(usageCpu)}`}
              </span>
            ) : memoryFigure !== null ? (
              <span className="creation-card-status-figure">
                {live ? memoryFigure : `· ${memoryFigure}`}
              </span>
            ) : null}
            {storageTotal !== null && (
              <>
                {(!live ||
                  header.tone === "warn" ||
                  memoryFigure !== null ||
                  (usageCpu !== null && (highCpu || live))) && (
                  <span className="creation-card-status-sep" aria-hidden="true">
                    ·
                  </span>
                )}
                <span
                  className="creation-card-status-figure creation-card-status-storage"
                  title="Total Pocket storage on disk"
                >
                  <IconHardDrive size={12} />
                  <span>{formatBytes(storageTotal)}</span>
                  {live && <span>disk</span>}
                </span>
              </>
            )}
            {hasUsage && (
              <dl
                id={usageId}
                role="tooltip"
                className="creation-usage"
                aria-label="Resource usage"
              >
                {usageCpu !== null && rawUsageCpu !== null && (
                  <div
                    className="creation-usage-item"
                    title={
                      usableCpuCores !== null
                        ? `${formatPercent(usageCpu)} of ${usableCpuCores} ${usableCpuCores === 1 ? "core" : "cores"} (${formatCoreUsage(rawUsageCpu)} / ${usableCpuCores} cores)`
                        : "Container CPU (100% = one core)"
                    }
                  >
                    <dt>CPU</dt>
                    <dd>{formatPercent(usageCpu)}</dd>
                  </div>
                )}
                {memoryFigure !== null && (
                  <div className="creation-usage-item">
                    <dt>Memory</dt>
                    <dd>{memoryFigure}</dd>
                  </div>
                )}
                {storageTotal !== null && (
                  <div className="creation-usage-item">
                    <dt>Storage</dt>
                    <dd>{formatBytes(storageTotal)}</dd>
                  </div>
                )}
                {storageTotal !== null && storageData !== null && (
                  <div className="creation-usage-item creation-usage-subitem">
                    <dt>App data</dt>
                    <dd>{formatBytes(storageData)}</dd>
                  </div>
                )}
                {storageTotal !== null && storageImage !== null && (
                  <div className="creation-usage-item creation-usage-subitem">
                    <dt>
                      {storage && storage.imageCount > 1 ? "Images" : "Image"}
                    </dt>
                    <dd>{formatBytes(storageImage)}</dd>
                  </div>
                )}
                {storageTotal !== null &&
                  storageBackups !== null &&
                  storageBackups > 0 && (
                    <div className="creation-usage-item creation-usage-subitem">
                      <dt>Backups</dt>
                      <dd>{formatBytes(storageBackups)}</dd>
                    </div>
                  )}
              </dl>
            )}
          </span>
        </div>
      </div>
      {/* The one visible trace of lineage on this card: the panel resolved
          this draft's persisted `editedFrom` to an installed record in the
          current catalog, so the card states the parent's real manifest
          name. Nothing else about the card changes. */}
      {!inWorkspace && editedFromName !== undefined && (
        <p className="creation-edited-from">Edited from {editedFromName}</p>
      )}
      {!inWorkspace && !live && description}
      {compact &&
        !showUpdateBanner &&
        !liveUpdate &&
        !backup &&
        typeof builtAt === "number" && (
          <time
            className="live-built"
            title={builtDate ?? undefined}
            dateTime={new Date(builtAt * 1000).toISOString()}
          >
            Built{" "}
            {new Date(builtAt * 1000).toLocaleDateString(undefined, {
              day: "numeric",
              month: "short",
              year: "numeric",
            })}
          </time>
        )}
      {!live && meta.length > 0 && (
        <p className="creation-card-meta">
          {meta.map((item) => (
            <span key={item} className="creation-card-meta-item">
              {item}
            </span>
          ))}
        </p>
      )}

      {showBuildSection && (
        <section
          className="creation-build-section"
          aria-live="polite"
          aria-busy={build?.running === true}
        >
          {inWorkspace && built && unsynced ? (
            <p className="hint creation-update-notice">
              Your linked folder has changes not yet in the installed app.
              Update syncs and installs them while keeping saved data.
            </p>
          ) : inWorkspace && built && pending ? (
            <p className="hint creation-update-notice">
              The saved source has changes ready to install. Update replaces the
              installed version and keeps its saved data.
            </p>
          ) : null}

          {build?.running && (
            <p className="hint strong" role="status">
              {(() => {
                if (build.status?.state !== "running") {
                  return "Packaging your Pocket…";
                }
                const outputLocation = inWorkspace
                  ? "Technical details"
                  : "Manage";
                const elapsed =
                  typeof build.status.elapsedSecs === "number"
                    ? formatElapsedSecs(build.status.elapsedSecs)
                    : null;
                if (build.status.pull) {
                  const summary = formatPullSummary(build.status.pull);
                  return `Building your Pocket — pulling ${build.status.pull.image} (${summary}${elapsed ? `, ${elapsed}` : ""}). Live output is under ${outputLocation}.`;
                }
                if (build.status.step) {
                  return `Building your Pocket — ${build.status.step}${elapsed ? ` (${elapsed})` : ""}. Live output is under ${outputLocation}.`;
                }
                return `Building your Pocket — the live output is under ${outputLocation}.`;
              })()}
            </p>
          )}

          {failed && (
            <p className="error">
              {built ? "The update failed." : "The build failed."}{" "}
              {/* The current invocation's rejection first: a rejected
                  request (busy guard, runtime unavailable, pre-build
                  failure) leaves a previous run's `failed` status
                  remembered, which would mask the real reason. */}
              {build?.error ??
                build?.status?.error ??
                "No reason was reported."}{" "}
              {inWorkspace
                ? "The full output is under Technical details."
                : "The full output is under Manage."}
            </p>
          )}

          {succeeded && !running && (
            <p className="hint strong">
              Saved in your Pockets. Start it when ready.
            </p>
          )}

          {/* On a live card only a failed snapshot is news. Other outcomes
              are listed under Manage, and here would stretch the whole row. */}
          {updateSnapshot &&
            !stoppedUpdate &&
            (!live || updateSnapshot.outcome === "failed") && (
              <p
                className={
                  updateSnapshot.outcome === "failed" ? "error" : "hint"
                }
                role={updateSnapshot.outcome === "failed" ? "alert" : "status"}
              >
                {describeSnapshot(updateSnapshot, "this update")}
              </p>
            )}

          {stoppedUpdate && (
            <>
              {/* A failure just reported above already gives the reason. */}
              {!failed && (
                <p className="error">
                  {describeSnapshot(stoppedUpdate, "the last update")}
                </p>
              )}
              <button
                type="button"
                disabled={
                  buildBusy || !runtimeReady || project.readyToBuild === false
                }
                onClick={() => onSkipSnapshot(project)}
              >
                Update without a snapshot…
              </button>
            </>
          )}

          {canBuild && !runtimeReady && (
            <p className="hint">
              Building is available once the container runtime is ready.
            </p>
          )}

          {showPullEstimate && pullEstimate !== null && (
            <p className="hint creation-pull-estimate">
              Estimated image download:{" "}
              <span className="creation-pull-estimate-size">
                {pullEstimate.complete ? "~" : "at least ~"}
                {formatBytes(pullEstimate.totalDownloadBytes!)}
              </span>
              {pullEstimate.uncachedCount > 1
                ? ` (${pullEstimate.uncachedCount} images)`
                : ""}
            </p>
          )}
        </section>
      )}

      {/* Anchor URL, resource usage, action buttons, and disclosures together
          at the bottom of the card so they stay tightly paired and aligned
          across cards regardless of description length. */}
      <div className="creation-card-footer">
        {built && (
          <section
            className="creation-lifecycle"
            aria-live="polite"
            aria-busy={operation !== null}
          >
            {/* The pip and word in the card header already carry the state, so
                this lane says what to do about it instead of repeating it. */}
            {!runtimeReady ? (
              <p>
                Status and Pocket controls return once the container runtime is
                ready.
              </p>
            ) : compact ? null : statusValue ? (
              <p>
                {/* Friendly copy only: the raw native message can carry the
                    container's internal id and stays under Technical details. */}
                {running ? (
                  statusValue.ready ? (
                    statusValue.url ? (
                      <span className="creation-address">
                        {/* Address and copy are one field that never wraps
                            apart; only the Tailscale badge may drop below. */}
                        <span className="creation-address-field">
                          <button
                            type="button"
                            className="creation-address-text"
                            aria-label={displayAddress(statusValue.url)}
                            title={`Open ${statusValue.url}`}
                            onClick={() => onOpen(project)}
                            disabled={!canOpen}
                          >
                            <span className="creation-address-head">
                              {addressHead}
                            </span>
                            <span className="creation-address-tail">
                              {addressTail}
                            </span>
                          </button>
                          <button
                            type="button"
                            className="creation-address-copy"
                            aria-label="Copy address"
                            title={copied ? "Copied" : "Copy address"}
                            onClick={() => copyAddress(statusValue.url!)}
                          >
                            {copied ? <IconCheckSmall /> : <IconCopy />}
                          </button>
                        </span>
                        {!live && shareShortcut}
                      </span>
                    ) : (
                      "Your Pocket is ready."
                    )
                  ) : (
                    "Still starting — try Open again shortly."
                  )
                ) : degraded ? (
                  "Some services stopped — stop or open to restart."
                ) : (
                  "Ready to open."
                )}
              </p>
            ) : status?.status === "error" ? (
              <p className="error">
                Could not load the Pocket&apos;s status. {status.message}
              </p>
            ) : (
              <p className="muted">Checking the Pocket status…</p>
            )}

            {runtimeReady && (status?.status === "error" || recovering) && (
              <RecoverPocket
                projectId={project.id}
                busy={busy}
                onRunningChange={setRecovering}
                onRecovered={(result) => {
                  setRecoveryNote(describeRecovery(result));
                  onRecovered(project.id, result);
                }}
              />
            )}
            {recoveryNote && stopped && <p role="status">{recoveryNote}</p>}

            {operation && (
              <p className="hint strong">
                {LIFECYCLE_LABELS[operation]}
                {(operation === "starting" || operation === "restarting") &&
                  STARTING_NOTE}
              </p>
            )}

            {operationError && (
              <>
                <div className="error-row">
                  <p className="error">
                    The operation failed. {operationError.message}
                  </p>
                  <button
                    type="button"
                    className="error-dismiss"
                    onClick={onDismissOperationError}
                  >
                    Dismiss
                  </button>
                </div>
                <p className="hint">
                  Status re-checked: Stop is still available if the Pocket is
                  running, and unrelated containers are never changed.
                </p>
              </>
            )}
          </section>
        )}

        {live &&
          dataFeedback &&
          (dataFeedback.keep || dataFeedback.tone === "error") && (
            <div className="creation-backup-result">
              <DataFeedbackNote
                feedback={dataFeedback}
                onDismiss={onDismissDataFeedback}
              />
            </div>
          )}

        {project.readyToBuild === false && (
          <div className="creation-build-blockers" role="status">
            <p className="hint">
              <strong>
                {built ? "Update blocked:" : "Not ready to build:"}
              </strong>{" "}
              {project.buildBlockers && project.buildBlockers.length > 0
                ? project.buildBlockers[0]
                : built
                  ? "Fix the linked folder issue and run `pockets validate`."
                  : "Finish adapting this Pocket in your coding tool and run `pockets validate`."}
            </p>
          </div>
        )}

        <div className="creation-command-row">
          {liveUpdate && <LiveUpdateProgress status={liveUpdate.status} />}
          {live && backup && (
            <BackupProgress
              run={backup}
              detail={
                goesOffline(backup) ? "Offline while data is copied" : undefined
              }
            />
          )}
          {queued && (
            <QueuedNotice
              name={metadata.name}
              kind={built ? "update" : "build"}
              waitingFor={queued.waitingFor}
              onCancel={() => onCancelQueued(project.id)}
            />
          )}
          {live &&
            runtimeReady &&
            running &&
            statusValue?.ready &&
            shareShortcut}
          {showUpdateBanner && (
            <div
              className="creation-card-banner"
              data-update={updateKind}
              role="status"
              title={
                builtDate !== null
                  ? `${waitingUpdateTooltip} · Built ${builtDate}`
                  : waitingUpdateTooltip
              }
            >
              {!live && (
                <span
                  className="status-pip"
                  data-tone="warn"
                  aria-hidden="true"
                />
              )}
              <span className="creation-card-banner-text">
                {updateBannerText}
              </span>
              {bannerHostsBuild
                ? renderBuildButton(
                    "creation-build creation-card-banner-action",
                  )
                : onSelectProject && (
                    <button
                      type="button"
                      className="creation-card-banner-action"
                      onClick={() => onSelectProject(project.id)}
                    >
                      Review
                    </button>
                  )}
            </div>
          )}

          <div className="creation-card-actions">
            <div className="creation-card-buttons">
              {showInstalledActions && (
                <button
                  type="button"
                  className={
                    compact || (buildPrimary && !bannerHostsBuild)
                      ? "creation-visit"
                      : "creation-visit button-primary"
                  }
                  title={compact ? "Start and open in your browser" : undefined}
                  onClick={() => onOpen(project)}
                  disabled={!canOpen}
                >
                  {compact && (
                    <span className="creation-start-icon" aria-hidden="true" />
                  )}
                  {visitBusy
                    ? operation === "opening"
                      ? LIFECYCLE_LABELS.opening
                      : LIFECYCLE_LABELS.starting
                    : visitWord}
                  {compact ? null : live ? (
                    <IconArrowUpRight size={14} />
                  ) : (
                    <IconExternalLink />
                  )}
                </button>
              )}
              {canBuild &&
                queued === null &&
                !liveUpdate &&
                !(live && backup) &&
                !bannerHostsBuild &&
                renderBuildButton(
                  buildPrimary
                    ? "creation-build button-primary"
                    : "creation-build",
                )}
              {onSelectProject && (
                <button
                  type="button"
                  className="creation-chat"
                  title={
                    liveUpdate ? "Open Manage for build output" : undefined
                  }
                  onClick={() => onSelectProject(project.id)}
                >
                  Manage
                </button>
              )}
              {showInstalledActions &&
                !compact &&
                (showStart ? (
                  <button
                    type="button"
                    className="creation-start"
                    aria-label={inWorkspace ? "Start installed app" : undefined}
                    title={startingOnly ? LIFECYCLE_LABELS.starting : "Start"}
                    onClick={() => onStart(project)}
                    disabled={!canStart}
                  >
                    <span className="creation-start-icon" aria-hidden="true" />
                    <span className="creation-lifecycle-label">
                      {startingOnly ? LIFECYCLE_LABELS.starting : "Start"}
                    </span>
                  </button>
                ) : (
                  <button
                    type="button"
                    className="creation-stop"
                    aria-label={inWorkspace ? "Stop installed app" : undefined}
                    title={
                      operation === "stopping"
                        ? LIFECYCLE_LABELS.stopping
                        : "Stop"
                    }
                    onClick={() => onStop(project)}
                    disabled={!canStop}
                  >
                    <span className="creation-stop-icon" aria-hidden="true" />
                    <span className="creation-lifecycle-label">
                      {operation === "stopping"
                        ? LIFECYCLE_LABELS.stopping
                        : "Stop"}
                    </span>
                  </button>
                ))}
              {!live && menu}
            </div>
          </div>
          {compact && (
            <>
              {capture}
              {menu}
            </>
          )}
        </div>

        {/* Secondary controls (Tailscale, Data, Source history, Technical
            details) live only on the Manage view's card. A grid card is a
            glance. The Pocket name opens Manage, which is the
            one place to change settings or run backups and resets. */}
        {inWorkspace && (
          <div className="creation-card-disclosures">
            {blockedReason && (
              <p className="hint creation-blocked-note" role="status">
                Settings, backups and source changes:{" "}
                {lowerFirst(blockedReason)}.
              </p>
            )}
            {built && (
              <LanShare
                key={project.id}
                lan={lan}
                id={project.id}
                minecraft={
                  project.manifest.metadata.id === "docker-minecraft-server"
                }
                ready={runtimeReady && running && statusValue.ready}
                busy={busy}
                url={statusValue?.url}
              />
            )}
            {built && (
              <details
                className="creation-tailscale"
                onToggle={(event) => {
                  if (
                    event.currentTarget.open &&
                    tailscaleReport.status === "idle"
                  ) {
                    onCheckTailscale();
                  }
                }}
              >
                <summary className="section-disclosure">
                  Tailscale
                  <span
                    className={
                      tailscaleActive
                        ? "creation-disclosure-meta creation-tailscale-meta-active"
                        : tailscaleNeedsReconnect
                          ? "creation-disclosure-meta creation-tailscale-meta-warn"
                          : "creation-disclosure-meta"
                    }
                  >
                    {tailscaleMeta}
                  </span>
                </summary>
                <div className="creation-tailscale-body">
                  <div className="creation-tailscale-row">
                    <div className="creation-tailscale-label">
                      <span>Share on your tailnet</span>
                      <p className="hint">
                        Private to your Tailscale devices. Pocket stays bound to
                        localhost.
                      </p>
                    </div>
                    <button
                      type="button"
                      role="switch"
                      className="tailscale-switch"
                      aria-checked={tailscaleEnabled}
                      aria-label={`Share ${project.manifest.metadata.name} on Tailscale`}
                      disabled={
                        busy ||
                        !runtimeReady ||
                        statusValue === null ||
                        (!tailscaleEnabled && !tailscaleReady)
                      }
                      onClick={() =>
                        onToggleTailscale(project, !tailscaleEnabled)
                      }
                    >
                      <span
                        className="tailscale-switch-pip"
                        aria-hidden="true"
                      />
                      {tailscaleBusy
                        ? tailscaleEnabled
                          ? "Stopping…"
                          : "Sharing…"
                        : tailscaleEnabled
                          ? "On"
                          : "Off"}
                    </button>
                  </div>

                  {!tailscaleEnabled &&
                    tailscaleReport.status === "ready" &&
                    tailscaleReport.value.state !== "ready" && (
                      <div className="creation-tailscale-qr-copy">
                        <p className="hint">{tailscaleReport.value.message}</p>
                        <div className="creation-tailscale-actions">
                          <button
                            type="button"
                            onClick={onCheckTailscale}
                            disabled={busy}
                          >
                            Re-check Tailscale
                          </button>
                        </div>
                      </div>
                    )}

                  {tailscaleUrl && (
                    <div className="creation-tailscale-active">
                      <div className="creation-tailscale-url-row">
                        <code
                          className="creation-tailscale-url"
                          title={tailscaleUrl}
                        >
                          {displayAddress(tailscaleUrl)}
                        </code>
                        <button
                          type="button"
                          className="creation-address-copy"
                          aria-label="Copy Tailscale URL"
                          title={
                            tailscaleCopied ? "Copied" : "Copy Tailscale URL"
                          }
                          onClick={() => copyTailscaleUrl(tailscaleUrl)}
                        >
                          {tailscaleCopied ? <IconCheckSmall /> : <IconCopy />}
                        </button>
                      </div>
                      <div className="creation-tailscale-qr-block">
                        <button
                          type="button"
                          className="creation-tailscale-qr-button"
                          aria-label={`Enlarge Tailscale QR code for ${project.manifest.metadata.name}`}
                          onClick={() =>
                            onShowTailscaleQr(project, tailscaleQrUrl!)
                          }
                        >
                          <QrCodeSvg
                            value={tailscaleQrUrl!}
                            label={`QR code for ${project.manifest.metadata.name} Tailscale URL`}
                            size={104}
                          />
                        </button>
                        <div className="creation-tailscale-qr-copy">
                          <p className="hint">
                            {tailscaleDirectUrl
                              ? "Named shortcut (above) works while the Pockets daemon is running. The QR code and direct port URL stay reachable even if the daemon is stopped."
                              : "Scan from another device on your Tailscale network. Stays reachable while this host and Pocket are running."}
                          </p>
                          {tailscaleDirectUrl && (
                            <p className="creation-tailscale-direct">
                              Direct:{" "}
                              <code title={tailscaleDirectUrl}>
                                {displayAddress(tailscaleDirectUrl)}
                              </code>
                            </p>
                          )}
                          {tailscale?.message && (
                            <p className="hint">{tailscale.message}</p>
                          )}
                          <div className="creation-tailscale-actions">
                            <button
                              type="button"
                              onClick={() =>
                                copyTailscaleDirectUrl(tailscaleQrUrl!)
                              }
                            >
                              {tailscaleDirectCopied ? "Copied" : "Copy URL"}
                            </button>
                            <button
                              type="button"
                              onClick={() =>
                                onShowTailscaleQr(project, tailscaleQrUrl!)
                              }
                            >
                              Enlarge QR
                            </button>
                          </div>
                        </div>
                      </div>
                    </div>
                  )}

                  {tailscaleEnabled && !tailscaleActive && (
                    <div className="creation-tailscale-qr-copy">
                      <p className="hint">
                        {tailscale?.message ??
                          "Paused while stopped — will share automatically when started."}
                      </p>
                      {tailscaleNeedsReconnect && (
                        <div className="creation-tailscale-actions">
                          <button
                            type="button"
                            disabled={busy || !runtimeReady}
                            onClick={() => onToggleTailscale(project, true)}
                          >
                            {tailscaleBusy ? "Reconnecting…" : "Reconnect"}
                          </button>
                        </div>
                      )}
                    </div>
                  )}

                  {tailscaleError && (
                    <div className="error-row">
                      <p className="error" role="alert">
                        {tailscaleError}
                      </p>
                      <button
                        type="button"
                        className="error-dismiss"
                        onClick={onDismissTailscaleError}
                      >
                        Dismiss
                      </button>
                    </div>
                  )}
                </div>
              </details>
            )}
            {built && (
              <InstalledRuntimeControls
                project={project}
                running={running}
                statusLoading={status?.status === "loading"}
                runtimeReady={runtimeReady}
                busy={busy}
                restarting={operation === "restarting"}
                services={
                  status?.status === "ready" ? status.value.services : undefined
                }
                runtimeOverview={runtimeOverview}
                usageByProject={usageByProject}
                otherRunningContext={otherRunningContext}
                onUpdated={() => {
                  onDismissOperationError();
                  onRestored();
                }}
                onRestart={(override) => onRestart(override ?? project)}
              />
            )}
            <details
              className="creation-data"
              onToggle={(event) => {
                const isOpen = event.currentTarget.open;
                setDataOpen(isOpen);
                if (isOpen && built && !storage && onRefreshStorage) {
                  onRefreshStorage();
                }
              }}
            >
              <summary className="section-disclosure">
                Data
                <span className="creation-disclosure-meta">
                  {project.lastSnapshot?.outcome === "failed" && (
                    <>
                      <span className="storage-meta-warn">
                        Last snapshot failed
                      </span>
                      {" · "}
                    </>
                  )}
                  {storageTotal !== null && (
                    <>
                      <span className="creation-data-meta-size">
                        {formatBytes(storageTotal)}
                      </span>
                      {" · "}
                    </>
                  )}
                  <span>
                    {built
                      ? project.runtimeBinding?.engine === "docker"
                        ? "Local Docker volume"
                        : "Local Podman volume"
                      : "Volume created on build"}
                  </span>
                  {" · "}
                  <span>
                    {
                      (project.installed?.manifest ?? project.manifest).storage
                        .path
                    }
                  </span>
                </span>
              </summary>
              <div className="creation-data-body">
                {built &&
                  (storage !== null || onRefreshStorage !== undefined) && (
                    <div className="creation-data-storage">
                      <div className="creation-data-storage-header">
                        <span className="creation-data-storage-title">
                          <IconHardDrive size={13} />
                          <span>Storage on disk</span>
                        </span>
                        <div className="creation-data-storage-header-right">
                          <span className="creation-data-storage-total">
                            {storageTotal !== null
                              ? formatBytes(storageTotal)
                              : storageRefreshing
                                ? "Measuring…"
                                : "—"}
                          </span>
                          {onRefreshStorage && (
                            <button
                              type="button"
                              className="creation-data-storage-refresh"
                              aria-label="Refresh storage usage"
                              disabled={storageRefreshing || !runtimeReady}
                              onClick={onRefreshStorage}
                            >
                              <IconReload size={12} />
                              <span>
                                {storageRefreshing ? "Refreshing…" : "Refresh"}
                              </span>
                            </button>
                          )}
                        </div>
                      </div>
                      {storage !== null && (
                        <>
                          <dl className="creation-data-storage-list">
                            <div className="creation-data-storage-row">
                              <dt>App data</dt>
                              <dd>
                                {storageData !== null
                                  ? formatBytes(storageData)
                                  : "—"}
                              </dd>
                            </div>
                            {storage.volumes && storage.volumes.length > 1 && (
                              <div className="creation-data-storage-volumes">
                                {storage.volumes.map((vol) => (
                                  <div
                                    key={vol.name}
                                    className="creation-data-storage-subrow"
                                  >
                                    <dt>
                                      <code>{vol.label}</code>
                                    </dt>
                                    <dd>
                                      {vol.bytes !== null
                                        ? formatBytes(vol.bytes)
                                        : "—"}
                                    </dd>
                                  </div>
                                ))}
                              </div>
                            )}
                            <div className="creation-data-storage-row">
                              <dt>
                                {storage.imageCount > 1
                                  ? `Container images (${storage.imageCount})`
                                  : "Container image"}
                              </dt>
                              <dd>
                                {storageImage !== null
                                  ? formatBytes(storageImage)
                                  : "—"}
                              </dd>
                            </div>
                            <div className="creation-data-storage-row">
                              <dt>
                                Data snapshots
                                {storage.backupCount > 0
                                  ? ` (${storage.backupCount})`
                                  : ""}
                              </dt>
                              <dd>{formatBytes(storage.backupsBytes)}</dd>
                            </div>
                          </dl>
                          <p className="hint creation-data-storage-footnote">
                            Image layers may be shared across Pockets. External
                            folders and drives are not included.
                          </p>
                        </>
                      )}
                    </div>
                  )}
                <p className="hint creation-data-note">
                  {built
                    ? project.runtimeBinding?.engine === "docker"
                      ? "Saved inside Docker, separate from your source folder. Removed if you delete this Pocket."
                      : "Saved inside Podman, separate from your source folder. Removed if you delete this Pocket."
                    : "A local container volume is created when built, separate from your source folder and preview data."}
                </p>
                {built && (
                  <>
                    <div className="creation-data-actions">
                      {backup ? (
                        <>
                          <BackupProgress run={backup} />
                          <button
                            type="button"
                            disabled={backup.cancelling}
                            onClick={() => onCancelExportData(project)}
                          >
                            {backup.cancelling
                              ? "Cancelling…"
                              : "Cancel export"}
                          </button>
                        </>
                      ) : (
                        <>
                          <button
                            type="button"
                            disabled={busy || !runtimeReady}
                            onClick={() => onExportData(project)}
                          >
                            Export backup…
                          </button>
                          <button
                            type="button"
                            disabled={busy || !runtimeReady}
                            onClick={() => onAskRestoreData(project)}
                          >
                            Restore backup…
                          </button>
                          <button
                            type="button"
                            className="creation-data-whole"
                            disabled={busy || !runtimeReady}
                            onClick={() => onExportData(project, true)}
                          >
                            Back up whole Pocket…
                          </button>
                        </>
                      )}
                    </div>
                    {backup ? (
                      <p className="hint creation-data-reason">
                        {goesOffline(backup) &&
                          "This Pocket is offline while its data is copied, then starts again. "}
                        Keep Pockets open until the backup finishes.
                      </p>
                    ) : (
                      (busy || !runtimeReady) &&
                      dataBlockedReason && (
                        <p className="hint creation-data-reason">
                          {dataBlockedReason}.
                        </p>
                      )
                    )}
                    {dataFeedback && (
                      <DataFeedbackNote
                        feedback={dataFeedback}
                        onDismiss={onDismissDataFeedback}
                      />
                    )}
                    <PreUpdateSnapshots
                      projectId={project.id}
                      open={dataOpen}
                      installedDigest={installedDigest}
                      lastSnapshot={project.lastSnapshot}
                      runtimeReady={runtimeReady}
                      busy={busy}
                      reloadKey={restoreCount}
                      onRestored={(result) =>
                        onSnapshotRestored(project.id, result)
                      }
                    />
                    <div className="creation-data-reset">
                      <div className="creation-data-reset-text">
                        <span>Reset data</span>
                        <span className="hint">
                          Erase everything this Pocket has saved.
                        </span>
                      </div>
                      <button
                        type="button"
                        className="creation-delete"
                        aria-label="Reset data"
                        disabled={busy || !runtimeReady}
                        onClick={() => onAskResetData(project)}
                      >
                        Reset…
                      </button>
                    </div>
                  </>
                )}
              </div>
            </details>

            {/* Upstream Git updates (for Hub/GitHub-pulled, remote-tracked, or multi-source Pockets). */}
            {(project.developmentLinked ||
              Object.keys(project.manifest.sources ?? {}).length > 0) && (
              <UpstreamUpdates
                projectId={project.id}
                built={built}
                workingDigest={project.sourceDigest}
                disabled={busy}
                onPulled={onRestored}
                onStatusChange={
                  onUpstreamStatusChange
                    ? (status) => onUpstreamStatusChange(project.id, status)
                    : undefined
                }
              />
            )}

            {/* Versions: what was made live, and what changed each time. */}
            {built && (
              <Versions
                projectId={project.id}
                workingDigest={project.sourceDigest}
                installedDigest={installedDigest}
                liveSince={project.installed?.builtAtSeconds ?? null}
                disabled={busy}
                onRestored={onRestored}
              />
            )}

            {/* A linked folder is the source: undo happens there (git or the
                coding tool), so Pockets' snapshot restore is only offered
                when its managed copy is the only source. */}
            {!project.developmentLinked && (
              <RevisionHistory
                projectId={project.id}
                workingDigest={project.sourceDigest}
                installedDigest={installedDigest}
                onRestored={onRestored}
                disabled={busy}
              />
            )}

            <div className="creation-details-disclosure">
              <button
                type="button"
                className="section-disclosure"
                aria-expanded={expanded}
                aria-controls={detailsId}
                onClick={() => setExpanded((open) => !open)}
              >
                Technical details
              </button>

              {expanded && (
                <div id={detailsId} className="creation-review">
                  {build?.status &&
                    (() => {
                      const status = build.status;
                      const pull = status.pull ?? null;
                      const elapsed =
                        typeof status.elapsedSecs === "number"
                          ? formatElapsedSecs(status.elapsedSecs)
                          : null;
                      // Never display 100% while an image pull is still active
                      // (layers may still be extracting, or config/manifest writing).
                      const pullBytePercent =
                        pull &&
                        typeof pull.totalBytes === "number" &&
                        pull.totalBytes > 0 &&
                        typeof pull.downloadedBytes === "number" &&
                        pull.downloadedBytes > 0
                          ? Math.min(
                              99,
                              Math.floor(
                                (pull.downloadedBytes / pull.totalBytes) * 100,
                              ),
                            )
                          : null;
                      const pullLayerPercent =
                        pull &&
                        typeof pull.totalLayers === "number" &&
                        pull.totalLayers > 0 &&
                        pull.completedLayers > 0
                          ? Math.min(
                              99,
                              Math.floor(
                                (pull.completedLayers / pull.totalLayers) * 100,
                              ),
                            )
                          : null;
                      const pullPercent = pullBytePercent ?? pullLayerPercent;
                      const buildMeta =
                        build.running && status.state === "running"
                          ? pull
                            ? [formatPullSummary(pull), elapsed]
                                .filter(Boolean)
                                .join(" · ")
                            : [status.step, elapsed].filter(Boolean).join(" · ")
                          : !build.running && elapsed
                            ? status.state === "succeeded"
                              ? `Completed in ${elapsed}`
                              : `Finished in ${elapsed}`
                            : null;
                      const progressDetail =
                        pull?.lastStatus ?? status.step ?? null;
                      const terminalTone =
                        build.running && status.state === "running"
                          ? "warn"
                          : status.state === "succeeded"
                            ? "ok"
                            : status.state === "failed"
                              ? "danger"
                              : "idle";
                      return (
                        <div className="creation-terminal creation-build-log-block">
                          <div className="creation-terminal-bar creation-build-log-header">
                            <div className="creation-terminal-title-group">
                              <span
                                className="creation-terminal-dot"
                                data-tone={terminalTone}
                                aria-hidden="true"
                              />
                              <h5 className="creation-review-title">
                                {pull
                                  ? `Pulling ${pull.image}`
                                  : "Build output"}
                              </h5>
                            </div>
                            {buildMeta && (
                              <span className="creation-build-meta">
                                {buildMeta}
                              </span>
                            )}
                          </div>
                          {build.running &&
                            status.state === "running" &&
                            (pull || status.step) && (
                              <div className="creation-build-progress">
                                <div className="creation-build-progress-row">
                                  <div
                                    className="creation-build-progress-track"
                                    role="progressbar"
                                    aria-label={
                                      pull
                                        ? `Pulling ${pull.image}`
                                        : (status.step ?? "Build progress")
                                    }
                                    aria-valuemin={0}
                                    aria-valuemax={100}
                                    aria-valuenow={pullPercent ?? undefined}
                                  >
                                    <div
                                      className={
                                        pullPercent !== null
                                          ? "creation-build-progress-fill"
                                          : "creation-build-progress-fill is-indeterminate"
                                      }
                                      style={
                                        pullPercent !== null
                                          ? { width: `${pullPercent}%` }
                                          : undefined
                                      }
                                    />
                                  </div>
                                  {pullPercent !== null && (
                                    <span className="creation-build-progress-pct">
                                      {pullPercent}%
                                    </span>
                                  )}
                                </div>
                                {progressDetail && (
                                  <p className="creation-build-progress-detail">
                                    {progressDetail}
                                  </p>
                                )}
                              </div>
                            )}
                          {/* Native-owned log, escaped as a text child like the
                            Containerfile. */}
                          {status.log !== "" && (
                            <pre
                              ref={buildLogRef}
                              className="creation-build-log"
                              onScroll={(event) => {
                                const el = event.currentTarget;
                                stickBuildLogToBottomRef.current =
                                  el.scrollHeight -
                                    el.scrollTop -
                                    el.clientHeight <
                                  24;
                              }}
                            >
                              {status.log}
                            </pre>
                          )}
                          {status.truncated && (
                            <p className="hint creation-log-truncated">
                              The log is longer than native keeps — earlier
                              output was trimmed.
                            </p>
                          )}
                        </div>
                      );
                    })()}

                  <ul className="creation-notes">
                    <li>
                      Building runs the app&apos;s generated Containerfile
                      instructions and can download packages from the internet.
                      Build code you trust.
                    </li>
                    <li>
                      Imports are filtered snapshots: local data,{" "}
                      <code>.env</code> files, and dependency caches are not
                      included.
                    </li>
                    <li>
                      The installed Pocket runs from a snapshot. Link a
                      development folder and use Build and start or Update to
                      sync and apply later edits into the same Pocket.
                    </li>
                    <li>
                      Each Pocket keeps its data in its own volume; your
                      original folder is never modified.
                    </li>
                  </ul>

                  <div className="creation-review-section creation-terminal">
                    <div className="creation-terminal-bar">
                      <h5 className="creation-review-title">Containerfile</h5>
                      <span className="creation-meta">
                        {project.containerfile.split(/\r?\n/).length} lines
                      </span>
                    </div>
                    {/* Rendered as a text child, so React escapes the untrusted
                      Containerfile; it is never interpreted as markup. */}
                    <pre className="creation-containerfile">
                      {project.containerfile}
                    </pre>
                  </div>

                  <div className="creation-review-section creation-terminal">
                    <div className="creation-terminal-bar">
                      <h5 className="creation-review-title">Snapshot files</h5>
                      <span className="creation-meta">
                        {project.files.length} files ·{" "}
                        {formatBytes(project.totalBytes)}
                      </span>
                    </div>
                    <ul className="creation-files">
                      {project.files.map((file) => (
                        <li key={file}>
                          <FileIcon path={file} />
                          <code>{file}</code>
                        </li>
                      ))}
                    </ul>
                  </div>

                  <div className="creation-digest-list">
                    <p className="creation-digest">
                      Working source digest{" "}
                      <code>{shortDigest(project.sourceDigest)}</code>
                    </p>

                    {project.installed != null && (
                      <p className="creation-digest">
                        Installed source digest{" "}
                        <code>
                          {shortDigest(project.installed.sourceDigest)}
                        </code>{" "}
                        {pending
                          ? "— waiting on Update"
                          : "— matches the working source"}
                      </p>
                    )}

                    {builtImage !== null && (
                      <p className="creation-digest">
                        Built image <code>{shortImageId(builtImage)}</code>
                      </p>
                    )}

                    {statusValue && (
                      <p className="creation-digest">
                        Status message {statusValue.message}
                      </p>
                    )}
                  </div>
                </div>
              )}
            </div>
          </div>
        )}
      </div>
    </article>
  );
}
