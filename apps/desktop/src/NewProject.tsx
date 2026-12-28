import { useEffect, useId, useRef, useState } from "react";
import { PocketLogo } from "./PocketLogo";
import { invoke } from "./api";
import type {
  PreviewApi,
  Project,
  ProjectManifest,
  RuntimeVariable,
} from "./CreationPanel";
import type { PocketizeSourceInfo } from "./ExternalWorkspace";
import { TitleBar } from "./TitleBar";
import { IconButton, StatusPip } from "./Status";
import {
  IconAlertTriangle,
  IconCheck,
  IconFolderOpen,
  IconPanelLeft,
  IconPanelRight,
  IconPocketsMark,
} from "./Icons";
import { formatMemoryCap } from "./formatBytes";
import { formatVersionTag } from "./formatVersion";
import {
  ENGINE_MEMORY_WARN_RATIO,
  formatEngineDisplayName,
  formatMemoryBudget,
  type MemoryRuntimeOverview,
} from "./memoryBudget";
import "./NewProject.css";
import { useScrollFade } from "./useScrollFade";

const FOLDER_RE = /^[a-z0-9]+(-[a-z0-9]+)*$/;

function describeAdded({ project, recovered }: AddedPocket): string {
  const missing = recovered?.missingVolumes ?? [];
  return [
    `“${project.manifest.metadata.name}” is back.`,
    missing.length > 0 &&
      `The backup had no saved data for ${missing.join(", ")}, so that starts empty.`,
    "Start it when you're ready. If it used connected folders or network drives, connect them again first.",
  ]
    .filter(Boolean)
    .join(" ");
}

export interface HubPocket {
  repo: string;
  repoUrl: string;
  branch?: string | null;
  id?: string | null;
  name: string;
  description: string;
  version?: string | null;
  category?: string | null;
  tags?: string[];
  verified: boolean;
  metadataSource: "repo" | "catalog" | string;
  hostSupported: boolean;
  hostError?: string | null;
  architectures?: string[];
  previewApis?: PreviewApi[];
  runtimeVariables?: RuntimeVariable[];
  existingProjectId?: string | null;
  memoryBudgetBytes?: number | null;
  serviceCount?: number | null;
}

export interface HubCatalogResponse {
  source: "remote" | "bundled" | string;
  hubUrl: string;
  pockets: HubPocket[];
}

export type GitHubImportMode =
  "existing_pocket" | "compose_config" | "source_snapshot";

export interface GitHubRepoInspection {
  mode: GitHubImportMode;
  owner: string;
  repo: string;
  slug: string;
  repoUrl: string;
  branch?: string | null;
  defaultBranch?: string | null;
  suggestedName: string;
  suggestedId: string;
  existingProjectId?: string | null;
  manifest?: ProjectManifest | null;
  hostSupported: boolean;
  hostError?: string | null;
  composeFile?: string | null;
  detectedStack?: string | null;
  services?: string[];
  hasDockerfile?: boolean;
  publishedImage?: string | null;
  adaptationNotes?: string[];
}

function prefersComposeWrapper(preview: GitHubRepoInspection): boolean {
  return Boolean(preview.publishedImage) || !preview.composeFile;
}

export interface GitHubPocketPreview {
  owner: string;
  repo: string;
  slug: string;
  repoUrl: string;
  branch?: string | null;
  manifest: ProjectManifest;
  hostSupported: boolean;
  hostError?: string | null;
  existingProjectId?: string | null;
  memoryBudgetBytes?: number | null;
  serviceCount?: number | null;
}

interface PocketizeResultPayload {
  project: Project;
  filesAdded: string[];
  filesUpdated: string[];
  existingFilesKept: string[];
  aiPrompt: string;
}

export interface ComposePasteInspection {
  suggestedName: string;
  suggestedId: string;
  entryService: string;
  entryPort: number;
  services: string[];
  hasLocalBuild: boolean;
  adaptationNotes?: string[];
}

export interface PocketizeInspection {
  folderName: string;
  folderPath: string;
  alreadyPocket: boolean;
  existingName?: string | null;
  existingId?: string | null;
  suggestedName: string;
  suggestedId: string;
  suggestedSubfolder: string;
  detectedStack?: string | null;
  hasServerJs: boolean;
  hasDockerfile: boolean;
  hasContainerfile: boolean;
  composeFile?: string | null;
  gitBranch?: string | null;
  gitIsRoot?: boolean;
  gitIsNonDefaultBranch?: boolean;
  inPlaceBlocker?: string | null;
  filesToAdd: string[];
  filesToUpdate: string[];
  existingFilesKept: string[];
  gitignoreWarning?: string | null;
  warnings: string[];
  blockers: string[];
}

function joinPathForDisplay(parent: string, child: string): string {
  const sep = parent.includes("\\") && !parent.includes("/") ? "\\" : "/";
  const trimmed = parent.endsWith(sep) ? parent.slice(0, -1) : parent;
  return `${trimmed}${sep}${child}`;
}

function slugFromName(value: string): string {
  return value
    .normalize("NFKD")
    .replace(/[\u0300-\u036f]/g, "")
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-|-$/g, "")
    .slice(0, 63)
    .replace(/-$/, "");
}

function safeExternalUrl(url?: string | null): string | null {
  if (!url) return null;
  return /^https?:\/\//i.test(url) ? url : null;
}

function formatError(failure: unknown): string {
  return failure instanceof Error ? failure.message : String(failure);
}

type ExistingTab = "hub" | "github" | "compose" | "folder" | "backup";

/** A Pocket added from a whole-Pocket backup. */
interface AddedPocket {
  project: Project;
  recovered: { missingVolumes?: string[]; skippedVolumes?: string[] } | null;
  /** Why it can't be started yet. */
  problem: string | null;
}
type CreationAction =
  | "starter"
  | "example"
  | "inspectFolder"
  | "chooseLocation"
  | "link"
  | "adapt"
  | "separate"
  | "pull"
  | "import"
  | "compose"
  | "backup";

function capabilitySummary(
  runtimeVariables?: RuntimeVariable[],
  previewApis?: PreviewApi[],
): string | null {
  const parts: string[] = [];
  const varCount = runtimeVariables?.length ?? 0;
  const apiCount = previewApis?.length ?? 0;
  if (varCount > 0) {
    parts.push(`${varCount} ${varCount === 1 ? "setting" : "settings"}`);
  }
  if (apiCount > 0) {
    parts.push(
      `${apiCount} ${apiCount === 1 ? "web service" : "web services"}`,
    );
  }
  return parts.length > 0 ? parts.join(" · ") : null;
}

function formatRepoSpec(repo: string, branch?: string | null): string {
  const trimmedBranch = branch?.trim();
  return trimmedBranch ? `${repo}@${trimmedBranch}` : repo;
}

function HubPocketFavicon({
  name,
  repo,
  branch,
  existingProjectId,
}: {
  name: string;
  repo: string;
  branch?: string | null;
  existingProjectId?: string | null;
}) {
  const trimmedBranch = branch?.trim();
  const faviconQuery = trimmedBranch
    ? `repo=${encodeURIComponent(repo)}&branch=${encodeURIComponent(trimmedBranch)}`
    : `repo=${encodeURIComponent(repo)}`;
  const src = existingProjectId
    ? `/api/projects/${encodeURIComponent(existingProjectId)}/favicon`
    : `/api/hub/favicon?${faviconQuery}`;
  return <PocketLogo name={name} src={src} />;
}

function formatHubRamFact(
  memoryBudgetBytes?: number | null,
  serviceCount?: number | null,
): string | null {
  if (
    typeof memoryBudgetBytes !== "number" ||
    !Number.isFinite(memoryBudgetBytes) ||
    memoryBudgetBytes <= 0
  ) {
    return null;
  }
  const budget = formatMemoryBudget(memoryBudgetBytes);
  if (
    typeof serviceCount === "number" &&
    Number.isFinite(serviceCount) &&
    serviceCount > 1
  ) {
    return `Up to ${budget} RAM (${Math.floor(serviceCount)} services)`;
  }
  return `Up to ${budget} RAM`;
}

function hubMemoryHeadsUp(
  memoryBudgetBytes: number | null | undefined,
  activeEngine: "podman" | "docker" | null | undefined,
  runtimeOverview: MemoryRuntimeOverview | null | undefined,
): string | null {
  if (
    typeof memoryBudgetBytes !== "number" ||
    !Number.isFinite(memoryBudgetBytes) ||
    memoryBudgetBytes <= 0 ||
    !runtimeOverview ||
    !Array.isArray(runtimeOverview.engines)
  ) {
    return null;
  }
  const targetEngine = activeEngine ?? runtimeOverview.defaultEngine;
  const entry = runtimeOverview.engines.find(
    (e) => e.engine === targetEngine && e.state === "ready",
  );
  const usableBytes = entry?.capabilities.memoryBytes ?? null;
  if (
    typeof usableBytes !== "number" ||
    !Number.isFinite(usableBytes) ||
    usableBytes <= 0
  ) {
    return null;
  }
  const threshold = Math.floor(usableBytes * ENGINE_MEMORY_WARN_RATIO);
  if (memoryBudgetBytes <= threshold) {
    return null;
  }
  const engineLabel = formatEngineDisplayName(targetEngine);
  if (memoryBudgetBytes > usableBytes) {
    if (entry?.capabilities.vmIsolated) {
      const configuredGib = Math.max(
        1,
        Math.round(usableBytes / (1024 * 1024 * 1024)),
      );
      return `Needs more ${engineLabel} memory (${configuredGib} GiB set)`;
    }
    return `Exceeds available RAM (${formatMemoryCap(usableBytes)} usable)`;
  }
  return `Close to ${engineLabel}'s ${formatMemoryCap(usableBytes)} usable RAM`;
}

