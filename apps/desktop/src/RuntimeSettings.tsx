import { useEffect, useRef, useState, type FormEvent } from "react";
import { invoke } from "./api";
import { Segmented } from "./Status";

type Environment = "preview" | "installed";
type Kind = "plain" | "secret";
type Variable =
  | { name: string; kind: "plain"; value: string }
  | {
      name: string;
      kind: "secret";
    };
type DeclaredVariable = {
  name: string;
  kind: Kind;
  purpose: string;
  required?: boolean;
  autoGenerate?: boolean;
};
type RuntimeSettingsSnapshot = {
  variables: Variable[];
  imageUpdatePending?: boolean;
  declared?: DeclaredVariable[];
  detected?: string[];
};
type Change =
  | { action: "set"; name: string; kind: Kind; value: string; replace: boolean }
  | { action: "remove"; name: string };
type Draft =
  | { mode: "add" }
  | { mode: "replace"; variable: Variable }
  | { mode: "setDeclared"; declared: DeclaredVariable }
  | { mode: "prefill"; name: string };
type SummaryCounts = {
  savedCount: number;
  totalCount: number;
  declaredCount: number;
  missingRequired: number;
};

type DirtyAction = "saved" | "removed";
type DirtyState = Partial<Record<Environment, DirtyAction>>;

function formatSummaryCount(summary: SummaryCounts): string {
  if (summary.savedCount === 0) return "None set";
  if (summary.declaredCount > 0) {
    return `${summary.savedCount} of ${summary.totalCount} set`;
  }
  return `${summary.savedCount} set`;
}

export default function RuntimeSettings({
  projectId,
  disabled,
  defaultEnvironment = "preview",
  showPreview = true,
  installedRunning = false,
  previewRunning = false,
  onRestartInstalled,
  onRestartPreview,
}: {
  projectId: string;
  disabled: boolean;
  defaultEnvironment?: Environment;
  showPreview?: boolean;
  installedRunning?: boolean;
  previewRunning?: boolean;
  /** Resolves `false` when the user cancelled, leaving the restart banner up. */
  onRestartInstalled?: () => Promise<boolean | void>;
  onRestartPreview?: () => Promise<boolean | void>;
}) {
  const [open, setOpen] = useState(false);
  const [environment, setEnvironment] = useState<Environment>(
    showPreview ? defaultEnvironment : "installed",
  );
  const [userSelectedEnvironment, setUserSelectedEnvironment] = useState(false);
  const [busy, setBusy] = useState(false);
  const [summary, setSummary] = useState<SummaryCounts | null>(null);
  const [dirtyEnvs, setDirtyEnvs] = useState<DirtyState>({});
  const prevInstalledRunning = useRef(installedRunning);
  const prevPreviewRunning = useRef(previewRunning);

  const effectiveEnvironment: Environment = showPreview
    ? environment
    : "installed";

  useEffect(() => {
    setUserSelectedEnvironment(false);
    setEnvironment(showPreview ? defaultEnvironment : "installed");
    setDirtyEnvs({});
    setBusy(false);
  }, [projectId]);

  useEffect(() => {
    if (!showPreview) {
      setEnvironment("installed");
      return;
    }
    if (!open && !userSelectedEnvironment) {
      setEnvironment(defaultEnvironment);
    }
  }, [showPreview, defaultEnvironment, open, userSelectedEnvironment]);

  useEffect(() => {
    if (prevInstalledRunning.current && !installedRunning) {
      setDirtyEnvs((current) => {
        if (!current.installed) return current;
        const next = { ...current };
        delete next.installed;
        return next;
      });
    }
    prevInstalledRunning.current = installedRunning;
  }, [installedRunning]);

  useEffect(() => {
    if (prevPreviewRunning.current && !previewRunning) {
      setDirtyEnvs((current) => {
        if (!current.preview) return current;
        const next = { ...current };
        delete next.preview;
        return next;
      });
    }
    prevPreviewRunning.current = previewRunning;
  }, [previewRunning]);

  useEffect(() => {
    setSummary(null);
  }, [projectId, effectiveEnvironment]);

  function markDirty(target: Environment, action: DirtyAction) {
    setDirtyEnvs((current) => ({ ...current, [target]: action }));
  }

  function clearDirty(target: Environment) {
    setDirtyEnvs((current) => {
      if (!current[target]) return current;
      const next = { ...current };
      delete next[target];
      return next;
    });
  }

  return (
    <details
      className="pane-details runtime-settings-details"
      data-missing-required={(summary?.missingRequired ?? 0) > 0 || undefined}
      onToggle={(event) => setOpen(event.currentTarget.open)}
    >
      <summary>
        <span>Runtime variables</span>
        {summary && summary.missingRequired > 0 && (
          <span className="runtime-settings-notice" aria-live="polite">
            {summary.missingRequired} required
          </span>
        )}
        {summary && (
          <span className="runtime-settings-count">
            {formatSummaryCount(summary)}
          </span>
        )}
      </summary>
      {open && (
        <div className="runtime-settings">
          {showPreview && (
            <div className="runtime-settings-env">
              <span className="runtime-settings-label">Environment</span>
              <Segmented
                ariaLabel="Environment"
                value={effectiveEnvironment}
                onChange={(id) => {
                  if (!busy && (id === "preview" || id === "installed")) {
                    setUserSelectedEnvironment(true);
                    setEnvironment(id);
                  }
                }}
                items={[
                  { id: "preview", label: "Preview" },
                  { id: "installed", label: "Installed app" },
                ]}
              />
            </div>
          )}
          <Variables
            key={`${projectId}/${effectiveEnvironment}`}
            projectId={projectId}
            environment={effectiveEnvironment}
            showPreview={showPreview}
            installedRunning={installedRunning}
            previewRunning={previewRunning}
            onRestartInstalled={onRestartInstalled}
            onRestartPreview={onRestartPreview}
            dirtyEnvs={dirtyEnvs}
            onMarkDirty={markDirty}
            onClearDirty={clearDirty}
            disabled={disabled || busy}
            setBusy={setBusy}
            onSummary={setSummary}
          />
        </div>
      )}
    </details>
  );
}

