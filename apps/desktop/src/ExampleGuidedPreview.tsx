import { useEffect, useRef, useState } from "react";
import { IconCheck } from "./Icons";
import "./ExampleGuidedPreview.css";

export type GuidedPreviewPhase = "waiting_for_start" | "active";

type WalkthroughStage =
  | "r1_pointer_enter"
  | "r1_paste"
  | "r1_typing"
  | "r1_ready_to_send"
  | "r1_sending"
  | "r1_building_todo"
  | "r1_todo_ready"
  | "r2_typing"
  | "r2_ready_to_send"
  | "r2_sending"
  | "r2_updating_todo"
  | "complete";

interface DemoTodo {
  id: string;
  text: string;
  done: boolean;
}

const ROUND1_TYPED_TEXT = "create me a todo list pocket";
const ROUND2_TYPED_TEXT =
  "Redesign it with a bright light theme, an indigo gradient header banner, a dark/light toggle, and a completion progress bar";

const INITIAL_DEMO_TODOS: DemoTodo[] = [
  { id: "demo-1", text: "Explore your new Todo List Pocket", done: true },
  { id: "demo-2", text: "Add a personal task below", done: false },
  { id: "demo-3", text: "Click Build & start to install locally", done: false },
];

function PointerCursor({
  position,
  clicking,
  hidden,
}: {
  position: "idle" | "input" | "send";
  clicking: boolean;
  hidden: boolean;
}) {
  return (
    <div
      className={`guided-pointer guided-pointer--${position}${clicking ? " is-clicking" : ""}${hidden ? " is-hidden" : ""}`}
      aria-hidden="true"
    >
      {clicking && <span className="guided-pointer-ripple" />}
      <svg
        width="20"
        height="22"
        viewBox="0 0 20 22"
        fill="none"
        xmlns="http://www.w3.org/2000/svg"
      >
        <path
          d="M2 1.5L17.5 11.2L10.6 12.7L7.3 19.8L2 1.5Z"
          fill="#ffffff"
          stroke="#111111"
          strokeWidth="1.6"
          strokeLinejoin="round"
        />
      </svg>
    </div>
  );
}

