// Forge connections in the mock, the org page's repository list, and the
// org's Diagnoses and their Repair (one repository created again on the forge,
// and moves checked from a repository's Settings tab or the Repairs page; a
// Repair from the page closes it for the life of the page).
import type { components } from "../api/schema";
import type { CheckedMove, CheckMovesResult, RepairMovesBody, RepairMovesResult } from "../api/connections";
import { paginate } from "../org-page";
import { ago, json, min, now } from "./base";
import { proj, projects } from "./runs";
import { me } from "./identity";

// One healthy GitHub connection covering the acme repos.
// Each connection serves one org (git-bug 19b0a45); `org: null` is unassigned
// and listed to global admins only.
export const connections: components["schemas"]["ConnectionDto"][] = [
  {
    id: "gh-acme",
    org: "acme",
    kind: "github",
    base_url: "https://api.github.com",
    web_url: "https://github.com",
    credential_ref: "github-app",
    credential_present: true,
    last_delivery_at: ago(240000),
    // Counted from the org page's list when it is served (`withCounts`).
    enabled_repos: 0,
    supports_resync: true,
    supports_preflight: true,
    managed_by_config: false,
    account_id: 12,
    account_login: "acme",
  },
  // The same account through a GitHub App acme registered: the connection its
  // Projects can move to.
  {
    id: "gh-install-90533",
    org: "acme",
    kind: "github",
    base_url: "https://api.github.com",
    web_url: "https://github.com",
    credential_ref: "github-app-771204",
    credential_present: true,
    last_delivery_at: ago(900_000),
    enabled_repos: 0,
    supports_resync: true,
    supports_preflight: true,
    managed_by_config: false,
    installation_id: 90533,
    github_app_id: 771204,
    account_id: 12,
    account_login: "acme",
  },
  // A self-hosted Forgejo connection: the kind added here by an admin.
  {
    id: "forgejo-7f3a91c2",
    org: "acme",
    kind: "forgejo",
    base_url: "https://git.acme.dev",
    web_url: "https://git.acme.dev",
    credential_ref: "forgejo-7f3a91c2-credential",
    credential_present: true,
    last_delivery_at: ago(3_600_000),
    enabled_repos: 0,
    supports_resync: true,
    // Forgejo tokens are not introspectable, so the preflight line is not
    // offered for them at all (the endpoint would only answer "unknown").
    supports_preflight: false,
    managed_by_config: false,
  },
  // Two installations that serve no org yet. 90211 is the App installed on
  // the `acme` account again, under an installation whose account id no acme
  // connection records, so the delivery could not prove it is acme's account.
  // 90377 was registered before connections served orgs (a legacy
  // connection), for an account no org has the name of; its delivery a day
  // ago recorded the login. Each lists its account login and id.
  {
    id: "github-install-90211",
    org: null,
    kind: "github",
    base_url: "https://api.github.com",
    web_url: "https://github.com",
    credential_ref: "github-app",
    credential_present: true,
    last_delivery_at: null,
    enabled_repos: 0,
    supports_resync: true,
    supports_preflight: false,
    managed_by_config: false,
    installation_id: 90211,
    account_id: 1029384,
    account_login: "acme",
  },
  {
    id: "github-install-90377",
    org: null,
    kind: "github",
    base_url: "https://api.github.com",
    web_url: "https://github.com",
    credential_ref: "github-app",
    credential_present: true,
    last_delivery_at: ago(86_400_000),
    enabled_repos: 0,
    supports_resync: true,
    supports_preflight: false,
    managed_by_config: false,
    installation_id: 90377,
    account_id: 5530911,
    account_login: "umbrella",
  },
];

/**
 * Why the server refuses to assign `conn` to `org`, as it words it
 * (`admin_assign_refusal`): an org served by a connection to another forge or
 * host, or an org that exists and no connection serves. Bound repositories of
 * another owner are not modelled: no waiting connection here binds any.
 */
export function assignRefusal(conn: components["schemas"]["ConnectionDto"], org: string): string | null {
  const servers = connections.filter((c) => c.id !== conn.id && c.org === org);
  const other = servers.find((c) => c.kind !== conn.kind || c.base_url !== conn.base_url);
  if (other) {
    return `org \`${org}\` has connection \`${other.id}\` to ${other.base_url}, another forge or host than ${conn.base_url}; an account of the same name there is not known to be the same account`;
  }
  if (servers.length === 0 && me.admin_orgs.includes(org)) {
    return `org \`${org}\` exists but no connection serves it, so nothing shows that the account \`${org}\` on ${conn.base_url} is the same account`;
  }
  return null;
}

