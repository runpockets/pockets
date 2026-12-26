/**
 * Browser-native RPC, backup transfer, and folder-picker bridge for the
 * cross-platform Pockets daemon (`pockets serve`).
 *
 * Replaces `@tauri-apps/api/core` and `@tauri-apps/api/event` so the React UI
 * runs identically in any desktop or mobile browser on macOS and Linux (including WSL2).
 */

export interface DirectoryEntry {
  name: string;
  path: string;
  hasPocketYaml: boolean;
}

export interface DirectoryListing {
  currentPath: string;
  parentPath: string | null;
  hasPocketYaml: boolean;
  entries: DirectoryEntry[];
  truncated: boolean;
  enclosingPocket?: {
    id: string;
    exact: boolean;
    name: string;
    siblingParent: string | null;
  };
}

export interface FolderPickRequest {
  title: string;
  description?: string;
  confirmLabel: string;
  /** When true, highlights folders containing `pocket.yaml`. */
  preferPocketFolder?: boolean;
  /** Optional subfolder name that will be created inside the chosen folder. */
  createSubfolder?: string;
}

type FolderPickerHandler = (
  request: FolderPickRequest,
) => Promise<string | null>;

let folderPickerHandler: FolderPickerHandler | null = null;
let authRequiredHandler: (() => void) | null = null;

/** Registers the UI modal responsible for folder selection in the browser. */
export function registerFolderPicker(
  handler: FolderPickerHandler | null,
): void {
  folderPickerHandler = handler;
}

/** Registers a callback invoked when the local daemon returns HTTP 401. */
export function registerAuthRequired(handler: (() => void) | null): void {
  authRequiredHandler = handler;
}

const SESSION_TOKEN_KEY = "pockets_session_token";

function readSessionToken(): string | null {
  try {
    return window.sessionStorage.getItem(SESSION_TOKEN_KEY);
  } catch {
    return null;
  }
}

function writeSessionToken(token: string | null): void {
  try {
    if (token) {
      window.sessionStorage.setItem(SESSION_TOKEN_KEY, token);
    } else {
      window.sessionStorage.removeItem(SESSION_TOKEN_KEY);
    }
  } catch {
    // sessionStorage unavailable (e.g. restricted iframe/test env).
  }
}

function consumeHashSessionToken(): void {
  try {
    const hash = window.location.hash;
    if (!hash || !hash.includes("pockets_session=")) return;
    const params = new URLSearchParams(hash.replace(/^#/, ""));
    const token = params.get("pockets_session")?.trim();
    if (token) {
      writeSessionToken(token);
      params.delete("pockets_session");
      const nextHash = params.toString();
      const nextUrl =
        window.location.pathname +
        window.location.search +
        (nextHash ? `#${nextHash}` : "");
      window.history.replaceState(null, "", nextUrl);
    }
  } catch {
    // ignore in non-browser test environments
  }
}

consumeHashSessionToken();

function authHeaders(extra?: Record<string, string>): Record<string, string> {
  const headers: Record<string, string> = { ...(extra ?? {}) };
  const token = readSessionToken();
  if (token) {
    headers.Authorization = `Bearer ${token}`;
  }
  return headers;
}

/** Authenticates this browser using a session token or full bootstrap URL. */
export async function authenticateSession(tokenOrUrl: string): Promise<void> {
  const response = await fetch("/auth/session", {
    method: "POST",
    credentials: "include",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ token: tokenOrUrl }),
  });
  let payload: { ok?: boolean; error?: string; sessionToken?: string } | null =
    null;
  try {
    payload = (await response.json()) as {
      ok?: boolean;
      error?: string;
      sessionToken?: string;
    };
  } catch {
    // fall through
  }
  if (!response.ok || payload?.ok === false) {
    throw new Error(
      payload?.error ?? `Could not connect browser (HTTP ${response.status}).`,
    );
  }
  if (typeof payload?.sessionToken === "string" && payload.sessionToken) {
    writeSessionToken(payload.sessionToken);
  }
}

async function pickFolder(request: FolderPickRequest): Promise<string | null> {
  if (folderPickerHandler !== null) {
    return folderPickerHandler(request);
  }
  const promptText = request.description
    ? `${request.title}\n${request.description}`
    : request.title;
  const entered = window.prompt(promptText);
  if (entered === null || entered.trim() === "") return null;
  return entered.trim();
}