export default function ExampleGuidedPreview({
  projectName,
  phase,
  starterPrompt,
  onFinish,
}: {
  projectName: string;
  phase: GuidedPreviewPhase;
  starterPrompt: string;
  onFinish: () => void;
}) {
  const [stage, setStage] = useState<WalkthroughStage>("r1_pointer_enter");
  const [typedCount, setTypedCount] = useState(0);
  const [sendingStep, setSendingStep] = useState(0);
  const [todoBuildStep, setTodoBuildStep] = useState(0);
  const [todoUpgradeStep, setTodoUpgradeStep] = useState(0);
  const [todos, setTodos] = useState<DemoTodo[]>(INITIAL_DEMO_TODOS);
  const [newTaskText, setNewTaskText] = useState("");
  const [todoTheme, setTodoTheme] = useState<"dark" | "light">("light");
  const [userPointerOver, setUserPointerOver] = useState(false);
  const transcriptRef = useRef<HTMLDivElement | null>(null);

  // Reset stage whenever we enter the active walkthrough.
  useEffect(() => {
    if (phase === "active") {
      setStage("r1_pointer_enter");
      setTypedCount(0);
      setSendingStep(0);
      setTodoBuildStep(0);
      setTodoUpgradeStep(0);
      setTodos(INITIAL_DEMO_TODOS);
      setTodoTheme("light");
      setNewTaskText("");
    }
  }, [phase]);

  // Keep the claudex transcript scrolled to the latest output line.
  useEffect(() => {
    const el = transcriptRef.current;
    if (el) {
      el.scrollTop = el.scrollHeight;
    }
  }, [phase, stage, sendingStep]);

  // Stage progression timers.
  useEffect(() => {
    if (phase !== "active") return;
    const timers: number[] = [];
    const intervals: number[] = [];
    const after = (ms: number, fn: () => void) => {
      timers.push(window.setTimeout(fn, ms));
    };

    if (stage === "r1_pointer_enter") {
      after(560, () => setStage("r1_paste"));
    } else if (stage === "r1_paste") {
      after(620, () => {
        setTypedCount(0);
        setStage("r1_typing");
      });
    } else if (stage === "r1_typing") {
      let next = 0;
      const id = window.setInterval(() => {
        next += 1;
        setTypedCount(next);
        if (next >= ROUND1_TYPED_TEXT.length) {
          window.clearInterval(id);
          after(300, () => setStage("r1_ready_to_send"));
        }
      }, 30);
      intervals.push(id);
    } else if (stage === "r1_sending") {
      after(700, () => setSendingStep(1));
      after(1450, () => setSendingStep(2));
      after(2150, () => setSendingStep(3));
      after(2650, () => {
        setTodoBuildStep(0);
        setStage("r1_building_todo");
      });
    } else if (stage === "r1_building_todo") {
      after(160, () => setTodoBuildStep(1));
      after(520, () => setTodoBuildStep(2));
      after(880, () => setTodoBuildStep(3));
      after(1260, () => setTodoBuildStep(4));
      after(1700, () => setStage("r1_todo_ready"));
    } else if (stage === "r2_typing") {
      let next = 0;
      const id = window.setInterval(() => {
        next += 1;
        setTypedCount(next);
        if (next >= ROUND2_TYPED_TEXT.length) {
          window.clearInterval(id);
          after(300, () => setStage("r2_ready_to_send"));
        }
      }, 24);
      intervals.push(id);
    } else if (stage === "r2_sending") {
      after(750, () => setSendingStep(1));
      after(1550, () => setSendingStep(2));
      after(2450, () => {
        setTodoUpgradeStep(0);
        setStage("r2_updating_todo");
      });
    } else if (stage === "r2_updating_todo") {
      after(360, () => setTodoUpgradeStep(1));
      after(860, () => setTodoUpgradeStep(2));
      after(1360, () => setTodoUpgradeStep(3));
      after(1780, () => setStage("complete"));
    }

    return () => {
      for (const id of timers) window.clearTimeout(id);
      for (const id of intervals) window.clearInterval(id);
    };
  }, [phase, stage]);

  if (phase === "waiting_for_start") {
    return (
      <div className="guided-preview guided-preview--waiting">
        <div className="guided-waiting-card">
          <span className="guided-eyebrow">Guided example · Step 1 of 3</span>
          <h3 className="guided-waiting-title">Start the guided example</h3>
          <p className="guided-waiting-body">
            Click <strong>Start walkthrough</strong> in the workspace on the
            left. We&rsquo;ll open <strong>claudex</strong> here and show how a
            mock coding tool turns your prompt into a live Pocket.
          </p>
        </div>
      </div>
    );
  }

  const isRound1Harness =
    stage === "r1_pointer_enter" ||
    stage === "r1_paste" ||
    stage === "r1_typing" ||
    stage === "r1_ready_to_send" ||
    stage === "r1_sending";
  const isRound2Harness =
    stage === "r2_typing" ||
    stage === "r2_ready_to_send" ||
    stage === "r2_sending";
  const harnessVisible = isRound1Harness || isRound2Harness;

  const isTodoStage =
    stage === "r1_building_todo" ||
    stage === "r1_todo_ready" ||
    stage === "r2_updating_todo" ||
    stage === "complete";

  const pastedVisible =
    stage === "r1_paste" ||
    stage === "r1_typing" ||
    stage === "r1_ready_to_send";
  const round1TypedSlice =
    stage === "r1_typing"
      ? ROUND1_TYPED_TEXT.slice(0, typedCount)
      : stage === "r1_ready_to_send"
        ? ROUND1_TYPED_TEXT
        : "";
  const round2TypedSlice =
    stage === "r2_typing"
      ? ROUND2_TYPED_TEXT.slice(0, typedCount)
      : stage === "r2_ready_to_send"
        ? ROUND2_TYPED_TEXT
        : "";

  const pointerPos: "idle" | "input" | "send" =
    stage === "r1_pointer_enter"
      ? "idle"
      : stage === "r1_paste" || stage === "r1_typing" || stage === "r2_typing"
        ? "input"
        : "send";
  const pointerClicking = stage === "r1_paste";

  const canClickSend =
    stage === "r1_ready_to_send" || stage === "r2_ready_to_send";

  const styledThemeActive = todoUpgradeStep >= 1 || stage === "complete";
  const toggleActive = todoUpgradeStep >= 2 || stage === "complete";
  const counterActive = todoUpgradeStep >= 3 || stage === "complete";

  const doneCount = todos.filter((item) => item.done).length;
  const totalCount = todos.length;
  const pct = totalCount === 0 ? 0 : Math.round((doneCount / totalCount) * 100);

  const buildTicker =
    stage === "r1_building_todo"
      ? todoBuildStep <= 1
        ? "Scaffolding layout & background…"
        : todoBuildStep === 2
          ? "Adding header component…"
          : todoBuildStep === 3
            ? "Adding task input composer…"
            : "Rendering saved tasks from /data…"
      : stage === "r2_updating_todo"
        ? todoUpgradeStep === 0
          ? "Hot-reloading edits from claudex…"
          : todoUpgradeStep === 1
            ? "Applying bright light theme & indigo gradient banner…"
            : todoUpgradeStep === 2
              ? "Adding dark / light mode toggle…"
              : "Adding completion progress bar…"
        : "Live preview ready";

  function handleSend() {
    if (stage === "r1_ready_to_send") {
      setSendingStep(0);
      setStage("r1_sending");
    } else if (stage === "r2_ready_to_send") {
      setSendingStep(0);
      setStage("r2_sending");
    }
  }

  function handleContinueToRound2() {
    setTypedCount(0);
    setStage("r2_typing");
  }

  function handleReplay() {
    setStage("r1_pointer_enter");
    setTypedCount(0);
    setSendingStep(0);
    setTodoBuildStep(0);
    setTodoUpgradeStep(0);
    setTodos(INITIAL_DEMO_TODOS);
    setTodoTheme("light");
    setNewTaskText("");
  }

  function handleAddDemoTodo(event: React.FormEvent) {
    event.preventDefault();
    const trimmed = newTaskText.trim();
    if (!trimmed) return;
    setTodos((prev) => [
      ...prev,
      { id: `demo-${Date.now()}`, text: trimmed, done: false },
    ]);
    setNewTaskText("");
  }

  function toggleDemoTodo(id: string) {
    setTodos((prev) =>
      prev.map((item) =>
        item.id === id ? { ...item, done: !item.done } : item,
      ),
    );
  }

  return (
    <div
      className="guided-preview"
      data-stage={stage}
      aria-label="Guided example preview walkthrough"
      onMouseEnter={() => setUserPointerOver(true)}
      onMouseLeave={() => setUserPointerOver(false)}
    >
      <div className="guided-stage">
        {/* Underlying live Todo List Pocket preview layer */}
        <div
          className={`guided-todo-layer${isTodoStage ? " is-visible" : ""}${styledThemeActive ? " is-styled" : ""}`}
          data-todo-theme={styledThemeActive ? todoTheme : "dark"}
          aria-hidden={!isTodoStage}
        >
          <div className="guided-todo-ticker" role="status" aria-live="polite">
            <span
              className={`guided-ticker-dot${
                stage === "r1_building_todo" || stage === "r2_updating_todo"
                  ? " is-busy"
                  : ""
              }`}
            />
            <span>{buildTicker}</span>
          </div>

          <div
            className={`guided-todo-surface${
              todoBuildStep >= 1 || stage !== "r1_building_todo" ? " is-in" : ""
            }`}
          >
            <div className="guided-todo-card">
              <header
                className={`guided-todo-header${
                  todoBuildStep >= 2 || stage !== "r1_building_todo"
                    ? " is-in"
                    : ""
                }`}
              >
                <div className="guided-todo-heading-wrap">
                  {styledThemeActive && (
                    <span className="guided-todo-kicker">Personal Tasks</span>
                  )}
                  <h3 className="guided-todo-title">{projectName}</h3>
                </div>
                {toggleActive && (
                  <button
                    type="button"
                    className="guided-todo-theme-toggle"
                    onClick={() =>
                      setTodoTheme((t) => (t === "dark" ? "light" : "dark"))
                    }
                  >
                    {todoTheme === "dark" ? "Light mode" : "Dark mode"}
                  </button>
                )}
              </header>

              <div className="guided-todo-body">
                {counterActive && (
                  <div className="guided-todo-progress" aria-live="polite">
                    <div className="guided-todo-progress-meta">
                      <span className="guided-todo-progress-count">
                        {doneCount} of {totalCount} completed
                      </span>
                      <span className="guided-todo-progress-pct">{pct}%</span>
                    </div>
                    <div className="guided-todo-progress-track">
                      <div
                        className="guided-todo-progress-fill"
                        style={{ width: `${pct}%` }}
                      />
                    </div>
                  </div>
                )}

                <form
                  className={`guided-todo-form${
                    todoBuildStep >= 3 || stage !== "r1_building_todo"
                      ? " is-in"
                      : ""
                  }`}
                  onSubmit={handleAddDemoTodo}
                >
                  <input
                    type="text"
                    value={newTaskText}
                    onChange={(event) => setNewTaskText(event.target.value)}
                    placeholder="Add a new task…"
                    aria-label="Add a new task"
                    tabIndex={isTodoStage ? 0 : -1}
                  />
                  <button
                    type="submit"
                    className="guided-todo-add"
                    tabIndex={isTodoStage ? 0 : -1}
                  >
                    Add
                  </button>
                </form>

                <ul
                  className={`guided-todo-list${
                    todoBuildStep >= 4 || stage !== "r1_building_todo"
                      ? " is-in"
                      : ""
                  }`}
                >
                  {todos.map((item, idx) => (
                    <li
                      key={item.id}
                      className={`guided-todo-item${item.done ? " is-done" : ""}`}
                      style={{ transitionDelay: `${idx * 90}ms` }}
                    >
                      <label>
                        <input
                          type="checkbox"
                          checked={item.done}
                          onChange={() => toggleDemoTodo(item.id)}
                          tabIndex={isTodoStage ? 0 : -1}
                        />
                        <span>{item.text}</span>
                      </label>
                    </li>
                  ))}
                </ul>
              </div>
            </div>
          </div>
        </div>

        {/* Sliding mock AI coding harness: claudex */}
        <div
          className={`guided-harness-layer${harnessVisible ? " is-open" : " is-slid-away"}`}
          aria-hidden={!harnessVisible}
        >
          <div className="claudex-window">
            <div className="claudex-header">
              <div className="claudex-brand">
                <span className="claudex-name">claudex</span>
              </div>
              <span className="claudex-workspace">~/my-todo-list</span>
            </div>

            <div className="claudex-transcript" ref={transcriptRef}>
              <div className="claudex-system-note">
                Connected to <code>my-todo-list</code> · Starter instructions
                detected (<code>AGENTS.md</code>, <code>POCKETS.md</code>)
              </div>

              {(stage === "r1_sending" || isRound2Harness) && (
                <>
                  <div className="claudex-msg claudex-msg--user">
                    <span className="claudex-prompt-chip">
                      Starter prompt pasted
                    </span>{" "}
                    {ROUND1_TYPED_TEXT}
                  </div>
                  <div className="claudex-msg claudex-msg--assistant">
                    {stage === "r1_sending" ? (
                      <ul className="claudex-steps">
                        <li
                          className={
                            sendingStep >= 1
                              ? "claudex-step is-done"
                              : "claudex-step is-active"
                          }
                        >
                          {sendingStep >= 1 ? (
                            <>
                              <IconCheck size={12} />
                              <span>
                                Read <code>AGENTS.md</code> and{" "}
                                <code>POCKETS.md</code>
                              </span>
                            </>
                          ) : (
                            <>
                              <span className="claudex-step-dot" />
                              <span>
                                Reading <code>AGENTS.md</code> and{" "}
                                <code>POCKETS.md</code>…
                              </span>
                            </>
                          )}
                        </li>
                        {sendingStep >= 1 && (
                          <li
                            className={
                              sendingStep >= 2
                                ? "claudex-step is-done"
                                : "claudex-step is-active"
                            }
                          >
                            {sendingStep >= 2 ? (
                              <>
                                <IconCheck size={12} />
                                <span>
                                  Wrote <code>server.js</code> and{" "}
                                  <code>/data/todos.json</code> store
                                </span>
                              </>
                            ) : (
                              <>
                                <span className="claudex-step-dot" />
                                <span>
                                  Writing <code>server.js</code> with{" "}
                                  <code>/health</code> and{" "}
                                  <code>/api/todos</code>…
                                </span>
                              </>
                            )}
                          </li>
                        )}
                        {sendingStep >= 2 && (
                          <li
                            className={
                              sendingStep >= 3
                                ? "claudex-step is-done"
                                : "claudex-step is-active"
                            }
                          >
                            {sendingStep >= 3 ? (
                              <>
                                <IconCheck size={12} />
                                <span>
                                  Tests passed — opening Live Preview…
                                </span>
                              </>
                            ) : (
                              <>
                                <span className="claudex-step-dot" />
                                <span>
                                  Running <code>npm test</code>…
                                </span>
                              </>
                            )}
                          </li>
                        )}
                      </ul>
                    ) : (
                      <span className="claudex-done-line">
                        <IconCheck size={13} />
                        Created <strong>My todo list</strong> in{" "}
                        <code>server.js</code> with <code>/health</code> and
                        persistent <code>/data</code> storage.
                      </span>
                    )}
                  </div>
                </>
              )}

              {stage === "r2_sending" && (
                <>
                  <div className="claudex-msg claudex-msg--user">
                    {ROUND2_TYPED_TEXT}
                  </div>
                  <div className="claudex-msg claudex-msg--assistant">
                    <ul className="claudex-steps">
                      <li
                        className={
                          sendingStep >= 1
                            ? "claudex-step is-done"
                            : "claudex-step is-active"
                        }
                      >
                        {sendingStep >= 1 ? (
                          <>
                            <IconCheck size={12} />
                            <span>
                              Redesigned <code>server.js</code> with bright
                              light theme &amp; indigo gradient banner
                            </span>
                          </>
                        ) : (
                          <>
                            <span className="claudex-step-dot" />
                            <span>
                              Redesigning layout &amp; gradient banner in{" "}
                              <code>server.js</code>…
                            </span>
                          </>
                        )}
                      </li>
                      {sendingStep >= 1 && (
                        <li
                          className={
                            sendingStep >= 2
                              ? "claudex-step is-done"
                              : "claudex-step is-active"
                          }
                        >
                          {sendingStep >= 2 ? (
                            <>
                              <IconCheck size={12} />
                              <span>
                                Added dark/light toggle &amp; completion counter
                                — reloading Live Preview…
                              </span>
                            </>
                          ) : (
                            <>
                              <span className="claudex-step-dot" />
                              <span>
                                Adding dark/light toggle and completion counter…
                              </span>
                            </>
                          )}
                        </li>
                      )}
                    </ul>
                  </div>
                </>
              )}
            </div>

            <div className="claudex-composer-wrap">
              <div
                className={`claudex-composer${
                  stage === "r1_paste" ||
                  stage === "r1_typing" ||
                  stage === "r2_typing"
                    ? " is-focused"
                    : ""
                }`}
              >
                {stage === "r1_paste" && (
                  <span className="claudex-paste-badge">⌘V Pasted prompt</span>
                )}
                <div
                  className={`claudex-input${
                    pastedVisible ? "" : " is-compact"
                  }`}
                  role="textbox"
                  aria-label="claudex prompt input"
                  aria-readonly="true"
                >
                  {isRound1Harness ? (
                    pastedVisible ? (
                      <>
                        <span className="claudex-pasted-text">
                          {starterPrompt}
                        </span>
                        <span className="claudex-typed-text">
                          {round1TypedSlice}
                        </span>
                        {stage === "r1_typing" && (
                          <span className="claudex-caret" aria-hidden="true" />
                        )}
                      </>
                    ) : (
                      <span className="claudex-placeholder">
                        Paste your Pockets prompt or ask claudex to build…
                      </span>
                    )
                  ) : stage === "r2_typing" || stage === "r2_ready_to_send" ? (
                    <>
                      <span className="claudex-typed-text">
                        {round2TypedSlice}
                      </span>
                      {stage === "r2_typing" && (
                        <span className="claudex-caret" aria-hidden="true" />
                      )}
                    </>
                  ) : (
                    <span className="claudex-placeholder">
                      Ask claudex for a follow-up change…
                    </span>
                  )}
                </div>

                <div className="claudex-composer-footer">
                  <span className="claudex-hint">
                    {stage === "r1_ready_to_send"
                      ? "Prompt ready — click Send to build your Pocket"
                      : stage === "r2_ready_to_send"
                        ? "Follow-up ready — click Send to apply changes"
                        : stage === "r2_typing"
                          ? "Typing a live follow-up change…"
                          : "Mock AI coding harness"}
                  </span>
                  <button
                    type="button"
                    className={`claudex-send-btn${
                      canClickSend ? " is-highlighted" : ""
                    }`}
                    disabled={!canClickSend}
                    onClick={handleSend}
                    tabIndex={harnessVisible ? 0 : -1}
                  >
                    {stage === "r1_sending" || stage === "r2_sending"
                      ? "Sending…"
                      : "Send"}
                  </button>
                </div>
              </div>

              {harnessVisible &&
                stage !== "r1_sending" &&
                stage !== "r2_sending" && (
                  <PointerCursor
                    position={pointerPos}
                    clicking={pointerClicking}
                    hidden={userPointerOver}
                  />
                )}
            </div>
          </div>
        </div>
      </div>

      {/* Bottom walkthrough bar for Continue / Finish controls */}
      {stage === "r1_todo_ready" && (
        <div className="guided-bar guided-bar--single">
          <button
            type="button"
            className="button-primary guided-bar-btn"
            onClick={handleContinueToRound2}
          >
            Continue
          </button>
        </div>
      )}

      {stage === "complete" && (
        <div className="guided-bar">
          <p className="guided-bar-copy">
            Your <strong>My todo list</strong> draft is ready in Pockets — start
            Live Preview or click <strong>Build &amp; start</strong> anytime.
          </p>
          <div className="guided-bar-actions">
            <button
              type="button"
              className="guided-bar-btn"
              onClick={handleReplay}
            >
              Replay
            </button>
            <button
              type="button"
              className="button-primary guided-bar-btn"
              onClick={onFinish}
            >
              Finish walkthrough
            </button>
          </div>
        </div>
      )}
    </div>
  );
}
