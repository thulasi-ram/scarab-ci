// The Run pipeline page's list: which pipelines show under which heading, in
// what order, and what the list and the page say of a pipeline's last runs.
// Pure, so it is tested without a DOM; `components/PipelineList.tsx` draws it.
import type { CatalogEntry, PipelineRecentRuns } from "./api/runs";
import { relTime } from "./fmt";

export type RecentRun = PipelineRecentRuns["pipelines"][number]["runs"][number];

export type PipelineRow = {
  entry: CatalogEntry;
  /** Newest first. */
  runs: RecentRun[];
  usualMs: number | null;
  /** No runs, and the server did not say there are none: it was not read, or
   * it listed only some of the pipelines. */
  unknown: boolean;
};

export type PipelineGroup = {
  key: string;
  title: string;
  rows: PipelineRow[];
  /** Its heading opens and closes it. */
  closes: boolean;
};

/** How many pipelines "Recently run by you" shows. */
const YOURS = 3;
const YOU = "you";
const OTHER = "Other";

/** A pipeline's runs are under the name they carry: the file's `name:` when
 * it has one, which the catalog gives as `run_name`. */
const runName = (e: CatalogEntry) => e.run_name ?? e.name;

const byName = (a: PipelineRow, b: PipelineRow) => (a.entry.name < b.entry.name ? -1 : 1);

/** The pipelines a person can start, with their runs; and the files that
 * cannot be read, for the end of the list. */
export function pipelineRows(
  catalog: CatalogEntry[],
  recent: PipelineRecentRuns | null,
): { rows: PipelineRow[]; unreadable: CatalogEntry[] } {
  const runs = new Map((recent?.pipelines ?? []).map((p) => [p.pipeline, p]));
  const rows = catalog
    .filter((e) => e.manual && !e.error)
    .map((entry) => {
      const p = runs.get(runName(entry));
      return {
        entry,
        runs: p?.runs ?? [],
        usualMs: p?.usual_duration_ms ?? null,
        unknown: !p && (!recent || recent.more),
      };
    })
    .sort(byName);
  return { rows, unreadable: catalog.filter((e) => e.error) };
}

const matches = (e: CatalogEntry, q: string) =>
  e.name.toLowerCase().includes(q) || runName(e).toLowerCase().includes(q);

/** The unreadable files a search finds; all of them for an empty search. */
export const unreadableFound = (files: CatalogEntry[], query: string): CatalogEntry[] =>
  files.filter((e) => matches(e, query.trim().toLowerCase()));

/** The list's groups. With a search: the pipelines it finds, in one group.
 * Without: the ones the viewer ran last, then the categories A to Z and the
 * pipelines with none under "Other"; or all of them under one heading when no
 * file names a category. Two spellings that differ only in case are one
 * category, under the first spelling. */
export function pipelineGroups(
  rows: PipelineRow[],
  recent: PipelineRecentRuns | null,
  query: string,
): PipelineGroup[] {
  const q = query.trim().toLowerCase();
  if (q) {
    // A name that starts with what was typed comes first: Enter picks the first.
    const late = (r: PipelineRow) => (r.entry.name.toLowerCase().startsWith(q) ? 0 : 1);
    const found = rows.filter((r) => matches(r.entry, q)).sort((a, b) => late(a) - late(b));
    return [
      { key: "found", title: found.length === 1 ? "1 match" : `${found.length} matches`, rows: found, closes: false },
    ];
  }
  const groups: PipelineGroup[] = [];
  const yours = (recent?.your_pipelines ?? [])
    .flatMap((o) => rows.find((r) => runName(r.entry) === o.pipeline) ?? [])
    .slice(0, YOURS);
  if (yours.length > 0) groups.push({ key: YOU, title: "Recently run by you", rows: yours, closes: false });
  if (!rows.some((r) => r.entry.display_category)) {
    if (rows.length > 0) groups.push({ key: "all", title: "All pipelines", rows, closes: false });
    return groups;
  }
  const other = OTHER.toLowerCase();
  const categories = new Map<string, PipelineGroup>();
  for (const r of rows) {
    const title = r.entry.display_category ?? OTHER;
    const id = title.toLowerCase();
    const group = categories.get(id) ?? { key: `category:${id}`, title, rows: [], closes: true };
    group.rows.push(r);
    categories.set(id, group);
  }
  const ids = [...categories.keys()].sort(
    (a, b) => Number(a === other) - Number(b === other) || a.localeCompare(b),
  );
  return [...groups, ...ids.map((id) => categories.get(id)!)];
}

/** What was picked: the pipeline, and the group its row was in. */
export type Picked = { name: string; group: string };

/** The one group that shows the picked row as picked: a pipeline can be in
 * two. When the group it was picked in is not shown any more (a search that
 * was cleared), its category. */
export function groupOfPicked(groups: PipelineGroup[], picked: Picked | null): string | null {
  if (!picked) return null;
  const holds = groups.filter((g) => g.rows.some((r) => r.entry.name === picked.name));
  return (holds.find((g) => g.key === picked.group) ?? holds.at(-1))?.key ?? null;
}

/** The list's first row: the pipeline the viewer ran last, when there is one. */
export function firstPicked(groups: PipelineGroup[]): Picked | null {
  const g = groups.find((x) => x.rows.length > 0);
  return g ? { name: g.rows[0]!.entry.name, group: g.key } : null;
}

/** The age at the end of a row: "2h", "3d", "never", or nothing when it is
 * not known. */
export function rowAge(r: PipelineRow): string {
  const last = r.runs[0];
  if (!last) return r.unknown ? "" : "never";
  const age = relTime(last.created_at);
  return age === "just now" ? "now" : age.replace(/ ago$/, "");
}

/** A usual duration, rounded: "45 s", "9 min", "1 h 20 min". */
export function roughTime(ms: number): string {
  const s = Math.max(1, Math.round(ms / 1000));
  if (s < 60) return `${s} s`;
  const m = Math.round(s / 60);
  if (m < 60) return `${m} min`;
  return m % 60 ? `${Math.floor(m / 60)} h ${m % 60} min` : `${m / 60} h`;
}

const SAID: Record<string, string> = {
  succeeded: "Succeeded",
  failed: "Failed",
  cancelled: "Cancelled",
  running: "Running, started",
  suspended: "Waiting at a gate, started",
  pending: "Not started yet, created",
};

/** The line under the pipeline's name: "Succeeded 2h ago, usually finishes
 * in 9 min". */
export function lastRunText(r: PipelineRow): string {
  const last = r.runs[0];
  if (!last) return r.unknown ? "" : "Never run";
  const said = `${SAID[last.status] ?? last.status} ${relTime(last.created_at)}`;
  return r.usualMs === null ? said : `${said}, usually finishes in ${roughTime(r.usualMs)}`;
}

// ── The categories this browser closed, by repository ───────────────────────

const closedKey = (repo: string) => `scarab-closed-categories:${repo}`;

export function readClosed(repo: string): string[] {
  try {
    const v: unknown = JSON.parse(localStorage.getItem(closedKey(repo)) ?? "[]");
    return Array.isArray(v) ? v.filter((k): k is string => typeof k === "string") : [];
  } catch {
    return [];
  }
}

export function writeClosed(repo: string, closed: string[]): void {
  try {
    if (closed.length > 0) localStorage.setItem(closedKey(repo), JSON.stringify(closed));
    else localStorage.removeItem(closedKey(repo));
  } catch {
    /* storage is off or full: the headings stay as they are for this page */
  }
}
