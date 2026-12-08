/**
 * Ordinary JavaScript helper module (`*.plain.ts`, `D18` & `Programming Model §6.5`).
 *
 * Exempt from Perceus-UI dialect rules (uses local `Map`, `RegExp`, `.filter`, `.sort`),
 * pure by promise, and verified automatically by Layer 7 tape self-replay.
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

export function searchDirectory(
  entries: readonly DirectoryEntry[],
  rawQuery: string,
): readonly SearchMatch[] {
  const trimmed = rawQuery.trim().toLowerCase();
  const escaped = trimmed.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const pattern = trimmed.length > 0 ? new RegExp(escaped, "i") : null;
  const roleWeights = new Map<string, number>([
    ["firmware", 30],
    ["compiler", 25],
    ["design", 20],
  ]);

  let matches = entries
    .filter((entry) => {
      if (!pattern) return true;
      return (
        pattern.test(entry.name) ||
        pattern.test(entry.role) ||
        entry.tags.some((t) => pattern.test(t))
      );
    })
    .map((entry) => {
      const base = roleWeights.get(entry.role.toLowerCase()) ?? 10;
      const prefixBonus =
        trimmed.length > 0 && entry.name.toLowerCase().startsWith(trimmed) ? 50 : 0;
      return {
        id: entry.id,
        label: `${entry.name} (${entry.role})`,
        score: base + prefixBonus,
      };
    });

  matches = matches.sort((a, b) => b.score - a.score || a.id - b.id);
  return matches;
}

export function parseBatchLines(csvLines: string): Array<{ id: number; text: string; pinned: boolean }> {
  const parts = csvLines
    .split(";")
    .map((s) => s.trim())
    .filter((s) => s.length > 0);
  return parts.map((text, idx) => ({
    id: 100 + idx,
    text,
    pinned: idx === 0,
  }));
}
