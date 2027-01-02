// Pure rules behind the Connections section (git-bug 19b0a45): a forge
// connection serves one org, and the org is the forge account that owns the
// repositories it binds. The server enforces every rule here; these only
// decide what the page offers, so the no-DOM vitest tier covers them.
import type { Chip } from "./libraries";

/** What these rules read from a connection. */
export interface ConnectionLike {
  org?: string | null;
}

/**
 * The connections that serve no org yet. Only a global admin is sent them,
 * and only a global admin can act on them.
 */
export function unassignedConnections<T extends ConnectionLike>(conns: readonly T[]): T[] {
  return conns.filter((c) => c.org == null);
}

/** What a re-sync answered, as one line under the connection. */
export function resyncNote(r: {
  available: string[];
  moved?: string[];
  confirmed: number;
  skipped?: string[];
}): string {
  const repos = (n: number) => (n === 1 ? "repository" : "repositories");
  const parts = [`${r.confirmed} enabled ${repos(r.confirmed)} confirmed.`];
  const moved = r.moved ?? [];
  if (moved.length > 0) {
    parts.push(`Moved ${moved.length} ${repos(moved.length)} to this connection: ${moved.join(", ")}.`);
  }
  if (r.available.length > 0) {
    parts.push(
      `${r.available.length} ${repos(r.available.length)} not enabled: ${r.available.join(", ")}. Enable them on the organization page.`,
    );
  }
  const skipped = r.skipped ?? [];
  if (skipped.length > 0) {
    parts.push(
      `Not listed: ${skipped.join(", ")} (owned by another account, or enabled through another connection).`,
    );
  }
  return parts.join(" ");
}

/**
 * Why `name` cannot name a new org, or null when it can. The org is the forge
 * account that owns the repositories, so it is one path segment. Names that
 * start with `_` are reserved for Scarab's own use.
 */
export function orgNameProblem(name: string): string | null {
  const n = name.trim();
  if (n === "") return "Name the organization.";
  if (n.startsWith("_")) return "Names that start with _ are reserved.";
  if (/[\s/]/.test(n)) return "Use the forge account name alone, without spaces or slashes.";
  return null;
}

/** A connection's kind as people name the forge: `GitHub`, `Forgejo`. */
export function forgeName(kind: string | null | undefined): string {
  if (kind === "github") return "GitHub";
  if (kind === "forgejo") return "Forgejo";
  return "the forge";
}

/** What a connection's list row and page read. */
export interface ConnectionSummaryLike {
  kind: string;
  base_url: string;
  web_url: string;
  credential_present: boolean;
  last_delivery_at?: number | null;
  managed_by_config: boolean;
  credential_ref?: string;
  /** The GitHub App the org registered that the connection mints with; absent for the server's App. */
  github_app_id?: number | null;
  /** The last check, on this server, of whether that App reaches the connection's installation. */
  installation_check?: InstallationCheckLike | null;
}

/** What GitHub answered when asked, with the minting App's key, about a
 *  connection's installation. */
export interface InstallationCheckLike {
  status: string;
  installation_id: number;
  app_id: number;
  server_app: boolean;
  detail?: string | null;
}

/** "the server's GitHub App (6093020)", "GitHub App 4743618". */
function appName(c: Pick<InstallationCheckLike, "app_id" | "server_app">): string {
  return c.server_app ? `the server's GitHub App (${c.app_id})` : `GitHub App ${c.app_id}`;
}

/** Whether the check found a problem: the App has no such installation. */
export function installationUnreachable(c: InstallationCheckLike): boolean {
  return c.status === "not_found";
}

/**
 * The connection page's line for an installation check. A failed call says
 * it could not check; only GitHub's 404 says the installation is not the
 * App's.
 */
export function installationLine(c: InstallationCheckLike): string {
  const app = appName(c);
  if (c.status === "reachable") return `${app} reaches installation ${c.installation_id}.`;
  if (c.status === "not_found") {
    const first = app.charAt(0).toUpperCase() + app.slice(1);
    return `${first} has no installation ${c.installation_id}, so every token request for this connection fails. The installation probably belongs to another GitHub App, or was removed.`;
  }
  return `Could not ask GitHub about installation ${c.installation_id}${c.detail ? `: ${c.detail}` : "."}`;
}

