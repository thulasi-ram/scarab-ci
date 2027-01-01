// People in the mock: /v1/me, sign-in providers, identity links, members,
// API tokens, and the step-up and security settings.
import type { components } from "../api/schema";
import type { OrgMember, OrgVisitor } from "../api/identity";
import { ago, json, min, now, pid } from "./base";
import { stepUpRefusal } from "./plugins";
import { RICH_RUN_ID } from "./runs";

// ── /v1/me ────────────────────────────────────────────────────────────────
// An Owner of the one implicit org, so the Settings gear renders.
// The Owner role is global, so Avery is a global admin: the org dropdown in
// Organization settings ends with New organization… (2 waiting): the two
// connections in connections.ts that serve no org wait on that page (git-bug 19b0a45). Avery
// administers two orgs, so the org dropdown in Organization settings offers a
// choice; globex has no connections or repositories of its own.
export const me = {
  subject: pid("a.kim"),
  id: pid("a.kim"),
  handle: "a.kim",
  display_name: "Avery Kim",
  roles: ["Owner"],
  can_administer: true,
  global_admin: true,
  no_role: false,
  admin_orgs: ["acme", "globex"],
  maintained_environments: [] as { org: string; environment: string }[],
  token_mint_orgs: ["acme"],
  // Signed in two ways: the legacy GitHub provider and Okta.
  identities: [
    { provider: "default", handle: "a-kim" },
    { provider: "okta", handle: "a.kim@acme.example" },
  ],
};

/** Who has no session left but, for the caller, the one in use. */
const signedOut = new Set<string>();
/** Ends the sessions of the person `id`: two, the first time. */
export function mockEndSessions(id: string): components["schemas"]["SessionsEndedDto"] {
  const ended = signedOut.has(id) ? 0 : 2;
  signedOut.add(id);
  return { ended };
}

// ── identity links ─────────────────────────────────────────────
// Three providers so the login page shows the multi-provider choice and the
// Account page has one left to link. Forgejo is link-only: the login page
// leaves it out, and the Account page offers it to link.
export const authProviders = [
  { id: "default", name: "GitHub", default: true, login: true },
  { id: "okta", name: "Okta", default: false, login: true },
  { id: "forgejo", name: "Forgejo", default: false, login: false },
];
// Members and repository Access: an org Owner and an org admin; Jordan, an
// org member who also holds roles on two repositories; collaborators the
// forge gave a role on `scarab`, one of whom never signed in; and an org
// viewer. So the `scarab` repository's Access shows a role granted in Scarab,
// roles from the forge, and access through an org role. The list is mutable:
// grant, revoke and re-sync change it for the life of the page.
type MockBinding = components["schemas"]["BindingDto"];
export const bindings: MockBinding[] = [
  { id: pid("a.kim"), handle: "a.kim", role: "owner", project: "", display_name: "Avery Kim", claimed: true, origin: "native" },
  { id: pid("m.diaz"), handle: "m.diaz", role: "admin", project: "", display_name: "Morgan Diaz", claimed: true, origin: "native" },
  { id: pid("j.lee"), handle: "j.lee", role: "member", project: "", display_name: "Jordan Lee", claimed: true, origin: "native" },
  { id: pid("j.lee"), handle: "j.lee", role: "admin", project: "orders-api", display_name: "Jordan Lee", claimed: true, origin: "native" },
  { id: pid("j.lee"), handle: "j.lee", role: "admin", project: "scarab", display_name: "Jordan Lee", claimed: true, origin: "native" },
  { id: pid("r.okafor"), handle: "r.okafor", role: "member", project: "scarab", claimed: false, origin: "import" },
  { id: pid("t.nguyen"), handle: "t.nguyen", role: "viewer", project: "scarab", display_name: "Taylor Nguyen", claimed: true, origin: "import" },
  { id: pid("okta:s.patel@acme.example"), handle: "okta:s.patel@acme.example", role: "viewer", project: "", display_name: "Sam Patel", claimed: true, origin: "native" },
];
/** `?org_role=admin`: the caller is an admin of acme and nothing on the whole
 *  server, Morgan owns acme, and Jordan owns its `scarab` repository.
 *  `?org_role=none`: the caller holds no role anywhere. */