async function rpcCall<T>(
  command: string,
  args?: Record<string, unknown>,
): Promise<T> {
  const response = await fetch(`/api/rpc/${encodeURIComponent(command)}`, {
    method: "POST",
    credentials: "include",
    headers: authHeaders({ "Content-Type": "application/json" }),
    body: JSON.stringify(args ?? {}),
  });

  let payload: { ok?: boolean; result?: T; error?: string } | null = null;
  try {
    payload = (await response.json()) as {
      ok?: boolean;
      result?: T;
      error?: string;
    };
  } catch {
    // Non-JSON proxy or server error falls through to status message below.
  }

  if (response.status === 401) {
    writeSessionToken(null);
    authRequiredHandler?.();
  }

  if (!response.ok || payload?.ok === false) {
    throw new Error(
      payload?.error ??
        `Pockets daemon returned HTTP ${response.status} for ${command}.`,
    );
  }
  return payload?.result as T;
}

function parseFilename(contentDisposition: string | null): string {
  if (contentDisposition !== null) {
    const match = /filename="([^"]+)"/i.exec(contentDisposition);
    if (match?.[1]) return match[1];
  }
  return "pocket-backup.tar";
}

interface ActiveBackupExport {
  controller: AbortController;
  cancelPromise: Promise<void> | null;
}

const activeBackupExports = new Map<string, ActiveBackupExport>();

async function downloadBackup(
  id: string,
  whole = false,
): Promise<string | null> {
  const controller = new AbortController();
  const active: ActiveBackupExport = { controller, cancelPromise: null };
  activeBackupExports.set(id, active);

  try {
    const response = await fetch(
      `/api/projects/${encodeURIComponent(id)}/backup${whole ? "?contents=whole" : ""}`,
      {
        method: "GET",
        credentials: "include",
        headers: authHeaders(),
        signal: controller.signal,
      },
    );
    if (response.status === 401) {
      writeSessionToken(null);
      authRequiredHandler?.();
    }
    if (!response.ok) {
      let message = `Could not export backup (HTTP ${response.status}).`;
      let cancelled = response.status === 499;
      try {
        const payload = (await response.json()) as {
          error?: string;
          cancelled?: boolean;
        };
        if (payload.cancelled) cancelled = true;
        if (payload.error) message = payload.error;
      } catch {
        // keep default message
      }
      if (cancelled || controller.signal.aborted) {
        await active.cancelPromise;
        return null;
      }
      throw new Error(message);
    }
    const fileName = parseFilename(response.headers.get("Content-Disposition"));
    const blob = await response.blob();
    if (controller.signal.aborted) {
      await active.cancelPromise;
      return null;
    }
    const objectUrl = URL.createObjectURL(blob);
    try {
      const anchor = document.createElement("a");
      anchor.href = objectUrl;
      anchor.download = fileName;
      document.body.appendChild(anchor);
      anchor.click();
      anchor.remove();
    } finally {
      window.setTimeout(() => URL.revokeObjectURL(objectUrl), 1000);
    }
    const warning = response.headers.get("X-Pockets-Backup-Warning");
    if (warning) {
      // The archive is good, but the Pocket is down and needs attention.
      throw new Error(
        `Backup saved to ${fileName}. ${decodeURIComponent(warning)}`,
      );
    }
    return fileName;
  } catch (err) {
    if (
      controller.signal.aborted ||
      (err instanceof DOMException && err.name === "AbortError") ||
      (err instanceof Error && err.name === "AbortError")
    ) {
      await active.cancelPromise;
      return null;
    }
    throw err;
  } finally {
    if (activeBackupExports.get(id) === active) {
      activeBackupExports.delete(id);
    }
  }
}

async function cancelBackupExport(id: string): Promise<boolean> {
  const active = activeBackupExports.get(id);
  if (active?.cancelPromise) {
    await active.cancelPromise;
    return true;
  }
  let cancelledOnServer = false;
  const cancelPromise = rpcCall<boolean>("cancel_export_project_data", { id })
    .then((result) => {
      cancelledOnServer = Boolean(result);
    })
    .catch(() => {
      // Best effort: aborting the fetch still disconnects the download even if
      // the daemon is temporarily unreachable.
    });
  if (active) {
    active.cancelPromise = cancelPromise;
    active.controller.abort();
  }
  await cancelPromise;
  return Boolean(active) || cancelledOnServer;
}