/**
 * What a connection's "last delivery" counts, under the time on its page.
 * A connection of an App the organization registered shares it with that
 * App's other installations; the server's App and token connections are
 * not told apart; a Forgejo connection counts its own endpoint only.
 */
export function lastDeliveryNote(c: Pick<ConnectionSummaryLike, "kind" | "github_app_id">): string {
  if (c.kind === "forgejo") {
    return "The latest delivery to this connection's own webhook endpoint. Deliveries to the old shared endpoint, /webhooks/forgejo, are not counted.";
  }
  if (c.kind === "github") {
    const app = c.github_app_id ?? null;
    return app != null
      ? `The latest delivery to GitHub App ${app}, for any of its installations.`
      : "The latest delivery signed with the server's GitHub webhook secret: the server's App and token connections share it, so it may be for another connection.";
  }
  return "The latest delivery recorded for this connection.";
}

/**
 * The host people know a connection by: the forge's web host (`github.com`,
 * `git.acme.dev`), not the API host (`api.github.com`). A URL that does not
 * parse is shown as written.
 */
export function connectionHost(c: { web_url: string; base_url: string }): string {
  const raw = c.web_url || c.base_url;
  try {
    return new URL(raw).host || raw;
  } catch {
    return raw;
  }
}

/** The address of one connection's page, under the org's Connections. */
export function connectionHref(org: string, id: string): string {
  return `/orgs/${encodeURIComponent(org)}/settings/connections/${encodeURIComponent(id)}`;
}

/**
 * What is wrong with a connection, most urgent first: a credential that does
 * not resolve, then an installation the minting App could not reach (or could
 * not ask about) at the last check. A healthy connection carries none.
 */
export function connectionChips(c: ConnectionSummaryLike): Chip[] {
  const out: Chip[] = [];
  if (!c.credential_present) {
    out.push({
      label: "credential missing",
      tone: "danger",
      title: "The credential's handle does not resolve, so Scarab cannot reach the forge.",
    });
  }
  const check = c.installation_check ?? null;
  if (check != null && installationUnreachable(check)) {
    out.push({
      label: "installation unreachable",
      tone: "danger",
      title: `At the last check, ${appName(check)} had no installation ${check.installation_id}, so token requests fail. The installation probably belongs to another GitHub App.`,
    });
  } else if (check != null && check.status === "unknown") {
    out.push({
      label: "installation check failed",
      tone: "muted",
      title: `The last check of installation ${check.installation_id} could not ask GitHub${check.detail ? `: ${check.detail}` : "."}`,
    });
  }
  return out;
}

/**
 * The quiet facts under a connection's row: its last delivery (`ago` says how
 * long since), the App it mints with when the org registered it, and that the
 * server's configuration owns it.
 */
export function connectionNotes(c: ConnectionSummaryLike, ago: (at: number) => string): string[] {
  const app = c.github_app_id ?? null;
  return [
    c.last_delivery_at != null ? `last delivery ${ago(c.last_delivery_at)}` : "no deliveries yet",
    ...(app != null ? [`GitHub App ${app}`] : []),
    ...(c.managed_by_config ? ["managed by configuration"] : []),
  ];
}

/** Where a connection's own management lives, when the forge has such a page.
 *  GitHub App installations are managed per account on github.com; the exact
 *  installation page is not in the model, so this is the account's list. */
export function manageUrl(c: { kind: string; web_url: string }): string | null {
  return c.kind === "github" ? `${c.web_url}/settings/installations` : null;
}

/** "1 enabled repository", "7 enabled repositories". */
export function enabledReposLabel(n: number): string {
  return `${n} enabled ${n === 1 ? "repository" : "repositories"}`;
}

/** What the waiting panel reads from a connection. */
export interface WaitingLike {
  kind: string;
  web_url: string;
  enabled_repos: number;
  installation_id?: number | null;
  account_id?: number | null;
  account_login?: string | null;
}

/**
 * What the New organization page says of a connection that serves no org.
 * `facts`: its forge and host, and the forge account (its login and immutable
 * id, as the last installation delivery recorded them). `notes`: its
 * installation id (GitHub) and how many repositories are enabled through it.
 * Two waiting connections of different accounts differ here even with nothing
 * enabled.
 */
