import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "./api";
import AppUpdateModal, { type AppUpdateStatus } from "./AppUpdateModal";
import AuthGateModal from "./AuthGateModal";
import { ExternalDrivesControl } from "./ExternalDrivesControl";
import FolderPickerModal from "./FolderPickerModal";
import CreationPanel, {
  type LoadState,
  type PocketCatalog,
  type PocketStorageUsage,
  type Project,
  type StorageSnapshot,
} from "./CreationPanel";
import PocketSidebar, {
  type PocketUsage,
  type ResourceSnapshot,
} from "./PocketSidebar";
import ExternalWorkspace, {
  buildStarterPrompt,
  type PocketizeSourceInfo,
} from "./ExternalWorkspace";
import type { GuidedPreviewPhase } from "./ExampleGuidedPreview";
import {
  summarizeUpstreamStatus,
  type UpstreamStatus,
  type UpstreamSummary,
} from "./UpstreamUpdates";
import { useScrollFade } from "./useScrollFade";

const UPSTREAM_INITIAL_DELAY_MS = 5_000;
const UPSTREAM_POLL_INTERVAL_MS = 4 * 60 * 60 * 1000;
const STORAGE_POLL_INTERVAL_MS = 60_000;

const POCKETIZE_HANDOFF_STORAGE_KEY = "pockets:pocketize-handoff";
const DISMISSED_SETUP_PROMPTS_STORAGE_KEY = "pockets:dismissed-setup-prompts";

function loadDismissedSetupPrompts(): string[] {
  try {
    const raw = window.localStorage.getItem(
      DISMISSED_SETUP_PROMPTS_STORAGE_KEY,
    );
    if (!raw) return [];
    const parsed = JSON.parse(raw) as unknown;
    if (Array.isArray(parsed)) {
      return parsed.filter((item): item is string => typeof item === "string");
    }
  } catch {
    // Ignore storage read errors in restricted environments.
  }
  return [];
}

function saveDismissedSetupPrompts(ids: string[]): void {
  try {
    if (ids.length === 0) {
      window.localStorage.removeItem(DISMISSED_SETUP_PROMPTS_STORAGE_KEY);
    } else {
      window.localStorage.setItem(
        DISMISSED_SETUP_PROMPTS_STORAGE_KEY,
        JSON.stringify(ids),
      );
    }
  } catch {
    // Ignore storage write errors in restricted environments.
  }
}

function loadPocketizeSources(): Record<string, PocketizeSourceInfo> {
  try {
    const raw = window.sessionStorage.getItem(POCKETIZE_HANDOFF_STORAGE_KEY);
    if (!raw) return {};
    const parsed = JSON.parse(raw) as unknown;
    if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) {
      return parsed as Record<string, PocketizeSourceInfo>;
    }
  } catch {
    // Ignore storage read errors in restricted environments.
  }
  return {};
}

function savePocketizeSources(
  sources: Record<string, PocketizeSourceInfo>,
): void {
  try {
    if (Object.keys(sources).length === 0) {
      window.sessionStorage.removeItem(POCKETIZE_HANDOFF_STORAGE_KEY);
    } else {
      window.sessionStorage.setItem(
        POCKETIZE_HANDOFF_STORAGE_KEY,
        JSON.stringify(sources),
      );
    }
  } catch {
    // Ignore storage write errors in restricted environments.
  }
}
import NewProject from "./NewProject";
import PreviewPanel, { type PreviewBounds } from "./PreviewPanel";
import { useProjectPreview } from "./useProjectPreview";
import ResourceMonitor from "./ResourceMonitor";
import { EncryptedBackups } from "./EncryptedBackups";
import { TailscaleStatusPanel, type TailscaleReport } from "./TailscaleShare";
import { usePocketRoute } from "./usePocketRoute";
import { IconButton, Segmented, StatusPip } from "./Status";
import {
  IconAlertTriangle,
  IconMoon,
  IconPanelLeft,
  IconPanelRight,
  IconReload,
  IconSun,
} from "./Icons";
import { TitleBar } from "./TitleBar";
import { ColumnDivider } from "./ColumnDivider";
import { FullscreenProvider, useFullscreen } from "./useFullscreen";
import { OverlayProvider } from "./OverlayContext";
import { formatMemoryCap } from "./formatBytes";
import {
  estimatePodmanVmMemoryMib,
  evaluateStartMemoryWarning,
  maxSafePodmanMemoryMib,
  PODMAN_VM_MEMORY_PRESETS_MIB,
  type StartMemoryWarning,
} from "./memoryBudget";
import { MemoryWarningModal } from "./MemoryWarningModal";
import {
  CHAT_MIN_WIDTH,
  PREVIEW_MIN_WIDTH,
  SIDEBAR_MAX_WIDTH,
  SIDEBAR_MIN_WIDTH,
  loadLayout,
  saveLayout,
  type LayoutState,
} from "./layout";
import {
  applyTheme,
  loadThemeMode,
  resolveTheme,
  saveThemeMode,
  watchSystemTheme,
  type ResolvedTheme,
  type ThemeMode,
} from "./theme";

type EngineKind = "podman" | "docker";

/** Active container runtime detection report returned by `detect_runtime`. */
interface DetectionReport {
  state: "missing" | "unavailable" | "ready";
  message: string;
  version: string | null;
  cpuCores?: number | null;
  hostCpuCores?: number | null;
  engine?: EngineKind | null;
  provider?: string | null;
  memoryBytes?: number | null;
  rootless?: boolean | null;
  secretsMode?: "nativeEngineSecrets" | "ephemeralEnvFile" | null;
}

interface EngineCapabilities {
  version?: string | null;
  cpuCores?: number | null;
  hostCpuCores?: number | null;
  memoryBytes?: number | null;
  hostMemoryBytes?: number | null;
  rootless?: boolean | null;
  vmIsolated: boolean;
  secretsMode: "nativeEngineSecrets" | "ephemeralEnvFile";
  nativeVolumeTransfer: boolean;
  offlineInternalLoopbackSupported: boolean;
  externalDrivesShared?: boolean | null;
}

interface EngineDetection {
  engine: EngineKind;
  state: "missing" | "unavailable" | "ready";
  message: string;
  identity?: {
    engine: EngineKind;
    instanceId?: string | null;
    provider?: string | null;
    context?: string | null;
  } | null;
  capabilities: EngineCapabilities;
  warnings?: string[];
}

interface RuntimeOverview {
  defaultEngine: EngineKind;
  configuredDefault?: EngineKind | null;
  engines: EngineDetection[];
  active: EngineDetection;
  warnings?: string[];
}

const STATE_LABELS: Record<DetectionReport["state"], string> = {
  ready: "Ready",
  unavailable: "Unavailable",
  missing: "Not installed",
};

/**
 * The cross-platform web daemon serves the frontend over loopback HTTP, so
 * the local Pockets backend is always available in the browser.
 */
const inTauri = true;

function errorMessage(err: unknown): string {
  if (typeof err === "string") return err;
  if (err instanceof Error) return err.message;
  return "The request failed for an unknown reason.";
}

/**
 * Catalog snapshots. CreationPanel is the single owner of catalog state and
 * publishes snapshots through `onCatalogChange`; App only mirrors the latest
 * one for the sidebar, the header count and not-found detection. Until the
 * first snapshot lands the store is honestly loading; in a plain browser
 * nothing will ever publish, so the sidebar gets an honest empty instead of
 * a spinner that can never finish.
 */
const LOADING_CATALOG: PocketCatalog = {
  projects: [],
  statuses: {},
  loading: true,
  error: null,
  buildingProjectId: null,
};

const EMPTY_CATALOG: PocketCatalog = { ...LOADING_CATALOG, loading: false };

/**
 * Wires the preview panel's reserved rect to the native pane
 * (docs/live-preview.md "The preview pane"): every rect PreviewPanel reports
 * on mount or resize is forwarded to `project_preview_set_bounds`, and the pane
 * is torn down with `project_preview_hide` when the panel unmounts, the preview
 * session switches, or the pane is told to step aside (`visible`, v3 §9 —
 * an in-app overlay is open and the native view would draw on top of it).
 * App feeds this hook the route-effective session id, so moving to another
 * pocket or to the management page hides the pane exactly like a session
 * switch does.
 *
 * Becoming visible again re-reports the most recent rect, so an overlay
 * closing restores the pane exactly where the panel says it belongs (v3
 * §9.3); reports arriving while hidden are stored, not dropped, and
 * PreviewPanel's rAF coalescing keeps them honest.
 *
 * Deliberately unthrottled beyond the panel's own rAF pass: the spike
 * measured a native move round trip at median 1 ms (spikes/pane/RESULTS.md),
 * and native decides each report against the preview registry (create, move,
 * reclaim, or skip). Rejections are silent because placement is advisory:
 * the panel keeps its in-card fallback UI, and the next report corrects a
 * missed one. A null session — the state until the generation slice hands
 * its id over — has no pane to address, so both directions no-op.
 */
export function usePreviewPane(
  previewSessionId: string | null,
  visible: boolean,
) {
  const latestBoundsRef = useRef<PreviewBounds | null>(null);

  const send = useCallback((sessionId: string, bounds: PreviewBounds) => {
    void invoke("project_preview_set_bounds", {
      projectId: sessionId,
      x: bounds.x,
      y: bounds.y,
      width: bounds.width,
      height: bounds.height,
    }).catch(() => {
      // Advisory placement: the next ResizeObserver report retries.
    });
  }, []);

  const handlePreviewBounds = useCallback(
    (bounds: PreviewBounds) => {
      if (previewSessionId === null) return;
      latestBoundsRef.current = bounds;
      if (!visible) return;
      send(previewSessionId, bounds);
    },
    [previewSessionId, visible, send],
  );

  useEffect(() => {
    if (previewSessionId === null) {
      latestBoundsRef.current = null;
      return;
    }
    const sessionId = previewSessionId;
    if (!visible) {
      // Step aside for an overlay: hide exactly like a collapse would; the
      // session itself stays bound and the panel keeps its state.
      void invoke("project_preview_hide", { projectId: sessionId }).catch(
        () => {
          /* best effort, same as the cleanup path */
        },
      );
      return;
    }
    // (Re)showing: hand the pane the freshest rect the panel reported.
    const latest = latestBoundsRef.current;
    if (latest !== null) send(sessionId, latest);
    // Runs on unmount and before every session switch or hide; native skips
    // the request when the visible pane belongs to another session.
    return () => {
      void invoke("project_preview_hide", { projectId: sessionId }).catch(
        () => {
          // Best effort: native also reclaims the pane when the preview
          // itself stops, and a late hide stays harmless.
        },
      );
    };
  }, [previewSessionId, visible, send]);

  return handlePreviewBounds;
}

