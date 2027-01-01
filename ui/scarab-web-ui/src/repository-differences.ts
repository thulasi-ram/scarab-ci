// What the Repository differences page says and where its rows lead, without
// Solid, so it runs under the node test tier.
import type { Difference, RepositoryDifferences } from "./api/client";
import { environmentHref } from "./org-environments";
import { policyEditHref } from "./policy-editor";
import { repoSettingsHref } from "./repo-settings-nav";
import { orgHref } from "./settings-nav";

/** The verdicts the page filters by, the weakest first. A setting that is the
 *  repository's own is listed only for a repository that is not enabled. */
export const VERDICTS = ["weaker", "different", "stricter"] as const;
export type Verdict = (typeof VERDICTS)[number];

const VERDICT_TONE: Record<string, "warn" | "plain" | "ok" | "muted"> = {
  weaker: "warn",
  different: "plain",
  stricter: "ok",
  own: "muted",
};
export const verdictTone = (verdict: string) => VERDICT_TONE[verdict] ?? "plain";

/** Each kind of setting: one, and several. */
const KINDS: Record<string, readonly [string, string]> = {
  environment_rules: ["Environment rules", "sets of environment rules"],
  privilege_grant: ["Privilege grant", "privilege grants"],
  policy_exception: ["Policy exception", "policy exceptions"],
  policy: ["Policy", "policies"],
  cloud_identity: ["Cloud identity", "cloud identities"],
  secret: ["Secret", "secrets"],
};
export const DIFFERENCE_KINDS = Object.keys(KINDS);

/** A kind in words; an unknown (newer) kind is shown verbatim. */
export const kindLabel = (kind: string) => KINDS[kind]?.[0] ?? kind;

const ONE: Record<string, string> = { environment_rules: "1 set of environment rules" };
const counted = (n: number, kind: string) =>
  n === 1 ? (ONE[kind] ?? `1 ${kindLabel(kind).toLowerCase()}`) : `${n} ${KINDS[kind]?.[1] ?? kind}`;

const plural = (n: number, one: string, many = `${one}s`) => `${n} ${n === 1 ? one : many}`;

export const summaryText = (s: RepositoryDifferences["summary"]) =>
  `${s.differing} of ${plural(s.repositories, "repository", "repositories")} ${s.differing === 1 ? "differs" : "differ"}`;

export const settingsText = (n: number) => plural(n, "setting");

/** What the list leaves out, or nothing when every part was read. */
export function notShown(d: Pick<RepositoryDifferences, "secrets" | "cloud_identities">, org: string): string[] {
  const parts = [
    ["Secrets", d.secrets],
    ["Cloud identities", d.cloud_identities],
  ] as const;
  const of = (state: string) => parts.filter(([, s]) => s === state).map(([name]) => name);
  const join = (names: string[]) =>
    names.map((n, i) => (i === 0 ? n : n.toLowerCase())).join(" and ");
  const out: string[] = [];
  const hidden = of("admin_only");
  if (hidden.length > 0) {
    out.push(`${join(hidden)} are not in this list. Only an admin of ${org} can read their names.`);
  }
  const failed = of("failed");
  if (failed.length > 0) {
    out.push(`${join(failed)} could not be read, so they are not in this list. There may be differences in them.`);
  }
  return out;
}

/** What reaches one repository alone, and is listed on other pages. */
export function elsewhereText(e: RepositoryDifferences["elsewhere"]): string {
  const parts = [
    plural(e.roles, "role"),
    plural(e.tokens, "API token"),
    plural(e.service_account_roles, "service account role"),
  ];
  return `${parts[0]}, ${parts[1]} and ${parts[2]} reach a single repository`;
}

export interface Opens {
  label: string;
  href: string;
}

/** The page that changes `d`, for somebody who administers the org or not:
 *  `null` when it is not theirs to open. A repository that is not enabled has
 *  no pages. */
export function opens(org: string, d: Difference, admin: boolean): Opens | null {
  const environment = d.environment ?? d.name;
  switch (d.kind) {
    case "privilege_grant":
      return admin ? { label: `Open ${environment}`, href: environmentHref(org, environment) } : null;
    case "policy_exception":
      return admin && d.id ? { label: "Open policy", href: policyEditHref(org, d.id) } : null;
  }
  if (d.repository_state === "left") return null;
  switch (d.kind) {
    case "environment_rules":
      return {
        label: "Open environments",
        href: `/${encodeURIComponent(org)}/${encodeURIComponent(d.repository)}?tab=environments`,
      };
    case "policy":
      return { label: "Open policies", href: repoSettingsHref(org, d.repository, "policies") };
    case "cloud_identity":
      return { label: "Open cloud identities", href: repoSettingsHref(org, d.repository, "cloud-identities") };
    case "secret":
      return { label: "Open secrets", href: repoSettingsHref(org, d.repository, "secrets") };
    default:
      return null;
  }
}

/** The org's event log at the changes of `d`. */
export function historyHref(org: string, d: Difference): string {
  const environment = d.environment ?? d.name;
  const target =
    d.kind === "environment_rules" || d.kind === "privilege_grant"
      ? `${org}/${environment}/${d.repository}`
      : d.kind === "secret"
        ? [org, d.repository, d.environment, d.name].filter(Boolean).join("/")
        : (d.id ?? d.name);
  return `${orgHref(org, "security")}?${new URLSearchParams({ events: "all", target })}`;
}

/** The page's address, at one kind of setting. */
export const differencesHref = (org: string, kind?: string) =>
  `${orgHref(org, "differences")}${kind ? `?${new URLSearchParams({ kind })}` : ""}`;

/** What an org page says of `kinds`, a link for each that has any. */
export function countLinks(org: string, byKind: Record<string, number>, kinds: readonly string[]): Opens[] {
  return kinds
    .filter((kind) => (byKind[kind] ?? 0) > 0)
    .map((kind) => ({ label: counted(byKind[kind]!, kind), href: differencesHref(org, kind) }));
}
