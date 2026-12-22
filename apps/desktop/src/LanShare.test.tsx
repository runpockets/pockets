import { afterEach, describe, expect, it, vi } from "vitest";
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import { invoke } from "./api";
import { LanShare, useLanShares } from "./LanShare";

vi.mock("./api", () => ({ invoke: vi.fn() }));
const call = vi.mocked(invoke);
const network = { name: "en0", ip: "172.20.10.3", prefix: 28 };
const settings = { network, port: 25565 };

function Panel({ ready = true, minecraft = true }) {
  const lan = useLanShares(true, false);
  return (
    <LanShare
      lan={lan}
      id="game"
      minecraft={minecraft}
      ready={ready}
      busy={false}
      url="http://example.localhost:18806"
    />
  );
}
function open() {
  fireEvent.click(screen.getByText("LAN sharing"));
}

afterEach(() => {
  cleanup();
  call.mockReset();
  vi.unstubAllGlobals();
});

describe("LAN sharing", () => {
  it("requires a choice when more than one private address is available", async () => {
    call.mockImplementation(async (command) =>
      command === "lan_interfaces"
        ? [network, { name: "en1", ip: "192.168.1.5", prefix: 24 }]
        : {},
    );
    render(<Panel />);
    open();
    await screen.findByText("Choose an address");
    const approve = screen.getByText("Share on LAN") as HTMLButtonElement;
    expect(approve.disabled).toBe(true);
    fireEvent.change(screen.getByLabelText("Local address"), {
      target: { value: "1" },
    });
    expect(approve.disabled).toBe(false);
  });

  it("only starts on approval, copies separate web and game addresses and revokes even when the runtime is offline", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    vi.stubGlobal("navigator", { clipboard: { writeText } });
    let shared = false;
    call.mockImplementation(async (command, args) => {
      if (command === "lan_interfaces") return [network];
      if (command === "set_project_lan") shared = args?.settings !== null;
      if (command === "list_lan_shares" || command === "set_project_lan")
        return shared
          ? { game: { settings, active: true, message: null } }
          : {};
      throw new Error(command);
    });
    const panel = render(<Panel />);
    open();
    await screen.findByText("172.20.10.3/28 · en0");
    expect(call.mock.calls.some(([name]) => name === "set_project_lan")).toBe(
      false,
    );
    const input = screen.getByLabelText("TCP port") as HTMLInputElement;
    expect(input.value).toBe("25565");
    fireEvent.change(input, { target: { value: "80" } });
    expect(
      (screen.getByText("Share on LAN") as HTMLButtonElement).disabled,
    ).toBe(true);
    fireEvent.change(input, { target: { value: "25565" } });
    fireEvent.click(screen.getByText("Share on LAN"));
    await screen.findByRole("img", { name: "Scan to open the LAN web page" });
    expect(call).toHaveBeenCalledWith("set_project_lan", {
      id: "game",
      settings,
    });
    fireEvent.click(screen.getByText("Copy web URL"));
    await waitFor(() =>
      expect(writeText).toHaveBeenCalledWith("http://172.20.10.3:25565"),
    );
    fireEvent.click(screen.getByText("Copy server address"));
    await waitFor(() =>
      expect(writeText).toHaveBeenCalledWith("172.20.10.3:25565"),
    );
    panel.rerender(<Panel ready={false} />);
    fireEvent.click(screen.getByText("Turn off LAN sharing"));
    await screen.findByText("Off");
    expect(call).toHaveBeenCalledWith("set_project_lan", {
      id: "game",
      settings: null,
    });
  });
  it("defaults to the installed address port and reports conflicts without claiming success", async () => {
    call.mockImplementation(async (command) => {
      if (command === "lan_interfaces") return [network];
      if (command === "set_project_lan") throw new Error("Port already in use");
      return {};
    });
    render(<Panel minecraft={false} />);
    open();
    await screen.findByText("172.20.10.3/28 · en0");
    expect((screen.getByLabelText("TCP port") as HTMLInputElement).value).toBe(
      "18806",
    );
    fireEvent.click(screen.getByText("Share on LAN"));
    expect((await screen.findByRole("alert")).textContent).toContain(
      "Port already in use",
    );
    expect(screen.queryByRole("img")).toBeNull();
  });
  it("shows a detected network change without advertising an inactive address", async () => {
    call.mockResolvedValue({
      game: { settings, active: false, message: "Network changed." },
    });
    render(<Panel />);
    await screen.findByText("Needs attention");
    open();
    await screen.findByText("Network changed.");
    expect(screen.queryByRole("img")).toBeNull();
    expect(screen.queryByText("Share on LAN")).toBeNull();
  });
});