function HubPocketCard({
  pocket,
  activeEngine,
  runtimeOverview,
  busy,
  isPulling,
  onPullRepo,
  onSelectProject,
}: {
  pocket: HubPocket;
  activeEngine?: "podman" | "docker" | null;
  runtimeOverview?: MemoryRuntimeOverview | null;
  busy: boolean;
  isPulling: boolean;
  onPullRepo: (
    repo: string,
    branch: string | null | undefined,
    commits: boolean,
  ) => void;
  onSelectProject?: (id: string) => void;
}) {
  const [commits, setCommits] = useState(false);
  const alreadyAdded = Boolean(pocket.existingProjectId);
  const stableUnavailable = !commits && pocket.metadataSource === "catalog";
  const repoLabel = formatRepoSpec(pocket.repo, pocket.branch);
  const ramFact = formatHubRamFact(
    pocket.memoryBudgetBytes,
    pocket.serviceCount,
  );
  const memoryHeadsUp = hubMemoryHeadsUp(
    pocket.memoryBudgetBytes,
    activeEngine,
    runtimeOverview,
  );

  return (
    <li className="new-project-hub-card">
      <div className="new-project-hub-body">
        <div className="new-project-hub-title-row">
          <div className="new-project-hub-identity">
            <HubPocketFavicon
              name={pocket.name}
              repo={pocket.repo}
              branch={pocket.branch}
              existingProjectId={pocket.existingProjectId}
            />
            <h3 className="new-project-hub-name">{pocket.name}</h3>
          </div>
          {!commits && pocket.version && (
            <span className="new-project-hub-version">
              {formatVersionTag(pocket.version)}
            </span>
          )}
          {pocket.verified && (
            <span className="new-project-hub-verified">
              <IconCheck size={12} />
              Verified
            </span>
          )}
        </div>
        {pocket.description && (
          <p className="new-project-hub-description">{pocket.description}</p>
        )}
        <p className="new-project-hub-facts">
          {safeExternalUrl(pocket.repoUrl) ? (
            <a
              href={pocket.repoUrl}
              target="_blank"
              rel="noopener noreferrer"
              className="new-project-hub-source-link"
            >
              <span>{repoLabel}</span>
              <span className="new-project-hub-source-arrow" aria-hidden="true">
                ↗
              </span>
            </a>
          ) : (
            <span className="new-project-hub-source-text">{repoLabel}</span>
          )}
          {!commits && ramFact && (
            <span className="new-project-hub-ram">{ramFact}</span>
          )}
        </p>
        {!alreadyAdded && (
          <label className="new-project-hub-channel">
            Update channel
            <select
              aria-label={`Update channel for ${pocket.name}`}
              value={commits ? "commits" : "stable"}
              disabled={busy}
              onChange={(event) =>
                setCommits(event.currentTarget.value === "commits")
              }
            >
              <option value="stable">Stable releases</option>
              <option value="commits">Latest commits</option>
            </select>
          </label>
        )}
      </div>

      <div className="new-project-hub-footer">
        {alreadyAdded && pocket.existingProjectId && onSelectProject ? (
          <>
            <span className="new-project-hub-added">
              <StatusPip tone="ok" word="In your Pockets" />
            </span>
            <button
              type="button"
              className="new-project-hub-action"
              disabled={busy}
              onClick={() => onSelectProject(pocket.existingProjectId!)}
            >
              Manage
            </button>
          </>
        ) : (
          <>
            {stableUnavailable ? (
              <span className="new-project-hub-foot-warn">
                Stable release unavailable
              </span>
            ) : commits ? (
              <span className="new-project-hub-foot-warn">
                Includes unreleased changes
              </span>
            ) : !pocket.hostSupported && pocket.hostError ? (
              <span className="new-project-hub-foot-error">
                {pocket.hostError}
              </span>
            ) : memoryHeadsUp ? (
              <span className="new-project-hub-foot-warn">
                <IconAlertTriangle size={12} />
                <span>{memoryHeadsUp}</span>
              </span>
            ) : null}
            <button
              type="button"
              className="button-primary new-project-hub-action"
              disabled={
                busy || stableUnavailable || (!commits && !pocket.hostSupported)
              }
              onClick={() => onPullRepo(pocket.repo, pocket.branch, commits)}
            >
              {isPulling ? "Adding…" : "Add to Pockets"}
            </button>
          </>
        )}
      </div>
    </li>
  );
}

