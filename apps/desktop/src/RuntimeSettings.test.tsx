import { afterEach, expect, it, vi } from "vitest";
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { invoke } from "./api";
import RuntimeSettings from "./RuntimeSettings";

vi.mock("./api", () => ({ invoke: vi.fn() }));
const invokeMock = vi.mocked(invoke);

afterEach(() => {
  cleanup();
  invokeMock.mockReset();
});

function openSection() {
  const details = screen.getByText("Runtime variables").closest("details")!;
  details.open = true;
  fireEvent(details, new Event("toggle"));
  return details;
}

it("keeps secrets write-only, renders masked dots, and switches environments", async () => {
  invokeMock.mockImplementation(async (command, args) => {
    if (command === "project_runtime_settings") {
      return args && "environment" in args && args.environment === "preview"
        ? { variables: [{ name: "TMDB_API_KEY", kind: "secret" }] }
        : {
            variables: [{ name: "CURRENCY", kind: "plain", value: "NZD" }],
          };
    }
    if (command === "change_project_runtime_settings")
      return { variables: [{ name: "TMDB_API_KEY", kind: "secret" }] };
    throw new Error(`Unexpected command ${command}`);
  });

  render(<RuntimeSettings projectId="sample-project" disabled={false} />);
  expect(invokeMock).not.toHaveBeenCalled();
  openSection();

  expect(await screen.findByLabelText("Secret saved")).toBeTruthy();
  expect(screen.getByText("1 set")).toBeTruthy();

  fireEvent.click(screen.getByRole("button", { name: "Edit TMDB_API_KEY" }));
  const secret = screen.getByLabelText<HTMLInputElement>("Secret value");
  expect(secret.type).toBe("password");
  expect(secret.value).toBe("");
  fireEvent.change(secret, { target: { value: "replacement-fixture" } });
  fireEvent.click(screen.getByRole("button", { name: "Save" }));
  expect(secret.value).toBe("");
  expect(
    await screen.findByText(
      "Saved. Values apply the next time the preview starts.",
    ),
  ).toBeTruthy();
  expect(invokeMock).toHaveBeenCalledWith("change_project_runtime_settings", {
    id: "sample-project",
    environment: "preview",
    change: {
      action: "set",
      name: "TMDB_API_KEY",
      kind: "secret",
      value: "replacement-fixture",
      replace: true,
    },
  });

  const envTabs = screen.getByRole("tablist", { name: "Environment" });
  fireEvent.click(within(envTabs).getByRole("tab", { name: "Installed app" }));
  expect(screen.queryByText("TMDB_API_KEY")).toBeNull();
  expect(await screen.findByText("NZD")).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "Edit CURRENCY" }));
  expect(screen.getByLabelText<HTMLInputElement>("Value").value).toBe("NZD");
  expect(invokeMock).toHaveBeenCalledWith("project_runtime_settings", {
    id: "sample-project",
    environment: "installed",
  });
});