function selectBackupFile(): Promise<File | null> {
  return new Promise((resolve) => {
    const input = document.createElement("input");
    input.type = "file";
    input.accept = ".tar,application/x-tar";
    input.style.display = "none";
    let settled = false;
    const finish = (file: File | null) => {
      if (settled) return;
      settled = true;
      window.removeEventListener("focus", onFocus);
      input.remove();
      resolve(file);
    };
    const onFocus = () => {
      // Browsers fire focus back to the window before change when cancelled.
      window.setTimeout(() => {
        if (!settled) finish(input.files?.[0] ?? null);
      }, 300);
    };
    input.addEventListener("change", () => {
      finish(input.files?.[0] ?? null);
    });
    input.addEventListener("cancel", () => finish(null));
    window.addEventListener("focus", onFocus);
    document.body.appendChild(input);
    input.click();
  });
}

/** Uploads a chosen backup for one Pocket, or to add one when `id` is null. */
async function uploadBackup<T>(
  id: string | null,
  recover = false,
): Promise<T | null> {
  const file = await selectBackupFile();
  if (file === null) return null;
  const response = await fetch(
    id === null
      ? "/api/pocket-backups"
      : `/api/projects/${encodeURIComponent(id)}/backup`,
    {
      method: "POST",
      credentials: "include",
      headers: authHeaders({
        "Content-Type": "application/x-tar",
        "X-Backup-Filename": file.name,
        ...(recover ? { "X-Pockets-Recover": "1" } : {}),
      }),
      body: file,
    },
  );
  let payload: { ok?: boolean; result?: T; error?: string } | null = null;
  try {
    payload = (await response.json()) as {
      ok?: boolean;
      result?: T;
      error?: string;
    };
  } catch {
    // fall through
  }
  if (response.status === 401) {
    writeSessionToken(null);
    authRequiredHandler?.();
  }

  if (!response.ok || payload?.ok === false) {
    throw new Error(
      payload?.error ?? `Could not restore backup (HTTP ${response.status}).`,
    );
  }
  return payload?.result as T;
}

/**
 * Drop-in replacement for Tauri's `invoke`, transparently handling browser
 * folder selection, browser backup download/upload, clipboard copy, and tab
 * opening for local Pockets.
 */
