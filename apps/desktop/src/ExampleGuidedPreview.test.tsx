import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
} from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import ExampleGuidedPreview from "./ExampleGuidedPreview";

const STARTER_PROMPT =
  "Read AGENTS.md and POCKETS.md in this folder first. Here is what I want to build: ";

describe("ExampleGuidedPreview", () => {
  afterEach(() => {
    vi.useRealTimers();
    cleanup();
  });

  it("shows waiting instructions for starting the walkthrough without a skip button", () => {
    render(
      <ExampleGuidedPreview
        projectName="My todo list"
        phase="waiting_for_start"
        starterPrompt={STARTER_PROMPT}
        onFinish={vi.fn()}
      />,
    );

    expect(screen.getByText("Start the guided example")).toBeTruthy();
    expect(screen.getByText(/mock coding tool/i)).toBeTruthy();
    expect(
      screen.queryByRole("button", { name: /open claudex walkthrough/i }),
    ).toBeNull();
  });

  it("walks through claudex paste + typing, Send, Todo creation, Continue, manual round-2 Send, and Finish", () => {
    vi.useFakeTimers();
    const onFinish = vi.fn();
    const { container } = render(
      <ExampleGuidedPreview
        projectName="My todo list"
        phase="active"
        starterPrompt={STARTER_PROMPT}
        onFinish={onFinish}
      />,
    );

    // Mock harness 'claudex' is open without the 'cx' badge or 'claude × codex' tagline; Send starts disabled.
    expect(screen.getByText("claudex")).toBeTruthy();
    expect(screen.queryByText("cx")).toBeNull();
    expect(screen.queryByText(/claude × codex/i)).toBeNull();
    const sendButton = screen.getByRole("button", { name: "Send" });
    expect(sendButton.hasAttribute("disabled")).toBe(true);

    // Pointer moves to input and pastes the prompt.
    act(() => {
      vi.advanceTimersByTime(600);
    });
    expect(screen.getByText("⌘V Pasted prompt")).toBeTruthy();
    expect(
      screen.getByRole("textbox", { name: "claudex prompt input" }).textContent,
    ).toContain("Read AGENTS.md");

    // Transitions from paste -> typing -> ready to send.
    act(() => {
      vi.advanceTimersByTime(650);
    });
    act(() => {
      vi.advanceTimersByTime(1500);
    });
    expect(
      screen.getByRole("textbox", { name: "claudex prompt input" }).textContent,
    ).toContain("create me a todo list pocket");
    expect(
      screen.getByRole("button", { name: "Send" }).hasAttribute("disabled"),
    ).toBe(false);

    // User clicks Send -> claudex shows coding steps, then slides away and Todo List assembles piece by piece.
    const harnessLayer = container.querySelector(".guided-harness-layer");
    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    act(() => {
      vi.advanceTimersByTime(1500);
    });
    expect(harnessLayer?.classList.contains("is-open")).toBe(true);
    expect(screen.getByText(/Running/i)).toBeTruthy();

    act(() => {
      vi.advanceTimersByTime(1300);
    });
    act(() => {
      vi.advanceTimersByTime(1800);
    });

    expect(harnessLayer?.classList.contains("is-slid-away")).toBe(true);
    expect(screen.getByRole("heading", { name: "My todo list" })).toBeTruthy();
    expect(screen.getByText("Explore your new Todo List Pocket")).toBeTruthy();
    expect(
      screen.queryByText(/just appeared from your first prompt/i),
    ).toBeNull();

    // User clicks Continue -> claudex slides back, types round 2, and waits for manual Send.
    fireEvent.click(screen.getByRole("button", { name: "Continue" }));
    expect(harnessLayer?.classList.contains("is-open")).toBe(true);

    act(() => {
      vi.advanceTimersByTime(3800);
    });
    expect(harnessLayer?.classList.contains("is-open")).toBe(true);
    expect(
      screen.getByRole("textbox", { name: "claudex prompt input" }).textContent,
    ).toContain("indigo gradient header banner");
    const round2Send = screen.getByRole("button", { name: "Send" });
    expect(round2Send.hasAttribute("disabled")).toBe(false);

    // User clicks Send for round 2 -> claudex shows update steps, then slides away and updates the Todo List live.
    fireEvent.click(round2Send);
    act(() => {
      vi.advanceTimersByTime(900);
    });
    expect(harnessLayer?.classList.contains("is-open")).toBe(true);
    expect(screen.getByText(/Adding dark\/light toggle/i)).toBeTruthy();

    act(() => {
      vi.advanceTimersByTime(1700);
    });
    act(() => {
      vi.advanceTimersByTime(2000);
    });

    expect(harnessLayer?.classList.contains("is-slid-away")).toBe(true);
    const todoLayer = container.querySelector(".guided-todo-layer");
    expect(todoLayer?.classList.contains("is-styled")).toBe(true);
    expect(todoLayer?.getAttribute("data-todo-theme")).toBe("light");
    expect(screen.getByText("1 of 3 completed")).toBeTruthy();

    // Theme toggle works interactively in the finished preview (switches light -> dark).
    const themeToggle = screen.getByRole("button", { name: "Dark mode" });
    fireEvent.click(themeToggle);
    expect(todoLayer?.getAttribute("data-todo-theme")).toBe("dark");
    expect(screen.getByRole("button", { name: "Light mode" })).toBeTruthy();

    // Checking a second task updates the completion counter live.
    const checkboxes = screen.getAllByRole("checkbox") as HTMLInputElement[];
    fireEvent.click(checkboxes[1]);
    expect(screen.getByText("2 of 3 completed")).toBeTruthy();

    // Finish walkthrough notifies parent.
    fireEvent.click(screen.getByRole("button", { name: "Finish walkthrough" }));
    expect(onFinish).toHaveBeenCalledTimes(1);
  });

  it("hides the simulated cursor while the user's real cursor is over the preview panel", () => {
    const { container } = render(
      <ExampleGuidedPreview
        projectName="My todo list"
        phase="active"
        starterPrompt={STARTER_PROMPT}
        onFinish={vi.fn()}
      />,
    );

    const preview = container.querySelector(".guided-preview")!;
    const fakePointer = container.querySelector(".guided-pointer")!;
    expect(fakePointer.classList.contains("is-hidden")).toBe(false);

    fireEvent.mouseEnter(preview);
    expect(fakePointer.classList.contains("is-hidden")).toBe(true);

    fireEvent.mouseLeave(preview);
    expect(fakePointer.classList.contains("is-hidden")).toBe(false);
  });
});