export function setOrgRoleScene(scene: string | null) {
  if (scene === "none") {
    me.roles = [];
    me.can_administer = false;
    me.global_admin = false;
    me.no_role = true;
    me.admin_orgs = [];
    me.token_mint_orgs = [];
  }
  if (scene !== "admin") return;
  me.roles = [];
  me.global_admin = false;
  me.admin_orgs = ["acme"];
  const give = (handle: string, project: string, role: string) => {
    for (const b of bindings) if (b.handle === handle && b.project === project) b.role = role;
  };
  give("a.kim", "", "admin");
  give("m.diaz", "", "owner");
  give("j.lee", "scarab", "owner");
}

/** The repositories of acme the caller is an admin of without an org role. */
export const repoAdminOf = new Set<string>();

/** `?repo_admin=scarab` (a comma-separated list): the caller administers those
 *  repositories of acme and no org. */
export function setRepoAdminScene(scene: string | null) {
  if (!scene) return;
  me.roles = [];
  me.global_admin = false;
  me.can_administer = true;
  me.admin_orgs = [];
  for (const repo of scene.split(",")) repoAdminOf.add(repo);
}

/** `?maintains=acme/production` (a comma-separated list): the caller
 *  administers no org and maintains those environments. */
export function setMaintainsScene(scene: string | null) {
  if (!scene) return;
  me.roles = [];
  me.global_admin = false;
  me.can_administer = false;
  me.admin_orgs = [];
  me.maintained_environments = scene.split(",").map((s) => {
    const [org, environment] = s.split("/");
    return { org: org!, environment: environment! };
  });
}

// What the forge lists as each repository's collaborators, already mapped to
// roles (admin → admin, write → member, read → viewer). A re-sync of `scarab`
// raises Taylor to member and adds Priya; a repository not listed here has an
// empty listing, which, as on the server, changes nothing.
const forgeCollaborators: Record<string, MockBinding[]> = {
  scarab: [
    { id: pid("r.okafor"), handle: "r.okafor", role: "member", project: "scarab", claimed: false },
    { id: pid("t.nguyen"), handle: "t.nguyen", role: "member", project: "scarab", display_name: "Taylor Nguyen", claimed: true },
    { id: pid("p.ito"), handle: "p.ito", role: "viewer", project: "scarab", claimed: false },
  ],
};

// The server's re-sync, in the mock: seed or refresh the forge's rows, never
// a role granted in Scarab, and drop the forge's rows it no longer lists.
export function mockResync(repo: string): MockBinding[] {
  const listed = forgeCollaborators[repo] ?? [];
  if (listed.length === 0) return [];
  for (const c of listed) {
    const row = bindings.find((b) => b.id === c.id && b.project === repo);
    if (!row) bindings.push({ ...c, origin: "import" });
    else if (row.origin === "import") row.role = c.role;
  }
  for (let i = bindings.length - 1; i >= 0; i--) {
    const b = bindings[i]!;
    if (b.project === repo && b.origin === "import" && !listed.some((c) => c.id === b.id)) {
      bindings.splice(i, 1);
    }
  }
  return listed.map(({ id, handle, role, project }) => ({ id, handle, role, project }));
}

export function mockGrant(req: { subject?: string; role?: string; project?: string }) {
  const project = req.project ?? "";
  // The server takes a handle or an id and stores the id.
  const who = principals.find((x) => x.handle === req.subject || x.id === req.subject);
  const id = who?.id ?? pid(req.subject ?? "");
  const row = bindings.find((b) => b.id === id && b.project === project);
  if (row) {
    row.role = req.role ?? row.role;
    row.origin = "native";
  } else {
    bindings.push({
      id,
      handle: who?.handle ?? req.subject ?? "",
      role: req.role ?? "member",
      project,
      display_name: who?.display_name ?? null,
      claimed: who?.claimed ?? true,
      origin: "native",
    });
  }
}

