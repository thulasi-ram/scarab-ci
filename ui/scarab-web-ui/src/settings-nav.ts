// The settings route table (git-bug 734ffa1): which sections exist, where
// each one lives, who sees which group, and where the old URLs go.
//
// Two settings pages, each with its own sidebar. **Account settings** is
// everyone's and lives under `/settings/…`. **Organization settings** belongs
// to one org and lives under `/orgs/<org>/settings/…`, so an admin of two orgs
// can reach both (an org dropdown tops its sidebar) and a link names the org
// it is about. A new org comes into being with its first forge connection
// (git-bug 19b0a45); a global admin makes one from the org dropdown's last
// entry, New organization…, which opens `/orgs/_new` in the same frame. Every
// forge connection is added in one place, an org's Connections section, or
// that page for an org that does not exist yet. The connections that serve no
// org yet wait on that page too, and the dropdown entry counts them. The
// server enforces `Administer` on every request; the gating here only decides
// what to show.
//
// Someone who only maintains an environment of an org sees that org's
// settings with one section, Environments, and there only the environments
// they maintain. A Reader of an org opens one section, Repository differences,
// from the org's page.
//
// Pure functions over what `GET /v1/me` says of the caller, so the
// no-DOM vitest tier covers the table, the gating, the org dropdown, the user
// menu entries and the redirects.

export type SettingsGroupKind = "account" | "org";

export interface SettingsSection {
  id: string;
  label: string;
  /** One line for the command palette. */
  sub: string;
  /** The heading the section sits under in the sidebar. Sections of one group
   *  follow each other in the table. */
  group?: string;
}

/** What the gating reads from `GET /v1/me`. */
export interface SettingsCaller {
  can_administer: boolean;
  admin_orgs: string[];
  /** Holds a global `Administer` role: may create a new org (its first connection). */
  global_admin?: boolean;
  /** The environments whose protection rules they may change without being an
   *  admin of the org. */
  maintained_environments?: readonly { org: string; environment: string }[];
}

export const ACCOUNT_SECTIONS: readonly SettingsSection[] = [
  { id: "profile", label: "Profile", sub: "your sign-in accounts" },
  { id: "security", label: "Security", sub: "your passkeys and security events" },
  { id: "tokens", label: "API tokens", sub: "your tokens for the CLI and scripts" },
  { id: "connected-apps", label: "Connected apps", sub: "apps that act for you at a plugin endpoint" },
  { id: "appearance", label: "Appearance", sub: "palette and light or dark mode" },
];

// Four groups, each by what its sections are about. Connections first: without
// one there are no repositories, so nothing below it has anything to act on.
export const ORG_SECTIONS: readonly SettingsSection[] = [
  { id: "connections", label: "Connections", sub: "the forges this org is connected to", group: "Code" },
  { id: "repairs", label: "Repairs", sub: "repositories created again, and moves to another connection", group: "Code" },
  { id: "libraries", label: "Libraries", sub: "installed libraries", group: "Code" },
  { id: "plugins", label: "Plugins", sub: "installed plugins", group: "Code" },
  { id: "members", label: "Members", sub: "who holds which role", group: "People" },
  { id: "groups", label: "Groups", sub: "people an environment's approvers can name", group: "People" },
  { id: "service-accounts", label: "Service accounts", sub: "agents and services that act for no one person", group: "People" },
  { id: "tokens", label: "API tokens", sub: "every token issued in the org", group: "People" },
  { id: "environments", label: "Environments", sub: "where deploys land", group: "Deploys" },
  { id: "secrets", label: "Secrets", sub: "org-wide secrets", group: "Deploys" },
  { id: "cloud-identities", label: "Cloud identities", sub: "roles in outside clouds a Step can ask for", group: "Deploys" },
  { id: "policies", label: "Policies", sub: "CEL policies", group: "Guardrails" },
  { id: "differences", label: "Repository differences", sub: "where a repository's settings differ from the org's", group: "Guardrails" },
  { id: "security", label: "Security", sub: "step-up settings and the security event log", group: "Guardrails" },
];

