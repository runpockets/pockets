import {
  useEffect,
  useState,
  type KeyboardEvent as ReactKeyboardEvent,
} from "react";
import { createPortal } from "react-dom";
import { invoke } from "./api";
import { formatMemoryCap } from "./formatBytes";
import {
  formatMemoryBudget,
  type MemoryRuntimeOverview,
  type StartMemoryWarning,
} from "./memoryBudget";
import { useOverlay } from "./OverlayContext";

const FOCUSABLE_SELECTOR =
  'button:not([disabled]), input:not([disabled]), [tabindex]:not([tabindex="-1"])';

function trapFocus(event: ReactKeyboardEvent<HTMLElement>) {
  if (event.key !== "Tab") return;
  const focusable = Array.from(
    event.currentTarget.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR),
  );
  if (focusable.length === 0) return;
  const first = focusable[0];
  const last = focusable[focusable.length - 1];
  if (event.shiftKey && document.activeElement === first) {
    event.preventDefault();
    last.focus();
  } else if (!event.shiftKey && document.activeElement === last) {
    event.preventDefault();
    first.focus();
  }
}

function formatMibAsGib(mib: number): string {
  const gib = mib / 1024;
  return Number.isInteger(gib) ? `${gib} GiB` : `${gib.toFixed(1)} GiB`;
}

function errorMessage(err: unknown): string {
  if (typeof err === "string") return err;
  if (err instanceof Error) return err.message;
  return "Could not update Podman VM memory.";
}

export interface MemoryWarningModalProps {
  warning: StartMemoryWarning;
  /** Label for the action being gated (e.g. "start" or "build & start"). */
  actionLabel?: string;
  onCancel: () => void;
  onProceed: () => void;
  /** Called with the refreshed runtime overview after Podman VM memory is resized. */
  onRuntimeOverviewUpdated?: (overview?: MemoryRuntimeOverview) => void;
}

