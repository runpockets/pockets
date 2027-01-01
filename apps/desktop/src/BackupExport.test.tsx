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
import CreationPanel, { type Project } from "./CreationPanel";
import { invoke } from "./api";

vi.mock("./api", () => ({ invoke: vi.fn(), listen: vi.fn() }));
const invokeMock = vi.mocked(invoke);

const NAMES: Record<string, string> = { a: "Alpha", b: "Bravo" };

function pocket(id: string) {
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
  } as unknown as Project;
}

let states: Record<string, "running" | "stopped">;
let exports: Record<
  string,
  { resolve: (name: string | null) => void; reject: (reason: string) => void }
>;
let host: HTMLElement;

beforeEach(() => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  states = { a: "running", b: "running" };
  exports = {};
  host = document.createElement("div");
  document.body.appendChild(host);
  invokeMock.mockReset();
  invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
    const id = (args as { id?: string } | undefined)?.id ?? "";
    switch (cmd) {
      case "list_projects":
        return [pocket("a"), pocket("b")];
      case "project_status":
        return {
          state: states[id],
          url: states[id] === "running" ? "http://127.0.0.1:3000" : null,
          message: "",
          ready: states[id] === "running",
        };
      case "export_project_data":
        return new Promise((resolve, reject) => {
          exports[id] = {
            resolve,
            reject: (reason) => reject(new Error(reason)),
          };
        });
      case "build_project":
      case "stop_project":
        return new Promise(() => {});
      default:
        return null;
    }
  });
});
afterEach(() => {
  cleanup();
  host.remove();
  vi.useRealTimers();
});

const panel = (id: string, runtimeReady = true) => (
  <CreationPanel
    runtimeReady={runtimeReady}
    page="live"
    workspace={{ project: pocket(id), host }}
  />
);
const card = (id: string) => screen.getByRole("article", { name: NAMES[id] });
const group = (id: string) =>
  card(id).closest("[data-live-group]")!.getAttribute("data-live-group");
const data = () => within(host).getByText("Data").closest("details")!;
const button = (scope: HTMLElement, name: string) =>
  within(scope).getByRole<HTMLButtonElement>("button", { name });
const settle = (work: () => void) => act(async () => work());

async function open(id = "a") {
  const view = render(panel(id));
  data().open = true;
  fireEvent(data(), new Event("toggle"));
  await waitFor(() =>
    expect(button(data(), "Export backup…").disabled).toBe(false),
  );
  await waitFor(() => expect(group(id)).toBe(states[id]));
  return view;
}

function startExport() {
  fireEvent.click(button(data(), "Export backup…"));
  const confirm = screen.queryByRole("button", { name: "Stop and export" });
  if (confirm) fireEvent.click(confirm);
}

describe("backup export", () => {
  it("shows progress and elapsed time on the card and in Data", async () => {
    await open();
    startExport();
    for (const place of [card("a"), data()]) {
      within(place).getByText("Backing up…");
      within(place).getByText("0s");
    }
    within(card("a")).getByText("Offline while data is copied");
    expect(
      within(card("a")).queryByRole("button", { name: /Update/ }),
    ).toBeNull();
    expect(data().textContent).toContain(
      "This Pocket is offline while its data is copied, then starts again.",
    );
    expect(within(card("b")).queryByText("Backing up…")).toBeNull();

    await act(async () => vi.advanceTimersByTimeAsync(65_000));
    for (const place of [card("a"), data()]) {
      within(place).getByText(/^1m \ds$/);
    }
  });

  it("does not call an already stopped Pocket offline", async () => {
    states.a = "stopped";
    await open();
    startExport();
    within(card("a")).getByText("Backing up…");
    expect(card("a").textContent).not.toContain("Offline");
    expect(data().textContent).not.toContain("offline");
    expect(data().textContent).toContain("Keep Pockets open");
  });

  it("keeps the card in place and reads the status again afterwards", async () => {
    await open();
    startExport();
    states.a = "stopped";
    // Returning to the window reads every status, mid-copy included.
    fireEvent(window, new Event("focus"));
    await act(async () => vi.advanceTimersByTimeAsync(1_000));
    expect(group("a")).toBe("running");

    states.a = "running";
    await settle(() => exports.a.resolve("alpha.tar"));
    await waitFor(() =>
      expect(within(card("a")).queryByText("Backing up…")).toBeNull(),
    );
    expect(group("a")).toBe("running");
  });

  it("keeps each finished backup's file name until it is dismissed", async () => {
    const view = await open();
    startExport();
    await settle(() => exports.a.resolve("alpha.tar"));
    await waitFor(() =>
      expect(button(data(), "Export backup…").disabled).toBe(false),
    );
    view.rerender(panel("b"));
    await waitFor(() => button(data(), "Export backup…"));
    startExport();
    await settle(() => exports.b.resolve("bravo.tar"));
    await act(async () => vi.advanceTimersByTimeAsync(60_000));

    within(card("a")).getByText("Backup saved to alpha.tar.");
    within(card("b")).getByText("Backup saved to bravo.tar.");
    within(data()).getByText("Backup saved to bravo.tar.");

    fireEvent.click(button(card("b"), "Dismiss"));
    expect(screen.queryByText("Backup saved to bravo.tar.")).toBeNull();
    within(card("a")).getByText("Backup saved to alpha.tar.");
  });

  it("shows a failed backup on the card", async () => {
    await open();
    startExport();
    await settle(() => exports.a.reject("Not enough disk space."));
    await act(async () => vi.advanceTimersByTimeAsync(60_000));
    within(card("a")).getByText("Not enough disk space.");
    within(data()).getByText("Not enough disk space.");
  });

  it("clears a cancelled backup's note by itself", async () => {
    await open();
    startExport();
    fireEvent.click(button(data(), "Cancel export"));
    within(card("a")).getByText("Cancelling backup…");
    await settle(() => exports.a.resolve(null));
    within(data()).getByText("Backup export cancelled.");
    expect(card("a").textContent).not.toContain("cancelled");
    await act(async () => vi.advanceTimersByTimeAsync(13_000));
    expect(screen.queryByText("Backup export cancelled.")).toBeNull();
  });

  it("says beside the buttons why they are off", async () => {
    const view = await open();
    const reason = () =>
      data().querySelector(".creation-data-reason")?.textContent ?? null;
    expect(reason()).toBeNull();

    view.rerender(panel("a", false));
    expect(reason()).toBe("Available when the container runtime is ready.");
    view.rerender(panel("a"));

    await waitFor(() => expect(button(card("b"), "Stop").disabled).toBe(false));
    fireEvent.click(button(card("b"), "Stop"));
    expect(button(data(), "Export backup…").disabled).toBe(true);
    expect(reason()).toBe("Available when Bravo finishes stopping.");
  });

  it("names the Pocket whose update is holding backups", async () => {
    await open();
    fireEvent.click(button(card("b"), "Update"));
    expect(button(data(), "Export backup…").disabled).toBe(true);
    expect(data().querySelector(".creation-data-reason")?.textContent).toBe(
      "Available when Bravo finishes updating.",
    );
  });
});