// A correctly-configured App (git-bug 90644c6). The interesting fixture is the
// degraded one, but the demo stack shows a healthy install — the gap list is
// exercised by the server tests, not by screenshots.
export const connectionPreflight = {
  id: "gh-acme",
  kind: "github",
  status: "ok",
  checked: true,
  unavailable_reason: null,
  required: [],
  missing: [],
  granted_permissions: [
    { name: "contents", level: "read" },
    { name: "metadata", level: "read" },
    { name: "statuses", level: "write" },
  ],
  subscribed_events: ["push", "pull_request"],
};

// ── /v1/orgs/acme/repos: the org page's repository list ─────────────────
// Every acme repository the two connections reach: the projects in runs.ts are
// enabled (and infra, through Forgejo), the rest are not. 33 of them, so the
// list runs to two pages of 25. Enable and Disable flip `enabled` here and
// add or drop the project on /v1/repos, as the server would.
type OrgRepoDto = components["schemas"]["OrgRepoDto"];
const orgRepo = (
  name: string,
  connection: "gh-acme" | "forgejo-7f3a91c2",
  enabled: boolean,
  unreachable_since: number | null = null,
): OrgRepoDto => ({
  owner: "acme",
  name,
  enabled,
  project: enabled ? name : null,
  unreachable_since,
  connection_id: connection,
  kind: connection === "gh-acme" ? "github" : "forgejo",
  repo_url:
    connection === "gh-acme" ? `https://github.com/acme/${name}` : `https://git.acme.dev/acme/${name}`,
  can_change: true,
  managed_by_config: false,
  webhook: enabled && connection !== "gh-acme" ? "own" : null,
});
export const orgRepos: OrgRepoDto[] = [
  ...projects.map((p) => orgRepo(p.name, "gh-acme", true, p.unreachable_since)),
  orgRepo("infra", "forgejo-7f3a91c2", true),
  orgRepo("terraform-modules", "forgejo-7f3a91c2", false),
  orgRepo("runbooks", "forgejo-7f3a91c2", false),
  ...[
    "admin-portal",
    "analytics-etl",
    "auth-service",
    "catalog",
    "checkout-web",
    "cli",
    "design-system",
    "docs-site",
    "email-templates",
    "feature-flags",
    "fraud-rules",
    "helm-charts",
    "load-tests",
    "mobile-app",
    "notifications",
    "pricing-engine",
    "recommendations",
    "search-indexer",
    "shipping-rates",
    "status-page",
    "support-bot",
    "web",
    "api",
  ].map((name) => orgRepo(name, "gh-acme", false)),
].sort((a, b) => a.name.localeCompare(b.name));

export function orgReposPage(org: string, search: string): Response {
  const q = new URLSearchParams(search);
  const needle = (q.get("q") ?? "").trim().toLowerCase();
  const connection = q.get("connection");
  const page = Math.max(1, Number(q.get("page") ?? 1) || 1);
  const perPage = Math.min(100, Math.max(1, Number(q.get("per_page") ?? 25) || 25));
  const all = org === "acme" ? orgRepos : [];
  const matching = all.filter(
    (r) =>
      (!connection || r.connection_id === connection) &&
      (!needle || r.name.toLowerCase().includes(needle)),
  );
  const admin = me.admin_orgs.includes(org);
  return json({
    repos: paginate(matching, page, perPage).map((r) => ({ ...r, can_change: admin })),
    total: matching.length,
    enabled_total: all.filter((r) => r.enabled).length,
    page,
    per_page: perPage,
    can_administer: admin,
    unlisted: [],
    shared_webhook_open: false,
    shared_webhook_closes_at: null,
  });
}

/** Each connection with its count of enabled repositories, from the org
 *  page's list, so Enable and Disable move the counts. */
export const withCounts = (cs: typeof connections) =>
  cs.map((c) => ({
    ...c,
    enabled_repos: orgRepos.filter((r) => r.enabled && r.connection_id === c.id).length,
  }));

/** Enable or disable `owner/name`: the org page's list, /v1/repos and the
 *  connections' counts follow. */
