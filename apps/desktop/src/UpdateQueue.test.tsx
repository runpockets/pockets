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
import CreationPanel, { type PocketCatalog } from "./CreationPanel";
import { invoke } from "./api";

vi.mock("./api", () => ({ invoke: vi.fn(), listen: vi.fn() }));
const invokeMock = vi.mocked(invoke);

type Args = { id: string };
const NAMES: Record<string, string> = { a: "Alpha", b: "Bravo", c: "Charlie" };

function pocket(id: string, extra: Record<string, unknown> = {}) {
  return {
    id,
    manifest: {
      metadata: { id, name: NAMES[id], version: "1.0.0", description: "Demo." },
      runtime: { image: "node:22-slim", architectures: ["arm64"] },
      web: { port: 3000, healthcheck: "/" },
      storage: { name: `${id}-data`, path: "/data" },
    },
    phase: "installed",
    builtImageId: `sha256:${"c".repeat(64)}`,
    previewed: false,
    files: [],
    totalBytes: 1,
    containerfile: "FROM scratch",
    sourceDigest: `sha256:${id.repeat(64)}`,
    unsyncedChanges: true,
    ...extra,
  };
}

let store: ReturnType<typeof pocket>[];
let states: Record<string, "running" | "stopped">;
let builds: Record<
  string,
  { resolve: () => void; reject: (reason: string) => void }
>;
let stopGate: Promise<void> | null;

const status = (id: string) => ({
  state: states[id],
  url: states[id] === "running" ? "http://127.0.0.1:3000" : null,
  message: "",
  ready: states[id] === "running",
});
const built = () =>
  invokeMock.mock.calls
    .filter(([cmd]) => cmd === "build_project")
    .map(([, args]) => (args as Args).id);

beforeEach(() => {
  store = [pocket("a"), pocket("b"), pocket("c")];
  states = { a: "running", b: "running", c: "running" };
  builds = {};
  stopGate = null;
  invokeMock.mockReset();
  invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
    const id = (args as Args | undefined)?.id ?? "";
    switch (cmd) {
      case "list_projects":
        return store.map((entry) => ({ ...entry }));
      case "project_status":
        return status(id);
      case "project_build_status":
        return { state: "running", log: "", truncated: false, error: null };
      case "build_project":
        return new Promise((resolve, reject) => {
          builds[id] = {
            resolve: () => {
              store = store.map((entry) =>
                entry.id === id
                  ? { ...entry, phase: "installed", unsyncedChanges: false }
                  : entry,
              );
              resolve(store.find((entry) => entry.id === id));
            },
            reject: (reason) => reject(new Error(reason)),
          };
        });
      case "stop_project":
        await stopGate;
        states[id] = "stopped";
        return status(id);
      case "start_project":
        states[id] = "running";
        return status(id);
      default:
        return null;
    }
  });
});
afterEach(cleanup);

const card = (id: string) => screen.getByRole("article", { name: NAMES[id] });
const button = (id: string, name: string | RegExp) =>
  within(card(id)).getByRole<HTMLButtonElement>("button", { name });
const click = (id: string, name: string | RegExp) =>
  fireEvent.click(button(id, name));
const settle = (work: () => void) => act(async () => work());

async function open(
  props: Partial<Parameters<typeof CreationPanel>[0]> = {},
): Promise<void> {
  render(<CreationPanel runtimeReady={true} page="live" {...props} />);
  await waitFor(() => expect(button("a", "Stop").disabled).toBe(false));
}