/** An org's home section: where `/orgs/<org>/settings` opens, and where
 *  switching org lands when no section is in view. */
export const FIRST_ORG_SECTION = ORG_SECTIONS[0]!.id;

/** The one section someone who only maintains environments can open. */
const MAINTAINED_SECTION = "environments";

/** The section for whoever may read the org. */
const READERS_SECTION = "differences";

/**
 * The New organization page: a new org's first forge connection, for global
 * admins. It sits where an org's name goes in `/orgs/<org>/…`, and `_new`
 * cannot be an org's name (`_`-prefixed names are Scarab's own, and the
 * server refuses them), so it never shadows an org's pages.
 */
export const NEW_ORG_HREF = "/orgs/_new";

/** The org dropdown's value for New organization…. It holds a `/`, which no
 *  org name may, so it never equals an org. */
export const NEW_ORG_CHOICE = NEW_ORG_HREF;

export const accountHref = (section: string) => `/settings/${section}`;

export const orgHref = (org: string, section: string) =>
  `/orgs/${encodeURIComponent(org)}/settings/${section}`;

/** A member group's page. By id: a group can be renamed. */
export const groupHref = (org: string, id: string) =>
  `${orgHref(org, "groups")}/${encodeURIComponent(id)}/manage`;

/** A service account's page. */
export const serviceAccountHref = (org: string, id: string) =>
  `${orgHref(org, "service-accounts")}/${encodeURIComponent(id)}/manage`;

/** The library review page of `org`, without a query. */
export const libraryReviewHref = (org: string) => `${orgHref(org, "libraries")}/review`;

/** A route param (`:org`, `:env`), which the router leaves percent-encoded,
 *  decoded; a malformed escape stays as written. */
export function decodeParam(raw: string): string {
  try {
    return decodeURIComponent(raw);
  } catch {
    return raw;
  }
}

export function resolveSection(
  kind: SettingsGroupKind,
  id: string | undefined,
): SettingsSection | undefined {
  const table = kind === "account" ? ACCOUNT_SECTIONS : ORG_SECTIONS;
  return table.find((s) => s.id === id);
}

/**
 * The href of the sidebar section `pathname` sits in: the section's own URL,
 * or the section a page under it belongs to (`…/environments/<name>/manage` is
 * in Environments, `…/libraries/review` in Libraries). The sidebar link and
 * the narrow-screen section dropdown both mark this one. `null` outside settings or
 * for a section that does not exist.
 *
 * The org is decoded and escaped again with `orgHref`, so the result
 * compares equal to the hrefs `navGroup` builds however the path spelled it.
 */
export function activeSectionHref(pathname: string): string | null {
  const parts = pathname.split("/").filter((p) => p !== "");
  if (parts[0] === "settings" && parts[1] !== undefined) {
    return resolveSection("account", parts[1]) ? accountHref(parts[1]) : null;
  }
  if (parts[0] === "orgs" && parts[1] !== undefined && parts[2] === "settings" && parts[3] !== undefined) {
    return resolveSection("org", parts[3]) ? orgHref(decodeParam(parts[1]), parts[3]) : null;
  }
  return null;
}

/** May `who` administer `org`? Presentation only; the server decides. */
export const administers = (who: SettingsCaller | undefined, org: string | undefined) =>
  !!who && !!org && who.can_administer && who.admin_orgs.includes(org);

/** The names of `org`'s environments `who` maintains. */
export const maintainedIn = (who: SettingsCaller | undefined, org: string): string[] =>
  (who?.maintained_environments ?? []).filter((e) => e.org === org).map((e) => e.environment);

/** May `who` change the protection rules of `org`'s `env` as its maintainer?
 *  Presentation only; the server decides. */
export const maintains = (who: SettingsCaller | undefined, org: string, env: string) =>
  maintainedIn(who, org).includes(env);

/** The orgs `who` maintains an environment of and does not administer, sorted. */
export function maintainedOrgs(who: SettingsCaller): string[] {
  const orgs = new Set((who.maintained_environments ?? []).map((e) => e.org));
  return [...orgs].filter((org) => !administers(who, org)).sort();
}

