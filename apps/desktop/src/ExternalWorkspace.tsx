import { useEffect, useRef, useState } from "react";
import { invoke } from "./api";
import DevelopmentPanel, { type DevelopmentStatus } from "./DevelopmentPanel";
import HubSubmissionPanel, { PublishRelease } from "./HubSubmissionPanel";
import RuntimeSettings from "./RuntimeSettings";
import PreviewNetworkSettings from "./PreviewNetworkSettings";
import type { PreviewApiAccess } from "./useProjectPreview";
import type { PreviewApi } from "./CreationPanel";
import { TitleBar } from "./TitleBar";
import { IconButton, StatusPip } from "./Status";
import {
  IconCheck,
  IconClose,
  IconCopy,
  IconPanelLeft,
  IconPanelRight,
} from "./Icons";
import "./ExternalWorkspace.css";
import { useScrollFade } from "./useScrollFade";

export const PLACEHOLDER_CONTAINERFILE_MARKER =
  "# POCKETS-PLACEHOLDER-CONTAINERFILE";

export interface PocketizeSourceInfo {
  folderPath: string;
  folderName: string;
  /** `"starter"` for a brand-new scaffolded Pocket, `"example"` for the guided example walkthrough; omitted for Pocketize / import flows. */
  kind?: "starter" | "pocketize" | "example";
  detectedStack?: string | null;
  /** Non-null when the new Pocket folder was created inside the source repo (e.g. `"pocket"`). */
  targetSubfolder?: string | null;
  /** Backend-generated AI adaptation prompt (e.g. Compose v1alpha2 Pocketize from GitHub). */
  aiPrompt?: string | null;
  /** Original GitHub slug when imported via GitHub Import & Pocketize. */
  githubRepo?: string | null;
  /** Import mode when imported from GitHub. */
  importMode?: "compose_config" | "source_snapshot" | null;
  /** Detected Compose file when imported from a Compose repository. */
  composeFile?: string | null;
  /** True when an existing local repository was adapted in place at its root. */
  inPlace?: boolean;
}

export function buildStarterPrompt(projectName: string): string {
  return `Read AGENTS.md and POCKETS.md in this folder first so you know Pockets' runtime contract, security rules, and when to use v1alpha1 (single container / Live Preview) vs v1alpha2 (multi-service / Compose). Then help me plan and build ${projectName} here. Keep metadata.id in pocket.yaml unchanged, verify with \`pockets validate\` and tests when done, and record a one-line summary in POCKETS_CHANGES.md.\n\nHere is what I want to build: `;
}

export function buildCleanRoomPocketizePrompt(
  projectName: string,
  source: PocketizeSourceInfo,
): string {
  const prefix = source.targetSubfolder ? `${source.targetSubfolder}/` : "";
  const isCompose =
    source.detectedStack === "Compose" || Boolean(source.composeFile);
  if (isCompose) {
    const targetClause = source.targetSubfolder
      ? `inside ${source.targetSubfolder}/ using the existing project in this folder as reference`
      : `from ${source.folderPath} inside this Pocket`;
    return `Read ${prefix}AGENTS.md and ${prefix}POCKETS.md first, then walk me through recreating ${projectName} (Compose) ${targetClause} as a pockets.dev/v1alpha2 Compose Pocket: (1) adapt the Compose services into ${prefix}compose.yaml and ${prefix}pocket.yaml and confirm which service, port, and healthcheck path should be compose.entrypoint; (2) review each volume with me and configure compose.volumeBindings (small DB/config as type: managed + backupPolicy: auto; large media/uploads as type: user-selected + backupPolicy: manual or exclude; caches as backupPolicy: exclude); (3) replace any raw host bind mounts with abstract compose.externalFolderBindings (defaulting to access: read-only, never hardcoding local host paths); (4) set an appropriate \`mem_limit\` per service for its workload (e.g. 512m-1g for light web apps, 2g-4g for media servers/databases, 4g-8g for ML/indexing; range 16m-16g); (5) declare required settings and secrets under runtimeVariables (never committing .env values), add \`cap_add: [CHOWN, DAC_OVERRIDE, FOWNER, SETGID, SETUID]\` on official database/cache services (Postgres, Redis/Valkey, MariaDB, MySQL, Mongo) since Pockets runs with \`--cap-drop=ALL\`, use \`depends_on\` with \`condition: service_healthy\` where supported, remove any unused build: blocks when running published images, and remove any disallowed directives (privileged, network_mode: host, engine sockets); (6) keep metadata.id in ${prefix}pocket.yaml unchanged, verify with \`pockets validate\`, and record a one-line summary in ${prefix}POCKETS_CHANGES.md when done.`;
  }
  const stackClause = source.detectedStack ? ` (${source.detectedStack})` : "";
  const recreateClause = source.targetSubfolder
    ? `recreate ${projectName}${stackClause} inside ${source.targetSubfolder}/ using the existing project in this folder as reference`
    : `recreate the ${projectName} app from ${source.folderPath}${stackClause} inside this Pocket`;
  return `Read ${prefix}AGENTS.md and ${prefix}POCKETS.md first so you know Pockets' runtime contract, security rules, and when to use v1alpha1 (single container / Live Preview) vs v1alpha2 (multi-service / Compose). Then ${recreateClause}: ensure the HTTP server binds 0.0.0.0 on PORT (matching web.port in ${prefix}pocket.yaml), serves GET /health returning 200, persists app state under DATA_DIR (/data), declares any required environment variables under runtimeVariables and any external read-only HTTPS hosts under previewApis in ${prefix}pocket.yaml, uses a non-root Containerfile with a writable /data directory (or compose.yaml if multi-service v1alpha2 is a better fit), and displays the Pockets Edition badge from \`${prefix}pockets-brand/\` (\`pockets-edition-dark.svg\` / \`pockets-edition-light.svg\`) next to the app title in the header. Keep metadata.id in ${prefix}pocket.yaml unchanged, verify with \`pockets validate\` and tests when done, and record a one-line summary in ${prefix}POCKETS_CHANGES.md.`;
}