export const principals = [
  {
    id: pid("j.lee"),
    handle: "j.lee",
    display_name: "Jordan Lee",
    claimed: true,
    identities: [{ provider: "default", handle: "j.lee" }],
  },
  {
    id: pid("r.okafor"),
    handle: "r.okafor",
    display_name: null,
    claimed: false,
    identities: [{ provider: "default", handle: "r.okafor" }],
  },
  {
    id: pid("m.diaz"),
    handle: "m.diaz",
    display_name: "Morgan Diaz",
    claimed: true,
    identities: [{ provider: "default", handle: "m.diaz" }],
  },
  {
    id: pid("t.nguyen"),
    handle: "t.nguyen",
    display_name: "Taylor Nguyen",
    claimed: true,
    identities: [{ provider: "default", handle: "t.nguyen" }],
  },
  {
    id: pid("okta:s.patel@acme.example"),
    handle: "okta:s.patel@acme.example",
    display_name: "Sam Patel",
    claimed: true,
    identities: [{ provider: "okta", handle: "s.patel@acme.example" }],
  },
  {
    id: pid("d.okoye"),
    handle: "d.okoye",
    display_name: "Dana Okoye",
    claimed: true,
    identities: [{ provider: "default", handle: "d.okoye" }],
  },
  {
    id: pid("k.osei"),
    handle: "k.osei",
    display_name: "Kofi Osei",
    claimed: true,
    identities: [{ provider: "default", handle: "k.osei" }],
  },
  {
    id: pid("l.chen"),
    handle: "l.chen",
    display_name: "Lin Chen",
    claimed: true,
    identities: [{ provider: "default", handle: "l.chen" }],
  },
  {
    id: pid("okta:a.romero@acme.example"),
    handle: "okta:a.romero@acme.example",
    display_name: null,
    claimed: true,
    identities: [{ provider: "okta", handle: "a.romero@acme.example" }],
  },
];

// Kofi, Lin and A. Romero signed in and opened acme, and hold no role in it.
const visits: Record<string, { id: string; first: number; last: number }[]> = {
  acme: [
    { id: pid("k.osei"), first: ago(9 * 24 * 60 * min), last: ago(20 * min) },
    { id: pid("l.chen"), first: ago(2 * 24 * 60 * min), last: ago(5 * 60 * min) },
    { id: pid("okta:a.romero@acme.example"), first: ago(40 * 24 * 60 * min), last: ago(12 * 24 * 60 * min) },
  ],
};

/** `GET /v1/orgs/{org}/visitors`: who opened the org and holds no role in
 * it, newest first. A grant takes the person off the list, as on the server. */
export function orgVisitors(org: string): OrgVisitor[] {
  const held = new Set(bindings.map((b) => b.id));
  return (visits[org] ?? [])
    .filter((v) => !held.has(v.id))
    .sort((a, b) => b.last - a.last)
    .map((v) => {
      const who = principals.find((x) => x.id === v.id);
      return {
        id: v.id,
        handle: who?.handle ?? v.id,
        display_name: who?.display_name ?? null,
        identities: who?.identities ?? [],
        first_seen_at: v.first,
        last_seen_at: v.last,
      };
    });
}

// Dana holds no role: she is on acme's Members list because the forge listed
// her as a member of acme's account when she signed in, three days ago.
const forgeMembers: Record<string, { id: string; seenAt: number }[]> = {
  acme: [{ id: pid("d.okoye"), seenAt: ago(3 * 24 * 60 * min) }],
};


// GitHub (`default`) is the forge acme's connections are on: each member's
// account there is their forge account. Sam Patel signed in with Okta only
// and has not linked one.
const forgeAccountsOf = (id: string) =>
  (id === me.id ? me.identities : (principals.find((x) => x.id === id)?.identities ?? [])).filter(
    (i) => i.provider === "default",
  );

/** The roles held on all orgs, by person: none until the page gives one. */
export const allOrgsRoles = new Map<string, string>();

/** `GET /v1/orgs/{org}/members`: one row per person who holds a role, plus
 * the forge's members of the org, by handle. */
