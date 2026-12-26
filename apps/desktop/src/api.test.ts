import { afterEach, describe, expect, it, vi } from "vitest";
import { invoke, registerFolderPicker } from "./api";

describe("api RPC bridge", () => {
  afterEach(() => {
    registerFolderPicker(null);
    vi.restoreAllMocks();
  });

  it("posts JSON arguments to /api/rpc/<command> with credentials and returns result", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      new Response(JSON.stringify({ ok: true, result: { state: "ready" } }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      }),
    );
    vi.stubGlobal("fetch", fetchMock);

    const res = await invoke<{ state: string }>("detect_runtime");
    expect(res).toEqual({ state: "ready" });
    expect(fetchMock).toHaveBeenCalledWith(
      "/api/rpc/detect_runtime",
      expect.objectContaining({
        method: "POST",
        credentials: "include",
        body: "{}",
      }),
    );
  });

  it("throws the daemon error message on non-ok RPC responses", async () => {
    vi.stubGlobal(
      "fetch",
      vi
        .fn()
        .mockResolvedValue(
          new Response(
            JSON.stringify({ ok: false, error: "Podman is not running." }),
            { status: 400, headers: { "Content-Type": "application/json" } },
          ),
        ),
    );

    await expect(invoke("start_project", { id: "abc" })).rejects.toThrow(
      "Podman is not running.",
    );
  });

  it("requests a folder via the registered picker before linking a folder", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      new Response(JSON.stringify({ ok: true, result: { id: "p1" } }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      }),
    );
    vi.stubGlobal("fetch", fetchMock);
    registerFolderPicker(async () => "/tmp/my-pocket");

    const project = await invoke<{ id: string }>("link_development_folder", {});
    expect(project).toEqual({ id: "p1" });
    expect(fetchMock).toHaveBeenCalledWith(
      "/api/rpc/link_development_folder",
      expect.objectContaining({
        body: JSON.stringify({ folderPath: "/tmp/my-pocket" }),
      }),
    );
  });

  it("passes folderName as createSubfolder to the folder picker when creating a project", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      new Response(JSON.stringify({ ok: true, result: { id: "p1" } }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      }),
    );
    vi.stubGlobal("fetch", fetchMock);
    const picker = vi.fn().mockResolvedValue("~/Code");
    registerFolderPicker(picker);

    const project = await invoke<{ id: string }>("create_development_project", {
      name: "Recipe Box",
      folderName: "recipe-box",
    });

    expect(project).toEqual({ id: "p1" });
    expect(picker).toHaveBeenCalledWith({
      title: "Choose parent folder",
      confirmLabel: "Create here",
      createSubfolder: "recipe-box",
    });
    expect(fetchMock).toHaveBeenCalledWith(
      "/api/rpc/create_development_project",
      expect.objectContaining({
        body: JSON.stringify({
          name: "Recipe Box",
          folderName: "recipe-box",
          parentPath: "~/Code",
        }),
      }),
    );
  });

  it("requests a folder via the registered picker before inspecting a folder for pocketize", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      new Response(
        JSON.stringify({
          ok: true,
          result: { folderPath: "~/Code/budget", alreadyPocket: false },
        }),
        { status: 200, headers: { "Content-Type": "application/json" } },
      ),
    );
    vi.stubGlobal("fetch", fetchMock);
    const picker = vi.fn().mockResolvedValue("~/Code/budget");
    registerFolderPicker(picker);

    const info = await invoke<{ folderPath: string; alreadyPocket: boolean }>(
      "inspect_pocketize_folder",
      {},
    );
    expect(info).toEqual({
      folderPath: "~/Code/budget",
      alreadyPocket: false,
    });
    expect(picker).toHaveBeenCalledWith(
      expect.objectContaining({
        title: "Choose project folder",
        confirmLabel: "Choose folder",
        preferPocketFolder: true,
      }),
    );
    expect(fetchMock).toHaveBeenCalledWith(
      "/api/rpc/inspect_pocketize_folder",
      expect.objectContaining({
        body: JSON.stringify({ folderPath: "~/Code/budget" }),
      }),
    );
  });

  it("returns null without hitting the daemon when folder picking is cancelled", async () => {
    const fetchMock = vi.fn();
    vi.stubGlobal("fetch", fetchMock);
    registerFolderPicker(async () => null);

    const result = await invoke("create_development_project", {
      name: "Demo",
      folderName: "demo",
    });
    expect(result).toBeNull();
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it("opens verified URLs returned by open_project and project_preview_open in a new browser tab", async () => {
    const openSpy = vi.spyOn(window, "open").mockReturnValue(null);
    vi.stubGlobal(
      "fetch",
      vi.fn().mockResolvedValue(
        new Response(
          JSON.stringify({
            ok: true,
            result: "https://cloud-vm.tail00000.ts.net:41234",
          }),
          { status: 200, headers: { "Content-Type": "application/json" } },
        ),
      ),
    );

    await invoke("project_preview_open", { projectId: "a".repeat(32) });
    expect(openSpy).toHaveBeenCalledWith(
      "https://cloud-vm.tail00000.ts.net:41234",
      "_blank",
      "noopener,noreferrer",
    );
  });

  it("aborts an in-flight backup export and notifies the daemon when cancelled", async () => {
    let downloadSignal: AbortSignal | undefined;
    let resolveCancelRpc!: (response: Response) => void;
    const cancelRpcResponse = new Promise<Response>((resolve) => {
      resolveCancelRpc = resolve;
    });
    const fetchMock = vi.fn((url: string, init?: RequestInit) => {
      if (url === "/api/projects/p-1/backup") {
        downloadSignal = init?.signal ?? undefined;
        return new Promise<Response>((_resolve, reject) => {
          init?.signal?.addEventListener("abort", () => {
            reject(new DOMException("Aborted", "AbortError"));
          });
        });
      }
      if (url === "/api/rpc/cancel_export_project_data") {
        return cancelRpcResponse;
      }
      throw new Error(`Unexpected fetch URL: ${url}`);
    });
    vi.stubGlobal("fetch", fetchMock);

    const exportPromise = invoke<string | null>("export_project_data", {
      id: "p-1",
    });
    let exportSettled = false;
    void exportPromise.then(() => {
      exportSettled = true;
    });

    const cancelPromise = invoke<boolean>("cancel_export_project_data", {
      id: "p-1",
    });
    expect(downloadSignal?.aborted).toBe(true);
    expect(fetchMock).toHaveBeenCalledWith(
      "/api/rpc/cancel_export_project_data",
      expect.objectContaining({
        method: "POST",
        body: JSON.stringify({ id: "p-1" }),
      }),
    );

    // Export waits for the daemon cancel RPC (cleanup/restart) before settling.
    await Promise.resolve();
    expect(exportSettled).toBe(false);

    resolveCancelRpc(
      new Response(JSON.stringify({ ok: true, result: true }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      }),
    );
    expect(await cancelPromise).toBe(true);
    expect(await exportPromise).toBeNull();
  });

  it("saves the backup but reports a Pocket that did not restart", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn().mockResolvedValue(
        new Response("tar-bytes", {
          status: 200,
          headers: {
            "Content-Disposition": 'attachment; filename="notes.tar"',
            "X-Pockets-Backup-Warning": "Not%20restarted%3A%20port%20in%20use",
          },
        }),
      ),
    );
    const createObjectURL = vi.fn(() => "blob:backup");
    vi.stubGlobal(
      "URL",
      Object.assign(URL, { createObjectURL, revokeObjectURL: vi.fn() }),
    );
    const click = vi
      .spyOn(HTMLAnchorElement.prototype, "click")
      .mockImplementation(() => {});

    await expect(invoke("export_project_data", { id: "p-3" })).rejects.toThrow(
      "Backup saved to notes.tar. Not restarted: port in use",
    );
    expect(click).toHaveBeenCalledOnce();
    click.mockRestore();
  });

  it.each([
    ["recover_project", { id: "p-3", upload: true }, "1"],
    ["restore_project_data", { id: "p-3" }, undefined],
  ])("%s asks for recovery only by name", async (command, args, header) => {
    const fetchMock = vi.fn().mockResolvedValue(
      new Response(JSON.stringify({ ok: true, result: { fileName: "a" } }), {
        headers: { "Content-Type": "application/json" },
      }),
    );
    vi.stubGlobal("fetch", fetchMock);
    const click = vi
      .spyOn(HTMLInputElement.prototype, "click")
      .mockImplementation(function (this: HTMLInputElement) {
        Object.defineProperty(this, "files", {
          value: [new File(["tar"], "notes.tar")],
        });
        this.dispatchEvent(new Event("change"));
      });
    expect(await invoke(command, args)).toEqual({ fileName: "a" });
    const headers = new Headers(fetchMock.mock.calls[0][1].headers);
    expect(headers.get("X-Pockets-Recover") ?? undefined).toBe(header);
    click.mockRestore();
  });

  it("treats an HTTP 499 cancelled backup response as null rather than an error", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn().mockResolvedValue(
        new Response(
          JSON.stringify({
            error: "Backup export cancelled.",
            cancelled: true,
          }),
          { status: 499, headers: { "Content-Type": "application/json" } },
        ),
      ),
    );

    const result = await invoke<string | null>("export_project_data", {
      id: "p-2",
    });
    expect(result).toBeNull();
  });
});