export function setRepoEnabled(owner: string, name: string, enabled: boolean): OrgRepoDto | undefined {
  const r = orgRepos.find((x) => x.owner === owner && x.name === name);
  if (!r) return undefined;
  r.enabled = enabled;
  r.project = enabled ? name : null;
  r.unreachable_since = null;
  const i = projects.findIndex((p) => p.owner === owner && p.name === name);
  if (enabled && i < 0) {
    projects.push({ ...proj(name, null), repo_url: r.repo_url, connection_id: r.connection_id });
  }
  if (!enabled && i >= 0) projects.splice(i, 1);
  return r;
}

// ── Diagnoses and Repairs ──

type Diagnosis = components["schemas"]["DiagnosisDto"];

const diagnoses: Diagnosis[] = [
  {
    id: "dg_7f3a91c2",
    org: "acme",
    state: "open",
    summary: "acme/web was deleted and created again on the forge (id 4102 recorded, 4388 now)",
    opened_at: now - 40 * min,
    last_seen_at: now - 5 * min,
    facts: {
      kind: "repository_recreated",
      connection_id: "forgejo-acme",
      owner: "acme",
      name: "web",
      recorded_id: 4102,
      new_id: 4388,
      new_owner_id: 12,
      new_owner_login: "acme",
      new_created_at: "2026-12-07T08:30:00Z",
    },
  },
];

/** `/v1/orgs/{org}/diagnoses[/{id}[/repair]]`, or `null` for another path. */
export function repairsRoute(p: string, method: string): Response | null {
  let m = p.match(/^\/v1\/orgs\/([^/]+)\/diagnoses$/);
  if (m && method === "GET") {
    const org = decodeURIComponent(m[1]!);
    const mine = diagnoses.filter((d) => d.org === org);
    return json({ open: mine.filter((d) => d.state === "open"), closed: mine.filter((d) => d.state !== "open") });
  }
  m = p.match(/^\/v1\/orgs\/[^/]+\/diagnoses\/([^/]+)(\/repair)?$/);
  if (!m) return null;
  const d = diagnoses.find((x) => x.id === decodeURIComponent(m![1]!));
  if (!d) return new Response("not found", { status: 404 });
  if (m[2] && method === "POST") {
    d.state = "repaired";
    d.repaired_by = "p_mock_admin";
    d.closed_at = Date.now();
    return json({ diagnosis: d, follow_up: ["The webhook of acme/web was registered."] });
  }
  const answers = d.facts.kind === "connection_move" ? d.facts.forge_repo_id : d.facts.new_id;
  return json({
    diagnosis: d,
    review: d.state === "open" ? { forge_answers_id: answers } : null,
  });
}

/** `POST /v1/orgs/{org}/diagnoses/moves`: the move is recorded as an open
 *  Diagnosis, confirmed as asked. */
export function checkMoveRoute(p: string, method: string, body: string): Response | null {
  const m = p.match(/^\/v1\/orgs\/([^/]+)\/diagnoses\/moves$/);
  if (!m || method !== "POST") return null;
  const org = decodeURIComponent(m[1]!);
  const req = JSON.parse(body || "{}") as { owner: string; name: string; to_connection_id: string };
  const from = projects.find((x) => x.name === req.name)?.connection_id ?? "gh-acme";
  const d: Diagnosis = {
    id: `dg_move${diagnoses.length}`,
    org,
    state: "open",
    summary: `${req.owner}/${req.name} moves from ${from} to ${req.to_connection_id}`,
    opened_at: Date.now(),
    last_seen_at: Date.now(),
    facts: {
      kind: "connection_move",
      owner: req.owner,
      name: req.name,
      from_connection_id: from,
      to_connection_id: req.to_connection_id,
      forge_repo_id: 4102,
      account_id: 12,
      account_login: req.owner,
    },
  };
  diagnoses.push(d);
  return json({ diagnosis: d, review: { forge_answers_id: 4102 } }, { status: 201 });
}

/** `POST /v1/orgs/{org}/diagnoses/bulk-moves` and its `/repair`: the moves of
 *  a connection's enabled repositories, three to a page so the paging shows.
 *  Two outcomes are not a plain move: the second repository is refused, and
 *  the forge limits requests once before the last one is checked. */