export function orgMembers(org: string): OrgMember[] {
  const rows = new Map<string, OrgMember>();
  const row = (id: string, via: OrgMember["via"][number]) => {
    let r = rows.get(id);
    if (!r) {
      const who = principals.find((x) => x.id === id) ?? bindings.find((b) => b.id === id);
      r = {
        id,
        handle: who?.handle ?? id,
        display_name: who?.display_name ?? null,
        claimed: who?.claimed ?? true,
        org_role: null,
        all_orgs_role: allOrgsRoles.get(id) ?? null,
        repositories: [],
        via: [],
        forge_accounts: forgeAccountsOf(id),
      };
      rows.set(id, r);
    }
    if (!r.via.includes(via)) r.via.push(via);
    return r;
  };
  for (const b of bindings) {
    const r = row(b.id, "binding");
    if (!b.project) r.org_role = b.role;
    else if (!r.repositories.includes(b.project)) r.repositories.push(b.project);
  }
  for (const id of allOrgsRoles.keys()) row(id, "all_orgs_role");
  for (const m of forgeMembers[org] ?? []) row(m.id, "forge_membership").seen_at = m.seenAt;
  return [...rows.values()].sort((a, b) => a.handle.localeCompare(b.handle));
}

// ── API tokens (git-bug a4cb94f) ────────────────────────────────
// Four records covering every state the panels render differently: a live token
// in daily use, one narrowed to a single project and held by someone else, one
// inside the two-week expiry warning, and a revoked one (a killed credential
// stays visible). Last use and calls order the live ones differently (the
// project token is second by last use, the status poller second by calls), so
// the org list's sort can be seen to work. No plaintext anywhere: the mint 201 below is the only place
// one exists, and it is obviously fake.
const day = 86_400_000;
export const apiTokens: components["schemas"]["ApiTokenDto"][] = [
  {
    id: "9f2c1d84-0f2b-4f3a-9a11-2b7c5d0e4a10",
    name: "release-bot",
    owner_subject: pid("a.kim"),
    owner: { id: pid("a.kim"), handle: "a.kim", display_name: null },
    org: "acme",
    project: null,
    role: "member",
    created_by: "a.kim",
    created_at: ago(40 * day),
    expires_at: now + 50 * day,
    last_used_at: ago(4 * min),
    use_count: 18_412,
    revoked_at: null,
    kind: "issued",
  },
  {
    id: "3b7a9c02-6d41-4b8e-8c22-71f0ab993c55",
    name: "orders-api deploy gate",
    owner_subject: pid("j.lee"),
    owner: { id: pid("j.lee"), handle: "j.lee", display_name: null },
    org: "acme",
    project: "orders-api",
    role: "admin",
    created_by: "a.kim",
    created_at: ago(9 * day),
    expires_at: now + 81 * day,
    last_used_at: ago(20 * min),
    use_count: 1_203,
    revoked_at: null,
    kind: "issued",
  },
  {
    id: "c41e7f60-2a88-4f19-b0d3-5e6a7c1b2d34",
    name: "status poller",
    owner_subject: pid("a.kim"),
    owner: { id: pid("a.kim"), handle: "a.kim", display_name: null },
    org: "acme",
    project: null,
    role: "viewer",
    created_by: "a.kim",
    created_at: ago(84 * day),
    expires_at: now + 6 * day,
    last_used_at: ago(52 * min),
    use_count: 9_870,
    revoked_at: null,
    kind: "agent",
  },
  {
    id: "7d5b0e13-9c44-4a27-8e61-0f3d2c8a55b7",
    name: "amy's laptop",
    owner_subject: pid("a.kim"),
    owner: { id: pid("a.kim"), handle: "a.kim", display_name: null },
    org: "acme",
    project: null,
    role: "member",
    created_by: "a.kim",
    created_at: ago(120 * day),
    expires_at: now + 20 * day,
    last_used_at: ago(30 * day),
    use_count: 312,
    revoked_at: ago(11 * day),
    kind: "issued",
  },
];

export type MockToken = components["schemas"]["ApiTokenDto"];
let mintedTokens = 0;

// The `Idempotency-Key` of each mint is in `window.__scarabMockMintKeys`, and
// `window.__scarabMockMintLost` is how many answers are lost: the token is
// minted, and the page gets a network error.
type MintKnobs = { __scarabMockMintKeys?: string[]; __scarabMockMintLost?: number };
/** The token each key minted. The mock has none that was used since. */
const tokenOfKey = new Map<string, MockToken>();