/** What a page may change of one environment: everything, its protection
 *  rules, or nothing (the Helm chart owns it, or it is not theirs). */
export type EnvironmentAccess = "all" | "rules" | "none";

export function environmentAccess(
  who: SettingsCaller | undefined,
  org: string,
  env: string,
  ownedByChart: boolean,
): EnvironmentAccess {
  if (ownedByChart) return "none";
  if (administers(who, org)) return "all";
  return maintains(who, org, env) ? "rules" : "none";
}

/** The one section the org's Readers open too. `GET /v1/me` does not say whose
 *  org somebody reads, so the section itself asks the server and says so when
 *  they do not; it is offered where the org is known to be read, on its page. */
export const isReadersSection = (section: string | undefined) => section === READERS_SECTION;

/** May `who` open `section` of `org`'s settings, or the page of its `env`? */
export function opensOrgSection(
  who: SettingsCaller | undefined,
  org: string,
  section: string | undefined,
  env?: string,
): boolean {
  if (administers(who, org)) return true;
  if (section !== MAINTAINED_SECTION) return false;
  return env === undefined ? maintainedIn(who, org).length > 0 : maintains(who, org, env);
}

export interface NavItem {
  id: string;
  label: string;
  /** The heading it sits under, when the page groups its sections. */
  group?: string;
  href: string;
}

/** One entry of the org dropdown. */
export interface OrgChoice {
  org: string;
  /** False only for the org in the URL when none of its settings are the
   *  caller's to open: the dropdown shows it, but it cannot be picked. */
  pickable: boolean;
}

/** The sidebar of one settings page: one group, never the others. */
export interface NavGroup {
  kind: SettingsGroupKind;
  heading: string;
  /** The org this page configures (org page only); undefined on the New
   *  organization page. */
  org?: string;
  /** The org dropdown's orgs (org page only). */
  orgs?: OrgChoice[];
  /** The dropdown ends with New organization… (global admins, org page only). */
  newOrg?: boolean;
  items: NavItem[];
}

export const GROUP_HEADINGS: Record<SettingsGroupKind, string> = {
  account: "Account settings",
  org: "Organization settings",
};

/** The label of the org dropdown's last entry and of its page. */
export const NEW_ORG_LABEL = "New organization";

/**
 * The New organization entry as the org dropdown (`ellipsis`) and the
 * palette name it: with the count of forge connections that serve no
 * organization yet, when there are any. They wait on that page for a global
 * admin to choose one.
 */
export function newOrgEntryLabel(waiting: number, ellipsis: boolean): string {
  const base = ellipsis ? `${NEW_ORG_LABEL}…` : NEW_ORG_LABEL;
  return waiting > 0 ? `${base} (${waiting} waiting)` : base;
}

/** Is the org dropdown shown? Only on an org page, and only when it offers
 *  something: an org, or New organization…. */
export const showsOrgPick = (g: NavGroup) => (g.orgs?.length ?? 0) > 0 || !!g.newOrg;

/** The orgs `who` administers, sorted. */
export function administeredOrgs(who: SettingsCaller): string[] {
  return who.can_administer ? [...who.admin_orgs].sort() : [];
}

/** The orgs whose settings `who` can open: those they administer, then those
 *  they maintain an environment of. */
const settingsOrgs = (who: SettingsCaller): string[] => [...administeredOrgs(who), ...maintainedOrgs(who)];

/**
 * The orgs of the org dropdown at the top of an org page's sidebar: every org
 * whose settings `who` can open, shown even when there is only one so the control is
 * always in the same place. When the org in the URL (`current`; undefined on
 * the New organization page) is not one of them, it is listed too, not
 * pickable, so the dropdown still names the page's org. Empty for a caller
 * who can open no org's settings and is not a global admin: no dropdown.
 */
export function orgChoices(who: SettingsCaller, current: string | undefined): OrgChoice[] {
  const orgs = settingsOrgs(who);
  if (orgs.length === 0 && !who.global_admin) return [];
  const out: OrgChoice[] = orgs.map((org) => ({ org, pickable: true }));
  if (current !== undefined && !orgs.includes(current)) out.unshift({ org: current, pickable: false });
  return out;
}