export default function App() {
  const { route, selectProject, newPocket, showLivePockets, showDrafts } =
    usePocketRoute();
  // Theme mode (pockets-design-update-v2.md §9): "system" follows
  // prefers-color-scheme and keeps following it live; a manual override is
  // persisted. Both switch by changing the data-theme attribute only — no
  // reload, and nothing hard-codes a hex value.
  const [themeMode, setThemeMode] = useState<ThemeMode>(() => loadThemeMode());
  const [resolvedTheme, setResolvedTheme] = useState<ResolvedTheme>(() =>
    resolveTheme(themeMode),
  );
  useEffect(() => {
    setResolvedTheme(applyTheme(themeMode));
    if (themeMode !== "system") return;
    return watchSystemTheme(() => setResolvedTheme(applyTheme("system")));
  }, [themeMode]);
  const changeThemeMode = useCallback((mode: ThemeMode) => {
    saveThemeMode(mode);
    setThemeMode(mode);
  }, []);
  const toggleTheme = useCallback(() => {
    changeThemeMode(resolvedTheme === "dark" ? "light" : "dark");
  }, [changeThemeMode, resolvedTheme]);
  const isWorkspace = route.page === "workspace";
  // The two catalog pages ("Live pockets", "Drafts") share the shell
  // plumbing below (mounted-but-hidden panel, secondary management); which
  // record each shows is the panel's `page` prop, and which words lead the
  // page's title row follows the same route.
  const isCatalogPage = route.page === "live" || route.page === "drafts";
  const routeProjectId = isWorkspace ? route.projectId : null;

  // Column layout (pockets-design-update-v2.md §5, v3 §6/§8): the shell is
  // always columns — pockets sidebar, chat, divider, preview rail — and
  // never reflows panels on top of each other. The two side columns collapse
  // through the title-row toggles; the divider sets the preview width in px
  // or resets to the built-in ratio (`null`). Choices persist across
  // launches.
  const [layout, setLayout] = useState<LayoutState>(() => loadLayout());
  const toggleSidebar = useCallback(() => {
    setLayout((current) => {
      const next: LayoutState = {
        ...current,
        sidebarCollapsed: !current.sidebarCollapsed,
      };
      saveLayout(next);
      return next;
    });
  }, []);
  const togglePreview = useCallback(() => {
    setLayout((current) => {
      const next: LayoutState = {
        ...current,
        previewCollapsed: !current.previewCollapsed,
      };
      saveLayout(next);
      return next;
    });
  }, []);
  const expandPreview = useCallback(() => {
    setLayout((current) => {
      if (!current.previewCollapsed) return current;
      const next: LayoutState = {
        ...current,
        previewCollapsed: false,
      };
      saveLayout(next);
      return next;
    });
  }, []);
  const setSidebarWidth = useCallback((width: number | null) => {
    setLayout((current) => {
      if (current.sidebarWidth === width) return current;
      const next: LayoutState = { ...current, sidebarWidth: width };
      saveLayout(next);
      return next;
    });
  }, []);
  const setPreviewWidth = useCallback((width: number | null) => {
    setLayout((current) => {
      if (current.previewWidth === width) return current;
      const next: LayoutState = { ...current, previewWidth: width };
      saveLayout(next);
      return next;
    });
  }, []);

  // Divider geometry (v3 §6.2): the sidebar stays between 248px and 380px
  // (yielding further on tight windows so chat and preview keep their 360px
  // and 340px floors). `window.innerWidth` is the honest stand-in for the
  // shell width: the shell is the full window at every width.
  const [windowWidth, setWindowWidth] = useState(() => window.innerWidth);
  useEffect(() => {
    const onResize = () => setWindowWidth(window.innerWidth);
    window.addEventListener("resize", onResize);
    return () => window.removeEventListener("resize", onResize);
  }, []);
  // Live drag values stay out of `layout` (and out of storage) until the
  // interaction ends — a 60 Hz drag must not hammer localStorage (v3 §8.2).
  const [dragSidebarWidth, setDragSidebarWidth] = useState<number | null>(null);
  const [dragPreviewWidth, setDragPreviewWidth] = useState<number | null>(null);
  const sidebarMax = Math.max(
    SIDEBAR_MIN_WIDTH,
    Math.min(
      SIDEBAR_MAX_WIDTH,
      windowWidth -
        1 -
        CHAT_MIN_WIDTH -
        (isWorkspace && !layout.previewCollapsed ? 1 + PREVIEW_MIN_WIDTH : 0),
    ),
  );
  const clampSidebarWidth = useCallback(
    (value: number) =>
      Math.min(sidebarMax, Math.max(SIDEBAR_MIN_WIDTH, Math.round(value))),
    [sidebarMax],
  );
  const explicitSidebarWidth = dragSidebarWidth ?? layout.sidebarWidth;
  const activeSidebarWidth = clampSidebarWidth(
    explicitSidebarWidth ?? SIDEBAR_MIN_WIDTH,
  );
  const commitSidebarWidth = useCallback(
    (width: number | null) => {
      setDragSidebarWidth(null);
      setSidebarWidth(width);
    },
    [setSidebarWidth],
  );
  const workspaceWidth = Math.max(
    0,
    windowWidth - (layout.sidebarCollapsed ? 0 : activeSidebarWidth + 1),
  );
  const dividerMax = Math.max(
    PREVIEW_MIN_WIDTH,
    workspaceWidth - 1 - CHAT_MIN_WIDTH,
  );
  const clampPreviewWidth = useCallback(
    (value: number) =>
      Math.min(dividerMax, Math.max(PREVIEW_MIN_WIDTH, Math.round(value))),
    [dividerMax],
  );
  // Explicit width while set (persisted or mid-drag); otherwise the built-in
  // `1fr 1.2fr` ratio, mirrored in px for the divider's aria value and for
  // the width a drag starts from.
  const explicitPreviewWidth = dragPreviewWidth ?? layout.previewWidth;
  const dividerWidth = clampPreviewWidth(
    explicitPreviewWidth ?? ((workspaceWidth - 1) * 1.2) / 2.2,
  );
  const commitPreviewWidth = useCallback(
    (width: number | null) => {
      setDragPreviewWidth(null);
      setPreviewWidth(width);
    },
    [setPreviewWidth],
  );

  // Overlay counter (v3 §9): any popup that can reach the preview area
  // registers here; while the count is above 0 the native pane steps aside
  // (hidden exactly like a collapse — the session itself stays bound) and
  // comes back with the panel's freshest bounds when the count returns to
  // zero. The delete confirmation opened from the chat header is one of
  // these overlays and lives in App itself.
  const [overlayCount, setOverlayCount] = useState(0);
  const overlayApi = useMemo(
    () => ({
      setOverlay: (open: boolean) =>
        setOverlayCount((count) => (open ? count + 1 : Math.max(0, count - 1))),
    }),
    [],
  );
  const paneHidden = overlayCount > 0;

  // macOS full screen (v3 §2.3): the traffic lights move into the menu bar,
  // so title rows drop the 80px reserve — surfaced on `.app` for CSS and
  // read per-row by TitleBar itself.
  const fullscreen = useFullscreen();

  const [detection, setDetection] = useState<LoadState<DetectionReport>>({
    status: "loading",
  });
  const [refreshingRuntime, setRefreshingRuntime] = useState(false);
  const [runtimeSwitchError, setRuntimeSwitchError] = useState<string | null>(
    null,
  );

  // Mirrors of the catalog CreationPanel publishes (its page stays mounted,
  // hidden on the workspace, so builds and lifecycle ops survive navigation).
  const [storedCatalog, setStoredCatalog] =
    useState<PocketCatalog>(LOADING_CATALOG);
  // Bumped after chat-side writes so CreationPanel refetches in place — a
  // `key` remount would destroy active builds, so the panel is never
  // remounted for this.
  const [refreshKey, setRefreshKey] = useState(0);
  // Bumped after an in-place restart (e.g. the runtime-variable Restart
  // banner). Stop + start back-to-back keeps the same URL and status, so the
  // embedded installed iframe would otherwise keep showing the page that was
  // loaded before the restart, with its old configuration.
  const [installedRestartNonce, setInstalledRestartNonce] = useState(0);
  // A native creation/link result is already registered. Retain it through
  // the catalog's in-flight/stale snapshots so opening it never mounts the
  // a missing-project screen while waiting for the list to catch up.
  const [developmentHandoff, setDevelopmentHandoff] = useState<Project | null>(
    null,
  );
  const catalog = useMemo(() => {
    if (!inTauri) return EMPTY_CATALOG;
    if (
      developmentHandoff !== null &&
      !storedCatalog.projects.some(
        (project) =>
          project.id === developmentHandoff.id && project.developmentLinked,
      )
    ) {
      return {
        ...storedCatalog,
        projects: [
          ...storedCatalog.projects.filter(
            (project) => project.id !== developmentHandoff.id,
          ),
          developmentHandoff,
        ],
      };
    }
    return storedCatalog;
  }, [storedCatalog, developmentHandoff]);

  const [workspaceControls, setWorkspaceControls] =
    useState<HTMLDivElement | null>(null);
  const [catalogToolbar, setCatalogToolbar] = useState<HTMLDivElement | null>(
    null,
  );
  const catalogScrollRef = useScrollFade<HTMLDivElement>([
    route.page,
    catalog.projects.length,
  ]);
  const [resourceMonitorOpen, setResourceMonitorOpen] = useState(false);
  const [encryptedBackupsOpen, setEncryptedBackupsOpen] = useState(false);
  const [backupsNeedAttention, setBackupsNeedAttention] = useState(false);
  const [tailscaleReport, setTailscaleReport] = useState<
    | { status: "idle" }
    | { status: "loading" }
    | { status: "error"; message: string }
    | { status: "ready"; value: TailscaleReport }
  >({ status: "idle" });
  const [refreshingTailscale, setRefreshingTailscale] = useState(false);
  const [usageByProject, setUsageByProject] = useState<
    Record<string, PocketUsage>
  >({});
  const [storageByProject, setStorageByProject] = useState<
    Record<string, PocketStorageUsage>
  >({});
  const [storageRefreshing, setStorageRefreshing] = useState(false);
  const storageInFlightRef = useRef(false);
  const [appUpdate, setAppUpdate] = useState<AppUpdateStatus | null>(null);
  const [updateModalOpen, setUpdateModalOpen] = useState(false);
  const [checkingUpdate, setCheckingUpdate] = useState(false);
  const [upstreamByProject, setUpstreamByProject] = useState<
    Record<string, UpstreamSummary>
  >({});

  const checkAppUpdate = useCallback(async (force: boolean) => {
    setCheckingUpdate(true);
    try {
      const status = await invoke<AppUpdateStatus>("check_app_update", {
        force,
      });
      if (status && typeof status.currentVersion === "string") {
        setAppUpdate(status);
      }
    } catch {
      // Non-fatal: version indicator stays absent if daemon is unreachable.
    } finally {
      setCheckingUpdate(false);
    }
  }, []);

  const checkAllUpstreams = useCallback(async () => {
    try {
      const summaries = await invoke<Record<string, UpstreamSummary>>(
        "check_all_upstreams",
        { force: false },
      );
      if (summaries && typeof summaries === "object") {
        setUpstreamByProject(summaries);
      }
    } catch {
      // Non-fatal: background upstream checks fail silently when offline.
    }
  }, []);

  const handleUpstreamStatusChange = useCallback(
    (projectId: string, status: UpstreamStatus) => {
      setUpstreamByProject((prev) => {
        const summary = summarizeUpstreamStatus(status);
        if (!summary) {
          if (!(projectId in prev)) return prev;
          const next = { ...prev };
          delete next[projectId];
          return next;
        }
        return {
          ...prev,
          [projectId]: summary,
        };
      });
    },
    [],
  );

  useEffect(() => {
    if (!inTauri) return;
    void checkAppUpdate(false);
  }, [inTauri, checkAppUpdate]);

  useEffect(() => {
    if (!inTauri) return;
    const initialTimer = window.setTimeout(() => {
      void checkAllUpstreams();
    }, UPSTREAM_INITIAL_DELAY_MS);
    const interval = window.setInterval(() => {
      if (document.visibilityState === "visible") {
        void checkAllUpstreams();
      }
    }, UPSTREAM_POLL_INTERVAL_MS);
    const onVisibilityChange = () => {
      if (document.visibilityState === "visible") {
        void checkAllUpstreams();
      }
    };
    document.addEventListener("visibilitychange", onVisibilityChange);
    return () => {
      window.clearTimeout(initialTimer);
      window.clearInterval(interval);
      document.removeEventListener("visibilitychange", onVisibilityChange);
    };
  }, [inTauri, checkAllUpstreams]);

  const applyResourceSnapshot = useCallback((snapshot: ResourceSnapshot) => {
    const next: Record<string, PocketUsage> = {};
    for (const entry of snapshot.pockets ?? []) {
      next[entry.id] = entry;
    }
    setUsageByProject(next);
  }, []);

  const refreshStorage = useCallback(async () => {
    if (!inTauri || storageInFlightRef.current) return;
    storageInFlightRef.current = true;
    setStorageRefreshing(true);
    try {
      const snapshot = await invoke<StorageSnapshot>("storage_snapshot");
      if (snapshot && Array.isArray(snapshot.pockets)) {
        const next: Record<string, PocketStorageUsage> = {};
        for (const entry of snapshot.pockets) {
          next[entry.id] = entry;
        }
        setStorageByProject(next);
      }
    } catch {
      // Deliberately silent: unmeasured disk figures stay absent.
    } finally {
      storageInFlightRef.current = false;
      setStorageRefreshing(false);
    }
  }, [inTauri]);

  const busy = refreshingRuntime;
  const runtimeReady =
    detection.status === "ready" && detection.value.state === "ready";

  const installedStorageKey = useMemo(
    () =>
      catalog.projects
        .filter((p) => p.phase === "installed")
        .map(
          (p) =>
            `${p.id}:${p.installed?.imageId ?? p.builtImageId ?? ""}:${p.installed?.sourceDigest ?? ""}`,
        )
        .sort()
        .join("|"),
    [catalog.projects],
  );

  useEffect(() => {
    if (!inTauri || !runtimeReady || installedStorageKey === "") return;
    void refreshStorage();
    const interval = window.setInterval(() => {
      if (document.visibilityState === "visible") {
        void refreshStorage();
      }
    }, STORAGE_POLL_INTERVAL_MS);
    const onVisibility = () => {
      if (document.visibilityState === "visible") {
        void refreshStorage();
      }
    };
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      window.clearInterval(interval);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [inTauri, runtimeReady, installedStorageKey, refreshStorage]);

  // Latest route for callbacks that may fire after the user has moved on
  // (a generation finishing while the workspace shows another page).
  const routeRef = useRef(route);
  routeRef.current = route;

  // The pocket the route points at, or null. `null` while the catalog is
  // loading is different from `null` after a trustworthy load: only the
  // latter means "known missing".
  const selectedProject =
    routeProjectId === null
      ? null
      : (catalog.projects.find((project) => project.id === routeProjectId) ??
        null);

  // While the sidebar is open, PocketSidebar's 5s poll feeds `usageByProject`
  // with zero duplicate IPC. When the sidebar is collapsed on a view that
  // renders live Pocket cards (Live pockets page or an installed workspace),
  // keep the same 5s cadence running here so per-card CPU/memory stay fresh.
  const needsFallbackUsagePoll =
    inTauri &&
    layout.sidebarCollapsed &&
    (route.page === "live" ||
      (isWorkspace && selectedProject?.phase === "installed"));
  useEffect(() => {
    if (!needsFallbackUsagePoll) return;
    let active = true;
    let timer: number | null = null;
    let inFlight = false;

    const schedule = () => {
      if (timer !== null) {
        window.clearTimeout(timer);
        timer = null;
      }
      if (document.visibilityState === "hidden") return;
      timer = window.setTimeout(() => void sample(), 5000);
    };

    const sample = async () => {
      if (!active || inFlight || document.visibilityState === "hidden") return;
      inFlight = true;
      try {
        const value = await invoke<ResourceSnapshot>("resource_snapshot");
        if (active) applyResourceSnapshot(value);
      } catch {
        // Deliberately silent: unmeasured metrics stay absent.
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
  }, [needsFallbackUsagePoll, applyResourceSnapshot]);
  const catalogTrustworthy = !catalog.loading && catalog.error === null;
  const knownMissing =
    routeProjectId !== null && catalogTrustworthy && selectedProject === null;
  const selectedIsV2 =
    selectedProject?.manifest.apiVersion === "pockets.dev/v1alpha2";
  const previewUnavailableReason =
    selectedProject?.previewUnavailableReason ??
    (selectedIsV2
      ? selectedProject?.manifest.v2?.compose
        ? "Compose Pockets run directly via Build & start — once running, the live app appears here."
        : "Multi-service Pockets run directly via Build & start — once running, the live app appears here."
      : null);
  const previewProjectId =
    selectedProject?.developmentLinked && !previewUnavailableReason
      ? selectedProject.id
      : null;
  const preview = useProjectPreview(previewProjectId, {
    onStartError: () => setRefreshKey((value) => value + 1),
  });
  const previewRevisionRef = useRef<{
    projectId: string | null;
    revision: number | null;
  }>({ projectId: null, revision: null });
  useEffect(() => {
    const revision = preview.status?.revision ?? null;
    const previous = previewRevisionRef.current;
    previewRevisionRef.current = { projectId: previewProjectId, revision };
    if (
      previewProjectId !== null &&
      previous.projectId === previewProjectId &&
      previous.revision !== null &&
      revision !== null &&
      revision > previous.revision
    ) {
      setRefreshKey((value) => value + 1);
    }
  }, [previewProjectId, preview.status?.revision]);
  const handlePreviewBounds = usePreviewPane(
    layout.previewCollapsed ? null : previewProjectId,
    !paneHidden,
  );
  const previewPocketName = selectedProject?.manifest.metadata.name ?? null;
  const selectedStatus =
    selectedProject !== null ? catalog.statuses[selectedProject.id] : undefined;
  const selectedRunning =
    selectedStatus?.status === "ready" &&
    selectedStatus.value.state === "running";
  const isRemoteHost =
    typeof window !== "undefined" &&
    window.location.hostname !== "localhost" &&
    window.location.hostname !== "127.0.0.1" &&
    window.location.hostname !== "[::1]" &&
    !window.location.hostname.endsWith(".localhost");
  const selectedInstalledBuilt =
    selectedProject !== null &&
    (selectedProject.installed != null ||
      selectedProject.builtImageId !== null);
  const selectedInstalledUrl =
    selectedRunning && selectedStatus?.status === "ready"
      ? ((isRemoteHost
          ? (selectedStatus.value.tailscale?.directUrl ??
            selectedStatus.value.tailscale?.url ??
            null)
          : selectedStatus.value.url) ?? null)
      : null;
  const [runtimeOverview, setRuntimeOverview] =
    useState<RuntimeOverview | null>(null);
  const [switchingRuntime, setSwitchingRuntime] = useState(false);
  const [pendingStartWarning, setPendingStartWarning] = useState<{
    warning: StartMemoryWarning;
    resolve: (proceed: boolean) => void;
  } | null>(null);

  const confirmStartMemory = useCallback(
    (project: Project): Promise<boolean> => {
      const runningProjectIds: string[] = [];
      for (const [id, entry] of Object.entries(catalog.statuses)) {
        if (entry.status === "ready" && entry.value.state === "running") {
          runningProjectIds.push(id);
        }
      }
      const warning = evaluateStartMemoryWarning(
        project,
        runtimeOverview,
        usageByProject,
        undefined,
        { projects: catalog.projects, runningProjectIds },
      );
      if (!warning) return Promise.resolve(true);
      return new Promise<boolean>((resolve) => {
        setPendingStartWarning({ warning, resolve });
      });
    },
    [catalog.projects, catalog.statuses, runtimeOverview, usageByProject],
  );

  const installedPreviewView =
    selectedProject !== null && selectedInstalledBuilt
      ? {
          built: true,
          running: selectedRunning,
          url: selectedInstalledUrl,
          reloadKey: `${
            selectedProject.installed?.sourceDigest ??
            selectedProject.builtImageId ??
            selectedProject.sourceDigest
          }::${installedRestartNonce}`,
          onStart: async () => {
            const ok = await confirmStartMemory(selectedProject);
            if (!ok) return;
            await invoke("start_project", { id: selectedProject.id });
            setRefreshKey((value) => value + 1);
          },
          onOpen: async () => {
            await invoke("open_project", { id: selectedProject.id });
          },
        }
      : null;
  const selectedFaviconCacheKey =
    selectedProject !== null
      ? `${selectedProject.sourceDigest.slice(0, 12)}-${selectedRunning ? "1" : "0"}`
      : undefined;
  const [overlaySnapshot, setOverlaySnapshot] = useState<string | null>(null);
  useEffect(() => {
    if (!paneHidden || previewProjectId === null || !inTauri) {
      setOverlaySnapshot(null);
      return;
    }
    let cancelled = false;
    void invoke<{ dataUrl: string } | null>("pocket_thumb", {
      projectId: previewProjectId,
    })
      .then((thumb) => {
        if (!cancelled) setOverlaySnapshot(thumb?.dataUrl ?? null);
      })
      .catch(() => {
        // No honest snapshot, no picture: PreviewPanel falls back to the
        // name on `--bg`.
        if (!cancelled) setOverlaySnapshot(null);
      });
    return () => {
      cancelled = true;
    };
  }, [paneHidden, previewProjectId]);

  const refreshRuntimeOverview = useCallback(async () => {
    try {
      const overview = await invoke<RuntimeOverview>("detect_runtime_overview");
      if (overview && Array.isArray(overview.engines)) {
        setRuntimeOverview(overview);
      }
    } catch {
      // Backwards-compatible fallback when older backend / test mocks only handle `detect_runtime`.
    }
  }, []);

  const refreshRuntime = useCallback(async () => {
    setRuntimeSwitchError(null);
    setRefreshingRuntime(true);
    try {
      const value = await invoke<DetectionReport>("detect_runtime");
      setDetection({ status: "ready", value });
      void refreshRuntimeOverview();
    } catch (err) {
      setDetection({ status: "error", message: errorMessage(err) });
    } finally {
      setRefreshingRuntime(false);
    }
  }, [refreshRuntimeOverview]);

  const bootstrapRuntime = useCallback(async () => {
    setRuntimeSwitchError(null);
    setRefreshingRuntime(true);
    try {
      const value = await invoke<DetectionReport>("bootstrap_runtime");
      setDetection({ status: "ready", value });
      void refreshRuntimeOverview();
    } catch (err) {
      setDetection({ status: "error", message: errorMessage(err) });
    } finally {
      setRefreshingRuntime(false);
    }
  }, [refreshRuntimeOverview]);

  const selectDefaultRuntime = useCallback(async (engine: EngineKind) => {
    setRuntimeSwitchError(null);
    setSwitchingRuntime(true);
    try {
      const overview = await invoke<RuntimeOverview>("set_default_runtime", {
        engine,
      });
      setRuntimeOverview(overview);
      const value = await invoke<DetectionReport>("detect_runtime");
      setDetection({ status: "ready", value });
    } catch (err) {
      setRuntimeSwitchError(errorMessage(err));
    } finally {
      setSwitchingRuntime(false);
    }
  }, []);

  const refreshTailscale = useCallback(async () => {
    setRefreshingTailscale(true);
    try {
      const value = await invoke<TailscaleReport>("detect_tailscale");
      setTailscaleReport({ status: "ready", value });
    } catch (err) {
      setTailscaleReport({ status: "error", message: errorMessage(err) });
    } finally {
      setRefreshingTailscale(false);
    }
  }, []);

  useEffect(() => {
    if (!inTauri) return;
    void refreshRuntime();
  }, [refreshRuntime]);

  const [runtimeAutoPolling, setRuntimeAutoPolling] = useState(false);

  // While the active container runtime is unavailable (for example, right after
  // `pockets serve` / `npm run dev` opens the dashboard while Podman is still
  // booting in the background), quietly re-probe for up to ~45s so the UI
  // recovers automatically without requiring a manual Refresh click.
  const runtimeStateForPoll =
    detection.status === "ready" ? detection.value.state : null;
  useEffect(() => {
    if (!inTauri || runtimeStateForPoll !== "unavailable") {
      setRuntimeAutoPolling(false);
      return;
    }
    let active = true;
    let timer: number | null = null;
    let attempts = 0;
    const MAX_ATTEMPTS = 24;
    const POLL_DELAYS_MS = [500, 750, 1000, 1500, 2000, 2500, 3000];
    setRuntimeAutoPolling(true);

    const schedule = () => {
      if (!active) return;
      if (attempts >= MAX_ATTEMPTS) {
        setRuntimeAutoPolling(false);
        return;
      }
      if (document.visibilityState === "hidden") return;
      const delay =
        POLL_DELAYS_MS[Math.min(attempts, POLL_DELAYS_MS.length - 1)];
      timer = window.setTimeout(() => void probe(), delay);
    };

    const probe = async () => {
      attempts += 1;
      try {
        const value = await invoke<DetectionReport>("detect_runtime");
        if (!active) return;
        setDetection({ status: "ready", value });
        void refreshRuntimeOverview();
        if (value.state === "ready") {
          setRuntimeAutoPolling(false);
          return;
        }
        if (value.state !== "unavailable") {
          setRuntimeAutoPolling(false);
          return;
        }
      } catch {
        // Keep the existing detection state and retry up to MAX_ATTEMPTS.
      }
      schedule();
    };

    const onVisibility = () => {
      if (document.visibilityState === "visible" && timer === null) {
        schedule();
      }
    };
    document.addEventListener("visibilitychange", onVisibility);
    schedule();

    return () => {
      active = false;
      setRuntimeAutoPolling(false);
      if (timer !== null) window.clearTimeout(timer);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [runtimeStateForPoll, refreshRuntimeOverview]);

  const handleCatalogChange = useCallback((next: PocketCatalog) => {
    setDevelopmentHandoff((current) =>
      current !== null &&
      next.projects.some(
        (project) => project.id === current.id && project.developmentLinked,
      )
        ? null
        : current,
    );
    setStoredCatalog(next);
  }, []);

  const [pocketizeSources, setPocketizeSources] =
    useState<Record<string, PocketizeSourceInfo>>(loadPocketizeSources);
  const [dismissedSetupPrompts, setDismissedSetupPrompts] = useState<string[]>(
    loadDismissedSetupPrompts,
  );
  const [guidedWalkthrough, setGuidedWalkthrough] = useState<{
    projectId: string;
    phase: GuidedPreviewPhase;
  } | null>(null);

  const handleDevelopmentCreated = useCallback(
    (project: Project, pocketizeSource?: PocketizeSourceInfo) => {
      setDevelopmentHandoff(project);
      setDismissedSetupPrompts((prev) => {
        if (!prev.includes(project.id)) return prev;
        const next = prev.filter((id) => id !== project.id);
        saveDismissedSetupPrompts(next);
        return next;
      });
      if (pocketizeSource) {
        setPocketizeSources((prev) => {
          const next = { ...prev, [project.id]: pocketizeSource };
          savePocketizeSources(next);
          return next;
        });
      }
      if (pocketizeSource?.kind === "example") {
        setGuidedWalkthrough({
          projectId: project.id,
          phase: "waiting_for_start",
        });
        expandPreview();
      } else {
        setGuidedWalkthrough(null);
      }
      setRefreshKey((key) => key + 1);
      const current = routeRef.current;
      if (current.page === "workspace" && current.projectId === null)
        selectProject(project.id);
    },
    [expandPreview, selectProject],
  );

  // The nav rail's Workspace entry returns to the pocket the user last had
  // open, and only while it is still a known project; otherwise it opens a
  // new chat. It is the only way back to the workspace from a catalog page —
  // the topbar breadcrumb no longer navigates.
  const lastProjectIdRef = useRef<string | null>(null);
  useEffect(() => {
    if (route.page === "workspace" && route.projectId !== null) {
      lastProjectIdRef.current = route.projectId;
    }
  }, [route]);

  const handleBackToWorkspace = useCallback(() => {
    const id = lastProjectIdRef.current;
    // While the catalog is untrustworthy its absence proves nothing, so
    // only a trustworthy load that lacks the id sends the user to a new
    // chat instead of the last pocket.
    const knownGone =
      id !== null &&
      catalogTrustworthy &&
      !catalog.projects.some((project) => project.id === id);
    if (id === null || knownGone) {
      newPocket();
    } else {
      selectProject(id);
    }
  }, [catalog.projects, catalogTrustworthy, selectProject, newPocket]);

  // Page keyboard shortcuts (v3 §3): ⌘1 returns to the workspace exactly
  // like the old rail entry did, ⌘2/⌘3 open the two catalog pages, ⌘N is
  // the sidebar's New pocket — the tooltips on those controls promise them,
  // so the app owes them. Only a bare ⌘ (no Ctrl/Alt) counts, so native
  // input editing stays intact.
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (!event.metaKey || event.ctrlKey || event.altKey) return;
      // A modal owns the window while an overlay is open (v3 §9): no
      // shortcut navigates out from under it.
      if (paneHidden) return;
      if (event.key === "1") {
        event.preventDefault();
        handleBackToWorkspace();
      } else if (event.key === "2") {
        event.preventDefault();
        showLivePockets();
      } else if (event.key === "3") {
        event.preventDefault();
        showDrafts();
      } else if (event.key === "n" || event.key === "N") {
        event.preventDefault();
        newPocket();
      } else if (event.key === "b" || event.key === "B") {
        event.preventDefault();
        toggleSidebar();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [
    handleBackToWorkspace,
    showLivePockets,
    showDrafts,
    newPocket,
    toggleSidebar,
    paneHidden,
  ]);

  // Sidebar footer live count: only ever from trustworthy catalog statuses
  // (ready reads from `project_status`). No statuses read → nothing
  // claimed (the footer then shows the host alone); a host metric or
  // invented count never appears here.
  let knownStatuses = 0;
  let runningPockets = 0;
  for (const entry of Object.values(catalog.statuses)) {
    if (entry.status === "ready") {
      knownStatuses += 1;
      if (entry.value.state === "running" && entry.value.ready) {
        runningPockets += 1;
      }
    }
  }

  // A column that fell back to a placeholder still owns its slice of the
  // title row (v3 §1.4): the 52px band and its bottom border continue
  // across it, and — when the pockets column is collapsed and this is the
  // window's top-left — the sidebar toggle stays reachable from here. The
  // preview column is never the top-left, so its empty row reserves
  // nothing. Both are shared by the two ways a column can end up empty
  // (a route to a deleted pocket, and running outside the desktop app).
  const chatHeadEmpty = (
    <TitleBar
      ariaLabel="Chat"
      reserveTrafficLights={layout.sidebarCollapsed}
      leading={
        layout.sidebarCollapsed ? (
          <IconButton
            label="Toggle sidebar"
            title="Toggle sidebar ⌘B"
            onClick={toggleSidebar}
          >
            <IconPanelLeft />
          </IconButton>
        ) : undefined
      }
      // The preview toggle lives here only
      // while the preview is hidden, so a column showing a placeholder is
      // never a dead end — with the rail collapsed, this is its only way back
      // open.
      trailing={
        layout.previewCollapsed ? (
          <IconButton label="Toggle preview" onClick={togglePreview}>
            <IconPanelRight />
          </IconButton>
        ) : undefined
      }
    />
  );
  // The preview column without a session (or the browser fallback) still owns
  // its 52px slice of the row, and — like PreviewPanel itself while the rail
  // is open — carries the collapse control, since nothing else can reach it
  // from here.
  const previewHeadEmpty = (
    <TitleBar
      ariaLabel="Preview"
      trailing={
        <IconButton label="Toggle preview" pressed onClick={togglePreview}>
          <IconPanelRight />
        </IconButton>
      }
    />
  );

  // Track which container engines have installed Pockets so the Runtime panel
  // only warns about a second running VM when Pockets doesn't actually use it.
  const installedEngines = useMemo(() => {
    const engines = new Set<EngineKind>();
    for (const p of catalog.projects) {
      if (p.builtImageId !== null) {
        engines.add(p.runtimeBinding?.engine ?? "podman");
      }
    }
    return engines;
  }, [catalog.projects]);

  // Compute sidebar CPU/RAM denominators from the engine(s) that actually have
  // running Pockets (falling back to the active/default runtime when none are
  // running or legacy snapshots omit per-Pocket engine tags).
  const sidebarCapacity = useMemo(() => {
    const fallbackCpu =
      runtimeOverview?.active.capabilities.cpuCores ??
      (detection.status === "ready" && detection.value.state === "ready"
        ? (detection.value.cpuCores ?? null)
        : null);
    const fallbackMem =
      runtimeOverview?.active.capabilities.memoryBytes ??
      (detection.status === "ready" && detection.value.state === "ready"
        ? (detection.value.memoryBytes ?? null)
        : null);
    const fallbackEngine =
      runtimeOverview?.defaultEngine ??
      (detection.status === "ready" ? (detection.value.engine ?? null) : null);
    const fallbackScope = fallbackEngine
      ? formatEngineLabel(fallbackEngine)
      : null;

    const runningEngines = new Set<EngineKind>();
    for (const entry of Object.values(usageByProject)) {
      if (entry.state === "running" && entry.engine) {
        runningEngines.add(entry.engine);
      }
    }
    if (runningEngines.size === 0 || !runtimeOverview) {
      return {
        cpuCores: fallbackCpu,
        memoryLimitBytes: fallbackMem,
        memoryLimitScope: fallbackScope,
      };
    }

    const matched = runtimeOverview.engines.filter(
      (eng) => eng.state === "ready" && runningEngines.has(eng.engine),
    );
    if (matched.length === 0) {
      return {
        cpuCores: fallbackCpu,
        memoryLimitBytes: fallbackMem,
        memoryLimitScope: fallbackScope,
      };
    }
    if (matched.length === 1) {
      const only = matched[0];
      return {
        cpuCores: only.capabilities.cpuCores ?? fallbackCpu,
        memoryLimitBytes: only.capabilities.memoryBytes ?? fallbackMem,
        memoryLimitScope: formatEngineLabel(only.engine),
      };
    }

    // Running Pockets span both Podman and Docker simultaneously: sum both
    // ready engines' capacities so the sidebar meter matches the combined usage.
    const allHaveMem = matched.every(
      (e) =>
        typeof e.capabilities.memoryBytes === "number" &&
        Number.isFinite(e.capabilities.memoryBytes) &&
        e.capabilities.memoryBytes > 0,
    );
    const allHaveCpu = matched.every(
      (e) =>
        typeof e.capabilities.cpuCores === "number" &&
        e.capabilities.cpuCores > 0,
    );
    return {
      cpuCores: allHaveCpu
        ? matched.reduce((sum, e) => sum + (e.capabilities.cpuCores ?? 0), 0)
        : fallbackCpu,
      memoryLimitBytes: allHaveMem
        ? matched.reduce((sum, e) => sum + (e.capabilities.memoryBytes ?? 0), 0)
        : null,
      memoryLimitScope: "Podman + Docker",
    };
  }, [usageByProject, runtimeOverview, detection]);

  return (
    <OverlayProvider value={overlayApi}>
      <FullscreenProvider value={fullscreen}>
        <div className="app" data-fullscreen={fullscreen ? "true" : undefined}>
          {/* Inside Tauri on macOS the native title bar is merged into the row
            (tauri.conf.json sets titleBarStyle "Overlay" with hiddenTitle),
            and since v3 §2 there is exactly one 52px title row across the
            window: each column's own `TitleBar` claims its slice of it. The
            row drags the window through `useTitlebarDrag` (explicit
            mousedown → `startDragging`, double click → maximize; the
            capability grants `core:window:allow-start-dragging`), and the
            traffic lights sit above the sidebar's column — every row that
            can be the window's top-left passes `reserveTrafficLights` and
            TitleBar applies the 80px inset only inside Tauri and only out
            of full screen. Outside Tauri nothing drags and nothing is
            reserved. */}
          {!inTauri && (
            <p className="notice">
              This browser preview cannot reach the local runtime. Open the
              Tauri desktop application with <code>npm run dev</code>.
            </p>
          )}

          <main className="body">
            {/* The v3 §1 shell: the pockets column and one content column that
            swaps between the workspace and the management page — the nav
            rail is gone, the two catalog pages navigate from the sidebar's
            section rows. Columns only — panels never stack on top of each
            other at any width; the two side columns collapse instead. */}
            <div
              className="shell"
              data-sidebar-collapsed={String(layout.sidebarCollapsed)}
              style={
                !layout.sidebarCollapsed && explicitSidebarWidth !== null
                  ? {
                      gridTemplateColumns: `${activeSidebarWidth}px 1px minmax(0, 1fr)`,
                    }
                  : undefined
              }
            >
              {!layout.sidebarCollapsed && (
                <>
                  <div className="sidebar">
                    {/* Pocket selection plus (v3 §3) the two section rows and the
                    host footer; runtime, lifecycle and monitoring live on the
                    management page, not in this column. */}
                    <PocketSidebar
                      catalog={catalog}
                      selectedProjectId={routeProjectId}
                      onSelectProject={selectProject}
                      onNewPocket={newPocket}
                      page={route.page}
                      onShowLive={showLivePockets}
                      onShowDrafts={showDrafts}
                      onToggleCollapsed={toggleSidebar}
                      resolvedTheme={resolvedTheme}
                      onToggleTheme={toggleTheme}
                      hostLabel="pockets.local"
                      runningCount={knownStatuses > 0 ? runningPockets : null}
                      cpuCores={sidebarCapacity.cpuCores}
                      hostCpuCores={
                        detection.status === "ready"
                          ? (detection.value.hostCpuCores ?? null)
                          : null
                      }
                      memoryLimitBytes={sidebarCapacity.memoryLimitBytes}
                      memoryLimitScope={sidebarCapacity.memoryLimitScope}
                      runtimeReady={
                        detection.status === "ready"
                          ? detection.value.state === "ready"
                          : undefined
                      }
                      runtimeLoading={
                        detection.status === "loading" ||
                        refreshingRuntime ||
                        runtimeAutoPolling
                      }
                      onResourceSnapshot={applyResourceSnapshot}
                      appUpdate={appUpdate}
                      onOpenAppUpdate={() => setUpdateModalOpen(true)}
                      upstreamByProject={upstreamByProject}
                    />
                  </div>
                  <ColumnDivider
                    side="left"
                    ariaLabel="Resize sidebar"
                    width={activeSidebarWidth}
                    min={SIDEBAR_MIN_WIDTH}
                    max={sidebarMax}
                    onResize={setDragSidebarWidth}
                    onCommit={commitSidebarWidth}
                  />
                </>
              )}

              <div className="shell-main">
                {/* The management page's title row (v3 §5): the page name leads
                where the old crumb lived, the sidebar toggle appears only
                when the pockets column is collapsed (the sidebar's own row
                owns it otherwise), and — like the chat row — the traffic
                lights are reserved exactly when this column is the
                window's top-left. */}
                {isCatalogPage && (
                  <TitleBar
                    ariaLabel="Management"
                    className="catalog-titlebar"
                    trailing={
                      <>
                        <div
                          ref={setCatalogToolbar}
                          className="catalog-toolbar"
                        />
                        {layout.sidebarCollapsed && (
                          <IconButton
                            label={
                              resolvedTheme === "light"
                                ? "Switch to dark mode"
                                : "Switch to light mode"
                            }
                            onClick={toggleTheme}
                          >
                            {resolvedTheme === "light" ? (
                              <IconMoon />
                            ) : (
                              <IconSun />
                            )}
                          </IconButton>
                        )}
                      </>
                    }
                    reserveTrafficLights={layout.sidebarCollapsed}
                    leading={
                      layout.sidebarCollapsed ? (
                        <IconButton
                          label="Toggle sidebar"
                          title="Toggle sidebar ⌘B"
                          onClick={toggleSidebar}
                        >
                          <IconPanelLeft />
                        </IconButton>
                      ) : undefined
                    }
                    title={
                      <h1 className="page-head-title">
                        {route.page === "live" ? "Live pockets" : "Drafts"}
                      </h1>
                    }
                  />
                )}

                {/* The workspace page mounts and unmounts with the route: the
                chat and the native preview must never exist (or reserve a
                native rect) on the hidden page. */}
                {isWorkspace && (
                  <div
                    className="workspace"
                    data-preview-collapsed={String(layout.previewCollapsed)}
                    style={
                      !layout.previewCollapsed && explicitPreviewWidth !== null
                        ? {
                            gridTemplateColumns: `minmax(${CHAT_MIN_WIDTH}px, 1fr) 1px ${dividerWidth}px`,
                          }
                        : undefined
                    }
                  >
                    <section
                      className="pane pane-chat"
                      aria-label="Development"
                    >
                      {knownMissing ? (
                        /* The route points at a project the trustworthy catalog does
                   not contain: no stale chat, no stale preview — just honest
                   words and the two ways forward. The column still owns its
                   slice of the title row, because with the pockets column
                   collapsed this is the window's top-left and the only place
                   its toggle can live. */
                        <>
                          {chatHeadEmpty}
                          <div className="pane-placeholder">
                            <p className="placeholder-title">
                              Pocket not found
                            </p>
                            <p className="muted">
                              No loaded Pocket matches this address — it may
                              have been deleted.
                            </p>
                            <div className="actions placeholder-actions">
                              <button type="button" onClick={newPocket}>
                                New pocket
                              </button>
                              <button type="button" onClick={showLivePockets}>
                                Live pockets
                              </button>
                            </div>
                          </div>
                        </>
                      ) : inTauri && routeProjectId === null ? (
                        <NewProject
                          remoteHost={
                            isRemoteHost ? window.location.hostname : undefined
                          }
                          sidebarCollapsed={layout.sidebarCollapsed}
                          previewCollapsed={layout.previewCollapsed}
                          activeEngine={
                            runtimeOverview?.defaultEngine ??
                            (detection.status === "ready"
                              ? detection.value.engine
                              : null) ??
                            null
                          }
                          runtimeOverview={runtimeOverview}
                          onToggleSidebar={toggleSidebar}
                          onTogglePreview={togglePreview}
                          onCreated={handleDevelopmentCreated}
                          onSelectProject={selectProject}
                          onRecovered={() => setRefreshKey((key) => key + 1)}
                        />
                      ) : inTauri && selectedProject !== null ? (
                        <ExternalWorkspace
                          key={selectedProject.id}
                          projectId={selectedProject.id}
                          projectName={selectedProject.manifest.metadata.name}
                          faviconCacheKey={selectedFaviconCacheKey}
                          linked={selectedProject.developmentLinked === true}
                          isV2={selectedIsV2}
                          previewUnavailable={previewUnavailableReason !== null}
                          installedBuilt={
                            selectedProject.installed != null ||
                            selectedProject.builtImageId !== null
                          }
                          installedRunning={selectedRunning}
                          previewRunning={
                            preview.status?.state === "ready" ||
                            preview.status?.state === "updating"
                          }
                          onRestartInstalled={async () => {
                            const ok =
                              await confirmStartMemory(selectedProject);
                            if (!ok) return false;
                            try {
                              await invoke("stop_project", {
                                id: selectedProject.id,
                              });
                              await invoke("start_project", {
                                id: selectedProject.id,
                              });
                            } finally {
                              setInstalledRestartNonce((value) => value + 1);
                              setRefreshKey((value) => value + 1);
                            }
                            return true;
                          }}
                          onRestartPreview={async () => {
                            await invoke("project_preview_stop", {
                              projectId: selectedProject.id,
                            });
                            await invoke("project_preview_start", {
                              projectId: selectedProject.id,
                            });
                          }}
                          readyToBuild={selectedProject.readyToBuild}
                          placeholderContainerfile={
                            selectedProject.placeholderContainerfile
                          }
                          containerfile={selectedProject.containerfile}
                          projectFiles={selectedProject.files}
                          pocketizeSource={pocketizeSources[selectedProject.id]}
                          setupPromptDismissed={dismissedSetupPrompts.includes(
                            selectedProject.id,
                          )}
                          onDismissPocketizeSource={() => {
                            setPocketizeSources((prev) => {
                              if (!(selectedProject.id in prev)) return prev;
                              const next = { ...prev };
                              delete next[selectedProject.id];
                              savePocketizeSources(next);
                              return next;
                            });
                            setDismissedSetupPrompts((prev) => {
                              if (prev.includes(selectedProject.id))
                                return prev;
                              const next = [...prev, selectedProject.id];
                              saveDismissedSetupPrompts(next);
                              return next;
                            });
                            setGuidedWalkthrough((current) =>
                              current?.projectId === selectedProject.id
                                ? null
                                : current,
                            );
                          }}
                          onStartWalkthrough={() => {
                            setGuidedWalkthrough({
                              projectId: selectedProject.id,
                              phase: "active",
                            });
                            expandPreview();
                          }}
                          previewApiAccess={preview.apiAccess}
                          previewApis={selectedProject.manifest.previewApis}
                          building={
                            catalog.buildingProjectId !== null ||
                            Boolean(catalog.queuedProjectIds?.length)
                          }
                          buildingName={
                            catalog.buildingProjectId === selectedProject.id ||
                            catalog.queuedProjectIds?.length
                              ? undefined
                              : catalog.projects.find(
                                  (project) =>
                                    project.id === catalog.buildingProjectId,
                                )?.manifest.metadata.name
                          }
                          sidebarCollapsed={layout.sidebarCollapsed}
                          previewCollapsed={layout.previewCollapsed}
                          onToggleSidebar={toggleSidebar}
                          onTogglePreview={togglePreview}
                          onSourceChanged={() =>
                            setRefreshKey((value) => value + 1)
                          }
                          controlsRef={setWorkspaceControls}
                        />
                      ) : inTauri ? (
                        <>
                          {chatHeadEmpty}
                          <div className="pane-placeholder">
                            <p className="placeholder-title">Loading project</p>
                            {catalog.error && (
                              <p className="error">{catalog.error}</p>
                            )}
                          </div>
                        </>
                      ) : (
                        <>
                          {chatHeadEmpty}
                          <div className="pane-placeholder">
                            <p className="placeholder-title">
                              Develop in Pockets
                            </p>
                            <p className="muted">
                              Create or link a project in the desktop
                              application, then edit its source in your
                              preferred coding tool.
                            </p>
                          </div>
                        </>
                      )}
                    </section>

                    {/* The divider (v3 §6) sits between chat and preview and
                collapses with the column. It only ever reports widths
                inside the live clamp, and the value lands in storage when
                the interaction ends — never mid-drag. Collapsing the column
                unmounts the panel and drops the route-effective session to
                null, which hides the native pane;
                the preview session itself stays bound, so expanding brings
                the same preview back. */}
                    {!layout.previewCollapsed && (
                      <>
                        <ColumnDivider
                          width={dividerWidth}
                          min={PREVIEW_MIN_WIDTH}
                          max={dividerMax}
                          onResize={setDragPreviewWidth}
                          onCommit={commitPreviewWidth}
                        />
                        <section
                          className="pane pane-preview preview-rail"
                          aria-label="Preview"
                        >
                          {inTauri ? (
                            <PreviewPanel
                              preview={preview}
                              newProject={routeProjectId === null}
                              previewUnavailableReason={
                                previewUnavailableReason
                              }
                              installedView={installedPreviewView}
                              guidedWalkthrough={
                                selectedProject !== null &&
                                guidedWalkthrough?.projectId ===
                                  selectedProject.id
                                  ? {
                                      phase: guidedWalkthrough.phase,
                                      projectName:
                                        selectedProject.manifest.metadata.name,
                                      starterPrompt: buildStarterPrompt(
                                        selectedProject.manifest.metadata.name,
                                      ),
                                      onFinish: () =>
                                        setGuidedWalkthrough(null),
                                    }
                                  : null
                              }
                              onBounds={handlePreviewBounds}
                              onTogglePreview={togglePreview}
                              overlayOpen={paneHidden}
                              pocketName={previewPocketName}
                              snapshotUrl={overlaySnapshot}
                            />
                          ) : (
                            <>
                              {previewHeadEmpty}
                              <div className="pane-placeholder">
                                <p className="placeholder-title">
                                  No pocket selected
                                </p>
                                <p className="muted">
                                  The live preview is a native pane inside the
                                  desktop application.
                                </p>
                              </div>
                            </>
                          )}
                        </section>
                      </>
                    )}
                  </div>
                )}

                {/* The All-pockets management page. The host stays mounted on the
            workspace (hidden, not unmounted) so CreationPanel keeps active
            builds, lifecycle polls and dialogs alive and keeps publishing
            the catalog; only its visibility follows the route. */}
                <div
                  ref={catalogScrollRef}
                  className="pockets-host scroll-fade"
                  hidden={!isCatalogPage}
                >
                  <div className="pockets-page">
                    <div className="pockets-primary">
                      {inTauri ? (
                        <CreationPanel
                          toolbarHost={catalogToolbar}
                          runtimeReady={runtimeReady}
                          page={route.page === "drafts" ? "drafts" : "live"}
                          onCatalogChange={handleCatalogChange}
                          onSelectProject={selectProject}
                          onNewPocket={newPocket}
                          refreshKey={refreshKey}
                          usageByProject={usageByProject}
                          storageByProject={storageByProject}
                          storageRefreshing={storageRefreshing}
                          onRefreshStorage={() => void refreshStorage()}
                          cpuCores={sidebarCapacity.cpuCores}
                          upstreamByProject={upstreamByProject}
                          onUpstreamStatusChange={handleUpstreamStatusChange}
                          runtimeOverview={runtimeOverview}
                          onRuntimeOverviewUpdated={(updated) => {
                            if (
                              updated &&
                              Array.isArray(updated.engines) &&
                              "active" in updated
                            ) {
                              setRuntimeOverview(updated as RuntimeOverview);
                            }
                            void refreshRuntime();
                          }}
                          workspace={
                            selectedProject && workspaceControls
                              ? {
                                  project: selectedProject,
                                  host: workspaceControls,
                                }
                              : undefined
                          }
                        />
                      ) : (
                        <div className="pane-placeholder">
                          <p className="placeholder-title">No pocket catalog</p>
                          <p className="muted">
                            The pocket catalog reads the local runtime and is
                            only available in the Tauri desktop application.
                          </p>
                        </div>
                      )}
                    </div>

                    {/* Secondary management: real, but one deliberate click away
                under the grid (pockets-design-handoff.md: not why the
                window is open). Mounted only while this page shows, so no
                background polling follows the user into the workspace.
                Appearance is the one pure-frontend block, so it also
                carries the theme override outside Tauri (v2 §9 — no
                command palette exists, so this is where the manual
                System / Light / Dark choice is offered and persisted). */}
                    {isCatalogPage && (
                      <section
                        className="pockets-secondary"
                        aria-label="Pocket management"
                      >
                        <details className="pane-details">
                          <summary>Appearance</summary>
                          <div className="appearance">
                            <p className="hint">
                              Follow the system theme, or pick light or dark.
                              The choice is remembered.
                            </p>
                            <Segmented
                              ariaLabel="Theme"
                              value={themeMode}
                              onChange={(id) => {
                                if (
                                  id === "system" ||
                                  id === "light" ||
                                  id === "dark"
                                ) {
                                  changeThemeMode(id);
                                }
                              }}
                              items={[
                                { id: "system", label: "System" },
                                { id: "light", label: "Light" },
                                { id: "dark", label: "Dark" },
                              ]}
                            />
                          </div>
                        </details>
                        {inTauri && (
                          <>
                            <details className="pane-details">
                              <summary>Container runtime</summary>
                              <RuntimePanel
                                detection={detection}
                                overview={runtimeOverview}
                                installedEngines={installedEngines}
                                refreshing={refreshingRuntime}
                                switching={switchingRuntime}
                                switchError={runtimeSwitchError}
                                busy={busy || switchingRuntime}
                                onRefresh={refreshRuntime}
                                onBootstrap={bootstrapRuntime}
                                onSelectDefault={(engine) =>
                                  void selectDefaultRuntime(engine)
                                }
                                onExternalDrivesEnabled={() => {
                                  void refreshRuntime();
                                }}
                              />
                            </details>
                            <details
                              className="pane-details"
                              onToggle={(event) => {
                                if (
                                  event.currentTarget.open &&
                                  tailscaleReport.status === "idle"
                                ) {
                                  void refreshTailscale();
                                }
                              }}
                            >
                              <summary>Tailscale</summary>
                              <TailscaleStatusPanel
                                report={tailscaleReport}
                                refreshing={refreshingTailscale}
                                onRefresh={() => void refreshTailscale()}
                              />
                            </details>
                            <details
                              className="pane-details"
                              onToggle={(event) =>
                                setEncryptedBackupsOpen(
                                  event.currentTarget.open,
                                )
                              }
                            >
                              <summary>
                                Encrypted backups
                                {backupsNeedAttention && (
                                  <span className="encrypted-backups-attention">
                                    Needs attention
                                  </span>
                                )}
                              </summary>
                              <EncryptedBackups
                                open={encryptedBackupsOpen}
                                runtimeReady={runtimeReady}
                                reloadKey={refreshKey}
                                onAttention={setBackupsNeedAttention}
                                onRestored={() =>
                                  setRefreshKey((key) => key + 1)
                                }
                              />
                            </details>
                            <details
                              className="pane-details"
                              open={resourceMonitorOpen}
                              onToggle={(event) =>
                                setResourceMonitorOpen(event.currentTarget.open)
                              }
                            >
                              <summary>Resource monitor</summary>
                              <ResourceMonitor
                                controlledOpen={resourceMonitorOpen}
                                cpuCores={sidebarCapacity.cpuCores}
                                embedded
                              />
                            </details>
                          </>
                        )}
                      </section>
                    )}
                  </div>
                </div>
              </div>
            </div>
          </main>
          <FolderPickerModal
            onManage={selectProject}
            remoteHost={isRemoteHost ? window.location.hostname : undefined}
          />
          <AuthGateModal />
          <AppUpdateModal
            open={updateModalOpen}
            status={appUpdate}
            checking={checkingUpdate}
            onClose={() => setUpdateModalOpen(false)}
            onRecheck={() => void checkAppUpdate(true)}
          />
          {pendingStartWarning !== null && (
            <MemoryWarningModal
              warning={pendingStartWarning.warning}
              onCancel={() => {
                const { resolve } = pendingStartWarning;
                setPendingStartWarning(null);
                resolve(false);
              }}
              onProceed={() => {
                const { resolve } = pendingStartWarning;
                setPendingStartWarning(null);
                resolve(true);
              }}
              onRuntimeOverviewUpdated={(updated) => {
                if (
                  updated &&
                  Array.isArray(updated.engines) &&
                  "active" in updated
                ) {
                  setRuntimeOverview(updated as RuntimeOverview);
                }
                void refreshRuntime();
              }}
            />
          )}
        </div>
      </FullscreenProvider>
    </OverlayProvider>
  );
}

function formatEngineLabel(engine?: EngineKind | null): string {
  if (engine === "docker") return "Docker";
  if (engine === "podman") return "Podman";
  return "Container runtime";
}

function formatGib(bytes?: number | null): string | null {
  if (typeof bytes !== "number" || !Number.isFinite(bytes) || bytes <= 0) {
    return null;
  }
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(1)} GiB RAM`;
}

const DUAL_VM_WARNING_DISMISSED_KEY = "pockets:runtime-dual-vm-dismissed";

function loadDualVmWarningDismissed(): boolean {
  try {
    return window.localStorage.getItem(DUAL_VM_WARNING_DISMISSED_KEY) === "1";
  } catch {
    return false;
  }
}

function saveDualVmWarningDismissed(): void {
  try {
    window.localStorage.setItem(DUAL_VM_WARNING_DISMISSED_KEY, "1");
  } catch {
    // Ignore storage write errors in restricted environments.
  }
}

function formatRuntimeMeta(
  provider: string | null | undefined,
  activeLabel: string,
  version: string | null | undefined,
): string {
  const parts: string[] = [];
  const rawProvider = (provider ?? activeLabel).trim();
  const parenMatch = /^(.+?)\s*\((.+)\)$/.exec(rawProvider);
  if (parenMatch) {
    parts.push(parenMatch[1].trim(), parenMatch[2].trim());
  } else if (rawProvider) {
    parts.push(rawProvider);
  }
  if (version && version.trim()) {
    parts.push(version.trim());
  }
  return parts.join(" · ");
}

function isDualVmWarning(text: string): boolean {
  const lower = text.toLowerCase();
  return (
    lower.includes("both podman and docker") &&
    lower.includes("virtual machines")
  );
}

function RuntimePanel({
  detection,
  overview,
  installedEngines,
  refreshing,
  switching,
  switchError,
  busy,
  onRefresh,
  onBootstrap,
  onSelectDefault,
  onExternalDrivesEnabled,
}: {
  detection: LoadState<DetectionReport>;
  overview: RuntimeOverview | null;
  installedEngines: Set<EngineKind>;
  refreshing: boolean;
  switching: boolean;
  switchError: string | null;
  busy: boolean;
  onRefresh: () => void;
  onBootstrap: () => void;
  onSelectDefault: (engine: EngineKind) => void;
  onExternalDrivesEnabled: () => void;
}) {
  const activeEngine =
    overview?.defaultEngine ??
    (detection.status === "ready" ? detection.value.engine : null) ??
    "podman";
  const activeLabel = formatEngineLabel(activeEngine);
  const canBootstrap =
    detection.status === "ready" &&
    detection.value.state === "unavailable" &&
    activeEngine === "podman";
  const podmanEngine = overview?.engines.find((e) => e.engine === "podman");
  const podmanExternalDrivesShared =
    podmanEngine?.state === "ready"
      ? podmanEngine.capabilities.externalDrivesShared
      : null;
  const podmanUsableBytes =
    podmanEngine?.state === "ready" && podmanEngine.capabilities.vmIsolated
      ? (podmanEngine.capabilities.memoryBytes ?? null)
      : null;
  const podmanHostBytes = podmanEngine?.capabilities.hostMemoryBytes ?? null;
  const podmanMaxSafeMib = maxSafePodmanMemoryMib(podmanHostBytes);
  const podmanMemoryPresetsMib: number[] = PODMAN_VM_MEMORY_PRESETS_MIB.filter(
    (mib) => mib <= podmanMaxSafeMib,
  );
  const podmanVmMemoryMib =
    podmanUsableBytes && podmanUsableBytes > 0
      ? estimatePodmanVmMemoryMib(podmanUsableBytes)
      : null;
  const [selectedPodmanMemMib, setSelectedPodmanMemMib] = useState<
    number | null
  >(null);
  const [resizingPodmanMem, setResizingPodmanMem] = useState(false);
  const [podmanMemError, setPodmanMemError] = useState<string | null>(null);
  const [podmanMemStatus, setPodmanMemStatus] = useState<string | null>(null);
  const [dualVmDismissed, setDualVmDismissed] = useState<boolean>(() =>
    loadDualVmWarningDismissed(),
  );

  const effectivePodmanMemMib = selectedPodmanMemMib ?? podmanVmMemoryMib;
  const podmanMemChanged =
    podmanVmMemoryMib !== null &&
    effectivePodmanMemMib !== null &&
    effectivePodmanMemMib !== podmanVmMemoryMib;

  const handleResizePodmanMemory = async () => {
    if (
      resizingPodmanMem ||
      effectivePodmanMemMib === null ||
      effectivePodmanMemMib === podmanVmMemoryMib
    ) {
      return;
    }
    setResizingPodmanMem(true);
    setPodmanMemError(null);
    setPodmanMemStatus(null);
    try {
      await invoke<RuntimeOverview>("set_podman_machine_memory", {
        memoryMib: effectivePodmanMemMib,
      });
      setPodmanMemStatus(
        `Podman VM memory updated to ${effectivePodmanMemMib / 1024} GiB.`,
      );
      setSelectedPodmanMemMib(null);
      onExternalDrivesEnabled();
    } catch (err) {
      setPodmanMemError(errorMessage(err));
    } finally {
      setResizingPodmanMem(false);
    }
  };

  const allWarnings = overview?.warnings ?? [];
  const hasDualVmWarning = allWarnings.some(isDualVmWarning);
  const otherWarnings = allWarnings.filter((w) => !isDualVmWarning(w));
  const otherEngine: EngineKind =
    activeEngine === "podman" ? "docker" : "podman";
  const showDualVmBanner =
    hasDualVmWarning && !dualVmDismissed && !installedEngines.has(otherEngine);
  const dualVmBannerCopy =
    activeEngine === "podman"
      ? "Docker Desktop is also running. Two container VMs at once use extra memory, so quit Docker if you don't need it."
      : "Podman Machine is also running. Two container VMs at once use extra memory, so stop Podman if you don't need it.";

  const podmanMemorySubtitle = (() => {
    if (podmanVmMemoryMib === null) return null;
    const configuredLabel = `${podmanVmMemoryMib / 1024} GiB`;
    const usableLabel =
      podmanUsableBytes !== null ? formatMemoryCap(podmanUsableBytes) : null;
    if (usableLabel && usableLabel !== configuredLabel) {
      return `Shared by Podman Pockets. ${configuredLabel} set, ${usableLabel} usable.`;
    }
    return `Shared by Podman Pockets. ${configuredLabel} available.`;
  })();

  return (
    <section className="card runtime-card" aria-labelledby="runtime-heading">
      <div className="runtime-head">
        <h2 id="runtime-heading" className="visually-hidden">
          Container runtime
        </h2>
        <div
          className="runtime-head-status"
          aria-live="polite"
          aria-busy={refreshing}
        >
          {detection.status === "loading" && (
            <span className="muted">Checking container runtime…</span>
          )}
          {detection.status === "error" && (
            <span className="error">
              Could not check the runtime. {detection.message}
            </span>
          )}
          {detection.status === "ready" && (
            <>
              <StatusPip
                tone={detection.value.state === "ready" ? "ok" : "warn"}
                word={STATE_LABELS[detection.value.state]}
              />
              <span className="runtime-head-meta">
                {formatRuntimeMeta(
                  detection.value.provider,
                  activeLabel,
                  detection.value.version,
                )}
              </span>
            </>
          )}
        </div>
        <div className="runtime-head-actions">
          {canBootstrap && (
            <button
              type="button"
              className="button-primary"
              onClick={onBootstrap}
              disabled={busy}
            >
              {refreshing ? "Starting…" : "Start Podman"}
            </button>
          )}
          <button
            type="button"
            className="runtime-refresh-button"
            onClick={onRefresh}
            disabled={busy}
          >
            <IconReload size={13} />
            <span>{refreshing ? "Checking…" : "Refresh"}</span>
          </button>
        </div>
      </div>

      {detection.status === "ready" &&
        detection.value.state !== "ready" &&
        detection.value.message && (
          <div className="runtime-warning-banner" role="status">
            <div className="runtime-warning-content">
              <IconAlertTriangle size={14} className="runtime-warning-icon" />
              <span>{detection.value.message}</span>
            </div>
          </div>
        )}

      {showDualVmBanner && (
        <div className="runtime-warning-banner" role="note">
          <div className="runtime-warning-content">
            <IconAlertTriangle size={14} className="runtime-warning-icon" />
            <span>{dualVmBannerCopy}</span>
          </div>
          <button
            type="button"
            className="runtime-warning-dismiss"
            onClick={() => {
              setDualVmDismissed(true);
              saveDualVmWarningDismissed();
            }}
          >
            Dismiss
          </button>
        </div>
      )}

      {otherWarnings.length > 0 && (
        <div className="runtime-warning-banner" role="note">
          <div className="runtime-warning-content">
            <IconAlertTriangle size={14} className="runtime-warning-icon" />
            <span>{otherWarnings.join(" ")}</span>
          </div>
        </div>
      )}

      {podmanExternalDrivesShared !== null &&
        podmanExternalDrivesShared !== undefined && (
          <ExternalDrivesControl
            externalDrivesShared={podmanExternalDrivesShared}
            mode="settings"
            disabled={busy || resizingPodmanMem}
            onEnabled={onExternalDrivesEnabled}
          />
        )}

      {podmanVmMemoryMib !== null && effectivePodmanMemMib !== null && (
        <div className="runtime-setting-row">
          <div className="runtime-setting-main">
            <div className="runtime-setting-copy">
              <span className="runtime-setting-title">Podman memory</span>
              {podmanMemorySubtitle && (
                <p className="runtime-setting-desc">{podmanMemorySubtitle}</p>
              )}
            </div>
            <div className="runtime-setting-control">
              <select
                className="runtime-select"
                aria-label="Podman VM memory"
                value={String(effectivePodmanMemMib)}
                disabled={busy || resizingPodmanMem}
                onChange={(e) => {
                  setPodmanMemStatus(null);
                  setPodmanMemError(null);
                  setSelectedPodmanMemMib(Number(e.target.value));
                }}
              >
                {podmanMemoryPresetsMib.map((mib) => (
                  <option key={mib} value={String(mib)}>
                    {mib / 1024} GiB
                  </option>
                ))}
                {!podmanMemoryPresetsMib.includes(effectivePodmanMemMib) && (
                  <option value={String(effectivePodmanMemMib)}>
                    {Math.round((effectivePodmanMemMib / 1024) * 10) / 10} GiB
                  </option>
                )}
              </select>
            </div>
          </div>
          {podmanMemChanged && (
            <div className="runtime-setting-feedback">
              <p className="runtime-setting-desc">
                Applying restarts the Podman VM in place without losing any
                Pocket data.
              </p>
              <div className="runtime-setting-actions">
                <button
                  type="button"
                  className="button-primary"
                  disabled={busy || resizingPodmanMem}
                  onClick={() => void handleResizePodmanMemory()}
                >
                  {resizingPodmanMem
                    ? "Restarting VM…"
                    : `Apply ${effectivePodmanMemMib / 1024} GiB`}
                </button>
                <button
                  type="button"
                  disabled={busy || resizingPodmanMem}
                  onClick={() => {
                    setSelectedPodmanMemMib(null);
                    setPodmanMemError(null);
                  }}
                >
                  Cancel
                </button>
              </div>
            </div>
          )}
          {podmanMemStatus && (
            <div className="runtime-setting-feedback">
              <p className="runtime-setting-desc" role="status">
                {podmanMemStatus}
              </p>
            </div>
          )}
          {podmanMemError && (
            <div className="runtime-setting-feedback">
              <p className="error" role="alert">
                {podmanMemError}
              </p>
            </div>
          )}
        </div>
      )}

      {detection.status === "ready" && (
        <details className="runtime-details">
          <summary>Technical details</summary>
          <div className="runtime-details-body">
            {detection.value.state === "ready" && (
              <p className="muted">{detection.value.message}</p>
            )}
            {overview && overview.engines.length > 0 && (
              <div className="runtime-engine-list">
                {overview.engines.map((eng) => {
                  const isDefault = overview.defaultEngine === eng.engine;
                  const mem = formatGib(eng.capabilities.memoryBytes);
                  const cpus = eng.capabilities.cpuCores
                    ? `${eng.capabilities.cpuCores} CPUs`
                    : null;
                  const isolation =
                    eng.capabilities.rootless === true
                      ? "Rootless"
                      : eng.capabilities.rootless === false
                        ? "Rootful"
                        : null;
                  const secrets =
                    eng.capabilities.secretsMode === "nativeEngineSecrets"
                      ? "Native engine secrets"
                      : "Ephemeral 0600 env-file";
                  const meta =
                    eng.state === "missing"
                      ? ""
                      : [cpus, mem, isolation, secrets]
                          .filter(Boolean)
                          .join(" · ");
                  const badgeClass =
                    eng.state === "missing" &&
                    detection.status === "ready" &&
                    detection.value.state === "ready"
                      ? "badge badge-stopped"
                      : `badge badge-${eng.state}`;
                  return (
                    <div key={eng.engine} className="runtime-engine-item">
                      <div>
                        <strong>{formatEngineLabel(eng.engine)}</strong>{" "}
                        <span className={badgeClass}>
                          {STATE_LABELS[eng.state]}
                        </span>
                        {isDefault && (
                          <span className="muted">
                            {" "}
                            (default for new Pockets)
                          </span>
                        )}
                        {meta && (
                          <div className="runtime-engine-meta">{meta}</div>
                        )}
                      </div>
                      {!isDefault && eng.state !== "missing" && (
                        <button
                          type="button"
                          onClick={() => onSelectDefault(eng.engine)}
                          disabled={busy || switching}
                        >
                          {switching ? "Switching…" : "Use as default"}
                        </button>
                      )}
                    </div>
                  );
                })}
              </div>
            )}
          </div>
        </details>
      )}
      {switchError && <p className="error">{switchError}</p>}
    </section>
  );
}
