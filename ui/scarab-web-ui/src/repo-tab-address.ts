// Where a guessed repository tab address moves to. A repository's tabs
// live in the query (`/acme/web?tab=settings`), so `/acme/web/settings`
// moves there, and the rest of its query goes with it: the Runs filters of
// `/acme/web/runs?branch=main` stay on `/acme/web?branch=main`.
import { repoPlace, repoPlaceQuery } from "./repo-settings-nav";

/** The repository page address for `/:org/:repo/:tab` with query `search`:
 *  `tab=` set to `tab`, or removed for `runs` (the page itself), the rest of
 *  the query kept. `secrets`, a tab before, is a section of Settings. `org`,
 *  `repo` and `tab` are decoded. */
export function repoTabHref(org: string, repo: string, tab: string, search: string): string {
  const section = new URLSearchParams(search).get("section") ?? "";
  const query = repoPlaceQuery(search, repoPlace({ tab, section }, ""));
  return `/${encodeURIComponent(org)}/${encodeURIComponent(repo)}${query}`;
}