it("shows one unified list, opens the add form on demand, and supports declared + custom variables", async () => {
  const declared = [
    {
      name: "JELLYFIN_PublishedServerUrl",
      kind: "plain" as const,
      required: false,
      purpose: "Override the server URL advertised to clients.",
    },
  ];
  let saved: Array<
    | { name: string; kind: "plain"; value: string }
    | { name: string; kind: "secret" }
  > = [];

  invokeMock.mockImplementation(async (command, args) => {
    if (command === "project_runtime_settings") {
      return {
        variables: saved,
        declared,
        detected: ["EXTRA_FLAG"],
      };
    }
    if (command === "change_project_runtime_settings") {
      const change = (
        args as {
          change:
            | {
                action: "set";
                name: string;
                kind: "plain" | "secret";
                value: string;
              }
            | { action: "remove"; name: string };
        }
      ).change;
      if (change.action === "set") {
        saved = [
          ...saved.filter((item) => item.name !== change.name),
          change.kind === "plain"
            ? { name: change.name, kind: "plain", value: change.value }
            : { name: change.name, kind: "secret" },
        ];
      } else {
        saved = saved.filter((item) => item.name !== change.name);
      }
      return {
        variables: saved,
        declared,
        detected: ["EXTRA_FLAG"],
      };
    }
    throw new Error(`Unexpected command ${command}`);
  });

  render(
    <RuntimeSettings
      projectId="jellyfin"
      disabled={false}
      showPreview={false}
    />,
  );
  openSection();

  expect(
    await screen.findByText("Override the server URL advertised to clients."),
  ).toBeTruthy();
  expect(screen.getByText("None set")).toBeTruthy();
  expect(screen.queryByRole("tablist", { name: "Environment" })).toBeNull();
  // Form stays collapsed until the user clicks Set or + Add a variable.
  expect(screen.queryByLabelText("Variable name")).toBeNull();

  // Set the declared plain variable.
  fireEvent.click(
    screen.getByRole("button", { name: "Set JELLYFIN_PublishedServerUrl" }),
  );
  const nameInput = screen.getByLabelText<HTMLInputElement>("Variable name");
  expect(nameInput.value).toBe("JELLYFIN_PublishedServerUrl");
  expect(nameInput.readOnly).toBe(true);
  const plainInput = screen.getByLabelText<HTMLInputElement>("Value");
  expect(plainInput.type).toBe("text");
  fireEvent.change(plainInput, {
    target: { value: "https://jellyfin.home.example" },
  });
  fireEvent.click(screen.getByRole("button", { name: "Save" }));

  expect(await screen.findByText("https://jellyfin.home.example")).toBeTruthy();
  expect(screen.getByText("1 of 1 set")).toBeTruthy();
  expect(
    screen.getByRole("button", { name: "Clear JELLYFIN_PublishedServerUrl" }),
  ).toBeTruthy();

  // Add a custom secret variable via + Add a variable.
  fireEvent.click(screen.getByRole("button", { name: "+ Add a variable" }));
  const customName = screen.getByLabelText<HTMLInputElement>("Variable name");
  expect(customName.placeholder).toBe("NAME");
  fireEvent.change(customName, { target: { value: "TMDB_API_KEY" } });
  const secretInput = screen.getByLabelText<HTMLInputElement>("Secret value");
  fireEvent.change(secretInput, { target: { value: "secret-123" } });
  fireEvent.click(screen.getByRole("button", { name: "Add" }));

  expect(await screen.findByText("2 of 2 set")).toBeTruthy();
  expect(
    screen.getByRole("button", { name: "Remove TMDB_API_KEY" }),
  ).toBeTruthy();
  expect(screen.getByLabelText("Secret saved")).toBeTruthy();
});

it("shows a Restart banner only after changes when the app is running and calls onRestartInstalled", async () => {
  const onRestartInstalled = vi.fn().mockResolvedValue(undefined);
  invokeMock.mockImplementation(async (command) => {
    if (command === "project_runtime_settings") {
      return { variables: [] };
    }
    if (command === "change_project_runtime_settings") {
      return { variables: [{ name: "API_KEY", kind: "secret" }] };
    }
    throw new Error(`Unexpected command ${command}`);
  });

  render(
    <RuntimeSettings
      projectId="jellyfin"
      disabled={false}
      showPreview={false}
      installedRunning
      onRestartInstalled={onRestartInstalled}
    />,
  );
  openSection();

  expect(await screen.findByText("None set")).toBeTruthy();
  expect(screen.queryByRole("button", { name: "Restart" })).toBeNull();

  fireEvent.click(screen.getByRole("button", { name: "+ Add a variable" }));
  fireEvent.change(screen.getByLabelText("Variable name"), {
    target: { value: "API_KEY" },
  });
  fireEvent.change(screen.getByLabelText("Secret value"), {
    target: { value: "secret-123" },
  });
  fireEvent.click(screen.getByRole("button", { name: "Add" }));

  const restartBtn = await screen.findByRole("button", { name: "Restart" });
  expect(
    screen.getByText(
      /Saved\. Restart the app to use the new values\. No rebuild needed\./,
    ),
  ).toBeTruthy();

  fireEvent.click(restartBtn);
  await waitFor(() => expect(onRestartInstalled).toHaveBeenCalledTimes(1));
  await waitFor(() =>
    expect(screen.queryByRole("button", { name: "Restart" })).toBeNull(),
  );
});