describe("update queue", () => {
  it("runs queued updates one at a time, in order", async () => {
    let catalog: PocketCatalog | undefined;
    await open({ onCatalogChange: (value) => (catalog = value) });
    click("a", "Update");
    click("b", "Update");
    click("c", "Update");

    expect(built()).toEqual(["a"]);
    within(card("b")).getByText("Queued · waiting for Alpha to finish");
    within(card("c")).getByText("Queued · waiting for Bravo to finish");
    expect(catalog?.queuedProjectIds).toEqual(["b", "c"]);

    await settle(() => builds.a.resolve());
    await waitFor(() => expect(built()).toEqual(["a", "b"]));
    within(card("c")).getByText("Queued · waiting for Bravo to finish");
    await settle(() => builds.b.resolve());
    await waitFor(() => expect(built()).toEqual(["a", "b", "c"]));
    await settle(() => builds.c.resolve());
    await waitFor(() => expect(catalog?.buildingProjectId).toBeNull());
    expect(catalog?.queuedProjectIds).toBeUndefined();
    expect(built()).toEqual(["a", "b", "c"]);
  });

  it("carries on after a failure and keeps the error on its card", async () => {
    await open();
    click("a", "Update");
    click("b", "Update");
    await settle(() => builds.a.reject("disk full"));
    await waitFor(() => expect(built()).toEqual(["a", "b"]));
    expect(card("a").textContent).toContain("disk full");
    expect(card("b").textContent).not.toContain("disk full");

    // Retrying queues it again and clears the old error.
    click("a", "Retry update");
    within(card("a")).getByText("Queued · waiting for Bravo to finish");
    expect(card("a").textContent).not.toContain("disk full");
  });

  it("cancels a queued update", async () => {
    await open();
    click("a", "Update");
    click("b", "Update");
    click("b", "Cancel queued update for Bravo");
    expect(button("b", "Update").disabled).toBe(false);
    await settle(() => builds.a.resolve());
    await waitFor(() => expect(button("c", "Update").disabled).toBe(false));
    expect(built()).toEqual(["a"]);
  });

  it("skips a queued Pocket that was deleted or is already up to date", async () => {
    await open();
    click("a", "Update");
    click("b", "Update");
    click("c", "Update");
    store = [store[0], pocket("c", { unsyncedChanges: false })];
    await settle(() => builds.a.resolve());
    await waitFor(() => expect(screen.queryByText(/^Queued/)).toBeNull());
    expect(built()).toEqual(["a"]);
    expect(screen.queryByRole("article", { name: "Bravo" })).toBeNull();
  });

  it("cancels an update whose turn has just come", async () => {
    await open();
    click("a", "Update");
    click("b", "Update");
    click("c", "Update");
    let release!: () => void;
    const gate = new Promise<void>((resolve) => (release = resolve));
    let listsAfterBuild = 0;
    const respond = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation(async (cmd, args) => {
      // The first list belongs to Alpha's finished update. The second is the
      // queue checking Bravo before it starts.
      if (cmd === "list_projects" && ++listsAfterBuild === 2) await gate;
      return respond(cmd, args);
    });
    await settle(() => builds.a.resolve());
    await waitFor(() => expect(listsAfterBuild).toBe(2));
    click("b", "Cancel queued update for Bravo");
    await settle(() => release());
    await waitFor(() => expect(built()).toEqual(["a", "c"]));
  });

  it("skips a queued Pocket that can no longer be updated", async () => {
    await open();
    click("a", "Update");
    click("b", "Update");
    click("c", "Update");
    store = [store[0], pocket("b", { readyToBuild: false }), store[2]];
    await settle(() => builds.a.resolve());
    await waitFor(() => expect(built()).toEqual(["a", "c"]));
  });

  it("waits while the container engine is unavailable", async () => {
    const view = render(<CreationPanel runtimeReady={true} page="live" />);
    await waitFor(() => expect(button("a", "Stop").disabled).toBe(false));
    click("a", "Update");
    click("b", "Update");
    view.rerender(<CreationPanel runtimeReady={false} page="live" />);
    await settle(() => builds.a.resolve());
    await waitFor(() => within(card("b")).getByText("Queued"));
    expect(built()).toEqual(["a"]);
    view.rerender(<CreationPanel runtimeReady={true} page="live" />);
    await waitFor(() => expect(built()).toEqual(["a", "b"]));
  });

  it("waits while the next Pocket is still stopping", async () => {
    await open();
    click("a", "Update");
    click("b", "Update");
    let release!: () => void;
    stopGate = new Promise((resolve) => (release = resolve));
    click("b", "Stop");
    await settle(() => builds.a.resolve());
    expect(built()).toEqual(["a"]);
    await settle(() => release());
    await waitFor(() => expect(built()).toEqual(["a", "b"]));
  });
});

describe("actions during an update", () => {
  it("keeps Open and Stop working on other Pockets", async () => {
    await open();
    click("a", "Update");
    expect(
      within(card("a")).queryByRole("button", { name: "Stop" }),
    ).toBeNull();
    expect(button("b", "Visit").disabled).toBe(false);
    click("b", "Stop");
    await waitFor(() => expect(states.b).toBe("stopped"));
    expect(built()).toEqual(["a"]);
  });

  it("does not lose another Pocket's status when the update settles", async () => {
    await open();
    click("a", "Update");
    click("b", "Visit");
    await settle(() => builds.a.resolve());
    await waitFor(() => {
      expect(button("a", "Stop").disabled).toBe(false);
      expect(button("b", "Stop").disabled).toBe(false);
    });
    expect(screen.queryByText("Checking…")).toBeNull();
  });

  it("opens a new Pocket only after another one's Stop finishes", async () => {
    store = [pocket("a", { phase: "draft", builtImageId: null }), pocket("b")];
    const view = render(<CreationPanel runtimeReady={true} page="drafts" />);
    await waitFor(() =>
      expect(button("a", "Build and start").disabled).toBe(false),
    );
    click("a", "Build and start");
    view.rerender(<CreationPanel runtimeReady={true} page="live" />);
    let release!: () => void;
    stopGate = new Promise((resolve) => (release = resolve));
    // Bravo's status loads with the Live page, and a click on a disabled
    // button is silently ignored.
    await waitFor(() => expect(button("b", "Stop").disabled).toBe(false));
    click("b", "Stop");
    await settle(() => builds.a.resolve());
    const started = () =>
      invokeMock.mock.calls.some(([cmd]) => cmd === "start_project");
    expect(started()).toBe(false);
    await settle(() => release());
    await waitFor(() => expect(started()).toBe(true));
  });

  it("says why Delete is unavailable", async () => {
    await open();
    click("a", "Update");
    click("b", "More actions");
    const menu = within(card("b"));
    expect(
      menu.getByRole<HTMLButtonElement>("menuitem", { name: "Delete pocket…" })
        .disabled,
    ).toBe(true);
    menu.getByText("Available when Alpha finishes updating");
  });
});
