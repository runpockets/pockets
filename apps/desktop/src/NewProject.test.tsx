import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { invoke } from "./api";
import NewProject, {
  type GitHubPocketPreview,
  type HubCatalogResponse,
} from "./NewProject";
import newProjectCss from "./NewProject.css?raw";

vi.mock("./api", () => ({ invoke: vi.fn() }));
const native = vi.mocked(invoke);

const project = {
  id: "created-project",
  manifest: { metadata: { name: "My portfolio" } },
};

const hubCatalog: HubCatalogResponse = {
  source: "remote",
  hubUrl:
    "https://raw.githubusercontent.com/runpockets/pockets-hub/main/catalog.json",
  pockets: [
    {
      repo: "runpockets/coinkiwi",
      repoUrl: "https://github.com/runpockets/coinkiwi",
      id: "coinkiwi",
      name: "CoinKiwi",
      description: "Track crypto portfolios and NZD prices locally.",
      version: "0.4.0",
      category: "Finance",
      verified: true,
      metadataSource: "repo",
      hostSupported: true,
      architectures: ["arm64", "amd64"],
      previewApis: [
        {
          host: "api.coingecko.com",
          name: "CoinGecko",
          purpose: "Fetch live market prices",
        },
      ],
      runtimeVariables: [],
    },
  ],
};

const validPreview: GitHubPocketPreview = {
  owner: "runpockets",
  repo: "coinkiwi",
  slug: "runpockets/coinkiwi",
  repoUrl: "https://github.com/runpockets/coinkiwi",
  manifest: {
    metadata: {
      id: "coinkiwi",
      name: "CoinKiwi",
      version: "0.4.0",
      description: "Track crypto portfolios and NZD prices locally.",
    },
    runtime: {
      image: "localhost/pockets-coinkiwi:0.4.0",
      architectures: ["arm64", "amd64"],
    },
    web: { port: 8080, healthcheck: "/health" },
    storage: { name: "coinkiwi-data", path: "/data" },
    previewApis: [
      {
        host: "api.coingecko.com",
        name: "CoinGecko",
        purpose: "Fetch live market prices",
      },
    ],
    runtimeVariables: [
      {
        name: "COINGECKO_API_KEY",
        kind: "secret",
        purpose: "Optional API key",
        required: false,
      },
    ],
  },
  hostSupported: true,
};

function stubInvoke(
  handlers: Record<string, (args?: Record<string, unknown>) => unknown>,
) {
  native.mockImplementation(async (command, args) => {
    if (command in handlers) {
      return handlers[command](args as Record<string, unknown> | undefined);
    }
    if (command === "list_hub_pockets") {
      return hubCatalog;
    }
    return null;
  });
}

function renderForm(remoteHost?: string) {
  const onCreated = vi.fn();
  const onSelectProject = vi.fn();
  const view = render(
    <NewProject
      remoteHost={remoteHost}
      sidebarCollapsed={false}
      previewCollapsed={false}
      onToggleSidebar={vi.fn()}
      onTogglePreview={vi.fn()}
      onCreated={onCreated}
      onSelectProject={onSelectProject}
    />,
  );
  return { ...view, onCreated, onSelectProject };
}

