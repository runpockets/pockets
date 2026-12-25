/**
 * Formats a Pocket manifest `metadata.version` (or fork release tag) for display
 * (e.g. `0.2.0` -> `v0.2.0`, `v0.2.0` -> `v0.2.0`, `pocket-v1.0.0` -> `pocket-v1.0.0`).
 */
export function formatVersionTag(version: string): string {
  const trimmed = version.trim();
  if (!trimmed) return "";
  if (/^pocket-v/i.test(trimmed)) return trimmed;
  const bare = trimmed.replace(/^[vV]+/, "");
  return bare ? `v${bare}` : trimmed;
}