it("keeps the Restart banner when the installed restart is cancelled", async () => {
  const onRestartInstalled = vi.fn().mockResolvedValue(false);
  invokeMock.mockImplementation(async (command) => {
    if (command === "project_runtime_settings") {
      return { variables: [] };
    }
    if (command === "change_project_runtime_settings") {
      return { variables: [{ name: "API_KEY", kind: "secret" }] };
    }
    throw new Error(`Unexpected command ${command}`);
  });

  render(
    <RuntimeSettings
      projectId="jellyfin"
      disabled={false}
      showPreview={false}
      installedRunning
      onRestartInstalled={onRestartInstalled}
    />,
  );
  openSection();

  expect(await screen.findByText("None set")).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "+ Add a variable" }));
  fireEvent.change(screen.getByLabelText("Variable name"), {
    target: { value: "API_KEY" },
  });
  fireEvent.change(screen.getByLabelText("Secret value"), {
    target: { value: "secret-123" },
  });
  fireEvent.click(screen.getByRole("button", { name: "Add" }));

  fireEvent.click(await screen.findByRole("button", { name: "Restart" }));
  await waitFor(() => expect(onRestartInstalled).toHaveBeenCalledTimes(1));
  expect(await screen.findByRole("button", { name: "Restart" })).toBeTruthy();
});

it("optionally saves to the other environment using its own replace state and prompts to restart the running app", async () => {
  const onRestartInstalled = vi.fn().mockResolvedValue(undefined);
  const store: Record<
    "preview" | "installed",
    Array<
      | { name: string; kind: "plain"; value: string }
      | { name: string; kind: "secret" }
    >
  > = {
    preview: [],
    installed: [{ name: "API_KEY", kind: "secret" }],
  };

  invokeMock.mockImplementation(async (command, rawArgs) => {
    const args = rawArgs as {
      environment: "preview" | "installed";
      change?:
        | {
            action: "set";
            name: string;
            kind: "plain" | "secret";
            value: string;
            replace: boolean;
          }
        | { action: "remove"; name: string };
    };
    if (command === "project_runtime_settings") {
      return { variables: store[args.environment] };
    }
    if (command === "change_project_runtime_settings" && args.change) {
      const change = args.change;
      if (change.action === "set") {
        store[args.environment] = [
          ...store[args.environment].filter((v) => v.name !== change.name),
          change.kind === "plain"
            ? { name: change.name, kind: "plain", value: change.value }
            : { name: change.name, kind: "secret" },
        ];
      }
      return { variables: store[args.environment] };
    }
    throw new Error(`Unexpected command ${command}`);
  });

  render(
    <RuntimeSettings
      projectId="coinkiwi"
      disabled={false}
      defaultEnvironment="preview"
      showPreview
      installedRunning
      previewRunning={false}
      onRestartInstalled={onRestartInstalled}
    />,
  );
  openSection();
  expect(await screen.findByText("None set")).toBeTruthy();

  fireEvent.click(screen.getByRole("button", { name: "+ Add a variable" }));
  fireEvent.change(screen.getByLabelText("Variable name"), {
    target: { value: "API_KEY" },
  });
  fireEvent.change(screen.getByLabelText("Secret value"), {
    target: { value: "live-key-123" },
  });
  fireEvent.click(screen.getByLabelText("Also save to Installed app"));
  fireEvent.click(screen.getByRole("button", { name: "Add" }));

  const restartBtn = await screen.findByRole("button", { name: "Restart" });
  expect(
    screen.getByText(
      /Saved to Preview and Installed app\. Restart the app to use the new values\. No rebuild needed\./,
    ),
  ).toBeTruthy();

  // Preview got replace: false (new), Installed got replace: true (already existed).
  expect(invokeMock).toHaveBeenCalledWith("change_project_runtime_settings", {
    id: "coinkiwi",
    environment: "preview",
    change: {
      action: "set",
      name: "API_KEY",
      kind: "secret",
      value: "live-key-123",
      replace: false,
    },
  });
  expect(invokeMock).toHaveBeenCalledWith("change_project_runtime_settings", {
    id: "coinkiwi",
    environment: "installed",
    change: {
      action: "set",
      name: "API_KEY",
      kind: "secret",
      value: "live-key-123",
      replace: true,
    },
  });

  fireEvent.click(restartBtn);
  await waitFor(() => expect(onRestartInstalled).toHaveBeenCalledTimes(1));
  await waitFor(() =>
    expect(screen.queryByRole("button", { name: "Restart" })).toBeNull(),
  );
});