describe("New project", () => {
  beforeEach(() => {
    native.mockReset();
    stubInvoke({});
  });
  afterEach(cleanup);

  it.each(["家計簿", "🌿"])(
    "keeps the editor mounted while entering a folder for %s",
    async (name) => {
      renderForm();
      await screen.findByText("CoinKiwi");
      fireEvent.change(screen.getByLabelText("Pocket name"), {
        target: { value: name },
      });
      const input = screen.getByLabelText<HTMLInputElement>("Folder name");
      act(() => input.focus());
      for (const value of ["k", "ka", "", "kakeibo"]) {
        fireEvent.change(input, { target: { value } });
        expect(screen.getByLabelText("Folder name")).toBe(input);
        expect(document.activeElement).toBe(input);
      }
      fireEvent.click(screen.getByRole("button", { name: "Done" }));
      fireEvent.click(screen.getByText("Try a guided example"));
      fireEvent.click(screen.getByText("Back to custom Pocket"));
      expect(screen.getByText("kakeibo")).toBeTruthy();
      expect(screen.getByLabelText<HTMLInputElement>("Pocket name").value).toBe(
        name,
      );
    },
  );

  it("shows a remote destination and derives bounded IDs", async () => {
    renderForm("studio.local");
    expect(await screen.findByText("studio.local")).toBeTruthy();
    const input = screen.getByLabelText("Pocket name");
    fireEvent.change(input, { target: { value: "Café déjà" } });
    expect(screen.getByText("cafe-deja")).toBeTruthy();
    fireEvent.change(input, { target: { value: "1".repeat(62) + " test" } });
    expect(screen.getByText("1".repeat(62))).toBeTruthy();
  });

  it("keeps pending imports and their errors visible while navigating by keyboard", async () => {
    let fail!: (e: Error) => void;
    stubInvoke({
      add_hub_pocket: () =>
        new Promise((_resolve, reject) => {
          fail = reject;
        }),
    });
    renderForm();
    fireEvent.click(
      await screen.findByRole("button", { name: "Add to Pockets" }),
    );
    const hub = screen.getByRole("tab", { name: "Pockets Hub" });
    fireEvent.keyDown(hub, { key: "ArrowLeft" });
    expect(document.activeElement).toBe(
      screen.getByRole("tab", { name: "Backup file" }),
    );
    expect(screen.getByRole("status").textContent).toContain(
      "runpockets/coinkiwi",
    );
    await act(async () => fail(new Error("Unavailable")));
    expect(screen.getByRole("alert").textContent).toContain("Unavailable");
    fireEvent.keyDown(document.activeElement!, { key: "Home" });
    expect(document.activeElement).toBe(hub);
    const alert = screen.getByRole("alert");
    expect(alert.textContent).toContain("Unavailable");
    expect(
      alert.compareDocumentPosition(screen.getByRole("tablist")) &
        Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
    fireEvent.keyDown(hub, { key: "ArrowRight" });
    expect(
      screen.getByRole("tab", { name: "GitHub" }).getAttribute("aria-selected"),
    ).toBe("true");
    fireEvent.keyDown(document.activeElement!, { key: "End" });
    expect(screen.getByRole("tab", { name: "Backup file" }).tabIndex).toBe(0);
  });

  it("brings a Pocket back from a whole-Pocket backup", async () => {
    const onRecovered = vi.fn();
    const onSelectProject = vi.fn();
    let result: unknown = {
      project,
      recovered: { missingVolumes: ["cache"] },
      problem: null,
    };
    native.mockImplementation(async (command) => {
      if (command === "add_pocket_from_backup") {
        if (result instanceof Error) throw result;
        return result;
      }
      return command === "list_hub_pockets" ? hubCatalog : undefined;
    });
    render(
      <NewProject
        sidebarCollapsed={false}
        previewCollapsed={false}
        onToggleSidebar={vi.fn()}
        onTogglePreview={vi.fn()}
        onCreated={vi.fn()}
        onSelectProject={onSelectProject}
        onRecovered={onRecovered}
      />,
    );
    fireEvent.click(screen.getByRole("tab", { name: "Backup file" }));
    const choose = screen.getByRole("button", { name: "Choose backup file…" });
    expect(screen.getByRole("tabpanel").textContent).toMatch(/you trust/);

    fireEvent.click(choose);
    const done = await screen.findByText(/“My portfolio” is back/);
    expect(done.textContent).toMatch(/no saved data for cache/);
    expect(onRecovered).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByRole("button", { name: "Open My portfolio" }));
    expect(onSelectProject).toHaveBeenCalledWith("created-project");

    // Added, but still locked: say so instead of claiming success.
    result = { project, recovered: null, problem: "The build failed." };
    fireEvent.click(choose);
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toMatch(/isn't back yet. The build failed/);
    expect(screen.queryByText(/is back\./)).toBeNull();

    // Refused outright.
    result = new Error("This backup file is damaged.");
    fireEvent.click(choose);
    expect(await screen.findByText(/This backup file is damaged/)).toBeTruthy();
    expect(onRecovered).toHaveBeenCalledTimes(2);
  });

  it("creates a linked starter project without a project brief field and auto-derives the folder slug", async () => {
    stubInvoke({ create_development_project: () => project });
    const { onCreated } = renderForm();
    expect(
      screen.queryByLabelText(/brief|what do you want to build/i),
    ).toBeNull();

    fireEvent.change(screen.getByLabelText("Pocket name"), {
      target: { value: "My portfolio" },
    });
    expect(screen.getByText("my-portfolio")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "Choose folder…" }));
    await waitFor(() =>
      expect(onCreated).toHaveBeenCalledWith(
        {
          ...project,
          developmentLinked: true,
        },
        {
          kind: "starter",
          folderPath: "",
          folderName: "my-portfolio",
        },
      ),
    );
    expect(native).toHaveBeenCalledWith("create_development_project", {
      name: "My portfolio",
      folderName: "my-portfolio",
    });
  });

  it("switches to Create Example Pocket prefilled with My todo list and creates an example draft on one click", async () => {
    const todoProject = {
      ...project,
      id: "proj-todo-1",
      manifest: {
        ...project.manifest,
        metadata: {
          ...project.manifest.metadata,
          id: "my-todo-list",
          name: "My todo list",
        },
      },
    };
    stubInvoke({ create_example_pocket: () => todoProject });
    const { onCreated } = renderForm();

    fireEvent.click(
      screen.getByRole("button", { name: "Try a guided example" }),
    );

    expect(
      screen.getByRole("heading", { name: "Create Example Pocket" }),
    ).toBeTruthy();
    expect(
      (screen.getByLabelText("Pocket name") as HTMLInputElement).value,
    ).toBe("My todo list");

    fireEvent.click(
      screen.getByRole("button", { name: "Create example Pocket" }),
    );

    await waitFor(() =>
      expect(onCreated).toHaveBeenCalledWith(
        {
          ...todoProject,
          developmentLinked: true,
        },
        {
          kind: "example",
          folderPath: "",
          folderName: "my-todo-list",
        },
      ),
    );
    expect(native).toHaveBeenCalledWith("create_example_pocket", {
      name: "My todo list",
      folderName: "my-todo-list",
    });
  });

  it("lets the user switch back from Create Example Pocket to Create a Pocket", () => {
    renderForm();

    fireEvent.click(
      screen.getByRole("button", { name: "Try a guided example" }),
    );
    expect(
      screen.getByRole("heading", { name: "Create Example Pocket" }),
    ).toBeTruthy();

    fireEvent.click(
      screen.getByRole("button", { name: "Back to custom Pocket" }),
    );
    expect(
      screen.getByRole("heading", { name: "Create a Pocket" }),
    ).toBeTruthy();
  });

  it("preserves form input on picker cancellation and respects an edited folder name", async () => {
    stubInvoke({ create_development_project: () => null });
    const { onCreated } = renderForm();
    fireEvent.change(screen.getByLabelText("Pocket name"), {
      target: { value: "First name" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Change" }));
    fireEvent.change(screen.getByLabelText("Folder name"), {
      target: { value: "custom-folder" },
    });
    fireEvent.change(screen.getByLabelText("Pocket name"), {
      target: { value: "Second name" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Choose folder…" }));
    await waitFor(() =>
      expect(
        screen
          .getByRole("button", { name: "Choose folder…" })
          .hasAttribute("disabled"),
      ).toBe(false),
    );
    expect(
      (screen.getByLabelText("Pocket name") as HTMLInputElement).value,
    ).toBe("Second name");
    expect(
      (screen.getByLabelText("Folder name") as HTMLInputElement).value,
    ).toBe("custom-folder");
    expect(screen.queryByRole("alert")).toBeNull();
    expect(onCreated).not.toHaveBeenCalled();
  });

  it("shows creation errors and prevents duplicate submission while the picker is pending", async () => {
    let reject!: (error: Error) => void;
    stubInvoke({
      create_development_project: () =>
        new Promise((_resolve, fail) => {
          reject = fail;
        }),
    });
    renderForm();
    fireEvent.change(screen.getByLabelText("Pocket name"), {
      target: { value: "Tracker" },
    });
    const form = screen.getByLabelText("Pocket name").closest("form")!;
    fireEvent.submit(form);
    fireEvent.submit(form);
    const createCalls = native.mock.calls.filter(
      ([cmd]) => cmd === "create_development_project",
    );
    expect(createCalls).toHaveLength(1);
    await act(async () =>
      reject(
        new Error(
          "That folder already exists. Use Local folder → Link folder.",
        ),
      ),
    );
    expect((await screen.findByRole("alert")).textContent).toContain(
      "already exists",
    );
    expect(
      (screen.getByLabelText("Pocket name") as HTMLInputElement).value,
    ).toBe("Tracker");
  });

  it("shows the Already a Pocket summary and links on Link folder, reporting registration after unmount", async () => {
    let resolve!: (value: unknown) => void;
    stubInvoke({
      inspect_pocketize_folder: () => ({
        folderName: "notes-pocket",
        folderPath: "~/Code/Pockets/notes-pocket",
        alreadyPocket: true,
        existingName: "Notes Pocket",
        existingId: "notes-pocket",
        suggestedName: "Notes Pocket",
        suggestedId: "notes-pocket",
        detectedStack: "Node.js",
        hasServerJs: true,
        hasDockerfile: false,
        hasContainerfile: true,
        filesToAdd: [],
        filesToUpdate: [],
        existingFilesKept: [],
        warnings: [],
        blockers: [],
      }),
      link_development_folder: () =>
        new Promise((done) => {
          resolve = done;
        }),
    });
    const { onCreated, unmount } = renderForm();
    fireEvent.click(screen.getByRole("tab", { name: "Local folder" }));
    await act(async () => {
      fireEvent.click(
        screen.getByRole("button", { name: "Choose local folder…" }),
      );
    });
    expect(native).toHaveBeenCalledWith("inspect_pocketize_folder", {});

    const existing = await screen.findByRole("region", {
      name: "Existing Pocket folder",
    });
    expect(within(existing).getByText("Already a Pocket")).toBeTruthy();
    expect(within(existing).getByText("Notes Pocket")).toBeTruthy();

    fireEvent.click(
      within(existing).getByRole("button", { name: "Link folder" }),
    );
    expect(native).toHaveBeenCalledWith("link_development_folder", {
      folderPath: "~/Code/Pockets/notes-pocket",
    });
    unmount();
    await act(async () => resolve(project));
    expect(onCreated).toHaveBeenCalledWith({
      ...project,
      developmentLinked: true,
    });
  });

  it.each([
    { reselect: false, subfolder: "pocket" },
    { reselect: true, subfolder: "dabn-app" },
  ])(
    "creates the displayed subfolder $subfolder in the selected project",
    async ({ reselect, subfolder }) => {
      stubInvoke({
        inspect_pocketize_folder: () => ({
          folderName: "dabn",
          folderPath: "~/Code/personal/dabn",
          alreadyPocket: false,
          suggestedName: "Dabn",
          suggestedId: "dabn",
          suggestedSubfolder: "pocket",
          detectedStack: "Rust",
          hasServerJs: false,
          hasDockerfile: false,
          hasContainerfile: false,
          filesToAdd: [],
          filesToUpdate: [],
          existingFilesKept: [],
          warnings: [],
          blockers: [],
        }),
        pick_parent_folder: () => "~/Code/personal/dabn",
        create_development_project: () => project,
      });
      const { onCreated } = renderForm();
      fireEvent.click(screen.getByRole("tab", { name: "Local folder" }));
      await act(async () => {
        fireEvent.click(
          screen.getByRole("button", { name: "Choose local folder…" }),
        );
      });

      const card = await screen.findByRole("form", {
        name: "Project folder review",
      });
      expect(screen.getByText("~/Code/personal/dabn")).toBeTruthy();
      expect(screen.getByText("Rust")).toBeTruthy();
      expect(
        within(card).getByText("~/Code/personal/dabn/pocket"),
      ).toBeTruthy();
      expect(
        within(card).getByText(/Does not auto-convert or run existing code/),
      ).toBeTruthy();

      fireEvent.change(within(card).getByLabelText("Pocket name"), {
        target: { value: "Dabn App" },
      });
      expect(
        within(card).getByLabelText<HTMLInputElement>("Pocket ID").value,
      ).toBe("dabn-app");
      if (reselect) {
        await act(async () => {
          fireEvent.click(
            within(card).getByRole("button", { name: "Change location" }),
          );
        });
        expect(native).toHaveBeenCalledWith("pick_parent_folder", {
          folderName: "dabn-app",
        });
      }
      expect(
        within(card).getByText(`~/Code/personal/dabn/${subfolder}`),
      ).toBeTruthy();

      await act(async () => {
        fireEvent.click(
          within(card).getByRole("button", { name: "Create Pocket" }),
        );
      });
      expect(native).toHaveBeenCalledWith("create_development_project", {
        parentPath: "~/Code/personal/dabn",
        name: "Dabn App",
        id: "dabn-app",
        folderName: subfolder,
        includeEditionBrand: true,
      });
      expect(onCreated).toHaveBeenCalledWith(
        {
          ...project,
          developmentLinked: true,
        },
        {
          folderPath: "~/Code/personal/dabn",
          folderName: "dabn",
          detectedStack: "Rust",
          targetSubfolder: subfolder,
        },
      );
    },
  );

  it("auto-selects Adapt this folder in place for a fork on a non-default branch and calls pocketize_development_folder", async () => {
    stubInvoke({
      inspect_pocketize_folder: () => ({
        folderName: "my-fork",
        folderPath: "~/Code/forks/my-fork",
        alreadyPocket: false,
        suggestedName: "My Fork",
        suggestedId: "my-fork",
        suggestedSubfolder: "pocket",
        detectedStack: "Node.js",
        hasServerJs: false,
        hasDockerfile: true,
        hasContainerfile: false,
        gitBranch: "pockets",
        gitIsRoot: true,
        gitIsNonDefaultBranch: true,
        filesToAdd: ["pocket.yaml", "Containerfile", "POCKETS.md"],
        filesToUpdate: ["AGENTS.md"],
        existingFilesKept: [".gitignore"],
        gitignoreWarning: "Your .gitignore doesn't ignore .env.",
        warnings: [],
        blockers: [],
      }),
      pocketize_development_folder: () => ({
        project,
        filesAdded: ["pocket.yaml", "Containerfile", "POCKETS.md"],
        filesUpdated: ["AGENTS.md"],
        existingFilesKept: [],
        aiPrompt: "Read AGENTS.md and POCKETS.md first, then adapt My Fork.",
      }),
    });
    const { onCreated } = renderForm();
    fireEvent.click(screen.getByRole("tab", { name: "Local folder" }));
    await act(async () => {
      fireEvent.click(
        screen.getByRole("button", { name: "Choose local folder…" }),
      );
    });

    const card = await screen.findByRole("form", {
      name: "Project folder review",
    });
    expect(screen.getByText("branch: pockets")).toBeTruthy();

    const inPlaceRadio = within(card).getByRole("radio", {
      name: /Adapt this folder in place/i,
    }) as HTMLInputElement;
    expect(inPlaceRadio.checked).toBe(true);
    expect(inPlaceRadio.closest("label")?.textContent).toContain("Recommended");
    expect(within(card).getByText(/Submit to Pockets Hub/)).toBeTruthy();
    expect(
      within(card).getByText("Your .gitignore doesn't ignore .env."),
    ).toBeTruthy();

    await act(async () => {
      fireEvent.click(
        within(card).getByRole("button", { name: "Adapt & link folder" }),
      );
    });

    expect(native).toHaveBeenCalledWith("pocketize_development_folder", {
      folderPath: "~/Code/forks/my-fork",
      name: "My Fork",
      id: "my-fork",
    });
    expect(onCreated).toHaveBeenCalledWith(
      {
        ...project,
        developmentLinked: true,
      },
      {
        folderPath: "~/Code/forks/my-fork",
        folderName: "my-fork",
        detectedStack: "Node.js",
        targetSubfolder: null,
        aiPrompt: "Read AGENTS.md and POCKETS.md first, then adapt My Fork.",
        composeFile: null,
        inPlace: true,
      },
    );
  });

  it("disables Adapt in place upfront and recommends Create separate folder when a large fork exceeds snapshot limits", async () => {
    stubInvoke({
      inspect_pocketize_folder: () => ({
        folderName: "Mindustry",
        folderPath: "~/Code/external/Mindustry",
        alreadyPocket: false,
        suggestedName: "Mindustry",
        suggestedId: "mindustry",
        suggestedSubfolder: "pocket",
        detectedStack: null,
        hasServerJs: false,
        hasDockerfile: false,
        hasContainerfile: false,
        gitBranch: "pockets-integration",
        gitIsRoot: true,
        gitIsNonDefaultBranch: true,
        inPlaceBlocker:
          "This folder holds more than 2000 files (excluding .git, node_modules, venv, __pycache__, dist, target, and data).",
        filesToAdd: ["pocket.yaml", "Containerfile"],
        filesToUpdate: [],
        existingFilesKept: [],
        warnings: [],
        blockers: [],
      }),
    });
    renderForm();
    fireEvent.click(screen.getByRole("tab", { name: "Local folder" }));
    await act(async () => {
      fireEvent.click(
        screen.getByRole("button", { name: "Choose local folder…" }),
      );
    });

    const card = await screen.findByRole("form", {
      name: "Project folder review",
    });
    const inPlaceRadio = within(card).getByRole("radio", {
      name: /Adapt this folder in place/i,
    }) as HTMLInputElement;
    const separateRadio = within(card).getByRole("radio", {
      name: /Create separate folder/i,
    }) as HTMLInputElement;

    expect(inPlaceRadio.disabled).toBe(true);
    expect(inPlaceRadio.checked).toBe(false);
    expect(inPlaceRadio.closest("label")?.textContent).toContain("Unavailable");
    expect(inPlaceRadio.closest("label")?.textContent).toContain(
      "more than 2000 files",
    );

    expect(separateRadio.checked).toBe(true);
    expect(separateRadio.closest("label")?.textContent).toContain(
      "Recommended",
    );
    expect(
      within(card)
        .getByRole("button", { name: "Create Pocket" })
        .hasAttribute("disabled"),
    ).toBe(false);
  });

  it("disables Pocketize when inspection reports blockers", async () => {
    stubInvoke({
      inspect_pocketize_folder: () => ({
        folderName: "managed-dir",
        folderPath: "~/Library/Application Support/dev.pockets.desktop",
        alreadyPocket: false,
        suggestedName: "Managed Dir",
        suggestedId: "managed-dir",
        suggestedSubfolder: "pocket",
        detectedStack: null,
        hasServerJs: false,
        hasDockerfile: false,
        hasContainerfile: false,
        filesToAdd: [],
        filesToUpdate: [],
        existingFilesKept: [],
        warnings: [],
        blockers: [
          "Choose an external project folder, outside Pockets' managed storage.",
        ],
      }),
    });
    renderForm();
    fireEvent.click(screen.getByRole("tab", { name: "Local folder" }));
    await act(async () => {
      fireEvent.click(
        screen.getByRole("button", { name: "Choose local folder…" }),
      );
    });

    const card = await screen.findByRole("form", {
      name: "Project folder review",
    });
    expect(within(card).getByRole("alert").textContent).toContain(
      "managed storage",
    );
    expect(
      within(card).getByRole<HTMLButtonElement>("button", {
        name: "Create Pocket",
      }).disabled,
    ).toBe(true);
  });

  it("explains invalid folder slugs inline while keeping submission disabled", () => {
    renderForm();
    fireEvent.change(screen.getByLabelText("Pocket name"), {
      target: { value: "My App" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Change" }));
    const folderInput = screen.getByLabelText<HTMLInputElement>("Folder name");
    fireEvent.change(folderInput, { target: { value: "Bad Folder!" } });
    expect(folderInput.getAttribute("aria-invalid")).toBe("true");
    expect(
      screen.getByText(/Use lowercase letters, numbers, and single hyphens/),
    ).toBeTruthy();
    expect(
      screen
        .getByRole("button", { name: "Choose folder…" })
        .hasAttribute("disabled"),
    ).toBe(true);
  });

  it("lists CoinKiwi from Pockets Hub on the default tab with its repo description and pulls it on click", async () => {
    const coinKiwiProject = {
      id: "coinkiwi-id",
      manifest: { metadata: { name: "CoinKiwi" } },
    };
    stubInvoke({ add_hub_pocket: () => coinKiwiProject });
    const { onCreated } = renderForm();

    const hubPanel = screen.getByRole("tabpanel", { name: "Pockets Hub" });
    expect(await within(hubPanel).findByText("CoinKiwi")).toBeTruthy();
    expect(
      within(hubPanel).getByText(
        "Track crypto portfolios and NZD prices locally.",
      ),
    ).toBeTruthy();
    const repoLink = within(hubPanel).getByRole("link", {
      name: "runpockets/coinkiwi",
    });
    expect(repoLink.getAttribute("href")).toBe(
      "https://github.com/runpockets/coinkiwi",
    );
    expect(repoLink.getAttribute("target")).toBe("_blank");
    expect(repoLink.getAttribute("rel")).toBe("noopener noreferrer");
    expect(within(hubPanel).queryByText(/web service|setting/)).toBeNull();
    expect(within(hubPanel).queryByText(/Runs (locally )?on /)).toBeNull();

    await act(async () => {
      fireEvent.click(
        within(hubPanel).getByRole("button", { name: "Add to Pockets" }),
      );
    });
    expect(native).toHaveBeenCalledWith("add_hub_pocket", {
      source: "runpockets/coinkiwi",
    });
    expect(onCreated).toHaveBeenCalledWith({
      ...coinKiwiProject,
      developmentLinked: true,
    });
  });

  it("requires explicit commit tracking if a Hub listing has no verified stable release", async () => {
    stubInvoke({
      list_hub_pockets: () => ({
        ...hubCatalog,
        pockets: [
          {
            ...hubCatalog.pockets[0],
            metadataSource: "catalog",
            version: null,
          },
        ],
      }),
      add_github_pocket: () => project,
    });
    renderForm();
    const select = (await screen.findByLabelText(
      "Update channel for CoinKiwi",
    )) as HTMLSelectElement;
    expect(select.value).toBe("stable");
    const add = screen.getByRole("button", {
      name: "Add to Pockets",
    }) as HTMLButtonElement;
    expect(add.disabled).toBe(true);
    fireEvent.change(select, { target: { value: "commits" } });
    expect(add.disabled).toBe(false);
    await act(async () => fireEvent.click(add));
    expect(native).toHaveBeenCalledWith("add_github_pocket", {
      source: "runpockets/coinkiwi",
    });
  });

  it("shows In your Pockets and Manage when a Hub Pocket is already added", async () => {
    stubInvoke({
      list_hub_pockets: () => ({
        ...hubCatalog,
        pockets: [
          { ...hubCatalog.pockets[0], existingProjectId: "existing-coinkiwi" },
        ],
      }),
    });
    const { onSelectProject } = renderForm();

    const hubPanel = screen.getByRole("tabpanel", { name: "Pockets Hub" });
    expect(await within(hubPanel).findByText("In your Pockets")).toBeTruthy();
    const favicon = hubPanel.querySelector("img.pocket-logo-img");
    expect(favicon?.getAttribute("src")).toBe(
      "/api/projects/existing-coinkiwi/favicon",
    );
    const manageBtn = within(hubPanel).getByRole("button", {
      name: "Manage",
    });
    fireEvent.click(manageBtn);
    expect(onSelectProject).toHaveBeenCalledWith("existing-coinkiwi");
  });

  it("shows a Hub Pocket's site favicon once loaded and its initial when missing", async () => {
    renderForm();

    const hubPanel = screen.getByRole("tabpanel", { name: "Pockets Hub" });
    await within(hubPanel).findByText("CoinKiwi");

    const img = hubPanel.querySelector("img.pocket-logo-img")!;
    expect(img).toBeTruthy();
    expect(img.getAttribute("src")).toBe(
      "/api/hub/favicon?repo=runpockets%2Fcoinkiwi",
    );
    expect(img.getAttribute("data-loaded")).toBeNull();

    fireEvent.load(img);
    expect(img.getAttribute("data-loaded")).toBe("true");

    fireEvent.error(img);
    expect(hubPanel.querySelector("img.pocket-logo-img")).toBeNull();
    expect(hubPanel.querySelector(".pocket-logo-letter")?.textContent).toBe(
      "C",
    );
  });

  it("validates a GitHub repository on the GitHub tab before pulling and shows its manifest preview", async () => {
    stubInvoke({
      inspect_github_repo: () => ({
        mode: "existing_pocket",
        suggestedName: "CoinKiwi",
        suggestedId: "coinkiwi",
        ...validPreview,
      }),
      add_github_pocket: () => project,
    });
    const { onCreated } = renderForm();

    fireEvent.click(screen.getByRole("tab", { name: "GitHub" }));
    fireEvent.change(screen.getByLabelText("GitHub repository"), {
      target: { value: "https://github.com/runpockets/coinkiwi" },
    });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Check repo" }));
    });
    expect(native).toHaveBeenCalledWith("inspect_github_repo", {
      source: "https://github.com/runpockets/coinkiwi",
    });

    const preview = await screen.findByRole("region", {
      name: "Validated repository preview",
    });
    expect(within(preview).getByText("Valid Pocket repository")).toBeTruthy();
    expect(
      within(preview)
        .getByRole("link", { name: "runpockets/coinkiwi" })
        .getAttribute("href"),
    ).toBe("https://github.com/runpockets/coinkiwi");
    expect(within(preview).getByText("CoinKiwi")).toBeTruthy();
    expect(
      within(preview).getByText(
        "Track crypto portfolios and NZD prices locally.",
      ),
    ).toBeTruthy();

    await act(async () => {
      fireEvent.click(
        within(preview).getByRole("button", { name: "Pull Pocket" }),
      );
    });
    expect(native).toHaveBeenCalledWith("add_github_pocket", {
      source: "runpockets/coinkiwi",
    });
    expect(onCreated).toHaveBeenCalledWith({
      ...project,
      developmentLinked: true,
    });
  });

  it("supports image-only Compose GitHub repos with config-only explanation and Import & Pocketize handoff", async () => {
    const importedProject = {
      ...project,
      id: "audiobookshelf",
      manifest: {
        ...project.manifest,
        apiVersion: "pockets.dev/v1alpha2",
        metadata: {
          ...project.manifest.metadata,
          id: "audiobookshelf",
          name: "Audiobookshelf",
        },
        v2: {
          compatibility: { architectures: ["arm64", "amd64"] },
          compose: { file: "docker-compose.yml" },
        },
      },
    };
    stubInvoke({
      inspect_github_repo: () => ({
        mode: "compose_config",
        owner: "advplyr",
        repo: "audiobookshelf",
        slug: "advplyr/audiobookshelf",
        repoUrl: "https://github.com/advplyr/audiobookshelf",
        suggestedName: "Audiobookshelf",
        suggestedId: "audiobookshelf",
        hostSupported: true,
        composeFile: "docker/docker-compose.yml",
        detectedStack: "Compose",
        services: ["audiobookshelf"],
        adaptationNotes: [
          "Host bind mounts (./audiobooks) must be mapped to named volumes or externalFolderBindings.",
        ],
      }),
      import_github_repo: () => ({
        project: importedProject,
        filesAdded: ["pocket.yaml", "POCKETS.md"],
        filesUpdated: [],
        existingFilesKept: ["docker-compose.yml"],
        aiPrompt:
          "Read POCKETS.md and walk me through adapting Audiobookshelf as a pockets.dev/v1alpha2 Pocket.",
      }),
    });
    const { onCreated } = renderForm();

    fireEvent.click(screen.getByRole("tab", { name: "GitHub" }));
    fireEvent.change(screen.getByLabelText("GitHub repository"), {
      target: { value: "advplyr/audiobookshelf" },
    });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Check repo" }));
    });

    const preview = await screen.findByRole("region", {
      name: "Validated repository preview",
    });
    expect(
      within(preview).getByText("Not a Pocket yet — Compose config found"),
    ).toBeTruthy();
    expect(preview.textContent).toContain("no source code");
    expect(preview.textContent).toContain("Services: audiobookshelf");
    expect(preview.textContent).toContain("externalFolderBindings");

    await act(async () => {
      fireEvent.click(
        within(preview).getByRole("button", { name: "Import Compose" }),
      );
    });
    expect(native).toHaveBeenCalledWith("import_github_repo", {
      source: "advplyr/audiobookshelf",
      name: "Audiobookshelf",
      id: "audiobookshelf",
      folderName: "audiobookshelf",
      watchUpstream: true,
    });
    expect(onCreated).toHaveBeenCalledWith(
      { ...importedProject, developmentLinked: true },
      expect.objectContaining({
        githubRepo: "advplyr/audiobookshelf",
        importMode: "compose_config",
        composeFile: "docker/docker-compose.yml",
        aiPrompt: expect.stringContaining("v1alpha2"),
      }),
    );
  });

  it("pre-selects Create wrapper with clear explanations and allows switching to Download source when a GitHub repo has no Compose file", async () => {
    const jellyfinWrapperProject = {
      ...project,
      id: "jellyfin",
      manifest: {
        ...project.manifest,
        apiVersion: "pockets.dev/v1alpha2",
        metadata: {
          ...project.manifest.metadata,
          id: "jellyfin",
          name: "Jellyfin",
        },
        v2: {
          compatibility: { architectures: ["arm64", "amd64"] },
          compose: { file: "compose.yaml" },
        },
      },
    };
    stubInvoke({
      inspect_github_repo: () => ({
        mode: "source_snapshot",
        owner: "jellyfin",
        repo: "jellyfin",
        slug: "jellyfin/jellyfin",
        repoUrl: "https://github.com/jellyfin/jellyfin",
        suggestedName: "Jellyfin",
        suggestedId: "jellyfin",
        hostSupported: true,
        detectedStack: null,
        hasDockerfile: false,
        adaptationNotes: [
          "No pocket.yaml or Compose file found — your coding agent will configure Containerfile and pocket.yaml.",
        ],
      }),
      import_github_repo: () => ({
        project: jellyfinWrapperProject,
        filesAdded: ["pocket.yaml", "POCKETS.md"],
        filesUpdated: [],
        existingFilesKept: ["compose.yaml"],
        aiPrompt:
          "Read POCKETS.md and set up Jellyfin (https://github.com/jellyfin/jellyfin) as a pockets.dev/v1alpha2 Compose Pocket.",
      }),
    });
    const { onCreated } = renderForm();

    fireEvent.click(screen.getByRole("tab", { name: "GitHub" }));
    fireEvent.change(screen.getByLabelText("GitHub repository"), {
      target: { value: "jellyfin/jellyfin" },
    });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Check repo" }));
    });

    const preview = await screen.findByRole("region", {
      name: "Validated repository preview",
    });
    expect(
      within(preview).getByText("Not a Pocket yet — GitHub repository"),
    ).toBeTruthy();

    const wrapperRadio = within(preview).getByRole("radio", {
      name: /Create wrapper/i,
    }) as HTMLInputElement;
    const sourceRadio = within(preview).getByRole("radio", {
      name: /Download source/i,
    }) as HTMLInputElement;
    expect(wrapperRadio.checked).toBe(true);
    expect(sourceRadio.checked).toBe(false);
    expect(wrapperRadio.closest("label")?.textContent).toContain("Recommended");
    expect(sourceRadio.closest("label")?.textContent).not.toContain(
      "Recommended",
    );
    expect(preview.textContent).toContain("researches the app");

    const watchCheckbox = within(preview).getByRole("checkbox", {
      name: /Watch upstream repository for updates/i,
    }) as HTMLInputElement;
    expect(watchCheckbox.checked).toBe(true);
    expect(preview.textContent).toContain("requires your coding tool");

    // Switching to Download source updates the single primary CTA label.
    fireEvent.click(sourceRadio);
    expect(
      within(preview).getByRole("button", { name: "Download source" }),
    ).toBeTruthy();

    // Switching back to Create wrapper submits compose_wrapper (with watchUpstream).
    fireEvent.click(wrapperRadio);
    await act(async () => {
      fireEvent.click(
        within(preview).getByRole("button", {
          name: "Create wrapper",
        }),
      );
    });
    expect(native).toHaveBeenCalledWith("import_github_repo", {
      source: "jellyfin/jellyfin",
      name: "Jellyfin",
      id: "jellyfin",
      folderName: "jellyfin",
      strategy: "compose_wrapper",
      watchUpstream: true,
    });
    expect(onCreated).toHaveBeenCalledWith(
      { ...jellyfinWrapperProject, developmentLinked: true },
      expect.objectContaining({
        githubRepo: "jellyfin/jellyfin",
        importMode: "compose_config",
        composeFile: "compose.yaml",
        aiPrompt: expect.stringContaining(
          "https://github.com/jellyfin/jellyfin",
        ),
      }),
    );
  });

  it("recommends Create wrapper over Download source when a build-only Compose repo also publishes a container image", async () => {
    const mealieWrapperProject = {
      ...project,
      id: "mealie",
      manifest: {
        ...project.manifest,
        apiVersion: "pockets.dev/v1alpha2",
        metadata: {
          ...project.manifest.metadata,
          id: "mealie",
          name: "Mealie",
        },
        v2: {
          compatibility: { architectures: ["arm64", "amd64"] },
          compose: { file: "compose.yaml" },
        },
      },
    };

    stubInvoke({
      inspect_github_repo: () => ({
        mode: "source_snapshot",
        owner: "mealie-recipes",
        repo: "mealie",
        slug: "mealie-recipes/mealie",
        repoUrl: "https://github.com/mealie-recipes/mealie",
        defaultBranch: "mealie-next",
        suggestedName: "Mealie",
        suggestedId: "mealie",
        hostSupported: true,
        composeFile: "docker/docker-compose.yml",
        detectedStack: "Compose",
        services: ["mealie"],
        hasDockerfile: true,
        publishedImage: "ghcr.io/mealie-recipes/mealie",
        adaptationNotes: [
          "Compose file builds from local source (build:) — requires repo files.",
        ],
      }),
      import_github_repo: () => ({
        project: mealieWrapperProject,
        filesAdded: ["pocket.yaml", "POCKETS.md"],
        filesUpdated: [],
        existingFilesKept: ["compose.yaml"],
        aiPrompt:
          "Use ghcr.io/mealie-recipes/mealie to configure Mealie as a pockets.dev/v1alpha2 Compose Pocket.",
      }),
    });

    const { onCreated } = renderForm();

    fireEvent.click(screen.getByRole("tab", { name: "GitHub" }));
    fireEvent.change(screen.getByLabelText("GitHub repository"), {
      target: { value: "https://github.com/mealie-recipes/mealie" },
    });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Check repo" }));
    });

    const preview = await screen.findByRole("region", {
      name: "Validated repository preview",
    });
    expect(preview.textContent).toContain("ghcr.io/mealie-recipes/mealie");

    const wrapperRadio = within(preview).getByRole("radio", {
      name: /Create wrapper/i,
    }) as HTMLInputElement;
    const sourceRadio = within(preview).getByRole("radio", {
      name: /Download source/i,
    }) as HTMLInputElement;
    expect(wrapperRadio.checked).toBe(true);
    expect(sourceRadio.checked).toBe(false);
    expect(wrapperRadio.closest("label")?.textContent).toContain("Recommended");
    expect(sourceRadio.closest("label")?.textContent).not.toContain(
      "Recommended",
    );

    await act(async () => {
      fireEvent.click(
        within(preview).getByRole("button", { name: "Create wrapper" }),
      );
    });
    expect(native).toHaveBeenCalledWith("import_github_repo", {
      source: "mealie-recipes/mealie",
      name: "Mealie",
      id: "mealie",
      folderName: "mealie",
      strategy: "compose_wrapper",
      watchUpstream: true,
    });
    expect(onCreated).toHaveBeenCalledWith(
      { ...mealieWrapperProject, developmentLinked: true },
      expect.objectContaining({
        githubRepo: "mealie-recipes/mealie",
        importMode: "compose_config",
        composeFile: "compose.yaml",
      }),
    );
  });

  it("shows a validation error for an invalid GitHub repo and clears it on edit", async () => {
    stubInvoke({
      inspect_github_repo: () =>
        Promise.reject(
          new Error(
            "Repository octocat/does-not-exist was not found on GitHub (or is private).",
          ),
        ),
    });
    renderForm();

    fireEvent.click(screen.getByRole("tab", { name: "GitHub" }));
    const input = screen.getByLabelText("GitHub repository");
    fireEvent.change(input, { target: { value: "octocat/does-not-exist" } });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Check repo" }));
    });
    expect((await screen.findByRole("alert")).textContent).toContain(
      "not found on GitHub",
    );

    fireEvent.change(input, { target: { value: "runpockets/coinkiwi" } });
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("shows GitHub import errors inline inside the repository preview and lets source-snapshot Compose repos switch to Create wrapper", async () => {
    stubInvoke({
      inspect_github_repo: () => ({
        mode: "source_snapshot",
        owner: "example",
        repo: "large-compose-app",
        slug: "example/large-compose-app",
        repoUrl: "https://github.com/example/large-compose-app",
        suggestedName: "Large Compose App",
        suggestedId: "large-compose-app",
        hostSupported: true,
        composeFile: "docker-compose.yaml",
        detectedStack: "Compose",
        services: ["app"],
        adaptationNotes: [
          "Compose file builds from local source (build:) — requires repo files.",
        ],
      }),
      import_github_repo: () =>
        Promise.reject(
          new Error(
            "Imported example/large-compose-app but could not pocketize it: This folder holds more than 2000 files.",
          ),
        ),
    });
    renderForm();

    fireEvent.click(screen.getByRole("tab", { name: "GitHub" }));
    fireEvent.change(screen.getByLabelText("GitHub repository"), {
      target: { value: "example/large-compose-app" },
    });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Check repo" }));
    });

    const preview = await screen.findByRole("region", {
      name: "Validated repository preview",
    });
    const sourceRadio = within(preview).getByRole("radio", {
      name: /Download source/i,
    }) as HTMLInputElement;
    const wrapperRadio = within(preview).getByRole("radio", {
      name: /Create wrapper/i,
    }) as HTMLInputElement;
    expect(sourceRadio.checked).toBe(true);
    expect(wrapperRadio.checked).toBe(false);
    expect(sourceRadio.closest("label")?.textContent).toContain("Recommended");
    expect(wrapperRadio.closest("label")?.textContent).not.toContain(
      "Recommended",
    );

    await act(async () => {
      fireEvent.click(
        within(preview).getByRole("button", { name: "Download source" }),
      );
    });

    const alert = await within(preview).findByRole("alert");
    expect(alert.textContent).toContain("holds more than 2000 files");
    expect(alert.textContent?.startsWith("Error:")).toBe(false);

    // Switching to Create wrapper clears the stale error and updates the CTA.
    fireEvent.click(wrapperRadio);
    expect(within(preview).queryByRole("alert")).toBeNull();
    expect(
      within(preview).getByRole("button", { name: "Create wrapper" }),
    ).toBeTruthy();
  });

  it("inspects a pasted Compose snippet on the Paste Compose tab and creates a v1alpha2 Pocket", async () => {
    const jellyfinProject = {
      ...project,
      id: "jellyfin",
      manifest: {
        ...project.manifest,
        apiVersion: "pockets.dev/v1alpha2",
        metadata: {
          ...project.manifest.metadata,
          id: "jellyfin",
          name: "Jellyfin",
        },
        v2: {
          compatibility: { architectures: ["arm64", "amd64"] },
          compose: { file: "compose.yaml" },
        },
      },
    };
    const snippet =
      "services:\n  jellyfin:\n    image: jellyfin/jellyfin:latest\n    ports:\n      - 8096:8096\n";
    stubInvoke({
      inspect_pasted_compose: () => ({
        suggestedName: "Jellyfin",
        suggestedId: "jellyfin",
        entryService: "jellyfin",
        entryPort: 8096,
        services: ["jellyfin"],
        hasLocalBuild: false,
        adaptationNotes: [
          "Unpinned image tags (jellyfin/jellyfin:latest) should be pinned to an explicit release version.",
        ],
      }),
      import_pasted_compose: () => ({
        project: jellyfinProject,
        filesAdded: ["pocket.yaml", "POCKETS.md"],
        filesUpdated: [],
        existingFilesKept: ["compose.yaml"],
        aiPrompt:
          "Read POCKETS.md and walk me through adapting Jellyfin as a pockets.dev/v1alpha2 Pocket.",
      }),
    });
    const { onCreated } = renderForm();

    fireEvent.click(screen.getByRole("tab", { name: "Paste Compose" }));
    fireEvent.change(screen.getByLabelText("Docker Compose YAML"), {
      target: { value: snippet },
    });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Check Compose" }));
    });

    expect(native).toHaveBeenCalledWith("inspect_pasted_compose", {
      composeYaml: snippet,
    });
    const preview = await screen.findByRole("region", {
      name: "Inspected Compose preview",
    });
    expect(within(preview).getByText("Compose inspected")).toBeTruthy();
    expect(preview.textContent).toContain("jellyfin:8096");
    expect(preview.textContent).toContain("Unpinned image tags");

    await act(async () => {
      fireEvent.click(
        within(preview).getByRole("button", { name: "Create Pocket" }),
      );
    });
    expect(native).toHaveBeenCalledWith("import_pasted_compose", {
      composeYaml: snippet,
      name: "Jellyfin",
      id: "jellyfin",
      folderName: "jellyfin",
    });
    expect(onCreated).toHaveBeenCalledWith(
      { ...jellyfinProject, developmentLinked: true },
      expect.objectContaining({
        importMode: "compose_config",
        composeFile: "compose.yaml",
        aiPrompt: expect.stringContaining("v1alpha2"),
      }),
    );
  });

  it("advertises RAM budgets on Pockets Hub cards and flags Pockets exceeding runtime memory", async () => {
    const MIB = 1024 * 1024;
    const GIB = 1024 * 1024 * 1024;
    stubInvoke({
      list_hub_pockets: () => ({
        source: "remote",
        hubUrl:
          "https://raw.githubusercontent.com/runpockets/pockets-hub/main/catalog.json",
        pockets: [
          {
            repo: "runpockets/immich-pocket",
            repoUrl: "https://github.com/runpockets/immich-pocket",
            id: "immich",
            name: "Immich",
            description: "Self-hosted photo and video library.",
            version: "1.132.0",
            verified: true,
            metadataSource: "repo",
            hostSupported: true,
            memoryBudgetBytes: 8.5 * GIB,
            serviceCount: 4,
          },
          {
            repo: "runpockets/notes-pocket",
            repoUrl: "https://github.com/runpockets/notes-pocket",
            id: "notes",
            name: "Notes",
            description: "Lightweight local notes.",
            version: "0.2.0",
            verified: true,
            metadataSource: "repo",
            hostSupported: true,
            memoryBudgetBytes: 512 * MIB,
            serviceCount: 1,
          },
        ],
      }),
    });

    render(
      <NewProject
        sidebarCollapsed={false}
        previewCollapsed={false}
        activeEngine="podman"
        runtimeOverview={{
          defaultEngine: "podman",
          engines: [
            {
              engine: "podman",
              state: "ready",
              capabilities: {
                memoryBytes: Math.round(3.85 * GIB),
                hostMemoryBytes: 64 * GIB,
                vmIsolated: true,
              },
            },
          ],
        }}
        onToggleSidebar={vi.fn()}
        onTogglePreview={vi.fn()}
        onCreated={vi.fn()}
      />,
    );

    const immichHeading = await screen.findByRole("heading", {
      name: "Immich",
    });
    const immichCard = immichHeading.closest("li")!;
    expect(immichCard.textContent).toContain("Up to 8.5 GiB RAM (4 services)");
    expect(immichCard.textContent).toContain(
      "Needs more Podman memory (4 GiB set)",
    );

    const notesHeading = screen.getByRole("heading", { name: "Notes" });
    const notesCard = notesHeading.closest("li")!;
    expect(notesCard.textContent).toContain("Up to 512 MiB RAM");
    expect(notesCard.textContent).not.toContain("Needs more Podman memory");
  });

  it("displays branch-backed Hub entries and passes branch when pulling and loading favicons", async () => {
    const forkProject = {
      id: "upstream-fork-id",
      manifest: { metadata: { name: "Upstream Fork" } },
    };
    stubInvoke({
      list_hub_pockets: () => ({
        source: "remote",
        hubUrl:
          "https://raw.githubusercontent.com/runpockets/pockets-hub/main/catalog.json",
        pockets: [
          {
            repo: "alice/upstream-fork",
            repoUrl: "https://github.com/alice/upstream-fork/tree/pockets",
            branch: "pockets",
            id: "upstream-fork",
            name: "Upstream Fork",
            description: "Adapted for Pockets on a dedicated branch.",
            version: "1.0.0",
            verified: false,
            metadataSource: "repo",
            hostSupported: true,
          },
        ],
      }),
      add_hub_pocket: () => forkProject,
    });

    const onCreated = vi.fn();
    render(
      <NewProject
        sidebarCollapsed={false}
        previewCollapsed={false}
        onToggleSidebar={vi.fn()}
        onTogglePreview={vi.fn()}
        onCreated={onCreated}
      />,
    );

    const heading = await screen.findByRole("heading", {
      name: "Upstream Fork",
    });
    const card = heading.closest("li")!;
    const link = card.querySelector("a.new-project-hub-source-link");
    expect(link?.getAttribute("href")).toBe(
      "https://github.com/alice/upstream-fork/tree/pockets",
    );
    expect(link?.textContent).toContain("alice/upstream-fork@pockets");

    const img = card.querySelector("img.pocket-logo-img");
    expect(img?.getAttribute("src")).toBe(
      "/api/hub/favicon?repo=alice%2Fupstream-fork&branch=pockets",
    );

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Add to Pockets" }));
    });
    expect(native).toHaveBeenCalledWith("add_hub_pocket", {
      source: "alice/upstream-fork",
      branch: "pockets",
    });
    expect(onCreated).toHaveBeenCalledWith({
      ...forkProject,
      developmentLinked: true,
    });
  });

  it("omits the host runtime hint on Hub cards and keeps the Add button aligned right", async () => {
    const footerRule = newProjectCss.match(
      /\.new-project-hub-footer\s*\{([^}]*)\}/,
    )?.[1];
    const actionRule = newProjectCss.match(
      /\.new-project-hub-action\s*\{([^}]*)\}/,
    )?.[1];

    expect(footerRule).toContain("flex-wrap: nowrap;");
    expect(actionRule).toContain("flex: none;");
    expect(actionRule).toContain("margin-left: auto;");
    expect(actionRule).toContain("white-space: nowrap;");

    stubInvoke({
      list_hub_pockets: () => hubCatalog,
    });

    renderForm("pockets-proxmox.example.ts.net");

    const hubPanel = screen.getByRole("tabpanel", { name: "Pockets Hub" });
    await within(hubPanel).findByText("CoinKiwi");
    expect(within(hubPanel).queryByText(/Runs (locally )?on /)).toBeNull();
  });

  it("clips leading dot separators on wrapped Hub card fact lines", async () => {
    const factsRule = newProjectCss.match(
      /\.new-project-hub-body\s+\.new-project-hub-facts\s*\{([^}]*)\}/,
    )?.[1];
    const itemRule = newProjectCss.match(
      /\.new-project-hub-facts\s*>\s*\*\s*\{([^}]*)\}/,
    )?.[1];
    const sepRule = newProjectCss.match(
      /\.new-project-hub-facts\s*>\s*\*\s*\+\s*\*::before\s*\{([^}]*)\}/,
    )?.[1];

    expect(factsRule).toContain("display: flex;");
    expect(factsRule).toContain("flex-wrap: wrap;");
    expect(factsRule).toContain("overflow: hidden;");
    expect(factsRule).toContain("padding: 4px;");
    expect(factsRule).toContain("margin: auto -4px -4px;");
    expect(itemRule).toContain("position: relative;");
    expect(sepRule).toContain('content: "";');
    expect(sepRule).toContain("width: 2px;");
    expect(sepRule).toContain("left: -8px;");
    expect(sepRule).toContain("position: absolute;");

    stubInvoke({
      list_hub_pockets: () => hubCatalog,
    });

    renderForm();

    const heading = await screen.findByRole("heading", { name: "CoinKiwi" });
    const card = heading.closest("li")!;
    expect(card.querySelector(".new-project-hub-facts-sep")).toBeNull();
  });
});