export function MemoryWarningModal({
  warning,
  actionLabel = "start",
  onCancel,
  onProceed,
  onRuntimeOverviewUpdated,
}: MemoryWarningModalProps) {
  const { setOverlay } = useOverlay();
  const [resizing, setResizing] = useState(false);
  const [resizeError, setResizeError] = useState<string | null>(null);

  useEffect(() => {
    setOverlay(true);
    return () => setOverlay(false);
  }, [setOverlay]);

  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape" && !resizing) {
        onCancel();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onCancel, resizing]);

  const budgetLabel = formatMemoryBudget(warning.pocketTotalBytes);
  const usableLabel = formatMemoryCap(warning.engineUsableBytes);
  const allocatedVmNote =
    warning.vmIsolated && warning.currentVmMemoryMib !== null
      ? ` (${formatMibAsGib(warning.currentVmMemoryMib)} allocated)`
      : "";
  const containerScope =
    warning.serviceCount > 1
      ? `is configured for ${budgetLabel} across ${warning.serviceCount} services`
      : `has a ${budgetLabel} memory limit`;

  const engineTarget = warning.vmIsolated
    ? `your ${warning.engineLabel} VM`
    : warning.engineLabel;

  const headline =
    warning.exceedsEngineAlone ||
    warning.exceedsEngineCombined ||
    warning.overcommitsEngineLimits
      ? `Not enough ${warning.engineLabel} memory`
      : `Low ${warning.engineLabel} memory headroom`;

  const otherNoun =
    warning.otherRunningCount === 1
      ? "1 other running Pocket"
      : `${warning.otherRunningCount} other running Pockets`;
  const combinedLimitsLabel = formatMemoryBudget(
    warning.pocketTotalBytes + warning.otherRunningLimitBytes,
  );
  const otherLimitsLabel = formatMemoryBudget(warning.otherRunningLimitBytes);
  const otherUsageNote =
    warning.otherRunningUsageBytes > 0
      ? `, ${formatMemoryBudget(warning.otherRunningUsageBytes)} currently used`
      : "";

  const primaryBody = warning.exceedsEngineAlone
    ? `“${warning.projectName}” ${containerScope}, which exceeds the ${usableLabel} usable RAM in ${engineTarget}${allocatedVmNote}${warning.otherRunningCount > 0 && warning.otherRunningLimitBytes > 0 ? ` (${combinedLimitsLabel} combined with ${otherNoun})` : ""}. Starting it without more memory can trigger out-of-memory crashes${warning.vmIsolated ? " or lock up the VM" : ""}.`
    : warning.overcommitsEngineLimits && warning.otherRunningCount > 0
      ? `“${warning.projectName}” ${containerScope}. Together with ${otherNoun} on ${warning.engineLabel} (${otherLimitsLabel} configured${otherUsageNote}), combined limits reach ${combinedLimitsLabel} — exceeding the ${usableLabel} usable RAM in ${engineTarget}${allocatedVmNote}. If multiple Pockets peak at once, the VM can out-of-memory kill containers${warning.vmIsolated ? " or lock up" : ""}.`
      : warning.otherRunningUsageBytes > 0
        ? `“${warning.projectName}” ${containerScope}, and ${otherNoun} on ${warning.engineLabel} are currently using ${formatMemoryBudget(warning.otherRunningUsageBytes)} of ${usableLabel} usable RAM${allocatedVmNote}. Starting it now risks out-of-memory crashes${warning.vmIsolated ? " or freezing the VM" : ""}.`
        : `“${warning.projectName}” ${containerScope}, leaving little headroom in ${engineTarget}’s ${usableLabel} usable RAM${allocatedVmNote}. Starting it may trigger out-of-memory crashes under load.`;

  const recommendedMib = warning.recommendedPodmanMemoryMib;
  const recommendedLabel =
    recommendedMib !== null ? formatMibAsGib(recommendedMib) : null;

  const guidance = (() => {
    if (recommendedMib !== null && recommendedLabel !== null) {
      if (warning.recommendedCoversBudget) {
        return `Increasing Podman VM memory to ${recommendedLabel} restarts the VM in place without losing any Pocket data, then continues.`;
      }
      return `The highest safe Podman VM memory on this Mac is ${recommendedLabel}. Increasing it restarts the VM in place without losing any Pocket data, though you may also want to lower this Pocket’s memory limit under Resources.`;
    }
    if (warning.engine === "podman" && warning.vmIsolated) {
      return "Your Podman VM is already at its maximum safe memory limit. Lower this Pocket’s memory limit under Resources or stop other running Pockets before starting.";
    }
    if (warning.engine === "docker" && warning.vmIsolated) {
      return "Increase Docker’s memory limit in Docker Desktop settings, or lower this Pocket’s memory limit under Resources, before starting.";
    }
    return "Lower this Pocket’s memory limit under Resources or stop other running Pockets if you encounter out-of-memory crashes.";
  })();

  const handleResizeAndProceed = async () => {
    if (resizing || recommendedMib === null) return;
    setResizing(true);
    setResizeError(null);
    try {
      const updated = await invoke<MemoryRuntimeOverview>(
        "set_podman_machine_memory",
        {
          memoryMib: recommendedMib,
        },
      );
      onRuntimeOverviewUpdated?.(updated);
      onProceed();
    } catch (err) {
      setResizeError(errorMessage(err));
      setResizing(false);
    }
  };

  return createPortal(
    <div
      className="creation-modal-backdrop"
      onClick={(event) => {
        if (event.target === event.currentTarget && !resizing) onCancel();
      }}
    >
      <div
        className="creation-modal creation-modal--wide"
        role="dialog"
        aria-modal="true"
        aria-labelledby="creation-memory-warning-title"
        onKeyDown={trapFocus}
      >
        <h3 id="creation-memory-warning-title" className="creation-modal-title">
          {headline}
        </h3>
        <p className="creation-modal-warning">{primaryBody}</p>
        <p className="hint creation-modal-note">{guidance}</p>
        {resizeError && (
          <p className="error" role="alert">
            {resizeError}
          </p>
        )}
        <div className="creation-modal-actions">
          <button
            type="button"
            onClick={onCancel}
            disabled={resizing}
            autoFocus={recommendedMib === null}
          >
            Cancel
          </button>
          <button type="button" onClick={onProceed} disabled={resizing}>
            {actionLabel === "build & start"
              ? "Build & start anyway"
              : actionLabel === "restart"
                ? "Restart anyway"
                : "Start anyway"}
          </button>
          {recommendedMib !== null && recommendedLabel !== null && (
            <button
              type="button"
              className="button-primary"
              disabled={resizing}
              autoFocus
              onClick={() => void handleResizeAndProceed()}
            >
              {resizing
                ? `Updating Podman to ${recommendedLabel}…`
                : `Increase to ${recommendedLabel} & ${actionLabel}`}
            </button>
          )}
        </div>
      </div>
    </div>,
    document.body,
  );
}
