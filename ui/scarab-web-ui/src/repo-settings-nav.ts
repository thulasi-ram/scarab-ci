// Where a repository page's address opens: which tab, and in Settings which
// section of its menu. Both live in the query of `/:org/:repo`
// (`?tab=settings&section=access`), beside the Runs filters.
//
// Old addresses open the place they named, and are not rewritten: Secrets was
// a tab (`?tab=secrets`), and the policy lists were anchors on the one long
// Settings tab (`?tab=settings#library-policies`).
//
// Pure functions, so the no-DOM vitest tier covers them.
import { LIBRARY_POLICIES_ANCHOR, PLUGIN_POLICIES_ANCHOR } from "./policies";

export type RepoTab = "runs" | "schedules" | "environments" | "settings";

/** The tabs, in order, with their labels. */
export const REPO_TABS: readonly (readonly [RepoTab, string])[] = [
  ["runs", "Runs"],
  ["schedules", "Schedules"],
  ["environments", "Environments"],
  ["settings", "Settings"],
];

/** The tab Secrets was before it moved into Settings. */
const OLD_SECRETS_TAB = "secrets";

/** Whether `t` names a tab of the repository page, now or before. */
export const isRepoTab = (t: string) => t === OLD_SECRETS_TAB || REPO_TABS.some(([id]) => id === t);

export type RepoSettingsSection = "general" | "access" | "secrets" | "cloud-identities" | "policies";

/** The Settings menu, in order. General is where `?tab=settings` opens. */
export const REPO_SETTINGS_SECTIONS: readonly { id: RepoSettingsSection; label: string }[] = [
  { id: "general", label: "General" },
  { id: "access", label: "Access" },
  { id: "secrets", label: "Secrets" },
  { id: "cloud-identities", label: "Cloud identities" },
  { id: "policies", label: "Policies" },
];

/** The anchor the Library policies list had first; links still carry it. */
export const OLD_REPO_LIBRARY_POLICIES_ANCHOR = "project-lists";

const POLICY_ANCHORS: readonly string[] = [
  LIBRARY_POLICIES_ANCHOR,
  OLD_REPO_LIBRARY_POLICIES_ANCHOR,
  PLUGIN_POLICIES_ANCHOR,
];

export interface RepoPlace {
  tab: RepoTab;
  /** The Settings section; `general` on every other tab. */
  section: RepoSettingsSection;
}

/** What the repository page shows for `?tab=` and `?section=` (empty when
 *  absent) and the address's `hash`, with its `#`. An unknown tab is Runs, an
 *  unknown section General. A `section` wins over an anchor. */
export function repoPlace(query: { tab: string; section: string }, hash: string): RepoPlace {
  if (query.tab === OLD_SECRETS_TAB) return { tab: "settings", section: "secrets" };
  const tab = REPO_TABS.find(([id]) => id === query.tab)?.[0] ?? "runs";
  if (tab !== "settings") return { tab, section: "general" };
  if (query.section === "" && POLICY_ANCHORS.includes(hash.replace(/^#/, ""))) {
    return { tab, section: "policies" };
  }
  return { tab, section: REPO_SETTINGS_SECTIONS.find((s) => s.id === query.section)?.id ?? "general" };
}

/** The query `search` moved to `place`, the rest of it (the Runs filters, the
 *  picked Environment) kept: `""`, or with its `?`. It never has a hash, so
 *  an old anchor does not follow a person to the next tab or section. */
export function repoPlaceQuery(search: string, place: RepoPlace): string {
  const query = new URLSearchParams(search);
  if (place.tab === "runs") query.delete("tab");
  else query.set("tab", place.tab);
  if (place.tab === "settings" && place.section !== "general") query.set("section", place.section);
  else query.delete("section");
  const rest = query.toString();
  return rest ? `?${rest}` : "";
}

/** A section of a repository's Settings. `org` and `repo` are decoded. */
export const repoSettingsHref = (org: string, repo: string, section: RepoSettingsSection) =>
  `/${encodeURIComponent(org)}/${encodeURIComponent(repo)}${repoPlaceQuery("", { tab: "settings", section })}`;