/** Where picking `target` in the org dropdown goes: the same section in that
 *  org, or its home when no known section is in view or `who` cannot open
 *  that one there. */
export function orgSwitchHref(target: string, section: string | undefined, who?: SettingsCaller): string {
  if (who && !opensOrgSection(who, target, section)) return groupHome("org", target, who);
  return resolveSection("org", section) ? orgHref(target, section!) : groupHome("org", target, who);
}

/** Where picking `value` in the org dropdown goes: New organization… opens
 *  its page, an org goes where `orgSwitchHref` says. */
export function orgPickHref(value: string, section: string | undefined, who?: SettingsCaller): string {
  return value === NEW_ORG_CHOICE ? NEW_ORG_HREF : orgSwitchHref(value, section, who);
}

/**
 * The sidebar of the settings page of `kind` (with `org` the org in the URL
 * on an org page, undefined on the New organization page): that page's
 * sections only. Account settings and an org's settings are separate pages;
 * the user menu links each one (`settingsMenu`).
 *
 * An org page lists its sections only to an admin of that org, and
 * Environments alone to someone who maintains one of its environments. The New
 * organization page lists none: the org has none until it exists.
 */
export function navGroup(who: SettingsCaller, kind: SettingsGroupKind, org?: string): NavGroup {
  const heading = GROUP_HEADINGS[kind];
  if (kind === "org") {
    return {
      kind,
      heading,
      org,
      orgs: orgChoices(who, org),
      newOrg: !!who.global_admin,
      items:
        org === undefined
          ? []
          : ORG_SECTIONS.filter((s) => opensOrgSection(who, org, s.id)).map((s) => ({
              id: s.id,
              label: s.label,
              group: s.group,
              href: orgHref(org, s.id),
            })),
    };
  }
  return {
    kind,
    heading,
    items: ACCOUNT_SECTIONS.map((s) => ({ id: s.id, label: s.label, href: accountHref(s.id) })),
  };
}

/** Top-level paths that are not an org (`/:org/:repo` sits below them). */
const NOT_AN_ORG = new Set(["settings", "orgs", "account", "security"]);

/**
 * The org `pathname` is about, or undefined: `/<org>/<repo>/…` and
 * `/orgs/<org>/settings/…`. Decoded.
 */
export function contextOrg(pathname: string): string | undefined {
  const parts = pathname.split("/").filter((p) => p !== "");
  if (parts[0] === "orgs" && parts[1] !== undefined && parts[2] === "settings") return decodeParam(parts[1]);
  if (parts.length >= 2 && !NOT_AN_ORG.has(parts[0]!)) return decodeParam(parts[0]!);
  return undefined;
}

export interface MenuEntry {
  kind: SettingsGroupKind;
  label: string;
  /** One line for the command palette. */
  sub: string;
  href: string;
}

/**
 * The settings entries of the user menu, one per settings page `who` can
 * use. Organization settings opens the org of the page in view when the
 * caller can open its settings (`pathname`, see `contextOrg`), else the first
 * they can; for a global admin with none, the New organization page; it is
 * left out for anyone else.
 */
export function settingsMenu(who: SettingsCaller, pathname: string): MenuEntry[] {
  const out: MenuEntry[] = [
    {
      kind: "account",
      label: GROUP_HEADINGS.account,
      sub: "your profile, security and API tokens",
      href: groupHome("account"),
    },
  ];
  const orgs = settingsOrgs(who);
  const here = contextOrg(pathname);
  const org = here !== undefined && orgs.includes(here) ? here : orgs[0];
  if (org !== undefined) {
    out.push({ kind: "org", label: GROUP_HEADINGS.org, sub: org, href: groupHome("org", org, who) });
  } else if (who.global_admin) {
    out.push({ kind: "org", label: GROUP_HEADINGS.org, sub: "new organization", href: NEW_ORG_HREF });
  }
  return out;
}

/** Where a group's URL with no section opens (`/orgs/<org>/settings`): its
 *  first section, or Environments for `who` maintains some there and does
 *  not administer the org. */