function Variables({
  projectId,
  environment,
  showPreview,
  installedRunning,
  previewRunning,
  onRestartInstalled,
  onRestartPreview,
  dirtyEnvs,
  onMarkDirty,
  onClearDirty,
  disabled,
  setBusy,
  onSummary,
}: {
  projectId: string;
  environment: Environment;
  showPreview: boolean;
  installedRunning: boolean;
  previewRunning: boolean;
  /** Resolves `false` when the user cancelled, leaving the restart banner up. */
  onRestartInstalled?: () => Promise<boolean | void>;
  onRestartPreview?: () => Promise<boolean | void>;
  dirtyEnvs: DirtyState;
  onMarkDirty: (target: Environment, action: DirtyAction) => void;
  onClearDirty: (target: Environment) => void;
  disabled: boolean;
  setBusy: (busy: boolean) => void;
  onSummary: (summary: SummaryCounts) => void;
}) {
  const [otherImageChanged, setOtherImageChanged] = useState(false);
  const [snapshot, setSnapshot] = useState<RuntimeSettingsSnapshot | null>(
    null,
  );
  const [attempt, retry] = useState(0);
  const [error, setError] = useState<string | null>(null);
  const [lastSavedBoth, setLastSavedBoth] = useState(false);
  const [restarting, setRestarting] = useState(false);
  const [draft, setDraft] = useState<Draft | null>(null);
  const [kind, setKind] = useState<Kind>("secret");
  const [alsoSaveOther, setAlsoSaveOther] = useState(false);
  const [formVersion, resetForm] = useState(0);
  const nameInputRef = useRef<HTMLInputElement>(null);
  const valueInputRef = useRef<HTMLInputElement>(null);

  const otherEnvironment: Environment =
    environment === "installed" ? "preview" : "installed";
  const running =
    environment === "installed" ? installedRunning : previewRunning;
  const otherRunning =
    otherEnvironment === "installed" ? installedRunning : previewRunning;
  const currentEnvLabel =
    environment === "installed" ? "Installed app" : "Preview";
  const otherEnvLabel =
    otherEnvironment === "installed" ? "Installed app" : "Preview";

  function applySnapshot(result: RuntimeSettingsSnapshot) {
    setSnapshot(result);
    const declaredList = result.declared ?? [];
    const declaredNames = new Set(declaredList.map((d) => d.name));
    const savedNames = new Set(result.variables.map((v) => v.name));
    const manualCount = result.variables.filter(
      (v) => !declaredNames.has(v.name),
    ).length;
    const missingRequired = declaredList.filter(
      (decl) =>
        decl.required && !decl.autoGenerate && !savedNames.has(decl.name),
    ).length;
    onSummary({
      savedCount: result.variables.length,
      totalCount: declaredList.length + manualCount,
      declaredCount: declaredList.length,
      missingRequired,
    });
  }

  useEffect(() => {
    let current = true;
    setError(null);
    void invoke<RuntimeSettingsSnapshot>("project_runtime_settings", {
      id: projectId,
      environment,
    })
      .then((result) => {
        if (current) applySnapshot(result);
      })
      .catch((failure: unknown) => {
        if (current) setError(String(failure));
      });
    return () => {
      current = false;
    };
  }, [projectId, environment, attempt]);

  const variables = snapshot?.variables ?? null;
  const declared = snapshot?.declared ?? [];
  const detected = snapshot?.detected ?? [];

  useEffect(() => {
    if (!draft) return;
    if (draft.mode === "add") {
      nameInputRef.current?.focus();
    } else {
      valueInputRef.current?.focus();
    }
  }, [draft, formVersion]);

  function startDraft(next: Draft | null) {
    setDraft(next);
    setError(null);
    setAlsoSaveOther(false);
    if (next?.mode === "replace") {
      setKind(next.variable.kind);
    } else if (next?.mode === "setDeclared") {
      setKind(next.declared.kind);
    } else {
      setKind("secret");
    }
    resetForm((version) => version + 1);
  }

  const mountedRef = useRef(true);
  const activeProjectRef = useRef(projectId);
  activeProjectRef.current = projectId;
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  async function changeVariable(change: Change, saveToOther = false) {
    const targetProjectId = projectId;
    const isStillCurrent = () =>
      mountedRef.current && activeProjectRef.current === targetProjectId;
    setBusy(true);
    setError(null);
    try {
      const result = await invoke<RuntimeSettingsSnapshot>(
        "change_project_runtime_settings",
        {
          id: targetProjectId,
          environment,
          change,
        },
      );
      if (!isStillCurrent()) return;
      applySnapshot(result);
      if (
        environment === "installed" &&
        (result.imageUpdatePending || snapshot?.imageUpdatePending)
      ) {
        window.dispatchEvent(new Event("pockets-image-selection"));
      }
      const draftName =
        draft?.mode === "replace"
          ? draft.variable.name
          : draft?.mode === "setDeclared"
            ? draft.declared.name
            : draft?.mode === "prefill"
              ? draft.name
              : null;
      if (change.action === "set" || change.name === draftName) {
        startDraft(null);
      }
      const action: DirtyAction = change.action === "set" ? "saved" : "removed";
      onMarkDirty(environment, action);
      if (saveToOther && showPreview && change.action === "set") {
        try {
          const otherSnapshot = await invoke<RuntimeSettingsSnapshot>(
            "project_runtime_settings",
            {
              id: targetProjectId,
              environment: otherEnvironment,
            },
          );
          if (!isStillCurrent()) return;
          const existsInOther = otherSnapshot.variables.some(
            (variable) => variable.name === change.name,
          );
          const savedOther = await invoke<RuntimeSettingsSnapshot>(
            "change_project_runtime_settings",
            {
              id: targetProjectId,
              environment: otherEnvironment,
              change: { ...change, replace: existsInOther },
            },
          );
          if (!isStillCurrent()) return;
          if (otherEnvironment === "installed") {
            setOtherImageChanged(!!savedOther.imageUpdatePending);
            if (
              savedOther.imageUpdatePending ||
              otherSnapshot.imageUpdatePending
            ) {
              window.dispatchEvent(new Event("pockets-image-selection"));
            }
          }
          onMarkDirty(otherEnvironment, "saved");
          setLastSavedBoth(true);
        } catch (otherFailure) {
          if (!isStillCurrent()) return;
          setLastSavedBoth(false);
          setError(
            `Saved to ${currentEnvLabel}, but could not save to ${otherEnvLabel}: ${String(otherFailure)}`,
          );
        }
      } else {
        setLastSavedBoth(false);
      }
    } catch (failure) {
      if (isStillCurrent()) {
        setError(String(failure));
      }
    } finally {
      if (isStillCurrent()) {
        setBusy(false);
      }
    }
  }

  async function handleRestart(targets: Environment[]) {
    if (disabled || restarting || targets.length === 0) return;
    const targetProjectId = projectId;
    const isStillCurrent = () =>
      mountedRef.current && activeProjectRef.current === targetProjectId;
    setRestarting(true);
    setBusy(true);
    setError(null);
    try {
      for (const target of targets) {
        const handler =
          target === "installed" ? onRestartInstalled : onRestartPreview;
        if (handler) {
          if ((await handler()) === false) return;
        } else if (target === "installed") {
          await invoke("stop_project", { id: targetProjectId });
          await invoke("start_project", { id: targetProjectId });
        } else {
          await invoke("project_preview_stop", { projectId: targetProjectId });
          await invoke("project_preview_start", { projectId: targetProjectId });
        }
        if (!isStillCurrent()) return;
        onClearDirty(target);
      }
      setLastSavedBoth(false);
    } catch (failure) {
      if (isStillCurrent()) {
        setError(String(failure));
      }
    } finally {
      if (isStillCurrent()) {
        setRestarting(false);
        setBusy(false);
      }
    }
  }

  function save(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (disabled) return;
    const fields = new FormData(event.currentTarget);
    const value = String(fields.get("value") ?? "");
    if (kind === "secret") {
      const input = event.currentTarget.elements.namedItem(
        "value",
      ) as HTMLInputElement;
      input.value = "";
    }
    void changeVariable(
      {
        action: "set",
        name: String(fields.get("name") ?? "").trim(),
        kind,
        value,
        replace: draft?.mode === "replace",
      },
      alsoSaveOther,
    );
  }

  const savedByName = new Map<string, Variable>();
  for (const variable of variables ?? []) {
    savedByName.set(variable.name, variable);
  }
  const declaredNames = new Set(declared.map((decl) => decl.name));
  const manualVariables = (variables ?? []).filter(
    (variable) => !declaredNames.has(variable.name),
  );
  const suggestions = detected.filter(
    (name) => !savedByName.has(name) && !declaredNames.has(name),
  );

  const lockedName =
    draft?.mode === "replace"
      ? draft.variable.name
      : draft?.mode === "setDeclared"
        ? draft.declared.name
        : null;
  const defaultName =
    lockedName ?? (draft?.mode === "prefill" ? draft.name : undefined);
  const isEditingExisting =
    draft?.mode === "replace" || draft?.mode === "setDeclared";
  const submitLabel = isEditingExisting ? "Save" : "Add";
  const envNoun = environment === "installed" ? "app" : "preview";
  const hasRows = declared.length > 0 || manualVariables.length > 0;

  return (
    <>
      {error && (
        <p className="error" role="alert">
          {error}
        </p>
      )}
      {variables === null ? (
        error ? (
          <button type="button" onClick={() => retry((count) => count + 1)}>
            Retry
          </button>
        ) : (
          <p className="hint" role="status">
            Reading runtime variables…
          </p>
        )
      ) : (
        <>
          {hasRows && (
            <ul className="runtime-variables">
              {declared.map((decl) => {
                const saved = savedByName.get(decl.name);
                return (
                  <li key={decl.name} className="runtime-variable-row">
                    <div className="runtime-variable-info">
                      <div className="runtime-variable-meta">
                        <code className="runtime-variable-name">
                          {decl.name}
                        </code>
                        <span
                          className={
                            decl.required && !decl.autoGenerate && !saved
                              ? "runtime-variable-kind runtime-variable-kind-required"
                              : "runtime-variable-kind"
                          }
                        >
                          {decl.autoGenerate
                            ? "auto"
                            : decl.required
                              ? "required"
                              : "optional"}
                        </span>
                      </div>
                      <p className="runtime-variable-purpose">{decl.purpose}</p>
                    </div>
                    <div className="runtime-variable-right">
                      {saved ? (
                        <>
                          {saved.kind === "secret" ? (
                            <span
                              className="runtime-variable-secret"
                              aria-label="Secret saved"
                            >
                              ••••••••
                            </span>
                          ) : (
                            <code
                              className="runtime-variable-value"
                              title={saved.value}
                            >
                              {saved.value}
                            </code>
                          )}
                          <button
                            type="button"
                            className="runtime-variable-link"
                            aria-label={`Edit ${decl.name}`}
                            disabled={disabled}
                            onClick={() =>
                              startDraft({ mode: "replace", variable: saved })
                            }
                          >
                            Edit
                          </button>
                          <button
                            type="button"
                            className="runtime-variable-link"
                            aria-label={`Clear ${decl.name}`}
                            disabled={disabled}
                            onClick={() =>
                              void changeVariable({
                                action: "remove",
                                name: decl.name,
                              })
                            }
                          >
                            Clear
                          </button>
                        </>
                      ) : (
                        <>
                          <span
                            className={
                              decl.required && !decl.autoGenerate
                                ? "runtime-variable-missing"
                                : "runtime-variable-unset"
                            }
                          >
                            {decl.autoGenerate
                              ? "Auto-generated on start"
                              : "Not set"}
                          </span>
                          <button
                            type="button"
                            className="runtime-variable-set-btn"
                            aria-label={`Set ${decl.name}`}
                            disabled={disabled}
                            onClick={() =>
                              startDraft({
                                mode: "setDeclared",
                                declared: decl,
                              })
                            }
                          >
                            Set
                          </button>
                        </>
                      )}
                    </div>
                  </li>
                );
              })}
              {manualVariables.map((variable) => (
                <li key={variable.name} className="runtime-variable-row">
                  <div className="runtime-variable-info">
                    <div className="runtime-variable-meta">
                      <code className="runtime-variable-name">
                        {variable.name}
                      </code>
                      {variable.kind === "secret" && (
                        <span className="runtime-variable-kind">secret</span>
                      )}
                    </div>
                  </div>
                  <div className="runtime-variable-right">
                    {variable.kind === "secret" ? (
                      <span
                        className="runtime-variable-secret"
                        aria-label="Secret saved"
                      >
                        ••••••••
                      </span>
                    ) : (
                      <code
                        className="runtime-variable-value"
                        title={variable.value}
                      >
                        {variable.value}
                      </code>
                    )}
                    <button
                      type="button"
                      className="runtime-variable-link"
                      aria-label={`Edit ${variable.name}`}
                      disabled={disabled}
                      onClick={() => startDraft({ mode: "replace", variable })}
                    >
                      Edit
                    </button>
                    <button
                      type="button"
                      className="runtime-variable-link"
                      aria-label={`Remove ${variable.name}`}
                      disabled={disabled}
                      onClick={() =>
                        void changeVariable({
                          action: "remove",
                          name: variable.name,
                        })
                      }
                    >
                      Remove
                    </button>
                  </div>
                </li>
              ))}
            </ul>
          )}

          {suggestions.length > 0 && (
            <div className="runtime-detected-row">
              <span className="runtime-settings-label">Detected in source</span>
              <div
                className="runtime-detected-list"
                role="group"
                aria-label="Detected in source"
              >
                {suggestions.map((name) => (
                  <button
                    key={name}
                    type="button"
                    className="runtime-detected-chip"
                    disabled={disabled}
                    aria-label={`Use detected variable ${name}`}
                    onClick={() => startDraft({ mode: "prefill", name })}
                  >
                    + <code>{name}</code>
                  </button>
                ))}
              </div>
            </div>
          )}

          {draft !== null ? (
            <form
              key={formVersion}
              className="runtime-variable-form"
              autoComplete="off"
              onSubmit={save}
            >
              <div className="runtime-variable-inputs">
                <input
                  ref={nameInputRef}
                  name="name"
                  aria-label="Variable name"
                  placeholder="NAME"
                  required
                  maxLength={128}
                  defaultValue={defaultName}
                  readOnly={lockedName !== null}
                  disabled={disabled}
                />
                <input
                  ref={valueInputRef}
                  key={kind}
                  name="value"
                  aria-label={kind === "secret" ? "Secret value" : "Value"}
                  placeholder="Value"
                  type={kind === "secret" ? "password" : "text"}
                  required={kind === "secret"}
                  maxLength={4096}
                  disabled={disabled}
                  defaultValue={
                    kind === "plain" &&
                    draft.mode === "replace" &&
                    draft.variable.kind === "plain"
                      ? draft.variable.value
                      : undefined
                  }
                />
              </div>
              <div className="runtime-variable-form-footer">
                <div className="runtime-variable-form-options">
                  <label className="runtime-secret-checkbox">
                    <input
                      type="checkbox"
                      checked={kind === "secret"}
                      disabled={disabled}
                      onChange={(event) =>
                        setKind(event.target.checked ? "secret" : "plain")
                      }
                    />
                    <span>Secret — hide the value after saving</span>
                  </label>
                  {showPreview && (
                    <label className="runtime-secret-checkbox">
                      <input
                        type="checkbox"
                        checked={alsoSaveOther}
                        disabled={disabled}
                        onChange={(event) =>
                          setAlsoSaveOther(event.target.checked)
                        }
                      />
                      <span>Also save to {otherEnvLabel}</span>
                    </label>
                  )}
                </div>
                <div className="runtime-variable-form-actions">
                  <button
                    type="button"
                    disabled={disabled}
                    onClick={() => startDraft(null)}
                  >
                    Cancel
                  </button>
                  <button
                    type="submit"
                    className="button-primary"
                    disabled={disabled}
                  >
                    {submitLabel}
                  </button>
                </div>
              </div>
            </form>
          ) : (
            <div className="runtime-add-row">
              <button
                type="button"
                className="runtime-add-trigger"
                disabled={disabled}
                onClick={() => startDraft({ mode: "add" })}
              >
                + Add a variable
              </button>
            </div>
          )}

          {(() => {
            const currentDirty = dirtyEnvs[environment] ?? null;
            const otherDirty = showPreview
              ? (dirtyEnvs[otherEnvironment] ?? null)
              : null;
            if (
              (environment === "installed" && snapshot?.imageUpdatePending) ||
              (environment === "preview" && lastSavedBoth && otherImageChanged)
            ) {
              return (
                <p role="status">
                  Image version changed. Choose Update on the Pocket to apply
                  it.
                </p>
              );
            }
            const restartTargets: Environment[] = [];
            if (currentDirty !== null && running) {
              restartTargets.push(environment);
            }
            if (lastSavedBoth && otherDirty !== null && otherRunning) {
              restartTargets.push(otherEnvironment);
            }
            if (restartTargets.length > 0) {
              const singleTarget =
                restartTargets.length === 1 ? restartTargets[0] : null;
              const singleNoun =
                singleTarget === "installed" ? "app" : "preview";
              const bannerText =
                restartTargets.length === 2
                  ? "Saved to Preview and Installed app. Restart both to use the new values."
                  : `${
                      lastSavedBoth
                        ? "Saved to Preview and Installed app."
                        : dirtyEnvs[singleTarget!] === "saved"
                          ? "Saved."
                          : "Removed."
                    } Restart the ${singleNoun} to use the new values.${
                      singleTarget === "installed" ? " No rebuild needed." : ""
                    }`;
              return (
                <div className="runtime-restart-banner" role="status">
                  <span className="runtime-restart-text">
                    <span className="runtime-restart-pip" aria-hidden="true" />
                    <span>{bannerText}</span>
                  </span>
                  <button
                    type="button"
                    className="runtime-restart-btn"
                    disabled={disabled || restarting}
                    onClick={() => void handleRestart(restartTargets)}
                  >
                    {restarting
                      ? "Restarting…"
                      : restartTargets.length === 2
                        ? "Restart both"
                        : "Restart"}
                  </button>
                </div>
              );
            }
            return (
              <p className="runtime-settings-foot" role="status">
                {lastSavedBoth && currentDirty !== null
                  ? "Saved to Preview and Installed app. Values apply the next time they start."
                  : currentDirty !== null
                    ? `${currentDirty === "saved" ? "Saved." : "Removed."} Values apply the next time the ${envNoun} starts.${environment === "installed" ? " No rebuild needed." : ""}`
                    : showPreview && environment === "preview"
                      ? "Preview and Installed app have separate values. Preview code reads these during live reload."
                      : `Values apply the next time the ${envNoun} starts.${environment === "installed" ? " No rebuild needed." : ""}`}
              </p>
            );
          })()}
        </>
      )}
    </>
  );
}