export async function invoke<T = unknown>(
  command: string,
  args?: Record<string, unknown>,
): Promise<T> {
  if (command === "create_development_project" && !args?.parentPath) {
    const folderName =
      typeof args?.folderName === "string" && args.folderName.trim() !== ""
        ? args.folderName.trim()
        : undefined;
    const parentPath = await pickFolder({
      title: "Choose parent folder",
      confirmLabel: "Create here",
      createSubfolder: folderName,
    });
    if (parentPath === null) return null as T;
    return rpcCall<T>(command, { ...args, parentPath });
  }

  if (
    (command === "import_github_repo" || command === "import_pasted_compose") &&
    !args?.destParent
  ) {
    const folderName =
      typeof args?.folderName === "string" && args.folderName.trim() !== ""
        ? args.folderName.trim()
        : undefined;
    const destParent = await pickFolder({
      title: "Choose destination folder",
      description:
        "Choose a parent folder where Pockets will create the new Pocket folder.",
      confirmLabel: "Import here",
      createSubfolder: folderName,
    });
    if (destParent === null) return null as T;
    return rpcCall<T>(command, { ...args, destParent });
  }

  if (command === "export_development_project" && !args?.parentPath) {
    const parentPath = await pickFolder({
      title: "Export saved source",
      description:
        "Choose a parent folder where Pockets will create an editable copy.",
      confirmLabel: "Export here",
    });
    if (parentPath === null) return null as T;
    return rpcCall<T>(command, { ...args, parentPath });
  }

  if (command === "link_development_folder" && !args?.folderPath) {
    const folderPath = await pickFolder({
      title: "Link Pocket folder",
      description:
        "Select a folder containing a pocket.yaml manifest to link for live preview.",
      confirmLabel: "Link folder",
      preferPocketFolder: true,
    });
    if (folderPath === null) return null as T;
    return rpcCall<T>(command, { ...args, folderPath });
  }

  if (command === "pick_parent_folder") {
    const folderName =
      typeof args?.folderName === "string" && args.folderName.trim() !== ""
        ? args.folderName.trim()
        : undefined;
    return pickFolder({
      title: "Choose parent folder",
      confirmLabel: "Use folder",
      createSubfolder: folderName,
    }) as Promise<T>;
  }

  if (command === "pick_backup_folder") {
    return pickFolder({
      title: "Choose where backups go",
      description:
        "Pick a folder on an external drive, or one that already holds Pockets backups. Pockets keeps its backups in a folder inside it.",
      confirmLabel: "Use folder",
    }) as Promise<T>;
  }

  if (command === "pick_storage_folder") {
    return pickFolder({
      title: "Choose a folder to add",
      description:
        "Pick a folder on this computer. You'll choose read-only or read & write access next.",
      confirmLabel: "Choose folder",
    }) as Promise<T>;
  }

  if (command === "inspect_pocketize_folder" && !args?.folderPath) {
    const folderPath = await pickFolder({
      title: "Choose project folder",
      description:
        "Select a Pocket folder to link or a project to review. You can adapt it in place or choose a separate starter folder.",
      confirmLabel: "Choose folder",
      preferPocketFolder: true,
    });
    if (folderPath === null) return null as T;
    return rpcCall<T>(command, { ...args, folderPath });
  }

  if (command === "import_project" && !args?.folderPath) {
    const folderPath = await pickFolder({
      title: "Import Pocket folder",
      description: "Select a folder containing pocket.yaml to import.",
      confirmLabel: "Import folder",
      preferPocketFolder: true,
    });
    if (folderPath === null) return null as T;
    return rpcCall<T>(command, { ...args, folderPath });
  }

  if (command === "set_storage_grant" && !args?.hostPath) {
    const slotName =
      typeof args?.name === "string" && args.name.trim() !== ""
        ? args.name.trim()
        : "storage";
    const accessLabel =
      args?.access === "read-write" ? "read-write" : "read-only";
    const description =
      typeof args?.description === "string" && args.description.trim() !== ""
        ? `${args.description.trim()} (${accessLabel} access for ${String(args?.service ?? "service")}:${String(args?.mountTarget ?? "/")}).`
        : `Choose a host folder to grant ${accessLabel} access to '${slotName}'.`;
    const hostPath = await pickFolder({
      title: `Grant folder for ${slotName}`,
      description,
      confirmLabel: "Grant folder",
    });
    if (hostPath === null) return null as T;
    const { description: _omit, ...rpcArgs } = args ?? {};
    return rpcCall<T>(command, { ...rpcArgs, hostPath });
  }

  if (command === "add_storage_grant" && !args?.hostPath) {
    const accessLabel =
      args?.access === "read-write" ? "read-write" : "read-only";
    const serviceLabel =
      typeof args?.service === "string" && args.service.trim() !== ""
        ? ` on ${args.service.trim()}`
        : "";
    const hostPath = await pickFolder({
      title: "Add host folder",
      description: `Choose an additional host folder to grant ${accessLabel} access${serviceLabel}. Pockets mounts extra folders at a separate sibling path (such as /mnt/<folder>) without modifying your files.`,
      confirmLabel: "Add folder",
    });
    if (hostPath === null) return null as T;
    return rpcCall<T>(command, { ...args, hostPath });
  }

  if (command === "export_project_data") {
    return downloadBackup(
      String(args?.id ?? ""),
      args?.contents === "whole",
    ) as Promise<T>;
  }

  if (command === "add_pocket_from_backup") {
    return uploadBackup<T>(null) as Promise<T>;
  }

  if (command === "cancel_export_project_data") {
    return cancelBackupExport(String(args?.id ?? "")) as Promise<T>;
  }

  if (command === "recover_project" && args?.upload === true) {
    return uploadBackup<T>(String(args.id ?? ""), true) as Promise<T>;
  }

  if (command === "restore_project_data") {
    return uploadBackup<T>(String(args?.id ?? "")) as Promise<T>;
  }

  if (command === "open_project" || command === "project_preview_open") {
    const url = await rpcCall<string>(command, args);
    if (typeof url === "string" && /^https?:\/\//i.test(url)) {
      window.open(url, "_blank", "noopener,noreferrer");
    }
    return undefined as T;
  }

  if (command === "copy_development_location") {
    const path = await rpcCall<string>(command, args);
    if (typeof path === "string" && path.length > 0) {
      try {
        await navigator.clipboard?.writeText(path);
      } catch {
        // Host clipboard already attempted natively; ignore browser permission denials.
      }
    }
    return undefined as T;
  }

  return rpcCall<T>(command, args);
}

/**
 * Compatibility event listener stub (used only by legacy thumbnail updates).
 */
export async function listen<T>(
  _event: string,
  _handler: (event: { payload: T }) => void,
): Promise<() => void> {
  return () => {};
}
