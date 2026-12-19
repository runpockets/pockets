import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import FolderPickerModal from "./FolderPickerModal";
import NewProject from "./NewProject";
import { invoke, type DirectoryListing } from "./api";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

function stubBrowse(listings: Record<string, DirectoryListing>) {
  const fetchMock = vi.fn().mockImplementation(async (url, init) => {
    if (url === "/api/rpc/browse_directory") {
      const body = JSON.parse(String(init?.body ?? "{}")) as {
        path?: string | null;
      };
      const key = body.path ?? "__default__";
      const result = listings[key];
      if (!result) {
        return new Response(
          JSON.stringify({ ok: false, error: `Unknown path: ${key}` }),
          { status: 400, headers: { "Content-Type": "application/json" } },
        );
      }
      return new Response(JSON.stringify({ ok: true, result }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    }
    return new Response(JSON.stringify({ ok: true, result: { id: "p1" } }), {
      status: 200,
      headers: { "Content-Type": "application/json" },
    });
  });
  vi.stubGlobal("fetch", fetchMock);
  return fetchMock;
}

const listing: DirectoryListing = {
  currentPath: "~/Code",
  parentPath: "~",
  hasPocketYaml: false,
  entries: [],
  truncated: false,
};
const create = () =>
  invoke("create_development_project", { name: "Notes", folderName: "notes" });

describe("FolderPickerModal", () => {
  it("cancels a starter and retries through the real form and picker bridge", async () => {
    const fetchMock = stubBrowse({ __default__: listing });
    const onCreated = vi.fn();
    render(
      <>
        <NewProject
          sidebarCollapsed={false}
          previewCollapsed={false}
          onToggleSidebar={vi.fn()}
          onTogglePreview={vi.fn()}
          onCreated={onCreated}
        />
        <FolderPickerModal />
      </>,
    );
    const name = screen.getByLabelText<HTMLInputElement>("Pocket name");
    fireEvent.change(name, { target: { value: "Café notes" } });
    const opener = screen.getByRole("button", { name: "Choose folder…" });
    opener.focus();
    fireEvent.click(opener);
    const input = await screen.findByDisplayValue("~/Code");
    fireEvent.keyDown(input, { key: "Escape" });
    await waitFor(() => expect(document.activeElement).toBe(opener));
    expect(name.value).toBe("Café notes");
    expect(onCreated).not.toHaveBeenCalled();
    fireEvent.click(opener);
    await screen.findByDisplayValue("~/Code");
    fireEvent.click(screen.getByRole("button", { name: "Create here" }));
    await waitFor(() => expect(onCreated).toHaveBeenCalledTimes(1));
    expect(onCreated).toHaveBeenCalledWith(
      { id: "p1", developmentLinked: true },
      { kind: "starter", folderName: "cafe-notes", folderPath: "" },
    );
    const requests = fetchMock.mock.calls.filter(([url]) =>
      url.endsWith("/create_development_project"),
    );
    expect(requests).toHaveLength(1);
    expect(JSON.parse(requests[0][1].body)).toEqual({
      name: "Café notes",
      folderName: "cafe-notes",
      parentPath: "~/Code",
    });
  });

  it("only submits a freshly resolved destination, including after a failed path", async () => {
    const fetchMock = stubBrowse({
      __default__: listing,
      "~/New": { ...listing, currentPath: "~/New" },
    });
    render(<FolderPickerModal />);
    const pending = create();
    const input = await screen.findByDisplayValue<HTMLInputElement>("~/Code");
    const submit = screen.getByRole<HTMLButtonElement>("button", {
      name: "Create here",
    });
    fireEvent.change(input, { target: { value: "~/Missing" } });
    expect(submit.disabled).toBe(true);
    expect(screen.queryByText("Will create")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Go" }));
    expect((await screen.findByRole("alert")).textContent).toContain(
      "~/Missing",
    );
    fireEvent.click(submit);
    expect(fetchMock).toHaveBeenCalledTimes(2);
    fireEvent.change(input, { target: { value: "~/New" } });
    fireEvent.submit(input.form!);
    await waitFor(() => expect(submit.disabled).toBe(false));
    expect(screen.getByText("notes").parentElement?.textContent).toBe(
      "~/New/notes",
    );
    fireEvent.click(submit);
    await pending;
    expect(JSON.parse(fetchMock.mock.calls.at(-1)![1].body).parentPath).toBe(
      "~/New",
    );
  });

  it("ignores an earlier response after another edit", async () => {
    const fetchMock = stubBrowse({ __default__: listing });
    render(<FolderPickerModal />);
    const pending = create();
    const input = await screen.findByDisplayValue<HTMLInputElement>("~/Code");
    let finish!: (response: Response) => void;
    fetchMock.mockImplementationOnce(
      () =>
        new Promise<Response>((resolve) => {
          finish = resolve;
        }),
    );
    fireEvent.change(input, { target: { value: "~/Old" } });
    fireEvent.submit(input.form!);
    fireEvent.change(input, { target: { value: "~/Current" } });
    await act(async () =>
      finish(
        Response.json({
          ok: true,
          result: { ...listing, currentPath: "~/Old" },
        }),
      ),
    );
    expect(input.value).toBe("~/Current");
    expect(
      screen.getByRole<HTMLButtonElement>("button", { name: "Create here" })
        .disabled,
    ).toBe(true);
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect(await pending).toBeNull();
  });

  it("contains Tab, restores the opener on Escape and announces truncated folders", async () => {
    stubBrowse({
      __default__: {
        ...listing,
        truncated: true,
        entries: [
          { name: "Child", path: "~/Code/Child", hasPocketYaml: false },
        ],
      },
    });
    render(
      <>
        <button>Open picker</button>
        <FolderPickerModal remoteHost="server.local" />
      </>,
    );
    const opener = screen.getByText("Open picker");
    opener.focus();
    const pending = create();
    expect(await screen.findByDisplayValue("~/Code")).toBe(
      document.activeElement,
    );
    expect(screen.getByText("server.local")).toBeTruthy();
    expect(
      screen.getByRole("button", { name: "Child" }).parentElement?.tagName,
    ).toBe("LI");
    expect(screen.getByRole("status").textContent).toContain("full path");
    const first = screen.getByRole("button", { name: "Close" });
    const last = screen.getByRole("button", { name: "Create here" });
    first.focus();
    fireEvent.keyDown(first, { key: "Tab", shiftKey: true });
    expect(document.activeElement).toBe(last);
    fireEvent.keyDown(last, { key: "Tab" });
    expect(document.activeElement).toBe(first);
    fireEvent.keyDown(first, { key: "Escape" });
    expect(await pending).toBeNull();
    await waitFor(() => expect(document.activeElement).toBe(opener));
  });

  it("offers a sibling outside a linked ancestor and rechecks the new path", async () => {
    stubBrowse({
      __default__: {
        ...listing,
        currentPath: "~/Code/parent/lib",
        enclosingPocket: {
          id: "a",
          name: "Parent",
          exact: false,
          siblingParent: "~/Code",
        },
      },
      "~/Code": listing,
    });
    render(<FolderPickerModal />);
    const pending = create();
    expect((await screen.findByRole("alert")).textContent).toContain("Parent");
    const submit = screen.getByRole<HTMLButtonElement>("button", {
      name: "Create here",
    });
    expect(submit.disabled).toBe(true);
    fireEvent.click(screen.getByRole("button", { name: /sibling folder/ }));
    await screen.findByDisplayValue("~/Code");
    expect(submit.disabled).toBe(false);
    fireEvent.click(submit);
    await pending;
  });

  it("offers Manage for a reserved path without creating anything", async () => {
    const fetchMock = stubBrowse({
      __default__: {
        ...listing,
        enclosingPocket: {
          id: "old",
          name: "Moved",
          exact: true,
          siblingParent: "~/Code",
        },
      },
    });
    const manage = vi.fn();
    render(<FolderPickerModal onManage={manage} />);
    const pending = create();
    fireEvent.click(
      await screen.findByRole("button", { name: "Manage existing Pocket" }),
    );
    expect(await pending).toBeNull();
    expect(manage).toHaveBeenCalledWith("old");
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it("shows a live destination preview with the chosen folder name while keeping the path input navigable", async () => {
    const fetchMock = stubBrowse({
      __default__: {
        currentPath: "~/Code",
        parentPath: "~",
        hasPocketYaml: false,
        entries: [
          { name: "personal", path: "~/Code/personal", hasPocketYaml: false },
          { name: "scratch", path: "~/Code/scratch", hasPocketYaml: false },
        ],
        truncated: false,
      },
      "~/Code/personal": {
        currentPath: "~/Code/personal",
        parentPath: "~/Code",
        hasPocketYaml: false,
        entries: [],
        truncated: false,
      },
    });

    render(<FolderPickerModal />);

    const pending = invoke("create_development_project", {
      name: "Recipe Box",
      folderName: "recipe-box",
    });

    const pathInput =
      await screen.findByLabelText<HTMLInputElement>("Folder path");
    await waitFor(() => expect(pathInput.value).toBe("~/Code"));

    expect(screen.getByText("Will create")).toBeTruthy();
    expect(
      screen.getByText(
        (_, node) =>
          node?.tagName === "CODE" && node.textContent === "~/Code/recipe-box",
      ),
    ).toBeTruthy();

    // Navigate into a subfolder and confirm the preview updates without appending to the input.
    fireEvent.click(screen.getByText("personal"));
    await waitFor(() => expect(pathInput.value).toBe("~/Code/personal"));
    expect(
      screen.getByText(
        (_, node) =>
          node?.tagName === "CODE" &&
          node.textContent === "~/Code/personal/recipe-box",
      ),
    ).toBeTruthy();

    // Confirming still submits the chosen parent folder, not the combined path.
    fireEvent.click(screen.getByRole("button", { name: "Create here" }));
    await pending;

    expect(fetchMock).toHaveBeenCalledWith(
      "/api/rpc/create_development_project",
      expect.objectContaining({
        body: JSON.stringify({
          name: "Recipe Box",
          folderName: "recipe-box",
          parentPath: "~/Code/personal",
        }),
      }),
    );
  });

  it("warns and disables confirmation when a folder with the chosen name already exists", async () => {
    stubBrowse({
      __default__: {
        currentPath: "~/Code",
        parentPath: "~",
        hasPocketYaml: false,
        entries: [
          {
            name: "recipe-box",
            path: "~/Code/recipe-box",
            hasPocketYaml: false,
          },
          { name: "scratch", path: "~/Code/scratch", hasPocketYaml: false },
        ],
        truncated: false,
      },
      "~/Code/scratch": {
        currentPath: "~/Code/scratch",
        parentPath: "~/Code",
        hasPocketYaml: false,
        entries: [],
        truncated: false,
      },
    });

    render(<FolderPickerModal />);

    const pending = invoke("create_development_project", {
      name: "Recipe Box",
      folderName: "recipe-box",
    });

    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("recipe-box");
    expect(
      screen.getByRole<HTMLButtonElement>("button", { name: "Create here" })
        .disabled,
    ).toBe(true);

    // Navigating into a folder without the collision clears the warning and re-enables confirmation.
    fireEvent.click(screen.getByText("scratch"));
    await waitFor(() => expect(screen.queryByRole("alert")).toBeNull());
    expect(
      screen.getByRole<HTMLButtonElement>("button", { name: "Create here" })
        .disabled,
    ).toBe(false);

    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect(await pending).toBeNull();
  });

  it("omits the destination preview for folder picks that do not create a subfolder", async () => {
    stubBrowse({
      __default__: {
        currentPath: "~/Code",
        parentPath: "~",
        hasPocketYaml: false,
        entries: [],
        truncated: false,
      },
    });

    render(<FolderPickerModal />);

    const pending = invoke("link_development_folder", {});

    const pathInput =
      await screen.findByLabelText<HTMLInputElement>("Folder path");
    await waitFor(() => expect(pathInput.value).toBe("~/Code"));
    expect(screen.queryByText("Will create")).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect(await pending).toBeNull();
  });
});
