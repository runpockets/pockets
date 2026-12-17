import { useCallback, useRef, useState } from "react";
import { invoke } from "./api";

export interface PodmanExternalDrivesPlan {
  supported: boolean;
  alreadyEnabled: boolean;
  machineName?: string | null;
  migratedPockets: string[];
  volumesGrantPockets?: string[];
  otherContainers: string[];
  otherVolumes: string[];
}

export interface EnableExternalDrivesResult {
  alreadyEnabled: boolean;
  migratedPockets: string[];
  warnings: string[];
}

function errorMessage(err: unknown): string {
  if (typeof err === "string") return err;
  if (err instanceof Error) return err.message;
  return "Something went wrong.";
}

interface ExternalDrivesControlProps {
  /** Whether `/Volumes` is currently shared into the macOS Podman VM. */
  externalDrivesShared: boolean | null | undefined;
  /** `"settings"` shows both Off and Enabled states; `"storage"` only shows when Off. */
  mode: "settings" | "storage";
  disabled?: boolean;
  onEnabled: () => void;
}

/**
 * Proactive macOS Podman `/Volumes` (external drives & NAS) setup control.
 * Surfaces before the user hits `vm-not-shared`, previews what Pockets will
 * back up and restore, and runs the guided migration only after confirmation.
 */