export function bulkMovesRoute(p: string, method: string, body: string): Response | null {
  const m = p.match(/^\/v1\/orgs\/([^/]+)\/diagnoses\/bulk-moves(\/repair)?$/);
  if (!m || method !== "POST") return null;
  if (m[2]) return repairMovesMock(JSON.parse(body) as RepairMovesBody);
  const org = decodeURIComponent(m[1]!);
  const req = JSON.parse(body) as { from_connection_id: string; to_connection_id: string; after?: string };
  const bound = orgRepos.filter((r) => r.enabled && r.connection_id === req.from_connection_id);
  const left = bound.filter((r) => !req.after || r.name > req.after);
  const page = left.slice(0, 3);
  const last = bound.length > 1 ? bound[bound.length - 1]!.name : null;
  const limited = !limitedOnce && page.some((r) => r.name === last);
  if (limited) limitedOnce = true;
  const results = page.map((r): CheckedMove => {
    if (limited && r.name === last) return { owner: r.owner, name: r.name, outcome: "not_checked" };
    if (r.name === bound[1]?.name) {
      return {
        owner: r.owner,
        name: r.name,
        outcome: "refused",
        code: "not_reached",
        message: `GitHub refused \`${req.to_connection_id}\` a token for ${r.owner}/${r.name}: add the repository to the App's installation on GitHub`,
      };
    }
    return { owner: r.owner, name: r.name, outcome: "ready", diagnosis: moveOf(org, r, req) };
  });
  const more = left.length > page.length || limited;
  const done = results.filter((r) => r.outcome !== "not_checked");
  const answer: CheckMovesResult = {
    total: bound.length,
    results,
    resume_after: more ? (done[done.length - 1]?.name ?? req.after ?? null) : null,
    stopped: limited ? `the forge is limiting the server's requests through \`${req.to_connection_id}\`; try again in 30 seconds` : null,
    notes: ["A branch protection rule that requires a status from the old App's checks waits until it names the new App."],
    moved_per_request: 100,
  };
  return json(answer);
}

let limitedOnce = false;

/** The open move of `r`, recorded once. */
function moveOf(
  org: string,
  r: OrgRepoDto,
  req: { from_connection_id: string; to_connection_id: string },
): Diagnosis {
  const id = `dg_move_${r.name}_${req.to_connection_id}`;
  const open = diagnoses.find((d) => d.id === id && d.state === "open");
  if (open) return open;
  const to = connections.find((c) => c.id === req.to_connection_id);
  const d: Diagnosis = {
    id,
    org,
    state: "open",
    summary: `${r.owner}/${r.name} moves from ${req.from_connection_id} to ${req.to_connection_id}`,
    opened_at: Date.now(),
    last_seen_at: Date.now(),
    facts: {
      kind: "connection_move",
      owner: r.owner,
      name: r.name,
      from_connection_id: req.from_connection_id,
      to_connection_id: req.to_connection_id,
      forge_repo_id: 4100 + orgRepos.indexOf(r),
      account_id: 12,
      account_login: r.owner,
      to_installation_id: to?.installation_id ?? null,
      to_github_app_id: to?.github_app_id ?? null,
    },
  };
  diagnoses.push(d);
  return d;
}

function repairMovesMock(body: RepairMovesBody): Response {
  const answer: RepairMovesResult = {
    results: body.projects.map((p) => {
      const d = diagnoses.find((x) => x.id === p.diagnosis_id);
      if (d) {
        d.state = "repaired";
        d.repaired_by = "p_mock_admin";
        d.closed_at = Date.now();
      }
      const r = orgRepos.find((x) => x.owner === p.owner && x.name === p.name);
      if (r) r.connection_id = body.to_connection_id;
      const project = projects.find((x) => x.owner === p.owner && x.name === p.name);
      if (project) project.connection_id = body.to_connection_id;
      return { diagnosis_id: p.diagnosis_id, owner: p.owner, name: p.name, outcome: "moved" as const, follow_up: [] };
    }),
    stopped: null,
    notes: [`The installation of \`${body.from_connection_id}\` keeps its access to the repositories on GitHub: remove them from it there if it should not have it.`],
  };
  return json(answer);
}

/** `GET /v1/orgs/{org}/forge-roles`: two people hold a role from the forge.
 *  Nobody checks them in an org with no connection. */
export function forgeRoles(org: string): components["schemas"]["OrgForgeRolesDto"] {
  const serving = connections.filter((c) => c.org === org);
  const only = serving.length === 1 ? serving[0]!.id : null;
  const unchecked = serving.length > 0 ? null : { people: 2, reason: "no_connection" as const, since: null };
  return { people: 2, including_you: false, admins_kept: 0, only_connection: only, unchecked };
}