export function groupHome(kind: SettingsGroupKind, org?: string, who?: SettingsCaller): string {
  if (kind === "org" && org !== undefined) {
    const only = !administers(who, org) && maintainedIn(who, org).length > 0;
    return orgHref(org, only ? MAINTAINED_SECTION : FIRST_ORG_SECTION);
  }
  return accountHref(ACCOUNT_SECTIONS[0]!.id);
}

/**
 * Where `/settings` lands: the first org's first section; for a global admin
 * with no org yet, the New organization page (an org comes to exist with its
 * first connection); for a maintainer, the environments of the first org they
 * maintain one in; else your profile.
 */
export function settingsHome(who: SettingsCaller): string {
  const org = who.can_administer ? who.admin_orgs[0] : undefined;
  if (org) return groupHome("org", org);
  if (who.global_admin) return NEW_ORG_HREF;
  const maintained = maintainedOrgs(who)[0];
  if (maintained) return groupHome("org", maintained, who);
  return groupHome("account");
}

/**
 * Where `who` adds a forge connection: the Connections section of their
 * first org, the New organization page for a global admin with no org, or
 * `null` for a caller who may do neither.
 */
export function addConnectionHref(who: SettingsCaller): string | null {
  const org = who.can_administer ? who.admin_orgs[0] : undefined;
  if (org) return orgHref(org, "connections");
  return who.global_admin ? NEW_ORG_HREF : null;
}

/**
 * Where an old settings URL now lives, keeping its query string (an old
 * `/account?identity_linked=…` or `/account/security?enroll=1` link still
 * lands on the right section, and an old filtered event log link keeps its
 * filters). `null` when `pathname` is not an old URL.
 */
export function legacyRedirect(pathname: string, search: string, who: SettingsCaller): string | null {
  const path = pathname.replace(/\/+$/, "") || "/";
  switch (path) {
    case "/account":
      return accountHref("profile") + search;
    case "/account/security":
      return accountHref("security") + search;
    case "/settings":
      return settingsHome(who) + search;
    case "/settings/libraries/review": {
      const org = who.admin_orgs[0];
      return org ? `${libraryReviewHref(org)}${search}` : settingsHome(who);
    }
    default:
      break;
  }
  // The former Event log section of an org: the log is now under the
  // Security section's step-up settings, and reads the same query params.
  const parts = path.split("/").filter((p) => p !== "");
  if (parts.length === 4 && parts[0] === "orgs" && parts[2] === "settings" && parts[3] === "events") {
    return orgHref(decodeParam(parts[1]!), "security") + search;
  }
  // The former Server administration page, whose one section (Connect a
  // forge) made a new org: now the New organization page.
  if (path === "/settings/server" || path.startsWith("/settings/server/")) {
    return who.global_admin ? NEW_ORG_HREF : settingsHome(who);
  }
  return null;
}

export interface PaletteEntry {
  label: string;
  sub: string;
  href: string;
}

/** Every settings section `who` can reach, for the ⌘K palette. `waiting`
 *  counts the connections that serve no organization (global admins only). */
export function paletteEntries(who: SettingsCaller, waiting = 0): PaletteEntry[] {
  const out: PaletteEntry[] = ACCOUNT_SECTIONS.map((s) => ({
    label: `${s.label} · your account`,
    sub: s.sub,
    href: accountHref(s.id),
  }));
  const orgs = who.admin_orgs.filter((o) => administers(who, o));
  for (const org of [...orgs, ...maintainedOrgs(who)]) {
    for (const s of ORG_SECTIONS.filter((s) => opensOrgSection(who, org, s.id))) {
      out.push({ label: `${s.label} · ${org}`, sub: s.sub, href: orgHref(org, s.id) });
    }
  }
  if (who.global_admin) {
    out.push({
      label: newOrgEntryLabel(waiting, false),
      sub:
        waiting > 0
          ? "a new organization, or a home for a connection that serves none"
          : "a new organization's first forge connection",
      href: NEW_ORG_HREF,
    });
  }
  return out;
}