export function waitingFacts(c: WaitingLike): { facts: string[]; notes: string[] } {
  const account = accountLabel(c);
  return {
    facts: [
      `${forgeName(c.kind)} · ${c.web_url.replace(/^https?:\/\//, "")}`,
      ...(account != null ? [`account ${account}`] : []),
    ],
    notes: [
      ...(c.installation_id != null ? [`installation ${c.installation_id}`] : []),
      c.enabled_repos === 0 ? "no enabled repositories" : enabledReposLabel(c.enabled_repos),
    ],
  };
}

/** `acme (id 4321)`, the id alone while no login is recorded, or null when
 *  neither is known. */
export function accountLabel(c: Pick<WaitingLike, "account_id" | "account_login">): string | null {
  const login = c.account_login?.trim() || null;
  const id = c.account_id ?? null;
  if (login != null && id != null) return `${login} (id ${id})`;
  if (login != null) return login;
  return id != null ? `id ${id}` : null;
}

/**
 * Why `name` cannot name a new org made from a waiting connection, or null
 * when it can: `orgNameProblem`, and a name that is already an org's (that
 * is an assignment, which the other action makes).
 */
export function newOrgNameProblem(name: string, orgs: readonly string[]): string | null {
  const problem = orgNameProblem(name);
  if (problem != null) return problem;
  const n = name.trim();
  return orgs.includes(n) ? `${n} is already an organization. Assign the connection to it instead.` : null;
}

/** The first line of the New organization page's waiting panel, for `n`
 *  connections. */
export function waitingIntro(n: number): string {
  return n === 1
    ? "Scarab could not prove this account owns an organization of the same name, so it serves none until you choose."
    : "Scarab could not prove these accounts own organizations of the same names, so they serve none until you choose.";
}

/** What the Remove dialog and the Members page read of an org's roles from the
 *  forge. */
export interface ForgeRolesLike {
  people: number;
  including_you: boolean;
  admins_kept: number;
  only_connection?: string | null;
  unchecked?: {
    people: number;
    reason: "no_connection" | "other_forge" | "no_answer";
    since?: number | null;
  } | null;
}

/** How an org with no connection left is connected again. An installation of
 *  the server's own GitHub App does not join an org that exists. */
function connectAgain(org: string, c: { kind: string; github_app_id?: number | null }): string {
  if (c.kind !== "github") return "add a connection again";
  return c.github_app_id != null
    ? "choose Find installations on its GitHub App"
    : `register a GitHub App of ${org}'s own, as installing the server's App again does not connect ${org}`;
}

/** What removing connection `c` of `org` does to the roles the forge gave, in
 *  paragraphs; none when another connection still checks them. */
export function lastConnectionNotes(
  org: string,
  c: { id: string; kind: string; github_app_id?: number | null },
  r: ForgeRolesLike,
): string[] {
  if (r.only_connection !== c.id) return [];
  const notes: string[] = [];
  if (r.people > 0) {
    notes.push(
      `It is the only connection of ${org}, so nothing would tell Scarab any more who leaves. ` +
        `${r.people} ${r.people === 1 ? "person loses" : "people lose"} the roles the forge gave them there, at once` +
        `${r.including_you ? ", and you are one of them" : ""}. Roles an admin gave stay.`,
      `To give them back, an admin of ${org} has to ${connectAgain(org, c)}, enable the repositories, and use ` +
        "Re-sync collaborators on each one's Access page. " +
        "API tokens and places on approver lists and in groups are kept, and do nothing for somebody with no role left.",
    );
  }
  if (r.admins_kept > 0) {
    notes.push(
      `${r.admins_kept} ${r.admins_kept === 1 ? "admin keeps a role" : "admins keep a role"} the forge gave, because nobody else can administer ${org}.`,
    );
  }
  return notes;
}

/** The Members page's warning that nobody checks roles the forge gave, or null
 *  while somebody does. `when` words a time. */
export function uncheckedRolesNote(r: ForgeRolesLike, when: (at: number) => string): string | null {
  const u = r.unchecked;
  if (!u) return null;
  const why = {
    no_connection: "no connection serves this org",
    other_forge: "no connection of this org is on the forge they signed in through",
    no_answer: "the forge does not answer the org's connection",
  }[u.reason];
  const one = u.people === 1;
  return (
    `Nobody checks whether ${u.people} ${one ? "person" : "people"} with a role from the forge ${one ? "is" : "are"} still there: ${why}` +
    `${u.since != null ? `, since ${when(u.since)}` : ""}. ` +
    "Somebody who leaves keeps the role until an admin revokes it."
  );
}