function detectStackFromFiles(files?: string[]): string | null {
  if (!files) return null;
  const set = new Set(files);
  if (set.has("package.json")) return "Node.js";
  if (
    set.has("pyproject.toml") ||
    set.has("requirements.txt") ||
    set.has("Pipfile")
  )
    return "Python";
  if (set.has("go.mod")) return "Go";
  if (set.has("Cargo.toml")) return "Rust";
  if (set.has("Gemfile")) return "Ruby";
  if (set.has("composer.json")) return "PHP";
  if (set.has("Dockerfile")) return "Docker";
  if (set.has("index.html")) return "Static Web";
  return null;
}

export function buildPocketizePrompt(
  projectName: string,
  files?: string[],
): string {
  const stack = detectStackFromFiles(files);
  const stackClause = stack ? ` (${stack})` : "";
  const hasDockerfile = files?.includes("Dockerfile") === true;
  const containerStep = hasDockerfile
    ? "replace the placeholder Containerfile by adapting the existing Dockerfile into a non-root container with a writable /data directory (removing the # POCKETS-PLACEHOLDER-CONTAINERFILE header)"
    : "replace the placeholder Containerfile with a clean non-root container for this app and a writable /data directory (removing the # POCKETS-PLACEHOLDER-CONTAINERFILE header)";
  return `Read AGENTS.md and POCKETS.md first, then adapt this existing ${projectName}${stackClause} project to run as a Pocket: ensure the HTTP server binds 0.0.0.0 on PORT (matching web.port in pocket.yaml), serves GET /health returning 200, persists app state under DATA_DIR (/data), declares any required environment variables under runtimeVariables and any external read-only HTTPS hosts under previewApis in pocket.yaml, ${containerStep}, and display the Pockets Edition badge from \`pockets-brand/\` (\`pockets-edition-dark.svg\` / \`pockets-edition-light.svg\`) next to the app title in the header. Keep metadata.id in pocket.yaml unchanged, verify with \`pockets validate\` and tests when done, and record a one-line summary in POCKETS_CHANGES.md.`;
}

function ProjectTitleFavicon({
  projectId,
  cacheKey,
}: {
  projectId: string;
  cacheKey?: string;
}) {
  const src = cacheKey
    ? `/api/projects/${encodeURIComponent(projectId)}/favicon?v=${encodeURIComponent(cacheKey)}`
    : `/api/projects/${encodeURIComponent(projectId)}/favicon`;
  const [loadState, setLoadState] = useState<{
    src: string;
    status: "loaded" | "missing";
  } | null>(null);
  const imgRef = useRef<HTMLImageElement | null>(null);

  const status = loadState?.src === src ? loadState.status : "loading";

  useEffect(() => {
    const img = imgRef.current;
    if (img && img.complete && img.naturalWidth > 0) {
      setLoadState({ src, status: "loaded" });
    }
  }, [src]);

  if (status === "missing") {
    return null;
  }

  return (
    <img
      key={src}
      ref={imgRef}
      className="external-workspace-favicon"
      src={src}
      alt=""
      aria-hidden="true"
      data-loaded={status === "loaded" ? "true" : undefined}
      onLoad={() => setLoadState({ src, status: "loaded" })}
      onError={() => setLoadState({ src, status: "missing" })}
    />
  );
}