it("offers Restart both when saving to both environments while both are running", async () => {
  const onRestartInstalled = vi.fn().mockResolvedValue(undefined);
  const onRestartPreview = vi.fn().mockResolvedValue(undefined);
  invokeMock.mockImplementation(async (command) => {
    if (command === "project_runtime_settings") return { variables: [] };
    if (command === "change_project_runtime_settings") {
      return { variables: [{ name: "MODE", kind: "plain", value: "live" }] };
    }
    throw new Error(`Unexpected command ${command}`);
  });

  render(
    <RuntimeSettings
      projectId="coinkiwi"
      disabled={false}
      defaultEnvironment="installed"
      showPreview
      installedRunning
      previewRunning
      onRestartInstalled={onRestartInstalled}
      onRestartPreview={onRestartPreview}
    />,
  );
  openSection();
  expect(await screen.findByText("None set")).toBeTruthy();

  fireEvent.click(screen.getByRole("button", { name: "+ Add a variable" }));
  fireEvent.click(
    screen.getByLabelText("Secret — hide the value after saving"),
  );
  fireEvent.change(screen.getByLabelText("Variable name"), {
    target: { value: "MODE" },
  });
  fireEvent.change(screen.getByLabelText("Value"), {
    target: { value: "live" },
  });
  fireEvent.click(screen.getByLabelText("Also save to Preview"));
  fireEvent.click(screen.getByRole("button", { name: "Add" }));

  const restartBothBtn = await screen.findByRole("button", {
    name: "Restart both",
  });
  expect(
    screen.getByText(
      /Saved to Preview and Installed app\. Restart both to use the new values\./,
    ),
  ).toBeTruthy();

  fireEvent.click(restartBothBtn);
  await waitFor(() => {
    expect(onRestartInstalled).toHaveBeenCalledTimes(1);
    expect(onRestartPreview).toHaveBeenCalledTimes(1);
  });
});

it("follows defaultEnvironment updates while closed and hides the cross-env checkbox when showPreview is false", async () => {
  invokeMock.mockResolvedValue({ variables: [] });

  const { rerender } = render(
    <RuntimeSettings
      projectId="coinkiwi"
      disabled={false}
      defaultEnvironment="preview"
      showPreview
    />,
  );

  // Before the user opens the section, defaultEnvironment flips to installed.
  rerender(
    <RuntimeSettings
      projectId="coinkiwi"
      disabled={false}
      defaultEnvironment="installed"
      showPreview
    />,
  );

  openSection();
  await waitFor(() =>
    expect(invokeMock).toHaveBeenCalledWith("project_runtime_settings", {
      id: "coinkiwi",
      environment: "installed",
    }),
  );

  // When showPreview is false, the cross-environment checkbox is absent.
  rerender(
    <RuntimeSettings
      projectId="coinkiwi"
      disabled={false}
      defaultEnvironment="installed"
      showPreview={false}
    />,
  );
  fireEvent.click(screen.getByRole("button", { name: "+ Add a variable" }));
  expect(screen.queryByLabelText(/Also save to/)).toBeNull();
});

it("displays autoGenerate secrets as auto-generated without flagging them as missing required", async () => {
  invokeMock.mockResolvedValue({
    variables: [],
    declared: [
      {
        name: "SESSION_SECRET",
        kind: "secret",
        purpose: "Signs session cookies.",
        required: true,
        autoGenerate: true,
      },
      {
        name: "EXTERNAL_API_KEY",
        kind: "secret",
        purpose: "Third-party API token.",
        required: true,
      },
    ],
  });

  render(
    <RuntimeSettings
      projectId="game-pocket"
      disabled={false}
      defaultEnvironment="installed"
      showPreview={false}
    />,
  );
  openSection();

  expect(await screen.findByText("Auto-generated on start")).toBeTruthy();
  expect(screen.getByText("auto")).toBeTruthy();
  // Only EXTERNAL_API_KEY counts as missing required, not SESSION_SECRET.
  expect(screen.getByText("1 required")).toBeTruthy();
});

it("directs a changed image selection to Update, keeping the running app online", async () => {
  invokeMock.mockResolvedValue({
    variables: [{ name: "IMMICH_VERSION", kind: "plain", value: "v2.0.0" }],
    imageUpdatePending: true,
  });
  render(
    <RuntimeSettings
      projectId="immich"
      disabled={false}
      showPreview={false}
      installedRunning
    />,
  );
  openSection();
  expect(
    await screen.findByText(/Image version changed. Choose Update/),
  ).toBeTruthy();
  expect(screen.queryByRole("button", { name: "Restart" })).toBeNull();
});
