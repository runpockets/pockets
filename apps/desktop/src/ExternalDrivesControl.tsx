import { useCallback, useState } from "react";
import { invoke } from "./api";

export interface PodmanExternalDrivesPlan {
  supported: boolean;
  alreadyEnabled: boolean;
  machineName?: string | null;
  migratedPockets: string[];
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
    "idle" | "inspecting" | "confirm" | "enabling" | "done"
  >("idle");
  const [plan, setPlan] = useState<PodmanExternalDrivesPlan | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [resultMessage, setResultMessage] = useState<string | null>(null);
  const [warnings, setWarnings] = useState<string[]>([]);

  const handleInspect = useCallback(async () => {
    setError(null);
    setResultMessage(null);
    setWarnings([]);
    setPhase("inspecting");
    try {
      const next = await invoke<PodmanExternalDrivesPlan>(
        "inspect_podman_external_drives_plan",
      );
      if (next.alreadyEnabled) {
        setPhase("done");
        setResultMessage("External drives & NAS (/Volumes) are enabled.");
        onEnabled();
        return;
      }
      setPlan(next);
      setPhase("confirm");
    } catch (err) {
      setError(errorMessage(err));
      setPhase("idle");
    }
  }, [onEnabled]);

  const handleConfirmEnable = useCallback(async () => {
    setError(null);
    setWarnings([]);
    setPhase("enabling");
    try {
      const res = await invoke<EnableExternalDrivesResult>(
        "enable_podman_external_drives",
      );
      setWarnings(res.warnings ?? []);
      setResultMessage(
        res.migratedPockets.length > 0
          ? `External drives & NAS (/Volumes) enabled. Migrated ${res.migratedPockets.join(", ")}.`
          : "External drives & NAS (/Volumes) enabled in Podman.",
      );
      setPlan(null);
      setPhase("done");
      onEnabled();
    } catch (err) {
      setError(errorMessage(err));
      setPhase("confirm");
    }
  }, [onEnabled]);

  if (externalDrivesShared === null || externalDrivesShared === undefined) {
    return null;
  }

  if (externalDrivesShared && phase !== "done") {
    if (mode === "storage") return null;
    return (
      <div className="external-drives-panel" data-state="enabled">
        <div className="external-drives-head">
          <span className="external-drives-title">
            External drives &amp; NAS (<code>/Volumes</code>)
          </span>
          <span className="storage-tag storage-tag-ready">Enabled</span>
        </div>
        <p className="storage-item-desc">
          Podman&apos;s VM can access external drives and mounted NAS shares
          under <code>/Volumes</code> when you grant a folder.
        </p>
      </div>
    );
  }

  const hasOtherWorkloads =
    plan !== null &&
    (plan.otherContainers.length > 0 || plan.otherVolumes.length > 0);

  return (
    <div
      className="external-drives-panel"
      data-state={phase === "done" ? "enabled" : "off"}
    >
      <div className="external-drives-head">
        <span className="external-drives-title">
          External drives &amp; NAS (<code>/Volumes</code>)
        </span>
        <span
          className={
            phase === "done"
              ? "storage-tag storage-tag-ready"
              : "storage-tag storage-tag-pending"
          }
        >
          {phase === "done" ? "Enabled" : "Off"}
        </span>
      </div>

      {phase === "idle" && (
        <>
          <p className="storage-item-desc">
            {mode === "storage"
              ? "Want to add a folder from an external drive or NAS? Enable /Volumes in Podman first — Pockets still asks for your approval for each folder."
              : "Allow Podman's VM to mount folders from external drives and mounted NAS shares under /Volumes. Pockets still asks for your approval for each folder."}
          </p>
          <div className="storage-item-actions">
            <button
              type="button"
              disabled={disabled}
              onClick={() => void handleInspect()}
            >
              Enable external drives…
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
              <p className="storage-item-desc">
                {plan.migratedPockets.length > 0
                  ? `Pockets will back up ${plan.migratedPockets.join(", ")}, recreate the Podman VM (${plan.machineName ?? "default"}) with /Volumes shared, and restore them automatically.`
                  : `Pockets will recreate the Podman VM (${plan.machineName ?? "default"}) with /Volumes shared. No installed Pockets need migration.`}
              </p>
              <div className="storage-item-actions">
                <button
                  type="button"
                  className="button-primary"
                  disabled={disabled}
                  onClick={() => void handleConfirmEnable()}
                >
                  Enable now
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

      {phase === "enabling" && (
        <p className="storage-item-desc" role="status">
          Backing up Pockets, updating Podman VM with /Volumes, and restoring…
          this may take a minute or two.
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