/** A mint by a.kim: the record joins `apiTokens`, the plaintext is fake. */
export function mintMockToken(body: string, key: string, pathOrg?: string): Response {
  const knobs = globalThis as unknown as MintKnobs;
  (knobs.__scarabMockMintKeys ??= []).push(key);
  const token = "scarab_pat_EXAMPLE0NOTAREALTOKEN0000000000000000000000";
  const held = key ? tokenOfKey.get(key) : undefined;
  if (held) return json({ token, record: held, replaced: true });
  const req = JSON.parse(body || "{}") as {
    org?: string;
    name?: string;
    project?: string;
    role?: string;
    expires_in_days?: number;
    used_by?: "me" | "agent";
    operations?: string[] | null;
  };
  mintedTokens += 1;
  const record: MockToken = {
    id: `0000ffff-0000-4fff-8fff-${String(mintedTokens).padStart(12, "0")}`,
    name: req.name ?? "new token",
    owner_subject: me.subject,
    owner: { id: me.id, handle: me.handle, display_name: me.display_name },
    org: pathOrg ?? req.org ?? "acme",
    project: req.project ?? null,
    role: req.role ?? "viewer",
    created_by: me.handle,
    created_at: Date.now(),
    expires_at: Date.now() + (req.expires_in_days ?? 90) * day,
    last_used_at: null,
    use_count: 0,
    revoked_at: null,
    kind: req.used_by === "agent" ? "agent" : "issued",
    operations: req.operations ?? null,
  };
  apiTokens.unshift(record);
  if (key) tokenOfKey.set(key, record);
  if (knobs.__scarabMockMintLost) {
    knobs.__scarabMockMintLost -= 1;
    throw new TypeError("Failed to fetch");
  }
  return json({ token, record }, { status: 201 });
}

/** The server's org-list order: descending by `sort`, then newest first. */
export function sortMockTokens(tokens: MockToken[], sort: string): MockToken[] {
  const key = (t: MockToken): number =>
    sort === "use_count" ? t.use_count : sort === "created" ? 0 : (t.last_used_at ?? -1);
  return [...tokens].sort((a, b) => key(b) - key(a) || b.created_at - a.created_at);
}

// ── step-up ────────────────────────────────────────────────────
// Enforced, one admin (j.lee) without a passkey so the banner and the Settings
// panel have something to say; a.kim holds two passkeys (one synced, one
// device-bound). A pending confirmation request lives at
// /security/confirm/req-demo-1. The ceremony endpoints are not mocked: a mock
// server cannot verify a passkey, and pretending to would be the lie.
type SecurityEventDto = components["schemas"]["SecurityEventDto"];
const secEvent = (
  seq: number,
  kind: string,
  minsAgo: number,
  o: Partial<SecurityEventDto> = {},
): SecurityEventDto => ({
  seq,
  id: `ev-${seq}`,
  at: ago(minsAgo * min),
  kind,
  subject: "a.kim",
  caller: "session:cookie",
  org: "acme",
  detail: {} as Record<string, never>,
  ...o,
});
export const securityEvents: SecurityEventDto[] = [
  secEvent(12, "op.completed", 6, { op: "secret.put", target: "acme/orders-api/production/DB_PASSWORD" }),
  secEvent(11, "step_up.confirmed", 7, { detail: { kind: "window" } as unknown as Record<string, never> }),
  secEvent(10, "step_up.refused", 7, {
    op: "secret.put",
    target: "acme/orders-api/production/DB_PASSWORD",
    detail: { mode: "window", reason: "not confirmed" } as unknown as Record<string, never>,
  }),
  secEvent(9, "request.raised", 40, {
    subject: "a.kim",
    caller: "api_token:9f2c1d84",
    op: "token.create",
    target: "acme",
    request_id: "req-demo-1",
  }),
  secEvent(8, "step_up.refused", 95, {
    subject: "j.lee",
    op: "binding.put",
    target: "acme",
    detail: { mode: "enroll", reason: "no passkey" } as unknown as Record<string, never>,
  }),
  secEvent(7, "passkey.enrolled", 3 * 24 * 60, { org: null, passkey_id: "pk-2" }),
];
// Older Org events, so the event log on Settings → Security has more than
// one page (50 a page) to step through. Not in `securityEvents`: the
// Account → Security list and the summary's recent refusals stay as they were.
const OLDER_KINDS = ["op.authorised", "op.completed", "step_up.confirmed", "step_up.refused"];
const OLDER_ACTORS = ["a.kim", "j.lee", "r.patel"];
const OLDER_TARGETS = [
  "acme/orders-api/production/DB_PASSWORD",
  "acme/edge-gateway/staging/TLS_KEY",
  `run ${RICH_RUN_ID}/deploy`,
  "acme",
];
const olderOrgEvents: SecurityEventDto[] = Array.from({ length: 64 }, (_, i) => {
  const kind = OLDER_KINDS[i % OLDER_KINDS.length]!;
  return secEvent(6 - i, kind, 4 * 24 * 60 + i * 90, {
    id: `ev-old-${i}`,
    subject: OLDER_ACTORS[i % OLDER_ACTORS.length]!,
    op: kind === "step_up.confirmed" ? null : "secret.put",
    target: OLDER_TARGETS[i % OLDER_TARGETS.length]!,
  });
});
const orgEventLog = [...securityEvents, ...olderOrgEvents];

