/**
 * Shared IEC binary byte formatter (1024-based): 1 KiB = 1024 B.
 * Used across the sidebar meters, resource monitor, and snapshot metadata so
 * the same byte count always reads identically everywhere in the app.
 */
export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes < 0) return "unknown size";
  const units = ["B", "KiB", "MiB", "GiB", "TiB"];
  let value = bytes;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return `${unit === 0 ? Math.round(value) : value.toFixed(1)} ${units[unit]}`;
}

/** "42.5%" / "9%" style; one decimal only when it carries information. */
export function formatPercent(value: number): string {
  const rounded = Math.round(value * 10) / 10;
  const text = Number.isInteger(rounded) ? String(rounded) : rounded.toFixed(1);
  return `${text}%`;
}

/**
 * Normalizes container engine CPU % (where 100% = 1 full core) into a 0–100%
 * share of total available CPU capacity when `cpuCores` is known.
 * Falls back to the raw value if `cpuCores` is absent or invalid.
 */
export function normalizeCpuPercent(
  rawPercent: number,
  cpuCores?: number | null,
): number {
  if (
    typeof cpuCores === "number" &&
    Number.isFinite(cpuCores) &&
    cpuCores > 0
  ) {
    return rawPercent / cpuCores;
  }
  return rawPercent;
}

/** Formats core count derived from raw engine CPU % (e.g. 57.3% -> "0.6"). */
export function formatCoreUsage(rawPercent: number): string {
  const cores = Math.max(0, rawPercent / 100);
  if (cores > 0 && cores < 0.05) return cores.toFixed(2);
  const rounded = Math.round(cores * 10) / 10;
  return Number.isInteger(rounded) ? String(rounded) : rounded.toFixed(1);
}

/** Compact IEC cap label ("512 MiB", "2 GiB", "1.9 GiB") without noisy `.0`. */
export function formatMemoryCap(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes < 0) return "unknown size";
  const units = ["B", "KiB", "MiB", "GiB", "TiB"];
  let value = bytes;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  const rounded = unit === 0 ? Math.round(value) : Math.round(value * 10) / 10;
  const text = Number.isInteger(rounded) ? String(rounded) : rounded.toFixed(1);
  return `${text} ${units[unit]}`;
}
