// What the Run pipeline page's branch picker lists for what was typed. Pure,
// so it is tested without a DOM; `components/RefPicker.tsx` draws it.
import type { ForgeRef, PipelineRecentRuns } from "./api/runs";
import { matchRefs, pickedRef } from "./dispatch-request";
import { relTime } from "./fmt";

export type RefKind = "branch" | "tag";

export type RefRow = {
  /** What the page reads the pipelines at: the name, or the full ref when a
   * branch and a tag share the name. */
  value: string;
  name: string;
  /** "default", or "you, 2h ago". */
  note: string;
};

/** How many rows show before "n more". */
export const REF_ROWS = 7;

export type OwnRef = PipelineRecentRuns["your_refs"][number];

/** The commit in what was typed: a full SHA, or the start of one that is long
 * enough to be meant as one. */
export function typedCommit(query: string): string | null {
  const q = query.trim().toLowerCase();
  return /^[0-9a-f]{7,40}$/.test(q) ? q : null;
}

/** The rows of one tab. Nothing typed: the default branch, the refs the
 * viewer started runs from, then the rest (tags newest version first).
 * Typed: the names that hold it, an exact one first, then the viewer's.
 * `more` is how many are left out. */
export function refRows(o: {
  kind: RefKind;
  query: string;
  refs: ForgeRef[];
  defaultBranch: string | null;
  own: OwnRef[];
}): { rows: RefRow[]; more: number } {
  const prefix = o.kind === "branch" ? "refs/heads/" : "refs/tags/";
  const ownAt = new Map(
    o.own.filter((r) => r.git_ref.startsWith(prefix)).map((r) => [r.git_ref.slice(prefix.length), r.at]),
  );
  const isDefault = (r: ForgeRef) => o.kind === "branch" && r.name === o.defaultBranch;
  let listed = o.refs.filter((r) => r.kind === o.kind);
  if (o.kind === "tag") {
    listed = [...listed].sort((a, b) => b.name.localeCompare(a.name, undefined, { numeric: true }));
  }
  const typed = o.query.trim();
  if (typed) {
    const rank = (r: ForgeRef) => (r.name === typed ? 0 : ownAt.has(r.name) ? 1 : 2);
    listed = [...matchRefs(typed, listed)].sort((a, b) => rank(a) - rank(b));
  } else {
    const first = listed.filter(isDefault);
    const own = listed
      .filter((r) => !isDefault(r) && ownAt.has(r.name))
      .sort((a, b) => ownAt.get(b.name)! - ownAt.get(a.name)!);
    const top = new Set([...first, ...own]);
    listed = [...top, ...listed.filter((r) => !top.has(r))];
  }
  const rows = listed.slice(0, REF_ROWS).map((r) => {
    const at = ownAt.get(r.name);
    return {
      value: pickedRef(r, o.refs),
      name: r.name,
      note: isDefault(r) ? "default" : at !== undefined ? `you, ${relTime(at)}` : "",
    };
  });
  return { rows, more: listed.length - rows.length };
}

/** A ref in the picker's words: a name without `refs/heads/`, the first seven
 * characters of a commit, "default branch" for the forge's `HEAD`. */
export function refShown(ref: string): { text: string; kind: RefKind | "commit" } {
  if (ref.startsWith("refs/tags/")) return { text: ref.slice("refs/tags/".length), kind: "tag" };
  if (ref.startsWith("refs/heads/")) return { text: ref.slice("refs/heads/".length), kind: "branch" };
  if (/^[0-9a-f]{40}$/.test(ref)) return { text: ref.slice(0, 7), kind: "commit" };
  return { text: ref === "HEAD" ? "default branch" : ref, kind: "branch" };
}