/** The Org event log as the server serves it: newest first by `seq`,
 * filtered, one page, with an opaque cursor (`seq:<n>`, base64url). */
export function orgEventsPage(search: string) {
  const q = new URLSearchParams(search);
  const kinds = q.get("kind")?.split(",").filter(Boolean) ?? [];
  const actor = q.get("actor")?.trim() || "";
  const target = q.get("target")?.trim().toLowerCase() || "";
  const from = q.get("from") ? Number(q.get("from")) : undefined;
  const to = q.get("to") ? Number(q.get("to")) : undefined;
  const cursor = q.get("cursor");
  let before: number | undefined;
  if (cursor) {
    let text = "";
    try {
      text = atob(cursor.replace(/-/g, "+").replace(/_/g, "/"));
    } catch {
      /* not base64 */
    }
    const m = /^seq:(-?\d+)$/.exec(text);
    if (!m) return json("`cursor` is not one this server issued", { status: 400 });
    before = Number(m[1]);
  }
  const limit = Math.min(Math.max(Number(q.get("limit") ?? 50) || 50, 1), 200);
  const rows = orgEventLog
    .filter((e) => !kinds.length || kinds.includes(e.kind))
    .filter((e) => !actor || e.subject === actor)
    .filter((e) => !target || (!!e.org && (e.target ?? "").toLowerCase().includes(target)))
    .filter((e) => from === undefined || e.at >= from)
    .filter((e) => to === undefined || e.at < to)
    .filter((e) => before === undefined || e.seq < before)
    .sort((a, b) => b.seq - a.seq);
  const events = rows.slice(0, limit);
  const more = rows.length > limit;
  const last = events[events.length - 1];
  const next = more && last ? last.seq : null;
  return json({
    events,
    next_before: next,
    next_cursor: next === null ? null : btoa(`seq:${next}`).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, ""),
  });
}

