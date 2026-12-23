// The dashboard's own lists, kept in this browser: the repositories the viewer
// pinned, the ones they visited, and the places the visited ones hold on the
// dashboard. The server knows none of this. Storage that holds something else
// reads as empty; the dashboard then shows the most active repositories.

/** Repositories visited, newest first: `[{org, project}]`. Written each time
 *  a repository's page opens. */
const VISITED_KEY = "scarab-visited-repos";
/** Repositories pinned, in the order they were pinned, in the same format. */
const PINNED_KEY = "scarab-pinned-repos";
/** The repositories last shown under Recently visited, by place. */
const PLACES_KEY = "scarab-recent-places";

/** More than the row shows: pinned repositories, and ones the viewer can no
 *  longer read, take none of its places. */
const MAX_VISITED = 24;
/** How many repositories Recently visited shows. */
export const RECENT_PLACES = 4;

export type RepoRef = { org: string; project: string };

export const repoKey = (r: RepoRef) => `${r.org}/${r.project}`;
const same = (a: RepoRef, b: RepoRef) => repoKey(a) === repoKey(b);

/** The list stored under `key`; null when storage cannot be read (it is off). */
function read(key: string): RepoRef[] | null {
  let text: string | null;
  try {
    text = localStorage.getItem(key);
  } catch {
    return null;
  }
  try {
    const list: unknown = JSON.parse(text ?? "[]");
    if (!Array.isArray(list)) return [];
    return list
      .filter((v) => typeof v?.org === "string" && v.org && typeof v.project === "string" && v.project)
      .map((v) => ({ org: v.org, project: v.project }))
      .filter((v, i, all) => all.findIndex((o) => same(o, v)) === i);
  } catch {
    return [];
  }
}

function write(key: string, list: readonly RepoRef[]): void {
  try {
    localStorage.setItem(key, JSON.stringify(list.map(({ org, project }) => ({ org, project }))));
  } catch {
    /* storage is off or full: the lists last as long as the page */
  }
}

export const getVisited = () => read(VISITED_KEY) ?? [];

export function recordVisit(org: string, project: string): void {
  const repo = { org, project };
  write(VISITED_KEY, [repo, ...getVisited().filter((v) => !same(v, repo))].slice(0, MAX_VISITED));
}

/** The pinned repositories; null when storage cannot be read, which is not the
 *  same as none pinned: another tab may have unpinned the last one. */
export const getPinned = () => read(PINNED_KEY);

/** Pins `repo` after the others, or unpins it. Returns the new list. */
export function togglePin(pinned: readonly RepoRef[], repo: RepoRef): RepoRef[] {
  const next = pinned.some((p) => same(p, repo)) ? pinned.filter((p) => !same(p, repo)) : [...pinned, repo];
  write(PINNED_KEY, next);
  return next;
}

export const getPlaces = () => read(PLACES_KEY) ?? [];
export const savePlaces = (places: readonly RepoRef[]) => write(PLACES_KEY, places);

/** The repositories Recently visited shows, by place. It shows the newest
 *  `RECENT_PLACES` of `visited` (newest first); the ones in `places` already
 *  stay where they are, and each new one takes the place of one that left.
 *  So a visit to a repository that is shown moves nothing, and a visit to
 *  another replaces the one visited longest ago. */
export function placeRecent<T extends RepoRef>(places: readonly RepoRef[], visited: readonly T[]): T[] {
  const shown = visited.slice(0, RECENT_PLACES);
  const byPlace = places.slice(0, RECENT_PLACES).map((p) => shown.find((v) => same(v, p)));
  const arriving = shown.filter((v) => !byPlace.includes(v));
  const filled = byPlace.map((v) => v ?? arriving.shift());
  return [...filled, ...arriving].filter((v): v is T => v !== undefined);
}
