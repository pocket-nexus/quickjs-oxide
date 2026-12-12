/**
 * Ordinary TypeScript helper module (no special file suffix required under D18–D21).
 *
 * Uses everyday JavaScript APIs (`Map`, `RegExp`, `.filter`, `.map`, `.sort`) on
 * `Shared<T>` data and returns derived arrays consumed directly by `<For>`.
 */

export interface DirectoryEntry {
  readonly id: number;
  readonly name: string;
  readonly role: string;
  readonly tags: readonly string[];
}

export interface SearchMatch {
  readonly id: number;
  readonly label: string;
  readonly score: number;
}

const ROLE_WEIGHTS = new Map<string, number>([
  ["firmware", 30],
  ["compiler", 25],
  ["design", 20],
]);

export function searchDirectory(
  entries: readonly DirectoryEntry[],
  rawQuery: string,
): readonly SearchMatch[] {
  const trimmed = rawQuery.trim().toLowerCase();
  const escaped = trimmed.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const pattern = trimmed.length > 0 ? new RegExp(escaped, "i") : null;

  return entries
    .filter((entry) => {
      if (!pattern) return true;
      return (
        pattern.test(entry.name) ||
        pattern.test(entry.role) ||
        entry.tags.some((t) => pattern.test(t))
      );
    })
    .map((entry) => {
      const base = ROLE_WEIGHTS.get(entry.role.toLowerCase()) ?? 10;
      const prefixBonus =
        trimmed.length > 0 && entry.name.toLowerCase().startsWith(trimmed) ? 50 : 0;
      return {
        id: entry.id,
        label: `${entry.name} (${entry.role})`,
        score: base + prefixBonus,
      };
    })
    .sort((a, b) => b.score - a.score || a.id - b.id);
}

export function parseBatchLines(
  csvLines: string,
): Array<{ id: number; text: string; pinned: boolean }> {
  return csvLines
    .split(";")
    .map((s) => s.trim())
    .filter((s) => s.length > 0)
    .map((text, idx) => ({
      id: 100 + idx,
      text,
      pinned: idx === 0,
    }));
}
