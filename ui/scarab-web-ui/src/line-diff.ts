// A line diff between two texts, for a Policy's history: which lines the
// newer version removed and added. Pure, no DOM.
//
// The lines both texts start and end with are matched first; the rest goes
// through a longest-common-subsequence table, which is quadratic in its line
// count. A stored Policy's YAML can be 64 KiB, tens of thousands of short
// lines, so a table over `MAX_DIFF_CELLS` cells is not built: the caller
// shows the text whole instead.

export type DiffLine = { kind: "same" | "add" | "del"; text: string };

/** The most cells (lines before × lines after, once the common start and end
 *  are taken off) a diff builds a table for: about 16 MB. */
export const MAX_DIFF_CELLS = 4_000_000;

/** The lines of `after` against `before`: unchanged lines as `same`,
 *  removed ones as `del` and added ones as `add`, in reading order (a
 *  replaced block lists its removed lines first). `null` when the changed
 *  middle of the two is too long to compare. */
export function lineDiff(before: string, after: string): DiffLine[] | null {
  const a = before === "" ? [] : before.split("\n");
  const b = after === "" ? [] : after.split("\n");
  let start = 0;
  while (start < a.length && start < b.length && a[start] === b[start]) start++;
  let endA = a.length;
  let endB = b.length;
  while (endA > start && endB > start && a[endA - 1] === b[endB - 1]) {
    endA--;
    endB--;
  }
  const n = endA - start;
  const m = endB - start;
  if (n * m > MAX_DIFF_CELLS) return null;

  // lcs[i][j]: the longest common subsequence of the middles from i and j.
  const lcs: Int32Array[] = Array.from({ length: n + 1 }, () => new Int32Array(m + 1));
  for (let i = n - 1; i >= 0; i--) {
    for (let j = m - 1; j >= 0; j--) {
      lcs[i]![j] = a[start + i] === b[start + j] ? lcs[i + 1]![j + 1]! + 1 : Math.max(lcs[i + 1]![j]!, lcs[i]![j + 1]!);
    }
  }
  const out: DiffLine[] = a.slice(0, start).map((text) => ({ kind: "same", text }));
  let i = 0;
  let j = 0;
  while (i < n && j < m) {
    if (a[start + i] === b[start + j]) {
      out.push({ kind: "same", text: a[start + i]! });
      i++;
      j++;
    } else if (lcs[i + 1]![j]! >= lcs[i]![j + 1]!) {
      out.push({ kind: "del", text: a[start + i]! });
      i++;
    } else {
      out.push({ kind: "add", text: b[start + j]! });
      j++;
    }
  }
  while (i < n) out.push({ kind: "del", text: a[start + i++]! });
  while (j < m) out.push({ kind: "add", text: b[start + j++]! });
  for (const text of a.slice(endA)) out.push({ kind: "same", text });
  return out;
}

/** How many lines were added and removed. */
export function diffStat(lines: readonly DiffLine[]): { added: number; removed: number } {
  return {
    added: lines.filter((l) => l.kind === "add").length,
    removed: lines.filter((l) => l.kind === "del").length,
  };
}