export function ExternalDrivesControl({
  externalDrivesShared,
  mode,
  disabled = false,
  onEnabled,
}: ExternalDrivesControlProps) {
  const [phase, setPhase] = useState<
    "idle" | "inspecting" | "confirm" | "applying" | "done"
  >("idle");
  const [targetEnabled, setTargetEnabled] = useState<boolean>(true);
  const [plan, setPlan] = useState<PodmanExternalDrivesPlan | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [resultMessage, setResultMessage] = useState<string | null>(null);
  const [warnings, setWarnings] = useState<string[]>([]);
  const inFlightRef = useRef(false);

  const handleInspect = useCallback(
    async (wantEnabled: boolean) => {
      if (inFlightRef.current) return;
      inFlightRef.current = true;
      setError(null);
      setResultMessage(null);
      setWarnings([]);
      setTargetEnabled(wantEnabled);
      setPhase("inspecting");
      try {
        const next = await invoke<PodmanExternalDrivesPlan>(
          "inspect_podman_external_drives_plan",
        );
        if (next.alreadyEnabled === wantEnabled) {
          setPhase("done");
          setResultMessage(
            wantEnabled
              ? "External drives & NAS (/Volumes) are enabled."
              : "External drives & NAS (/Volumes) are turned off.",
          );
          onEnabled();
          return;
        }
        setPlan(next);
        setPhase("confirm");
      } catch (err) {
        setError(errorMessage(err));
        setPhase("idle");
      } finally {
        inFlightRef.current = false;
      }
    },
    [onEnabled],
  );

  const handleConfirmApply = useCallback(async () => {
    if (inFlightRef.current) return;
    inFlightRef.current = true;
    setError(null);
    setWarnings([]);
    setPhase("applying");
    try {
      const cmd = targetEnabled
        ? "enable_podman_external_drives"
        : "disable_podman_external_drives";
      const res = await invoke<EnableExternalDrivesResult>(cmd);
      setWarnings(res.warnings ?? []);
      const verb = targetEnabled ? "enabled" : "disabled";
      setResultMessage(
        res.migratedPockets.length > 0
          ? `External drives & NAS (/Volumes) ${verb}. Migrated ${res.migratedPockets.join(", ")}.`
          : `External drives & NAS (/Volumes) ${verb} in Podman.`,
      );
      setPlan(null);
      setPhase("done");
      onEnabled();
    } catch (err) {
      setError(errorMessage(err));
      setPhase("confirm");
    } finally {
      inFlightRef.current = false;
    }
  }, [onEnabled, targetEnabled]);

  if (externalDrivesShared === null || externalDrivesShared === undefined) {
    return null;
  }

  if (externalDrivesShared && mode === "storage" && phase !== "done") {
    return null;
  }

  const hasOtherWorkloads =
    plan !== null &&
    (plan.otherContainers.length > 0 || plan.otherVolumes.length > 0);
  const volumesGrantPockets = plan?.volumesGrantPockets ?? [];
  const effectiveEnabled =
    phase === "done" ? targetEnabled : externalDrivesShared;

  if (mode === "settings") {
    const busyPhase = phase === "inspecting" || phase === "applying";
    return (
      <div className="runtime-setting-row">
        <div className="runtime-setting-main">
          <div className="runtime-setting-copy">
            <span className="runtime-setting-title">
              External drives &amp; NAS
            </span>
            <p className="runtime-setting-desc">
              Lets Podman Pockets use folders on external drives and mounted
              shares under <code>/Volumes</code> once you grant one.
            </p>
          </div>
          <div className="runtime-setting-control">
            <button
              type="button"
              role="switch"
              aria-checked={effectiveEnabled}
              aria-label="External drives and NAS"
              className="runtime-switch"
              data-checked={String(effectiveEnabled)}
              disabled={disabled || busyPhase}
              onClick={() => {
                if (phase === "confirm") {
                  setPlan(null);
                  setError(null);
                  setPhase("idle");
                  return;
                }
                void handleInspect(!effectiveEnabled);
              }}
            >
              <span className="runtime-switch-thumb" aria-hidden="true" />
            </button>
          </div>
        </div>

        {phase === "inspecting" && (
          <div className="runtime-setting-feedback">
            <p className="runtime-setting-desc" role="status">
              Checking Podman VM and installed Pockets…
            </p>
          </div>
        )}

        {phase === "confirm" && plan && (
          <div className="runtime-setting-feedback">
            {hasOtherWorkloads ? (
              <>
                <p className="error" role="alert">
                  Podman machine{" "}
                  <code>{plan.machineName ?? "podman-machine-default"}</code>{" "}
                  contains non-Pockets workloads (
                  {[
                    plan.otherContainers.length > 0
                      ? `containers: ${plan.otherContainers.join(", ")}`
                      : null,
                    plan.otherVolumes.length > 0
                      ? `volumes: ${plan.otherVolumes.join(", ")}`
                      : null,
                  ]
                    .filter(Boolean)
                    .join("; ")}
                  ). Pockets will not recreate the VM automatically while
                  unrelated workloads exist.
                </p>
                <div className="runtime-setting-actions">
                  <button
                    type="button"
                    onClick={() => {
                      setPlan(null);
                      setPhase("idle");
                    }}
                  >
                    Close
                  </button>
                </div>
              </>
            ) : (
              <>
                {!targetEnabled && volumesGrantPockets.length > 0 && (
                  <p className="error" role="alert">
                    {volumesGrantPockets.join(", ")} currently{" "}
                    {volumesGrantPockets.length === 1 ? "mounts" : "mount"} a
                    folder under <code>/Volumes</code>. Turning this off will
                    prevent Podman from accessing those external folders until
                    re-enabled. (Direct NAS SMB mounts are unaffected.)
                  </p>
                )}
                <p className="runtime-setting-desc">
                  {plan.migratedPockets.length > 0
                    ? `Pockets will temporarily copy all managed volumes for ${plan.migratedPockets.join(", ")}, including those excluded from regular backups, recreate the Podman VM (${plan.machineName ?? "default"}) ${targetEnabled ? "with /Volumes shared" : "without /Volumes"}, and restore them automatically.`
                    : `Pockets will recreate the Podman VM (${plan.machineName ?? "default"}) ${targetEnabled ? "with /Volumes shared" : "without /Volumes"}. No installed Pockets need migration.`}
                </p>
                <div className="runtime-setting-actions">
                  <button
                    type="button"
                    className="button-primary"
                    disabled={disabled}
                    onClick={() => void handleConfirmApply()}
                  >
                    {targetEnabled ? "Enable now" : "Disable now"}
                  </button>
                  <button
                    type="button"
                    disabled={disabled}
                    onClick={() => {
                      setPlan(null);
                      setError(null);
                      setPhase("idle");
                    }}
                  >
                    Cancel
                  </button>
                </div>
              </>
            )}
          </div>
        )}

        {phase === "applying" && (
          <div className="runtime-setting-feedback">
            <p className="runtime-setting-desc" role="status">
              {targetEnabled
                ? "Backing up Pockets, updating Podman VM with /Volumes, and restoring… this may take a minute or two."
                : "Backing up Pockets, updating Podman VM without /Volumes, and restoring… this may take a minute or two."}
            </p>
          </div>
        )}

        {(resultMessage || warnings.length > 0 || error) && (
          <div className="runtime-setting-feedback">
            {resultMessage && (
              <p className="runtime-setting-desc" role="status">
                {resultMessage}
              </p>
            )}
            {warnings.map((w, idx) => (
              <p key={idx} className="error" role="alert">
                {w}
              </p>
            ))}
            {error && (
              <p className="error" role="alert">
                {error}
              </p>
            )}
          </div>
        )}
      </div>
    );
  }

  return (
    <div
      className="external-drives-panel"
      data-state={effectiveEnabled ? "enabled" : "off"}
    >
      <div className="external-drives-head">
        <span className="external-drives-title">
          External drives &amp; NAS (<code>/Volumes</code>)
        </span>
        <span
          className={
            effectiveEnabled
              ? "storage-tag storage-tag-ready"
              : "storage-tag storage-tag-pending"
          }
        >
          {effectiveEnabled ? "Enabled" : "Off"}
        </span>
      </div>

      {phase === "idle" && (
        <>
          <p className="storage-item-desc">
            {effectiveEnabled
              ? "Podman's VM can access external drives and mounted NAS shares under /Volumes when you grant a folder."
              : mode === "storage"
                ? "Want to add a folder from an external drive or NAS? Enable /Volumes in Podman first — Pockets still asks for your approval for each folder."
                : "Allow Podman's VM to mount folders from external drives and mounted NAS shares under /Volumes. Pockets still asks for your approval for each folder."}
          </p>
          <div className="storage-item-actions">
            <button
              type="button"
              disabled={disabled}
              onClick={() => void handleInspect(!effectiveEnabled)}
            >
              {effectiveEnabled
                ? "Disable external drives…"
                : "Enable external drives…"}
            </button>
          </div>
        </>
      )}

      {phase === "inspecting" && (
        <p className="storage-item-desc" role="status">
          Checking Podman VM and installed Pockets…
        </p>
      )}

      {phase === "confirm" && plan && (
        <>
          {hasOtherWorkloads ? (
            <>
              <p className="error" role="alert">
                Podman machine{" "}
                <code>{plan.machineName ?? "podman-machine-default"}</code>{" "}
                contains non-Pockets workloads (
                {[
                  plan.otherContainers.length > 0
                    ? `containers: ${plan.otherContainers.join(", ")}`
                    : null,
                  plan.otherVolumes.length > 0
                    ? `volumes: ${plan.otherVolumes.join(", ")}`
                    : null,
                ]
                  .filter(Boolean)
                  .join("; ")}
                ). Pockets will not recreate the VM automatically while
                unrelated workloads exist.
              </p>
              <div className="storage-item-actions">
                <button
                  type="button"
                  onClick={() => {
                    setPlan(null);
                    setPhase("idle");
                  }}
                >
                  Close
                </button>
              </div>
            </>
          ) : (
            <>
              {!targetEnabled && volumesGrantPockets.length > 0 && (
                <p className="error" role="alert">
                  {volumesGrantPockets.join(", ")} currently{" "}
                  {volumesGrantPockets.length === 1 ? "mounts" : "mount"} a
                  folder under <code>/Volumes</code>. Turning this off will
                  prevent Podman from accessing those external folders until
                  re-enabled. (Direct NAS SMB mounts are unaffected.)
                </p>
              )}
              <p className="storage-item-desc">
                {plan.migratedPockets.length > 0
                  ? `Pockets will temporarily copy all managed volumes for ${plan.migratedPockets.join(", ")}, including those excluded from regular backups, recreate the Podman VM (${plan.machineName ?? "default"}) ${targetEnabled ? "with /Volumes shared" : "without /Volumes"}, and restore them automatically.`
                  : `Pockets will recreate the Podman VM (${plan.machineName ?? "default"}) ${targetEnabled ? "with /Volumes shared" : "without /Volumes"}. No installed Pockets need migration.`}
              </p>
              <div className="storage-item-actions">
                <button
                  type="button"
                  className="button-primary"
                  disabled={disabled}
                  onClick={() => void handleConfirmApply()}
                >
                  {targetEnabled ? "Enable now" : "Disable now"}
                </button>
                <button
                  type="button"
                  disabled={disabled}
                  onClick={() => {
                    setPlan(null);
                    setError(null);
                    setPhase("idle");
                  }}
                >
                  Cancel
                </button>
              </div>
            </>
          )}
        </>
      )}

      {phase === "applying" && (
        <p className="storage-item-desc" role="status">
          {targetEnabled
            ? "Backing up Pockets, updating Podman VM with /Volumes, and restoring… this may take a minute or two."
            : "Backing up Pockets, updating Podman VM without /Volumes, and restoring… this may take a minute or two."}
        </p>
      )}

      {resultMessage && (
        <p className="storage-item-desc" role="status">
          {resultMessage}
        </p>
      )}
      {warnings.map((w, idx) => (
        <p key={idx} className="error" role="alert">
          {w}
        </p>
      ))}
      {error && (
        <p className="error" role="alert">
          {error}
        </p>
      )}
    </div>
  );
}