export default function NewProject({
  sidebarCollapsed,
  previewCollapsed,
  activeEngine,
  runtimeOverview,
  onToggleSidebar,
  onTogglePreview,
  onCreated,
  onSelectProject,
  onRecovered,
  remoteHost,
}: {
  remoteHost?: string;
  sidebarCollapsed: boolean;
  previewCollapsed: boolean;
  activeEngine?: "podman" | "docker" | null;
  runtimeOverview?: MemoryRuntimeOverview | null;
  onToggleSidebar: () => void;
  onTogglePreview: () => void;
  onCreated: (project: Project, pocketizeSource?: PocketizeSourceInfo) => void;
  onSelectProject?: (id: string) => void;
  /** A Pocket was brought back from a whole-Pocket backup. */
  onRecovered?: (project: Project) => void;
}) {
  const [name, setName] = useState("");
  const [folder, setFolder] = useState("");
  const [customFolder, setCustomFolder] = useState(false);
  const [editingFolder, setEditingFolder] = useState(false);
  const [exampleMode, setExampleMode] = useState(false);
  const [existingTab, setExistingTab] = useState<ExistingTab>("hub");
  const [backupError, setBackupError] = useState<string | null>(null);
  const [added, setAdded] = useState<AddedPocket | null>(null);

  const [hubPockets, setHubPockets] = useState<HubPocket[]>([]);
  const [hubLoading, setHubLoading] = useState(true);
  const [hubError, setHubError] = useState<string | null>(null);

  const [githubSource, setGithubSource] = useState("");
  const [inspecting, setInspecting] = useState(false);
  const [repoPreview, setRepoPreview] = useState<GitHubRepoInspection | null>(
    null,
  );
  const [githubImportChoice, setGithubImportChoice] = useState<
    "compose_wrapper" | "source_snapshot"
  >("compose_wrapper");
  const [watchGithubUpstream, setWatchGithubUpstream] = useState(true);
  const [inspectError, setInspectError] = useState<string | null>(null);

  const [composeYaml, setComposeYaml] = useState("");
  const [composeInspecting, setComposeInspecting] = useState(false);
  const [composePreview, setComposePreview] =
    useState<ComposePasteInspection | null>(null);
  const [composeName, setComposeName] = useState("");
  const [composeId, setComposeId] = useState("");
  const [composeCustomId, setComposeCustomId] = useState(false);
  const [composeError, setComposeError] = useState<string | null>(null);

  const [pocketizePlan, setPocketizePlan] =
    useState<PocketizeInspection | null>(null);
  const [pocketizeName, setPocketizeName] = useState("");
  const [pocketizeId, setPocketizeId] = useState("");
  const [pocketizeCustomId, setPocketizeCustomId] = useState(false);
  const [pocketizeMode, setPocketizeMode] = useState<"in_place" | "separate">(
    "separate",
  );
  const [pocketizeCustomParent, setPocketizeCustomParent] = useState<
    string | null
  >(null);
  const [pocketizeError, setPocketizeError] = useState<string | null>(null);

  const [operation, setOperation] = useState<{
    action: CreationAction;
    message: string;
  } | null>(null);
  const busy = operation !== null;
  const [pullingRepo, setPullingRepo] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  const folderErrorId = useId();
  const pocketizeIdErrorId = useId();
  const folderInputRef = useRef<HTMLInputElement | null>(null);
  const inFlight = useRef(false);
  const mounted = useRef(true);
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);

  useEffect(() => {
    if (editingFolder) {
      folderInputRef.current?.focus();
    }
  }, [editingFolder]);

  useEffect(() => {
    let cancelled = false;
    setHubLoading(true);
    setHubError(null);
    invoke<HubCatalogResponse | undefined>("list_hub_pockets", {})
      .then((response) => {
        if (!cancelled && response && Array.isArray(response.pockets)) {
          setHubPockets(response.pockets);
        }
      })
      .catch((failure) => {
        if (!cancelled) setHubError(String(failure));
      })
      .finally(() => {
        if (!cancelled) setHubLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, []);

  async function submitCreate() {
    if (inFlight.current) return;
    inFlight.current = true;
    setOperation({ action: "starter", message: "Creating your starter…" });
    setError(null);
    try {
      const project = await invoke<Project | null>(
        "create_development_project",
        { name: name.trim(), folderName: folder },
      );
      if (project !== null) {
        onCreated(
          { ...project, developmentLinked: true },
          { kind: "starter", folderPath: "", folderName: folder },
        );
      }
    } catch (failure) {
      if (mounted.current) setError(formatError(failure));
    } finally {
      inFlight.current = false;
      if (mounted.current) setOperation(null);
    }
  }

  async function submitCreateExample() {
    if (inFlight.current) return;
    inFlight.current = true;
    setOperation({
      action: "example",
      message: "Creating the guided example…",
    });
    setError(null);
    try {
      const project = await invoke<Project | null>("create_example_pocket", {
        name: "My todo list",
        folderName: "my-todo-list",
      });
      if (project !== null) {
        onCreated(
          { ...project, developmentLinked: true },
          {
            kind: "example",
            folderPath: "",
            folderName: project.manifest.metadata.id,
          },
        );
      }
    } catch (failure) {
      if (mounted.current) setError(formatError(failure));
    } finally {
      inFlight.current = false;
      if (mounted.current) setOperation(null);
    }
  }

  async function chooseLocalFolder() {
    if (inFlight.current) return;
    inFlight.current = true;
    setOperation({
      action: "inspectFolder",
      message: "Checking the local folder…",
    });
    setError(null);
    setPocketizeError(null);
    try {
      const inspection = await invoke<PocketizeInspection | null>(
        "inspect_pocketize_folder",
        {},
      );
      if (inspection === null) return;
      if (mounted.current) {
        setPocketizePlan(inspection);
        setPocketizeName(inspection.suggestedName);
        setPocketizeId(inspection.suggestedId);
        setPocketizeCustomId(false);
        setPocketizeMode(
          inspection.gitIsNonDefaultBranch && !inspection.inPlaceBlocker
            ? "in_place"
            : "separate",
        );
        setPocketizeCustomParent(null);
      }
    } catch (failure) {
      if (mounted.current) setPocketizeError(formatError(failure));
    } finally {
      inFlight.current = false;
      if (mounted.current) setOperation(null);
    }
  }

  async function submitLinkFolder() {
    if (inFlight.current || pocketizePlan === null) return;
    inFlight.current = true;
    setOperation({ action: "link", message: "Linking the local folder…" });
    setError(null);
    setPocketizeError(null);
    try {
      const project = await invoke<Project | null>("link_development_folder", {
        folderPath: pocketizePlan.folderPath,
      });
      if (project !== null) {
        onCreated({ ...project, developmentLinked: true });
      }
    } catch (failure) {
      if (mounted.current) setPocketizeError(formatError(failure));
    } finally {
      inFlight.current = false;
      if (mounted.current) setOperation(null);
    }
  }

  async function choosePocketizeLocation() {
    if (inFlight.current || pocketizePlan === null) return;
    inFlight.current = true;
    setOperation({
      action: "chooseLocation",
      message: "Choosing a destination…",
    });
    setPocketizeError(null);
    try {
      const picked = await invoke<string | null>("pick_parent_folder", {
        folderName: pocketizeId || pocketizePlan.suggestedId,
      });
      if (picked !== null && mounted.current) {
        // Preserve the exact subfolder shown by the picker, even if the
        // selected parent is the original repository.
        setPocketizeCustomParent(picked);
      }
    } catch (failure) {
      if (mounted.current) setPocketizeError(formatError(failure));
    } finally {
      inFlight.current = false;
      if (mounted.current) setOperation(null);
    }
  }

  async function submitPocketize() {
    if (inFlight.current || pocketizePlan === null) return;
    inFlight.current = true;
    setOperation(
      pocketizeMode === "in_place"
        ? { action: "adapt", message: "Adapting the local folder…" }
        : { action: "separate", message: "Creating a separate Pocket…" },
    );
    setError(null);
    setPocketizeError(null);
    try {
      if (pocketizeMode === "in_place") {
        const result = await invoke<PocketizeResultPayload | null>(
          "pocketize_development_folder",
          {
            folderPath: pocketizePlan.folderPath,
            name: pocketizeName.trim(),
            id: pocketizeId,
          },
        );
        if (result !== null) {
          onCreated(
            { ...result.project, developmentLinked: true },
            {
              folderPath: pocketizePlan.folderPath,
              folderName: pocketizePlan.folderName,
              detectedStack: pocketizePlan.detectedStack ?? null,
              targetSubfolder: null,
              aiPrompt: result.aiPrompt,
              composeFile: pocketizePlan.composeFile ?? null,
              inPlace: true,
            },
          );
        }
        return;
      }

      const parentPath = pocketizeCustomParent ?? pocketizePlan.folderPath;
      const insideSource = parentPath === pocketizePlan.folderPath;
      const targetFolderName =
        pocketizeCustomParent === null
          ? pocketizePlan.suggestedSubfolder || "pocket"
          : pocketizeId;
      const includeEditionBrand =
        !pocketizePlan.composeFile ||
        pocketizePlan.filesToAdd.some((file) =>
          file.startsWith("pockets-brand/"),
        );
      const created = await invoke<Project | null>(
        "create_development_project",
        {
          parentPath,
          name: pocketizeName.trim(),
          id: pocketizeId,
          folderName: targetFolderName,
          ...(includeEditionBrand ? { includeEditionBrand: true } : {}),
        },
      );
      if (created !== null) {
        onCreated(
          { ...created, developmentLinked: true },
          {
            folderPath: pocketizePlan.folderPath,
            folderName: pocketizePlan.folderName,
            detectedStack: pocketizePlan.detectedStack ?? null,
            targetSubfolder: insideSource ? targetFolderName : null,
          },
        );
      }
    } catch (failure) {
      if (mounted.current) setPocketizeError(formatError(failure));
    } finally {
      inFlight.current = false;
      if (mounted.current) setOperation(null);
    }
  }

  async function inspectGitHubRepo() {
    const trimmed = githubSource.trim();
    if (inFlight.current || inspecting || trimmed === "") return;
    setInspecting(true);
    setInspectError(null);
    setRepoPreview(null);
    setError(null);
    try {
      const preview = await invoke<GitHubRepoInspection>(
        "inspect_github_repo",
        { source: trimmed },
      );
      if (mounted.current) {
        setRepoPreview(preview);
        setGithubImportChoice(
          prefersComposeWrapper(preview)
            ? "compose_wrapper"
            : "source_snapshot",
        );
        setWatchGithubUpstream(true);
      }
    } catch (failure) {
      if (mounted.current) setInspectError(formatError(failure));
    } finally {
      if (mounted.current) setInspecting(false);
    }
  }

  async function pullGitHubRepo(
    source: string,
    origin: "hub" | "hubCommits" | "github" = "hub",
    branch?: string | null,
  ) {
    const trimmed = source.trim();
    const trimmedBranch = branch?.trim() || undefined;
    if (inFlight.current || trimmed === "") return;
    inFlight.current = true;
    setOperation({ action: "pull", message: "Adding " + trimmed + "…" });
    setPullingRepo(formatRepoSpec(trimmed, trimmedBranch));
    setError(null);
    if (origin === "github") {
      setInspectError(null);
    } else {
      setHubError(null);
    }
    try {
      const payload: Record<string, unknown> = { source: trimmed };
      if (trimmedBranch) {
        payload.branch = trimmedBranch;
      }
      const project = await invoke<Project>(
        origin === "hub" ? "add_hub_pocket" : "add_github_pocket",
        payload,
      );
      onCreated({ ...project, developmentLinked: true });
    } catch (failure) {
      if (mounted.current) {
        if (origin === "github") {
          setInspectError(formatError(failure));
        } else {
          setHubError(formatError(failure));
        }
      }
    } finally {
      inFlight.current = false;
      if (mounted.current) {
        setOperation(null);
        setPullingRepo(null);
      }
    }
  }

  async function importAndPocketizeGitHubRepo(
    inspection: GitHubRepoInspection,
    strategy: "auto" | "compose_wrapper" | "source_snapshot" = "auto",
  ) {
    if (inFlight.current) return;
    inFlight.current = true;
    setOperation({
      action: "import",
      message: "Importing " + inspection.slug + "…",
    });
    setPullingRepo(formatRepoSpec(inspection.slug, inspection.branch));
    setError(null);
    setInspectError(null);
    const isWrapper = strategy === "compose_wrapper";
    try {
      const payload: Record<string, unknown> = {
        source: inspection.slug,
        name: inspection.suggestedName,
        id: inspection.suggestedId,
        folderName: inspection.suggestedId,
        watchUpstream: watchGithubUpstream,
      };
      if (inspection.branch) {
        payload.branch = inspection.branch;
      }
      if (strategy !== "auto") {
        payload.strategy = strategy;
      }
      const result = await invoke<PocketizeResultPayload | null>(
        "import_github_repo",
        payload,
      );
      if (result !== null) {
        onCreated(
          { ...result.project, developmentLinked: true },
          {
            folderPath: inspection.slug,
            folderName: inspection.suggestedId,
            detectedStack: isWrapper
              ? "Compose"
              : (inspection.detectedStack ?? null),
            targetSubfolder: null,
            aiPrompt: result.aiPrompt,
            githubRepo: inspection.slug,
            importMode:
              isWrapper || inspection.mode === "compose_config"
                ? "compose_config"
                : "source_snapshot",
            composeFile: isWrapper
              ? "compose.yaml"
              : (inspection.composeFile ?? null),
          },
        );
      }
    } catch (failure) {
      if (mounted.current) setInspectError(formatError(failure));
    } finally {
      inFlight.current = false;
      if (mounted.current) {
        setOperation(null);
        setPullingRepo(null);
      }
    }
  }

  async function inspectPastedCompose() {
    const trimmed = composeYaml.trim();
    if (inFlight.current || composeInspecting || trimmed === "") return;
    setComposeInspecting(true);
    setComposeError(null);
    setComposePreview(null);
    setError(null);
    try {
      const inspection = await invoke<ComposePasteInspection>(
        "inspect_pasted_compose",
        { composeYaml },
      );
      if (mounted.current) {
        setComposePreview(inspection);
        setComposeName(inspection.suggestedName);
        setComposeId(inspection.suggestedId);
        setComposeCustomId(false);
      }
    } catch (failure) {
      if (mounted.current) setComposeError(formatError(failure));
    } finally {
      if (mounted.current) setComposeInspecting(false);
    }
  }

  async function submitImportPastedCompose() {
    if (inFlight.current || composePreview === null) return;
    const trimmedName = composeName.trim();
    if (!trimmedName || !FOLDER_RE.test(composeId) || composeId.length > 63) {
      return;
    }
    inFlight.current = true;
    setOperation({ action: "compose", message: "Importing Compose…" });
    setComposeError(null);
    setError(null);
    try {
      const result = await invoke<PocketizeResultPayload | null>(
        "import_pasted_compose",
        {
          composeYaml,
          name: trimmedName,
          id: composeId,
          folderName: composeId,
        },
      );
      if (result !== null) {
        onCreated(
          { ...result.project, developmentLinked: true },
          {
            folderPath: composeId,
            folderName: composeId,
            detectedStack: "Compose",
            targetSubfolder: null,
            aiPrompt: result.aiPrompt,
            importMode: "compose_config",
            composeFile: "compose.yaml",
          },
        );
      }
    } catch (failure) {
      if (mounted.current) setComposeError(formatError(failure));
    } finally {
      inFlight.current = false;
      if (mounted.current) setOperation(null);
    }
  }

  async function addFromBackup() {
    if (inFlight.current) return;
    inFlight.current = true;
    setOperation({
      action: "backup",
      message:
        "Bringing the Pocket back. This can take a few minutes, and may download container images.",
    });
    setBackupError(null);
    setAdded(null);
    try {
      const result = await invoke<AddedPocket | null>("add_pocket_from_backup");
      if (result !== null) {
        if (mounted.current) setAdded(result);
        onRecovered?.(result.project);
      }
    } catch (failure) {
      if (mounted.current) setBackupError(formatError(failure));
    } finally {
      inFlight.current = false;
      if (mounted.current) setOperation(null);
    }
  }

  const importErrors = [
    { tab: "hub", source: "Pockets Hub", message: hubError },
    { tab: "github", source: "GitHub", message: inspectError },
    { tab: "compose", source: "Compose", message: composeError },
    { tab: "folder", source: "Local folder", message: pocketizeError },
    { tab: "backup", source: "Backup file", message: backupError },
  ] as const;
  const folderValid = FOLDER_RE.test(folder) && folder.length <= 63;
  const showFolderError =
    !folderValid && (folder.length > 0 || customFolder || name.trim() !== "");
  const showFolderInput = editingFolder || showFolderError;
  const createValid = name.trim() !== "" && name.length <= 80 && folderValid;

  const pocketizeIdValid =
    FOLDER_RE.test(pocketizeId) && pocketizeId.length <= 63;
  const showPocketizeIdError =
    pocketizePlan !== null &&
    !pocketizeIdValid &&
    (pocketizeId.length > 0 ||
      pocketizeCustomId ||
      pocketizeName.trim() !== "");
  const composeIdValid = FOLDER_RE.test(composeId) && composeId.length <= 63;
  const composeImportValid =
    composePreview !== null &&
    composeName.trim() !== "" &&
    composeName.length <= 80 &&
    composeIdValid;

  const pocketizeValid =
    pocketizePlan !== null &&
    pocketizePlan.blockers.length === 0 &&
    !(pocketizeMode === "in_place" && Boolean(pocketizePlan.inPlaceBlocker)) &&
    pocketizeName.trim() !== "" &&
    pocketizeName.length <= 80 &&
    pocketizeIdValid;

  const contentScrollRef = useScrollFade<HTMLDivElement>([exampleMode]);

  return (
    <div className="new-project">
      <TitleBar
        ariaLabel="New pocket"
        title={<span>New pocket</span>}
        reserveTrafficLights={sidebarCollapsed}
        leading={
          sidebarCollapsed ? (
            <IconButton
              label="Toggle sidebar"
              title="Toggle sidebar ⌘B"
              onClick={onToggleSidebar}
            >
              <IconPanelLeft />
            </IconButton>
          ) : undefined
        }
        trailing={
          previewCollapsed ? (
            <IconButton label="Toggle preview" onClick={onTogglePreview}>
              <IconPanelRight />
            </IconButton>
          ) : undefined
        }
      />
      <div ref={contentScrollRef} className="new-project-content scroll-fade">
        <div className="new-project-inner">
          {error && (
            <p role="alert" className="error">
              {error}
            </p>
          )}

          <section
            className="new-project-section new-project-create-section"
            aria-label={
              exampleMode ? "Create Example Pocket" : "Create a Pocket"
            }
          >
            {exampleMode ? (
              <>
                <div className="new-project-intro">
                  <div className="new-project-heading-row">
                    <h2 className="new-project-heading">
                      <IconPocketsMark
                        size={20}
                        className="new-project-heading-mark"
                      />
                      <span>Create Example Pocket</span>
                    </h2>
                    <button
                      type="button"
                      className="new-project-link-button new-project-mode-link"
                      disabled={busy}
                      onClick={() => {
                        setError(null);
                        setExampleMode(false);
                      }}
                    >
                      Back to custom Pocket
                    </button>
                  </div>
                  <p className="hint">
                    Create a Todo List draft and watch a simulated coding tool
                    build and update it in Preview.
                  </p>
                </div>
                <form
                  className="new-project-create-form"
                  onSubmit={(event) => {
                    event.preventDefault();
                    void submitCreateExample();
                  }}
                  aria-busy={busy}
                >
                  <div className="new-project-field-group">
                    <label className="new-project-field">
                      <span className="new-project-field-label">
                        Pocket name
                      </span>
                      <input
                        className="new-project-name-input new-project-example-input"
                        value="My todo list"
                        readOnly
                        disabled={busy}
                        aria-readonly="true"
                      />
                    </label>
                    <div className="new-project-folder-inline">
                      <span className="new-project-folder-prefix">Folder</span>
                      <span className="new-project-folder-value">
                        my-todo-list
                      </span>
                      <span
                        className="new-project-folder-sep"
                        aria-hidden="true"
                      >
                        ·
                      </span>
                      <span className="new-project-folder-prefix">
                        Saved to your Drafts automatically
                      </span>
                    </div>
                  </div>

                  <div className="new-project-submit-row">
                    <button
                      type="submit"
                      className="button-primary new-project-submit-button"
                      disabled={busy}
                    >
                      {operation?.action === "example"
                        ? "Creating…"
                        : "Create example Pocket"}
                    </button>
                    <p className="hint new-project-submit-hint">
                      Creates a real <strong>My todo list</strong> draft you can
                      preview and build once the guided walkthrough finishes.
                    </p>
                  </div>
                </form>
              </>
            ) : (
              <>
                <div className="new-project-intro">
                  <div className="new-project-heading-row">
                    <h2 className="new-project-heading">
                      <IconPocketsMark
                        size={20}
                        className="new-project-heading-mark"
                      />
                      <span>Create a Pocket</span>
                    </h2>
                    <button
                      type="button"
                      className="new-project-link-button new-project-mode-link"
                      disabled={busy}
                      onClick={() => {
                        setError(null);
                        setExampleMode(true);
                      }}
                    >
                      Try a guided example
                    </button>
                  </div>
                  <p className="hint">
                    Start with a runnable Node app, tests and instructions for
                    your coding tool.
                  </p>
                </div>
                <form
                  className="new-project-create-form"
                  onSubmit={(event) => {
                    event.preventDefault();
                    if (createValid) void submitCreate();
                  }}
                  aria-busy={busy}
                >
                  <div className="new-project-field-group">
                    <label className="new-project-field">
                      <span className="new-project-field-label">
                        Pocket name
                      </span>
                      <input
                        className="new-project-name-input"
                        value={name}
                        maxLength={80}
                        required
                        disabled={busy}
                        onChange={(event) => {
                          const value = event.target.value;
                          setError(null);
                          setName(value);
                          if (!customFolder) setFolder(slugFromName(value));
                        }}
                        placeholder="Habit tracker"
                      />
                    </label>

                    {showFolderInput ? (
                      <div className="new-project-folder-editor">
                        <div className="new-project-folder-editor-row">
                          <label className="new-project-folder-label">
                            <span className="new-project-folder-prefix">
                              Folder name
                            </span>
                            <input
                              ref={folderInputRef}
                              onFocus={() => setEditingFolder(true)}
                              value={folder}
                              maxLength={63}
                              pattern="[a-z0-9]+(-[a-z0-9]+)*"
                              required
                              disabled={busy}
                              aria-invalid={showFolderError || undefined}
                              aria-describedby={
                                showFolderError ? folderErrorId : undefined
                              }
                              onChange={(event) => {
                                setError(null);
                                setEditingFolder(true);
                                setCustomFolder(true);
                                setFolder(event.target.value);
                              }}
                              placeholder="habit-tracker"
                            />
                          </label>
                          {folderValid && (
                            <button
                              type="button"
                              className="new-project-link-button"
                              disabled={busy}
                              onClick={() => setEditingFolder(false)}
                            >
                              Done
                            </button>
                          )}
                        </div>
                        <p className="hint">
                          The folder name also becomes the Pocket ID.
                        </p>
                        {showFolderError && (
                          <p id={folderErrorId} className="error">
                            Use lowercase letters, numbers, and single hyphens
                            (for example, habit-tracker).
                          </p>
                        )}
                      </div>
                    ) : (
                      <div className="new-project-folder-inline">
                        <span className="new-project-folder-prefix">
                          Folder &amp; ID
                        </span>
                        <span
                          className={
                            folder
                              ? "new-project-folder-value"
                              : "new-project-folder-placeholder"
                          }
                        >
                          {folder || "habit-tracker"}
                        </span>
                        <span
                          className="new-project-folder-sep"
                          aria-hidden="true"
                        >
                          ·
                        </span>
                        <button
                          type="button"
                          className="new-project-link-button"
                          disabled={busy}
                          onClick={() => setEditingFolder(true)}
                        >
                          Change
                        </button>
                      </div>
                    )}
                  </div>

                  <div className="new-project-submit-row">
                    <button
                      type="submit"
                      className="button-primary new-project-submit-button"
                      disabled={busy || !createValid}
                    >
                      {operation?.action === "starter"
                        ? "Working…"
                        : "Choose folder…"}
                    </button>
                    <p className="hint new-project-submit-hint">
                      Choose where to save your starter
                      {remoteHost && (
                        <>
                          {" "}
                          on <strong>{remoteHost}</strong>
                        </>
                      )}
                      . It will appear in Drafts. Nothing runs until you start
                      Preview or build it.
                    </p>
                  </div>
                </form>
              </>
            )}
          </section>

          <section
            className="new-project-section new-project-existing-section"
            aria-label="Start from an existing project"
          >
            <h2 className="new-project-subheading">
              Or start from an existing project
            </h2>

            {(operation || inspecting || composeInspecting) && (
              <p className="hint" role="status">
                {[
                  operation?.message,
                  inspecting && "Checking GitHub…",
                  composeInspecting && "Checking Compose…",
                ]
                  .filter(Boolean)
                  .join(" ")}
              </p>
            )}
            {importErrors.map(({ tab, source, message }) => {
              if (!message) return null;
              // Keep detailed GitHub import errors next to the retry controls.
              if (tab === "github" && tab === existingTab && repoPreview) {
                return (
                  <p key={tab} className="error">
                    GitHub import failed. See the repository preview below.
                  </p>
                );
              }
              return (
                <div key={tab} role="alert" className="error">
                  {source} — {message}{" "}
                  {tab !== existingTab && (
                    <button
                      type="button"
                      className="new-project-link-button"
                      onClick={() => setExistingTab(tab)}
                    >
                      Review {source}
                    </button>
                  )}
                </div>
              );
            })}
            <div
              className="new-project-tabs"
              onKeyDown={(event) => {
                const tabs = Array.from(
                  event.currentTarget.querySelectorAll<HTMLButtonElement>(
                    '[role="tab"]',
                  ),
                );
                const index = tabs.indexOf(event.target as HTMLButtonElement);
                if (index < 0) return;
                const offsets: Record<string, number> = {
                  ArrowRight: index + 1,
                  ArrowLeft: index - 1,
                  Home: 0,
                  End: tabs.length - 1,
                };
                const next = offsets[event.key];
                if (next === undefined) return;
                event.preventDefault();
                const target = tabs[(next + tabs.length) % tabs.length];
                target.focus();
                target.click();
              }}
              role="tablist"
              aria-label="Start from an existing project"
            >
              <button
                type="button"
                role="tab"
                id="new-project-tab-hub"
                tabIndex={existingTab === "hub" ? 0 : -1}
                aria-selected={existingTab === "hub"}
                aria-controls="new-project-panel-hub"
                className="new-project-tab"
                onClick={() => setExistingTab("hub")}
              >
                Pockets Hub
              </button>
              <button
                type="button"
                role="tab"
                id="new-project-tab-github"
                tabIndex={existingTab === "github" ? 0 : -1}
                aria-selected={existingTab === "github"}
                aria-controls="new-project-panel-github"
                className="new-project-tab"
                onClick={() => setExistingTab("github")}
              >
                GitHub
              </button>
              <button
                type="button"
                role="tab"
                id="new-project-tab-compose"
                tabIndex={existingTab === "compose" ? 0 : -1}
                aria-selected={existingTab === "compose"}
                aria-controls="new-project-panel-compose"
                className="new-project-tab"
                onClick={() => setExistingTab("compose")}
              >
                Paste Compose
              </button>
              <button
                type="button"
                role="tab"
                id="new-project-tab-folder"
                tabIndex={existingTab === "folder" ? 0 : -1}
                aria-selected={existingTab === "folder"}
                aria-controls="new-project-panel-folder"
                className="new-project-tab"
                onClick={() => setExistingTab("folder")}
              >
                Local folder
              </button>
              <button
                type="button"
                role="tab"
                id="new-project-tab-backup"
                tabIndex={existingTab === "backup" ? 0 : -1}
                aria-selected={existingTab === "backup"}
                aria-controls="new-project-panel-backup"
                className="new-project-tab"
                onClick={() => setExistingTab("backup")}
              >
                Backup file
              </button>
            </div>

            {existingTab === "backup" && (
              <div
                role="tabpanel"
                id="new-project-panel-backup"
                aria-labelledby="new-project-tab-backup"
                className="new-project-tabpanel"
              >
                <p className="hint">
                  Bring back a Pocket from a file made with “Back up whole
                  Pocket”, with its data, settings and secrets. Only use a file
                  you trust: it runs as an app on this computer.
                </p>
                <div className="new-project-folder-actions">
                  <button
                    type="button"
                    disabled={busy}
                    onClick={() => void addFromBackup()}
                  >
                    Choose backup file…
                  </button>
                </div>
                {added && (
                  <div role={added.problem ? "alert" : "status"}>
                    <p className={added.problem ? "error" : undefined}>
                      {added.problem
                        ? `“${added.project.manifest.metadata.name}” was added, but its data isn't back yet. ${added.problem} Open it to try again.`
                        : describeAdded(added)}
                    </p>
                    {onSelectProject && (
                      <button
                        type="button"
                        onClick={() => onSelectProject(added.project.id)}
                      >
                        Open {added.project.manifest.metadata.name}
                      </button>
                    )}
                  </div>
                )}
              </div>
            )}

            {existingTab === "hub" && (
              <div
                role="tabpanel"
                id="new-project-panel-hub"
                aria-labelledby="new-project-tab-hub"
                className="new-project-tabpanel"
              >
                <p className="hint">
                  Stable follows published releases. Latest commits follows the
                  repository branch. You can switch channels later under
                  Updates.
                </p>

                {hubLoading && hubPockets.length === 0 ? (
                  <p className="hint">Loading featured Pockets…</p>
                ) : hubPockets.length > 0 ? (
                  <ul className="new-project-hub-grid">
                    {hubPockets.map((pocket) => {
                      const pocketKey = formatRepoSpec(
                        pocket.repo,
                        pocket.branch,
                      );
                      return (
                        <HubPocketCard
                          key={pocketKey}
                          pocket={pocket}
                          activeEngine={activeEngine}
                          runtimeOverview={runtimeOverview}
                          busy={busy}
                          isPulling={pullingRepo === pocketKey}
                          onPullRepo={(repo, branch, commits) =>
                            void pullGitHubRepo(
                              repo,
                              commits ? "hubCommits" : "hub",
                              branch,
                            )
                          }
                          onSelectProject={onSelectProject}
                        />
                      );
                    })}
                  </ul>
                ) : null}
              </div>
            )}

            {existingTab === "github" && (
              <div
                role="tabpanel"
                id="new-project-panel-github"
                aria-labelledby="new-project-tab-github"
                className="new-project-tabpanel"
              >
                <p className="hint">
                  Enter any public GitHub repository. Pockets checks for{" "}
                  <code>pocket.yaml</code> or a Compose file before downloading
                  anything.
                </p>
                <form
                  className="new-project-github-form"
                  onSubmit={(event) => {
                    event.preventDefault();
                    void inspectGitHubRepo();
                  }}
                  aria-busy={inspecting || busy}
                >
                  <div className="new-project-github">
                    <input
                      type="text"
                      value={githubSource}
                      disabled={busy || inspecting}
                      aria-label="GitHub repository"
                      onChange={(event) => {
                        setGithubSource(event.target.value);
                        setRepoPreview(null);
                        setInspectError(null);
                      }}
                      placeholder="owner/repo, owner/repo@branch, or GitHub URL"
                    />
                    <button
                      type="submit"
                      disabled={
                        busy || inspecting || githubSource.trim() === ""
                      }
                    >
                      {inspecting ? "Checking…" : "Check repo"}
                    </button>
                  </div>
                </form>

                {repoPreview && (
                  <div
                    className="new-project-repo-preview"
                    role="region"
                    aria-label="Validated repository preview"
                  >
                    <div className="new-project-repo-status">
                      {repoPreview.mode === "existing_pocket" ? (
                        <StatusPip
                          tone={repoPreview.hostSupported ? "ok" : "warn"}
                          word={
                            repoPreview.hostSupported
                              ? "Valid Pocket repository"
                              : "Incompatible host architecture"
                          }
                        />
                      ) : repoPreview.mode === "compose_config" ? (
                        <StatusPip
                          tone="warn"
                          word="Not a Pocket yet — Compose config found"
                        />
                      ) : (
                        <StatusPip
                          tone="warn"
                          word={
                            repoPreview.detectedStack
                              ? `Not a Pocket yet — ${repoPreview.detectedStack} repository`
                              : "Not a Pocket yet — GitHub repository"
                          }
                        />
                      )}
                      {safeExternalUrl(repoPreview.repoUrl) ? (
                        <a
                          href={repoPreview.repoUrl}
                          target="_blank"
                          rel="noopener noreferrer"
                          className="new-project-repo-slug new-project-repo-link"
                        >
                          {formatRepoSpec(repoPreview.slug, repoPreview.branch)}
                        </a>
                      ) : (
                        <span className="new-project-repo-slug">
                          {formatRepoSpec(repoPreview.slug, repoPreview.branch)}
                        </span>
                      )}
                    </div>

                    {repoPreview.mode === "existing_pocket" &&
                    repoPreview.manifest ? (
                      <>
                        <div className="new-project-hub-title-row">
                          <h3 className="new-project-hub-name">
                            {repoPreview.manifest.metadata.name}
                          </h3>
                          <span className="new-project-tag">
                            {formatVersionTag(
                              repoPreview.manifest.metadata.version,
                            )}
                          </span>
                        </div>
                        <p className="new-project-hub-description">
                          {repoPreview.manifest.metadata.description}
                        </p>
                        {(() => {
                          const caps = capabilitySummary(
                            repoPreview.manifest.runtimeVariables,
                            repoPreview.manifest.previewApis,
                          );
                          const archList =
                            repoPreview.manifest.v2?.compatibility
                              ?.architectures ??
                            repoPreview.manifest.runtime.architectures;
                          const archs = archList.join(", ");
                          return (
                            <p className="new-project-hub-meta">
                              <span>Arch: {archs}</span>
                              {repoPreview.manifest.v2?.compose && (
                                <span> · Compose</span>
                              )}
                              {caps && <span> · {caps}</span>}
                            </p>
                          );
                        })()}
                        {!repoPreview.hostSupported &&
                          repoPreview.hostError && (
                            <p className="error">{repoPreview.hostError}</p>
                          )}
                      </>
                    ) : (
                      <>
                        <div className="new-project-hub-title-row">
                          <h3 className="new-project-hub-name">
                            {repoPreview.suggestedName}
                          </h3>
                          {repoPreview.composeFile && (
                            <span className="new-project-tag">
                              {repoPreview.composeFile}
                            </span>
                          )}
                        </div>
                        <p className="new-project-hub-description">
                          {repoPreview.mode === "compose_config" ? (
                            <>
                              Imports{" "}
                              <code>
                                {repoPreview.composeFile ?? "compose.yaml"}
                              </code>{" "}
                              only (no source code) into a new folder and
                              scaffolds a draft <code>pocket.yaml</code> for
                              your coding tool to adapt.
                            </>
                          ) : repoPreview.publishedImage ? (
                            repoPreview.composeFile ? (
                              <>
                                Detected published container image{" "}
                                <code>{repoPreview.publishedImage}</code> (
                                <code>{repoPreview.composeFile}</code> builds
                                from local source). Create wrapper is
                                recommended to run the official image; download
                                source to build or customize it locally:
                              </>
                            ) : (
                              <>
                                Detected published container image{" "}
                                <code>{repoPreview.publishedImage}</code>.
                                Create wrapper is recommended to run the
                                official image; download source to build or
                                customize it locally:
                              </>
                            )
                          ) : repoPreview.composeFile ? (
                            <>
                              Found <code>{repoPreview.composeFile}</code>,
                              which needs files from this repository to build or
                              run. Download source is recommended unless this
                              app also publishes a container image:
                            </>
                          ) : (
                            <>
                              No <code>pocket.yaml</code> or Compose file found.
                              Create wrapper is recommended if this app
                              publishes a container image; download source to
                              build or customize it locally:
                            </>
                          )}
                        </p>
                        {repoPreview.mode === "source_snapshot" &&
                          !(
                            repoPreview.existingProjectId && onSelectProject
                          ) && (
                            <div
                              className="new-project-choice-group"
                              role="radiogroup"
                              aria-label="Import method"
                            >
                              <label
                                className="new-project-choice"
                                data-selected={String(
                                  githubImportChoice === "compose_wrapper",
                                )}
                              >
                                <input
                                  type="radio"
                                  name="github-import-choice"
                                  value="compose_wrapper"
                                  checked={
                                    githubImportChoice === "compose_wrapper"
                                  }
                                  disabled={busy}
                                  onChange={() => {
                                    setGithubImportChoice("compose_wrapper");
                                    setInspectError(null);
                                  }}
                                />
                                <span
                                  className="new-project-choice-indicator"
                                  aria-hidden="true"
                                />
                                <span className="new-project-choice-body">
                                  <span className="new-project-choice-header">
                                    <span className="new-project-choice-title">
                                      Create wrapper
                                    </span>
                                    {prefersComposeWrapper(repoPreview) && (
                                      <span className="new-project-choice-recommended">
                                        Recommended
                                      </span>
                                    )}
                                  </span>
                                  <span className="new-project-choice-desc">
                                    Best for running a published container
                                    image. Lightweight folder only (no source
                                    code): your coding tool researches the app
                                    and configures its container.
                                  </span>
                                </span>
                              </label>
                              <label
                                className="new-project-choice"
                                data-selected={String(
                                  githubImportChoice === "source_snapshot",
                                )}
                              >
                                <input
                                  type="radio"
                                  name="github-import-choice"
                                  value="source_snapshot"
                                  checked={
                                    githubImportChoice === "source_snapshot"
                                  }
                                  disabled={busy}
                                  onChange={() => {
                                    setGithubImportChoice("source_snapshot");
                                    setInspectError(null);
                                  }}
                                />
                                <span
                                  className="new-project-choice-indicator"
                                  aria-hidden="true"
                                />
                                <span className="new-project-choice-body">
                                  <span className="new-project-choice-header">
                                    <span className="new-project-choice-title">
                                      Download source
                                    </span>
                                    {!prefersComposeWrapper(repoPreview) && (
                                      <span className="new-project-choice-recommended">
                                        Recommended
                                      </span>
                                    )}
                                  </span>
                                  <span className="new-project-choice-desc">
                                    Best for building from source or customizing
                                    the app. Fetches the latest repo files (no
                                    git history) into a local folder.
                                  </span>
                                </span>
                              </label>
                            </div>
                          )}
                        {repoPreview.services &&
                          repoPreview.services.length > 0 && (
                            <p className="new-project-hub-meta">
                              Services: {repoPreview.services.join(", ")}
                            </p>
                          )}
                        {repoPreview.adaptationNotes &&
                          repoPreview.adaptationNotes.length > 0 &&
                          (repoPreview.composeFile ||
                            repoPreview.hasDockerfile) && (
                            <ul className="new-project-repo-notes">
                              {repoPreview.adaptationNotes.map((note) => (
                                <li key={note}>{note}</li>
                              ))}
                            </ul>
                          )}
                        {!(
                          repoPreview.existingProjectId && onSelectProject
                        ) && (
                          <label className="new-project-watch-option">
                            <input
                              type="checkbox"
                              checked={watchGithubUpstream}
                              disabled={busy}
                              onChange={(event) =>
                                setWatchGithubUpstream(event.target.checked)
                              }
                            />
                            <span className="new-project-watch-body">
                              <span className="new-project-watch-title">
                                Watch upstream repository for updates
                              </span>
                              <span className="new-project-watch-desc">
                                Checks <code>{repoPreview.slug}</code> for new
                                releases and commits. Upgrading requires your
                                coding tool to review and apply changes.
                              </span>
                            </span>
                          </label>
                        )}
                      </>
                    )}

                    {inspectError && (
                      <p role="alert" className="error">
                        {inspectError}
                      </p>
                    )}

                    <div className="new-project-repo-actions">
                      {repoPreview.existingProjectId && onSelectProject ? (
                        <>
                          <span className="new-project-hub-added">
                            <StatusPip tone="ok" word="In your Pockets" />
                          </span>
                          <button
                            type="button"
                            className="new-project-hub-action"
                            disabled={busy}
                            onClick={() =>
                              onSelectProject(repoPreview.existingProjectId!)
                            }
                          >
                            Manage
                          </button>
                        </>
                      ) : repoPreview.mode === "existing_pocket" ? (
                        <button
                          type="button"
                          className="button-primary new-project-action-right"
                          disabled={busy || !repoPreview.hostSupported}
                          onClick={() =>
                            void pullGitHubRepo(
                              repoPreview.slug,
                              "github",
                              repoPreview.branch,
                            )
                          }
                        >
                          {pullingRepo ===
                          formatRepoSpec(repoPreview.slug, repoPreview.branch)
                            ? "Pulling…"
                            : "Pull Pocket"}
                        </button>
                      ) : repoPreview.mode === "source_snapshot" ? (
                        <button
                          type="button"
                          className="button-primary new-project-action-right"
                          disabled={busy}
                          onClick={() =>
                            void importAndPocketizeGitHubRepo(
                              repoPreview,
                              githubImportChoice,
                            )
                          }
                        >
                          {pullingRepo ===
                          formatRepoSpec(repoPreview.slug, repoPreview.branch)
                            ? githubImportChoice === "compose_wrapper"
                              ? "Creating…"
                              : "Downloading…"
                            : githubImportChoice === "compose_wrapper"
                              ? "Create wrapper"
                              : "Download source"}
                        </button>
                      ) : (
                        <button
                          type="button"
                          className="button-primary new-project-action-right"
                          disabled={busy}
                          onClick={() =>
                            void importAndPocketizeGitHubRepo(repoPreview)
                          }
                        >
                          {pullingRepo ===
                          formatRepoSpec(repoPreview.slug, repoPreview.branch)
                            ? "Importing…"
                            : "Import Compose"}
                        </button>
                      )}
                    </div>
                  </div>
                )}
              </div>
            )}

            {existingTab === "compose" && (
              <div
                role="tabpanel"
                id="new-project-panel-compose"
                aria-labelledby="new-project-tab-compose"
                className="new-project-tabpanel"
              >
                <p className="hint">
                  Paste a <code>compose.yaml</code> or{" "}
                  <code>docker-compose.yml</code> snippet from any app&rsquo;s
                  docs. Pockets saves this YAML as source. Replace passwords and
                  tokens with variable references before pasting.
                </p>
                <form
                  className="new-project-compose-form"
                  onSubmit={(event) => {
                    event.preventDefault();
                    void inspectPastedCompose();
                  }}
                  aria-busy={composeInspecting || busy}
                >
                  <textarea
                    className="new-project-compose-textarea"
                    value={composeYaml}
                    disabled={busy || composeInspecting}
                    aria-label="Docker Compose YAML"
                    rows={8}
                    spellCheck={false}
                    onChange={(event) => {
                      setComposeYaml(event.target.value);
                      setComposePreview(null);
                      setComposeError(null);
                    }}
                    placeholder={
                      "services:\n  jellyfin:\n    image: docker.io/jellyfin/jellyfin:10.10.6\n    ports:\n      - 8096:8096"
                    }
                  />
                  <div className="new-project-compose-bar">
                    <button
                      type="submit"
                      disabled={
                        busy || composeInspecting || composeYaml.trim() === ""
                      }
                    >
                      {composeInspecting ? "Checking…" : "Check Compose"}
                    </button>
                  </div>
                </form>

                {composePreview && (
                  <div
                    className="new-project-repo-preview"
                    role="region"
                    aria-label="Inspected Compose preview"
                  >
                    <div className="new-project-repo-status">
                      <StatusPip
                        tone={composePreview.hasLocalBuild ? "warn" : "ok"}
                        word={
                          composePreview.hasLocalBuild
                            ? "Compose config uses local build"
                            : "Compose inspected"
                        }
                      />
                      <span className="new-project-repo-slug">
                        {composePreview.entryService}:{composePreview.entryPort}
                      </span>
                    </div>

                    <p className="new-project-hub-meta">
                      Services: {composePreview.services.join(", ")}
                    </p>

                    {composePreview.hasLocalBuild && (
                      <p className="hint">
                        This snippet uses <code>build:</code> without local
                        source files. Swap to a published <code>image:</code> or
                        use the GitHub tab if the repo builds from source.
                      </p>
                    )}

                    {composePreview.adaptationNotes &&
                      composePreview.adaptationNotes.length > 0 && (
                        <ul className="new-project-repo-notes">
                          {composePreview.adaptationNotes.map((note) => (
                            <li key={note}>{note}</li>
                          ))}
                        </ul>
                      )}

                    <p className="hint">
                      After adapting the draft, use{" "}
                      <strong>Build &amp; start</strong>. Compose skips Live
                      Preview.
                    </p>
                    <div className="new-project-compose-fields">
                      <label className="new-project-compose-field">
                        <span>Pocket name</span>
                        <input
                          type="text"
                          value={composeName}
                          disabled={busy}
                          maxLength={80}
                          onChange={(event) => {
                            const next = event.target.value;
                            setComposeName(next);
                            if (!composeCustomId) {
                              setComposeId(slugFromName(next));
                            }
                          }}
                        />
                      </label>
                      <label className="new-project-compose-field">
                        <span>Folder &amp; ID</span>
                        <input
                          type="text"
                          value={composeId}
                          disabled={busy}
                          maxLength={63}
                          onChange={(event) => {
                            setComposeCustomId(true);
                            setComposeId(event.target.value);
                          }}
                        />
                      </label>
                    </div>
                    {!composeIdValid && (
                      <p className="error">
                        Use lowercase letters, numbers, and single hyphens (for
                        example, jellyfin).
                      </p>
                    )}

                    <div className="new-project-repo-actions">
                      <button
                        type="button"
                        className="button-primary new-project-action-right"
                        disabled={busy || !composeImportValid}
                        onClick={() => void submitImportPastedCompose()}
                      >
                        {operation?.action === "compose"
                          ? "Creating…"
                          : "Create Pocket"}
                      </button>
                    </div>
                  </div>
                )}
              </div>
            )}

            {existingTab === "folder" && (
              <div
                role="tabpanel"
                id="new-project-panel-folder"
                aria-labelledby="new-project-tab-folder"
                className="new-project-tabpanel"
              >
                {pocketizePlan === null ? (
                  <>
                    <p className="hint">
                      Link an existing Pocket folder, adapt a local repository
                      or fork in place, or create a separate starter Pocket
                      alongside an existing project.
                    </p>
                    <div className="new-project-folder-actions">
                      <button
                        type="button"
                        disabled={busy}
                        onClick={() => void chooseLocalFolder()}
                      >
                        {operation?.action === "inspectFolder"
                          ? "Checking folder…"
                          : "Choose local folder…"}
                      </button>
                    </div>
                  </>
                ) : (
                  <div className="new-project-local-flow">
                    <div className="new-project-folder-picked">
                      <IconFolderOpen
                        size={15}
                        className="new-project-folder-picked-icon"
                      />
                      <div className="new-project-folder-picked-meta">
                        <div className="new-project-folder-picked-title">
                          <strong className="new-project-folder-picked-name">
                            {pocketizePlan.folderName}
                          </strong>
                          {pocketizePlan.detectedStack && (
                            <span className="new-project-folder-picked-stack">
                              {pocketizePlan.detectedStack}
                            </span>
                          )}
                          {pocketizePlan.gitBranch && (
                            <span className="new-project-folder-picked-branch">
                              branch: {pocketizePlan.gitBranch}
                            </span>
                          )}
                        </div>
                        <span className="new-project-folder-picked-path">
                          {pocketizePlan.folderPath}
                        </span>
                      </div>
                      <button
                        type="button"
                        className="new-project-link-button"
                        disabled={busy}
                        onClick={() => void chooseLocalFolder()}
                      >
                        Change folder
                      </button>
                    </div>

                    {pocketizePlan.alreadyPocket ? (
                      <div
                        className="new-project-pocketize-body"
                        role="region"
                        aria-label="Existing Pocket folder"
                      >
                        <div className="new-project-already-pocket-status">
                          <StatusPip
                            tone={
                              pocketizePlan.blockers.length === 0
                                ? "ok"
                                : "warn"
                            }
                            word="Already a Pocket"
                          />
                          {pocketizePlan.existingName && (
                            <>
                              <span
                                className="new-project-folder-sep"
                                aria-hidden="true"
                              >
                                ·
                              </span>
                              <span>{pocketizePlan.existingName}</span>
                            </>
                          )}
                          {pocketizePlan.existingId && (
                            <>
                              <span
                                className="new-project-folder-sep"
                                aria-hidden="true"
                              >
                                ·
                              </span>
                              <code>{pocketizePlan.existingId}</code>
                            </>
                          )}
                        </div>
                        <p className="new-project-already-pocket-note">
                          Pockets links the folder where it is. Your coding tool
                          keeps working in it, and nothing is added or run.
                        </p>
                        {pocketizePlan.blockers.map((blocker) => (
                          <p key={blocker} role="alert" className="error">
                            {blocker}
                          </p>
                        ))}
                        <div className="new-project-pocketize-footer">
                          <button
                            type="button"
                            disabled={busy}
                            onClick={() => {
                              setPocketizePlan(null);
                              setPocketizeError(null);
                            }}
                          >
                            Cancel
                          </button>
                          <button
                            type="button"
                            className="button-primary"
                            disabled={busy || pocketizePlan.blockers.length > 0}
                            onClick={() => void submitLinkFolder()}
                          >
                            {operation?.action === "link"
                              ? "Linking…"
                              : "Link folder"}
                          </button>
                        </div>
                      </div>
                    ) : (
                      <form
                        className="new-project-pocketize-body"
                        aria-label="Project folder review"
                        onSubmit={(event) => {
                          event.preventDefault();
                          if (pocketizeValid) void submitPocketize();
                        }}
                      >
                        <div className="new-project-pocketize-fields">
                          <label className="new-project-field">
                            <span className="new-project-field-label">
                              Pocket name
                            </span>
                            <input
                              type="text"
                              value={pocketizeName}
                              maxLength={80}
                              disabled={busy}
                              onChange={(event) => {
                                const nextName = event.target.value;
                                setPocketizeName(nextName);
                                if (!pocketizeCustomId) {
                                  setPocketizeId(slugFromName(nextName));
                                }
                              }}
                            />
                          </label>
                          <div className="new-project-field-group">
                            <label className="new-project-field">
                              <span className="new-project-field-label">
                                Pocket ID
                              </span>
                              <input
                                type="text"
                                value={pocketizeId}
                                maxLength={63}
                                disabled={busy}
                                aria-invalid={showPocketizeIdError}
                                aria-describedby={
                                  showPocketizeIdError
                                    ? pocketizeIdErrorId
                                    : undefined
                                }
                                onChange={(event) => {
                                  setPocketizeCustomId(true);
                                  setPocketizeId(event.target.value);
                                }}
                              />
                            </label>
                            {showPocketizeIdError ? (
                              <p id={pocketizeIdErrorId} className="error">
                                Use lowercase letters, numbers, and single
                                hyphens (for example, my-project).
                              </p>
                            ) : (
                              <span className="new-project-field-note">
                                Used in its address, so pick one you’ll keep.
                              </span>
                            )}
                          </div>
                        </div>

                        <div
                          className="new-project-choice-group"
                          role="radiogroup"
                          aria-label="Pocket setup method"
                        >
                          <label
                            className="new-project-choice"
                            data-selected={String(pocketizeMode === "in_place")}
                          >
                            <input
                              type="radio"
                              name="local-pocketize-mode"
                              value="in_place"
                              checked={pocketizeMode === "in_place"}
                              disabled={
                                busy || Boolean(pocketizePlan.inPlaceBlocker)
                              }
                              onChange={() => {
                                setPocketizeMode("in_place");
                                setPocketizeError(null);
                              }}
                            />
                            <span
                              className="new-project-choice-indicator"
                              aria-hidden="true"
                            />
                            <span className="new-project-choice-body">
                              <span className="new-project-choice-header">
                                <span className="new-project-choice-title">
                                  Adapt this folder in place
                                </span>
                                {pocketizePlan.inPlaceBlocker ? (
                                  <span className="new-project-choice-recommended">
                                    Unavailable
                                  </span>
                                ) : (
                                  Boolean(
                                    pocketizePlan.gitIsNonDefaultBranch,
                                  ) && (
                                    <span className="new-project-choice-recommended">
                                      Recommended
                                    </span>
                                  )
                                )}
                              </span>
                              <span className="new-project-choice-desc">
                                {pocketizePlan.inPlaceBlocker ? (
                                  <>
                                    {pocketizePlan.inPlaceBlocker} Use a
                                    separate folder (or wrap a published
                                    container image) instead.
                                  </>
                                ) : (
                                  <>
                                    Best for forks or repos you want to publish
                                    to Pockets Hub. Adds{" "}
                                    <code>pocket.yaml</code> at the root and
                                    links this folder. Review the files to add
                                    or update below.
                                  </>
                                )}
                              </span>
                            </span>
                          </label>
                          <label
                            className="new-project-choice"
                            data-selected={String(pocketizeMode === "separate")}
                          >
                            <input
                              type="radio"
                              name="local-pocketize-mode"
                              value="separate"
                              checked={pocketizeMode === "separate"}
                              disabled={busy}
                              onChange={() => {
                                setPocketizeMode("separate");
                                setPocketizeError(null);
                              }}
                            />
                            <span
                              className="new-project-choice-indicator"
                              aria-hidden="true"
                            />
                            <span className="new-project-choice-body">
                              <span className="new-project-choice-header">
                                <span className="new-project-choice-title">
                                  Create separate folder
                                </span>
                                {Boolean(pocketizePlan.inPlaceBlocker) && (
                                  <span className="new-project-choice-recommended">
                                    Recommended
                                  </span>
                                )}
                              </span>
                              <span className="new-project-choice-desc">
                                Start fresh in a subfolder or choose another
                                location. Existing files stay unchanged.
                              </span>
                            </span>
                          </label>
                        </div>

                        {pocketizeMode === "in_place" ? (
                          <div className="new-project-pocketize-destination">
                            <div className="new-project-pocketize-destination-row">
                              <span className="new-project-folder-prefix">
                                Links
                              </span>
                              <code className="new-project-folder-value">
                                {pocketizePlan.folderPath}
                              </code>
                            </div>
                            <ul className="new-project-pocketize-steps">
                              {pocketizePlan.filesToAdd.length > 0 && (
                                <li>
                                  Adds{" "}
                                  <code>
                                    {pocketizePlan.filesToAdd.join(", ")}
                                  </code>{" "}
                                  at the root — your existing source files are
                                  not overwritten.
                                </li>
                              )}
                              {pocketizePlan.filesToUpdate.length > 0 && (
                                <li>
                                  Appends Pockets notes to{" "}
                                  <code>
                                    {pocketizePlan.filesToUpdate.join(", ")}
                                  </code>
                                  .
                                </li>
                              )}
                              {pocketizePlan.gitignoreWarning && (
                                <li>{pocketizePlan.gitignoreWarning}</li>
                              )}
                              {pocketizePlan.gitIsRoot &&
                              pocketizePlan.gitBranch ? (
                                pocketizePlan.gitIsNonDefaultBranch ? (
                                  <li>
                                    Working on branch{" "}
                                    <code>{pocketizePlan.gitBranch}</code> —{" "}
                                    <strong>Submit to Pockets Hub</strong> will
                                    auto-fill this branch so <code>main</code>/
                                    <code>master</code> stays clean for upstream
                                    updates.
                                  </li>
                                ) : (
                                  <li>
                                    Currently on branch{" "}
                                    <code>{pocketizePlan.gitBranch}</code>. If
                                    this is an upstream fork, switch to a
                                    dedicated branch (for example,{" "}
                                    <code>git checkout -b pockets</code>) before
                                    committing so{" "}
                                    <code>{pocketizePlan.gitBranch}</code> stays
                                    clean for upstream syncs.
                                  </li>
                                )
                              ) : (
                                <li>
                                  Links this top-level folder directly and gives
                                  you a tailored prompt for your coding tool to
                                  finish adapting it.
                                </li>
                              )}
                            </ul>
                          </div>
                        ) : (
                          (() => {
                            const parent =
                              pocketizeCustomParent ?? pocketizePlan.folderPath;
                            const insideSource =
                              parent === pocketizePlan.folderPath;
                            const targetSubfolder =
                              pocketizeCustomParent === null
                                ? pocketizePlan.suggestedSubfolder || "pocket"
                                : pocketizeId || pocketizePlan.suggestedId;
                            const targetPath = joinPathForDisplay(
                              parent,
                              targetSubfolder,
                            );
                            return (
                              <div className="new-project-pocketize-destination">
                                <div className="new-project-pocketize-destination-row">
                                  <span className="new-project-folder-prefix">
                                    Creates
                                  </span>
                                  <code className="new-project-folder-value">
                                    {targetPath}
                                  </code>
                                  <span
                                    className="new-project-folder-sep"
                                    aria-hidden="true"
                                  >
                                    ·
                                  </span>
                                  <button
                                    type="button"
                                    className="new-project-link-button"
                                    disabled={busy || !pocketizeIdValid}
                                    onClick={() =>
                                      void choosePocketizeLocation()
                                    }
                                  >
                                    Change location
                                  </button>
                                  {pocketizeCustomParent !== null && (
                                    <>
                                      <span
                                        className="new-project-folder-sep"
                                        aria-hidden="true"
                                      >
                                        ·
                                      </span>
                                      <button
                                        type="button"
                                        className="new-project-link-button"
                                        disabled={busy}
                                        onClick={() =>
                                          setPocketizeCustomParent(null)
                                        }
                                      >
                                        Use default subfolder
                                      </button>
                                    </>
                                  )}
                                </div>
                                <ul className="new-project-pocketize-steps">
                                  <li>
                                    {insideSource ? (
                                      <>
                                        Creates a fresh starter Pocket in{" "}
                                        <code>{targetSubfolder}/</code> without
                                        modifying your existing{" "}
                                        <code>{pocketizePlan.folderName}</code>{" "}
                                        files.
                                      </>
                                    ) : (
                                      <>
                                        Creates a fresh starter Pocket at{" "}
                                        <code>{targetPath}</code> without
                                        modifying your original{" "}
                                        <code>{pocketizePlan.folderName}</code>{" "}
                                        folder.
                                      </>
                                    )}
                                  </li>
                                  <li>
                                    Does not auto-convert or run existing code.
                                    Next, you’ll get a tailored prompt for your
                                    coding tool to recreate the app here with
                                    Live Preview.
                                  </li>
                                </ul>
                              </div>
                            );
                          })()
                        )}

                        {pocketizePlan.blockers.map((blocker) => (
                          <p key={blocker} role="alert" className="error">
                            {blocker}
                          </p>
                        ))}

                        <div className="new-project-pocketize-footer">
                          <button
                            type="button"
                            disabled={busy}
                            onClick={() => {
                              setPocketizePlan(null);
                              setPocketizeCustomParent(null);
                              setPocketizeError(null);
                            }}
                          >
                            Cancel
                          </button>
                          <button
                            type="submit"
                            className="button-primary"
                            disabled={busy || !pocketizeValid}
                          >
                            {pocketizeMode === "in_place"
                              ? operation?.action === "adapt"
                                ? "Adapting…"
                                : "Adapt & link folder"
                              : operation?.action === "separate"
                                ? "Creating…"
                                : "Create Pocket"}
                          </button>
                        </div>
                      </form>
                    )}
                  </div>
                )}
              </div>
            )}
          </section>
        </div>
      </div>
    </div>
  );
}