export default function ExternalWorkspace({
  projectId,
  projectName,
  faviconCacheKey,
  linked,
  isV2 = false,
  previewUnavailable,
  installedBuilt = false,
  installedRunning = false,
  previewRunning = false,
  onRestartInstalled,
  onRestartPreview,
  readyToBuild,
  placeholderContainerfile,
  containerfile,
  projectFiles,
  pocketizeSource,
  setupPromptDismissed = false,
  onDismissPocketizeSource,
  onStartWalkthrough,
  previewApiAccess,
  previewApis,
  building,
  buildingName,
  sidebarCollapsed,
  previewCollapsed,
  onToggleSidebar,
  onTogglePreview,
  onSourceChanged,
  controlsRef,
}: {
  projectId: string;
  projectName: string;
  faviconCacheKey?: string;
  linked: boolean;
  isV2?: boolean;
  previewUnavailable?: boolean;
  installedBuilt?: boolean;
  installedRunning?: boolean;
  previewRunning?: boolean;
  onRestartInstalled?: () => Promise<boolean | void>;
  onRestartPreview?: () => Promise<boolean | void>;
  readyToBuild?: boolean;
  placeholderContainerfile?: boolean;
  containerfile?: string;
  projectFiles?: string[];
  pocketizeSource?: PocketizeSourceInfo;
  setupPromptDismissed?: boolean;
  onDismissPocketizeSource?: () => void;
  onStartWalkthrough?: () => void;
  previewApiAccess: PreviewApiAccess;
  previewApis?: PreviewApi[];
  building: boolean;
  /** The Pocket being built, when it is not this one. */
  buildingName?: string;
  sidebarCollapsed: boolean;
  previewCollapsed: boolean;
  onToggleSidebar: () => void;
  onTogglePreview: () => void;
  onSourceChanged: () => void;
  controlsRef: (element: HTMLDivElement | null) => void;
}) {
  const [logs, setLogs] = useState<string | null>(null);
  const [logError, setLogError] = useState<string | null>(null);
  const [loadingLogs, setLoadingLogs] = useState(false);
  const [promptCopied, setPromptCopied] = useState(false);
  const [promptCopyError, setPromptCopyError] = useState<string | null>(null);
  const [devStatus, setDevStatus] = useState<DevelopmentStatus | null>(null);
  const promptRef = useRef<HTMLPreElement>(null);
  const promptCopyTimer = useRef<number | null>(null);
  const linkedFolderPath = devStatus?.folder ?? devStatus?.fullPath ?? null;

  useEffect(() => {
    setPromptCopied(false);
    setPromptCopyError(null);
    return () => {
      if (promptCopyTimer.current !== null) {
        window.clearTimeout(promptCopyTimer.current);
        promptCopyTimer.current = null;
      }
    };
  }, [projectId]);

  const isExampleHandoff = pocketizeSource?.kind === "example";
  const previewDisabled = previewUnavailable ?? isV2;
  const isStarterHandoff =
    pocketizeSource?.kind === "starter" || isExampleHandoff;
  const isCleanRoomPocketize = Boolean(pocketizeSource) && !isStarterHandoff;
  const isComposePocketize =
    !isStarterHandoff &&
    (isV2 ||
      pocketizeSource?.importMode === "compose_config" ||
      pocketizeSource?.detectedStack === "Compose" ||
      Boolean(pocketizeSource?.composeFile));
  const hasPlaceholderContainerfile =
    typeof placeholderContainerfile === "boolean"
      ? placeholderContainerfile
      : readyToBuild !== true &&
        typeof containerfile === "string" &&
        containerfile.includes(PLACEHOLDER_CONTAINERFILE_MARKER);
  const isInPlacePlaceholder =
    !isStarterHandoff &&
    !isCleanRoomPocketize &&
    !setupPromptDismissed &&
    !isV2 &&
    linked &&
    hasPlaceholderContainerfile;
  const pocketizePrompt = isStarterHandoff
    ? buildStarterPrompt(projectName)
    : pocketizeSource?.aiPrompt
      ? pocketizeSource.aiPrompt
      : pocketizeSource
        ? buildCleanRoomPocketizePrompt(projectName, pocketizeSource)
        : isInPlacePlaceholder
          ? buildPocketizePrompt(projectName, projectFiles)
          : null;

  async function copyPocketizePrompt() {
    if (!pocketizePrompt) return;
    setPromptCopyError(null);
    setPromptCopied(false);
    if (promptCopyTimer.current !== null)
      window.clearTimeout(promptCopyTimer.current);
    try {
      if (!navigator.clipboard?.writeText)
        throw new Error("Clipboard unavailable");
      await navigator.clipboard.writeText(pocketizePrompt);
      setPromptCopied(true);
      promptCopyTimer.current = window.setTimeout(() => {
        promptCopyTimer.current = null;
        setPromptCopied(false);
      }, 2000);
    } catch {
      const selection = window.getSelection();
      if (promptRef.current && selection) {
        const range = document.createRange();
        range.selectNodeContents(promptRef.current);
        selection.removeAllRanges();
        selection.addRange(range);
      }
      setPromptCopyError(
        "Could not access the clipboard. Copy the prompt above manually.",
      );
    }
  }

  async function readLogs() {
    setLoadingLogs(true);
    setLogError(null);
    try {
      setLogs(await invoke<string>("project_preview_logs", { projectId }));
    } catch (error) {
      setLogError(String(error));
    } finally {
      setLoadingLogs(false);
    }
  }

  const contentScrollRef = useScrollFade<HTMLDivElement>([projectId]);

  return (
    <div className="external-workspace">
      <TitleBar
        ariaLabel="Development"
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
        title={
          <span className="external-workspace-title">
            <ProjectTitleFavicon
              projectId={projectId}
              cacheKey={faviconCacheKey}
            />
            <span className="external-workspace-title-text">{projectName}</span>
          </span>
        }
        trailing={
          previewCollapsed ? (
            <IconButton label="Toggle preview" onClick={onTogglePreview}>
              <IconPanelRight />
            </IconButton>
          ) : undefined
        }
      />
      <div
        ref={contentScrollRef}
        className="external-workspace-content scroll-fade"
      >
        {pocketizePrompt && (
          <section
            className="external-workspace-pocketize"
            data-tone={isStarterHandoff ? "starter" : undefined}
            aria-label={isStarterHandoff ? "Next steps" : "Finish setup"}
          >
            <div className="external-workspace-pocketize-header">
              <h2 className="external-workspace-pocketize-title">
                {isExampleHandoff
                  ? "Example Pocket created"
                  : isStarterHandoff
                    ? "Starter Pocket created"
                    : "Finish setup in your coding tool"}
              </h2>
              {isExampleHandoff ? (
                <StatusPip tone="ok" word="Guided walkthrough" />
              ) : isStarterHandoff ? (
                <StatusPip tone="ok" word="Starter ready" />
              ) : (
                typeof readyToBuild === "boolean" && (
                  <StatusPip
                    tone={readyToBuild ? "ok" : "warn"}
                    word={
                      readyToBuild ? "Ready to build" : "Not ready to build"
                    }
                  />
                )
              )}
              {onDismissPocketizeSource && (
                <IconButton
                  label="Dismiss setup prompt"
                  className="external-workspace-pocketize-dismiss"
                  onClick={onDismissPocketizeSource}
                >
                  <IconClose size={14} />
                </IconButton>
              )}
            </div>
            {isStarterHandoff ? (
              <>
                <p className="hint">
                  Pockets scaffolded a runnable Node starter (
                  <code>server.js</code>, <code>pocket.yaml</code>,{" "}
                  <code>Containerfile</code>, and tests) plus coding-tool
                  instructions (<code>AGENTS.md</code> and{" "}
                  <code>POCKETS.md</code>) in the linked folder below.
                </p>
                <ol className="external-workspace-starter-steps">
                  {isExampleHandoff ? (
                    <>
                      <li>
                        Click <strong>Start walkthrough</strong> below to launch
                        the guided <strong>claudex</strong> preview walkthrough
                        on the right.
                      </li>
                      <li>
                        Watch how a coding tool turns the starter prompt into{" "}
                        <strong>My todo list</strong> and applies a live
                        follow-up edit.
                      </li>
                      <li>
                        When finished, use <strong>Start</strong> in{" "}
                        <strong>Live Preview</strong> or click{" "}
                        <strong>Build &amp; start</strong> to install your real
                        draft Pocket.
                      </li>
                    </>
                  ) : (
                    <>
                      <li>
                        {devStatus?.remoteHost ? (
                          <>
                            Connect your coding tool to{" "}
                            {linkedFolderPath ? (
                              <code>{linkedFolderPath}</code>
                            ) : (
                              "the folder"
                            )}{" "}
                            on{" "}
                            {devStatus.sshTarget ? (
                              <code>{devStatus.sshTarget}</code>
                            ) : (
                              "your Pockets host"
                            )}{" "}
                            via SSH or Remote-SSH (see the path and SSH command
                            under <strong>External development</strong> below).
                          </>
                        ) : (
                          <>
                            Open{" "}
                            {linkedFolderPath ? (
                              <code>{linkedFolderPath}</code>
                            ) : (
                              "the linked folder"
                            )}{" "}
                            in your coding tool using{" "}
                            <strong>Open folder</strong> or{" "}
                            <strong>Copy folder path</strong> under{" "}
                            <strong>External development</strong> below.
                          </>
                        )}
                      </li>
                      <li>
                        Paste this starter prompt into your AI coding tool and
                        describe what you want to build.
                      </li>
                      <li>
                        Use <strong>Start</strong> in the{" "}
                        <strong>Preview</strong> pane for live edits
                        (dependency-free Node starter), or click{" "}
                        <strong>Build &amp; start</strong> when you&rsquo;re
                        ready to build and install.
                      </li>
                    </>
                  )}
                </ol>
              </>
            ) : pocketizeSource ? (
              pocketizeSource.aiPrompt ? (
                <p className="hint">
                  {isComposePocketize ? (
                    <>
                      Open{" "}
                      {linkedFolderPath ? (
                        <code>{linkedFolderPath}</code>
                      ) : (
                        "this folder"
                      )}{" "}
                      in your coding tool and paste this prompt to adapt{" "}
                      <code>compose.yaml</code> and <code>pocket.yaml</code>{" "}
                      (entrypoint, volumes, external folders, and runtime
                      secrets) for Pockets.
                    </>
                  ) : pocketizeSource.inPlace ? (
                    <>
                      Open{" "}
                      {linkedFolderPath ? (
                        <code>{linkedFolderPath}</code>
                      ) : (
                        "this folder"
                      )}{" "}
                      in your coding tool and paste this prompt to finish
                      adapting <code>{pocketizeSource.folderName}</code> in
                      place for Pockets.
                    </>
                  ) : (
                    <>
                      Open{" "}
                      {linkedFolderPath ? (
                        <code>{linkedFolderPath}</code>
                      ) : (
                        "this folder"
                      )}{" "}
                      in your coding tool and paste this prompt to adapt the
                      imported files from{" "}
                      <code>
                        {pocketizeSource.githubRepo ??
                          pocketizeSource.folderName}
                      </code>{" "}
                      to Pockets&rsquo; contract.
                    </>
                  )}
                </p>
              ) : pocketizeSource.targetSubfolder ? (
                <p className="hint">
                  Keep <code>{pocketizeSource.folderName}</code> open in your
                  coding tool and paste this prompt to build the Pocket inside{" "}
                  <code>{pocketizeSource.targetSubfolder}/</code> without
                  touching your existing files.
                </p>
              ) : (
                <p className="hint">
                  Open{" "}
                  {linkedFolderPath ? (
                    <code>{linkedFolderPath}</code>
                  ) : (
                    "this new Pocket folder"
                  )}{" "}
                  in your coding tool and paste this prompt so it recreates{" "}
                  <code>{pocketizeSource.folderName}</code> here without
                  touching the original project.
                </p>
              )
            ) : (
              <p className="hint">
                {linkedFolderPath ? (
                  <>
                    Open <code>{linkedFolderPath}</code> in your coding tool and
                    paste this prompt so it wires up{" "}
                  </>
                ) : (
                  <>Paste this prompt into your coding tool so it wires up </>
                )}
                <code>/health</code>, <code>/data</code>, and{" "}
                <code>Containerfile</code> for your stack.
              </p>
            )}
            <pre
              ref={promptRef}
              className="external-workspace-pocketize-prompt"
            >
              {pocketizePrompt}
            </pre>
            <div className="external-workspace-pocketize-actions">
              {isExampleHandoff && (
                <button
                  type="button"
                  className="button-primary"
                  onClick={onStartWalkthrough}
                >
                  Start walkthrough
                </button>
              )}
              <button
                type="button"
                className={
                  isExampleHandoff
                    ? "external-workspace-pocketize-copy"
                    : "button-primary external-workspace-pocketize-copy"
                }
                onClick={() => void copyPocketizePrompt()}
              >
                {promptCopied ? (
                  <>
                    <IconCheck size={14} />
                    Copied prompt
                  </>
                ) : (
                  <>
                    <IconCopy size={14} />
                    Copy AI prompt
                  </>
                )}
              </button>
            </div>
            {promptCopyError && (
              <p role="alert" className="error">
                {promptCopyError}
              </p>
            )}
            {!isStarterHandoff &&
              (isComposePocketize ? (
                <p className="hint">
                  Once adapted and validated, click{" "}
                  <strong>Build &amp; start</strong> below. Compose Pockets run
                  directly rather than through Live Preview.
                </p>
              ) : pocketizeSource && !pocketizeSource.aiPrompt ? (
                <p className="hint">
                  Start <strong>Preview</strong> to watch live edits as your
                  coding tool builds it, then click{" "}
                  <strong>Build &amp; start</strong> when ready.
                </p>
              ) : (
                <p className="hint">
                  Once <code>Containerfile</code> is adapted, click{" "}
                  <strong>Start preview</strong> or{" "}
                  <strong>Build &amp; start</strong> below.
                </p>
              ))}
          </section>
        )}
        <div className="external-workspace-section">
          <h2>Develop in your coding tool</h2>
          {building && (
            <p className="hint" role="status">
              Folder and runtime changes are available when{" "}
              {buildingName
                ? `${buildingName} finishes updating`
                : "updates finish"}
              .
            </p>
          )}
          <DevelopmentPanel
            projectId={projectId}
            disabled={building}
            onSourceChanged={onSourceChanged}
            onStatusChange={setDevStatus}
            initiallyExpanded
            isV2={isV2}
            previewUnavailable={previewDisabled}
          />
        </div>
        <div
          ref={controlsRef}
          className="external-workspace-install"
          role="region"
          aria-label="Installation and source history"
        />
        <div className="external-workspace-section">
          <h3 className="external-workspace-subheading">
            {previewDisabled
              ? "Runtime configuration"
              : "Preview & runtime configuration"}
          </h3>
          {linked && !previewDisabled && (
            <>
              <p className="hint">
                Preview runs with isolated test data (instant bind-mount for
                dependency-free <code>server.js</code>, or cached{" "}
                <code>Containerfile</code> rebuilds for custom stacks). Stop
                discards preview data.
              </p>
              <PreviewNetworkSettings
                projectId={projectId}
                access={previewApiAccess}
                previewApis={previewApis}
              />
              <details className="pane-details">
                <summary>Preview logs</summary>
                <div className="preview-log-content" aria-busy={loadingLogs}>
                  <button
                    type="button"
                    disabled={loadingLogs}
                    onClick={() => void readLogs()}
                  >
                    {loadingLogs
                      ? "Reading…"
                      : logs === null
                        ? "Read logs"
                        : "Refresh logs"}
                  </button>
                  {logError && (
                    <p role="alert" className="error">
                      {logError}
                    </p>
                  )}
                  {logs !== null &&
                    (logs.length === 0 ? (
                      <p className="hint">No preview output is available.</p>
                    ) : (
                      <pre className="creation-build-log">{logs}</pre>
                    ))}
                </div>
              </details>
            </>
          )}
          <RuntimeSettings
            projectId={projectId}
            disabled={building}
            defaultEnvironment={
              !linked || previewDisabled
                ? "installed"
                : previewRunning
                  ? "preview"
                  : installedBuilt || installedRunning
                    ? "installed"
                    : "preview"
            }
            showPreview={!previewDisabled}
            installedRunning={installedRunning}
            previewRunning={previewRunning}
            onRestartInstalled={onRestartInstalled}
            onRestartPreview={onRestartPreview}
          />
          {linked && <PublishRelease key={projectId} projectId={projectId} />}
          <HubSubmissionPanel projectId={projectId} />
        </div>
      </div>
    </div>
  );
}