export const meSecurity: components["schemas"]["MeSecurityResponse"] = {
  subject: pid("a.kim"),
  handle: "a.kim",
  step_up: "enforce",
  has_passkey: true,
  usable_passkey_count: 2,
  passkeys_hidden: false,
  can_enroll_first: false,
  fresh_login_until: null,
  fresh_login_url: "/v1/auth/login?next=/account/security%3Fenroll%3D1",
  window_expires_at: now + 3 * min,
  passkeys: [
    {
      id: "pk-1",
      label: "MacBook Touch ID",
      created_at: ago(40 * day),
      last_used_at: ago(7 * min),
      backup_eligible: true,
      backup_state: true,
      clone_suspected: false,
      transports: ["internal", "hybrid"],
    },
    {
      id: "pk-2",
      label: "YubiKey 5C",
      created_at: ago(3 * day),
      last_used_at: null,
      backup_eligible: false,
      backup_state: false,
      clone_suspected: false,
      transports: ["usb", "nfc"],
    },
  ],
};
export const orgSecuritySummary: components["schemas"]["OrgSecuritySummary"] = {
  enforced: true,
  caller_role: "owner",
  admins_without_passkey: ["j.lee"],
  admins_total: 2,
  unresolved_owner_entries: 0,
  recent_refusals: securityEvents.filter((e) => e.kind === "step_up.refused"),
  pending_requests: 1,
};
// Leak-check limits (Org settings › Security), one set for every org in the
// mock, changed by a PUT for the life of the page. The mock caller is an
// Owner, so it may change them; the bounds are the server's.
export const leakCheckLimits: components["schemas"]["LeakCheckLimitsDto"] = {
  per_hour: 20,
  per_day: 40,
  max_per_hour: 100,
  max_per_day: 1000,
  caller_role: "owner",
};
const forkRunApproval: components["schemas"]["ForkRunApprovalDto"] = {
  setting: "agent_started",
  can_change: true,
};
export function mockForkRunApproval(method: string, body: string): Response {
  if (method === "PUT") {
    const req = JSON.parse(body || "{}") as { setting?: unknown };
    if (req.setting !== "off" && req.setting !== "agent_started" && req.setting !== "all") {
      return new Response('the body must be JSON of the form {"setting": "off" | "agent_started" | "all"}', {
        status: 400,
      });
    }
    forkRunApproval.setting = req.setting as typeof forkRunApproval.setting;
  }
  return json(forkRunApproval);
}
export function mockLeakChecks(method: string, body: string): Response {
  if (method === "PUT") {
    const req = JSON.parse(body || "{}") as { per_hour?: unknown; per_day?: unknown };
    const ok = (v: unknown, max: number) => Number.isInteger(v) && (v as number) >= 0 && (v as number) <= max;
    if (!ok(req.per_hour, leakCheckLimits.max_per_hour) || !ok(req.per_day, leakCheckLimits.max_per_day)) {
      return json(
        {
          code: "out_of_bounds",
          message: `Checks per hour must be 0 to ${leakCheckLimits.max_per_hour} and per day 0 to ${leakCheckLimits.max_per_day}.`,
        },
        { status: 400 },
      );
    }
    leakCheckLimits.per_hour = req.per_hour as number;
    leakCheckLimits.per_day = req.per_day as number;
  }
  return json(leakCheckLimits);
}
export const stepUpRequest: components["schemas"]["StepUpRequestDto"] = {
  id: "req-demo-1",
  state: "pending",
  op: "token.create",
  org: "acme",
  method: "POST",
  path: "/v1/orgs/acme/tokens",
  query: "",
  summary: {
    operation: "Create an API token",
    target: "acme",
    changes: ["expires_in_days = 90", "name = release-bot-2", "role = member"],
  },
  requested_by: "API token “release-bot” (9f2c1d84)",
  requested_via: "api_token",
  for_human: "a.kim",
  created_at: ago(40 * min),
  expires_at: now + 20 * min,
};

// ── the debug shell's passkey question ─────────────────────────
// The check that goes before the WebSocket asks for a passkey until one is
// confirmed, as on the server. The mock has no shell to open, so a spec that
// confirms brings its own WebSocket.
let shellConfirmed = false;

export function shellRoute(p: string, method: string): Response | null {
  if (p === "/v1/me/step-up" && method === "POST") {
    shellConfirmed = true;
    return json({ valid_until: Date.now() + 5 * min });
  }
  const m = /^\/v1\/runs\/([^/]+)\/steps\/[^/]+\/(attach|debug-pod)$/.exec(p);
  if (!m) return null;
  // The answer to a request that asks for no WebSocket.
  if (shellConfirmed) return new Response("Connection header did not include 'upgrade'", { status: 400 });
  return m[2] === "attach"
    ? stepUpRefusal("step.attach", "Open a shell in a running step's Pod", "window", `run ${m[1]}`, [])
    : stepUpRefusal("step.debug_pod", "Open a debug Pod for a step", "window", `run ${m[1]}`, []);
}
