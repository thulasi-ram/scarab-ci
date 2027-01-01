// Secrets in the mock: secret names, the coverage matrix, the values left
// under removed Environments, and the leaked-value check. Then the cloud
// identities, which are defined at the same scopes: a token identity at the
// Org scope, a certificate identity served by the `aws` plugin in
// production, one at scarab's Project scope, and the install's trust
// material. Creates, edits and deletes change the list for the life of the
// page.
import type { components } from "../api/schema";
import { ago, json, min } from "./base";
import { leakCheckLimits, me, repoAdminOf } from "./identity";
import { SCARAB_LIBS } from "./libraries";
import { orgEnvironments } from "./environments";
import { cloudIdentityPlugins } from "./plugins";

export const secretNames = { names: ["DATABASE_URL", "SENTRY_DSN"] };
// Org scope (no `repo=`) holds the org-wide base of the inheritance chain — the
// Settings page's Org Secrets section.
export const orgSecretNames = { names: ["GHCR_TOKEN", "SENTRY_DSN"] };

export const secretMatrix = {
  columns: ["", "production", "qa"],
  environments: ["production", "qa"],
  keys: [
    {
      key: "GHCR_TOKEN",
      status: { "": "inherited", qa: "inherited", production: "inherited" },
      inherited_from: { "": "org", qa: "org", production: "org" },
      overrides: {},
    },
    {
      key: "SENTRY_DSN",
      status: { "": "set", qa: "inherited", production: "inherited" },
      inherited_from: { qa: "repo", production: "repo" },
      overrides: { "": "org" },
    },
    {
      key: "DATABASE_URL",
      status: { "": "set", qa: "set", production: "set" },
      inherited_from: {},
      overrides: { qa: "repo", production: "repo" },
    },
    {
      key: "SLACK_WEBHOOK_URL",
      status: { "": "unset", qa: "silenced", production: "set" },
      inherited_from: {},
      overrides: {},
    },
    // The org sets AWS_DEPLOY_ROLE for production and qa; scarab sets its own
    // for production.
    {
      key: "AWS_DEPLOY_ROLE",
      status: { "": "unset", qa: "inherited", production: "set" },
      inherited_from: { qa: "org_environment" },
      overrides: { production: "org_environment" },
    },
  ],
};

/**
 * The org's own values (Org settings › Secrets), by key: the scopes it sets
 * (`""` the Org default, else an Environment). Writes and clears from the page
 * change it for the life of the page. `orgSecretMatrix` builds
 * `GET /v1/orgs/{org}/secrets/matrix` from it, with the repositories that set
 * their own in front of each scope.
 */
export const orgSecretScopes = new Map<string, Set<string>>([
  ["GHCR_TOKEN", new Set([""])],
  ["SENTRY_DSN", new Set([""])],
  ["AWS_DEPLOY_ROLE", new Set(["production", "qa"])],
]);
// The repositories' own values, by the scope they stand in front of.
export const orgSecretReposWithOwn: Record<string, Record<string, string[]>> = {
  SENTRY_DSN: { "": ["scarab"] },
  AWS_DEPLOY_ROLE: { production: ["scarab"] },
};
export function orgSecretMatrix() {
  const environments = orgEnvironments.map((e) => e.name).sort();
  const keys = [...orgSecretScopes.entries()]
    .filter(([, scopes]) => scopes.size > 0)
    .map(([key, scopes]) => {
      const own = orgSecretReposWithOwn[key] ?? {};
      const status: Record<string, string> = Object.fromEntries(
        ["", ...environments].map((c) => [
          c,
          scopes.has(c) ? "set" : c !== "" && scopes.has("") ? "inherited" : "unset",
        ]),
      );
      // An Environment that falls to the Org default has each repository
      // default in front of it too, as the server answers.
      const repos_with_own: Record<string, string[]> = {};
      for (const c of ["", ...environments]) {
        const repos = new Set([...(own[c] ?? []), ...(status[c] === "inherited" ? (own[""] ?? []) : [])]);
        if (repos.size > 0) repos_with_own[c] = [...repos].sort();
      }
      return { key, status, repos_with_own };
    });
  return { columns: ["", ...environments], environments, keys };
}

/**
 * The values left under Environment names that no longer exist
 * (`GET /v1/orgs/{org}/secrets/orphaned`): the org's own for `preview`, and
 * scarab's own for it. A delete from the page removes the key for the life of
 * the page.
 */
export const orphanedSecrets: components["schemas"]["OrphanedSecretsDto"][] = [
  { environment: "preview", keys: ["PREVIEW_DEPLOY_TOKEN"], project: null },
  { environment: "preview", keys: ["DATABASE_URL"], project: "scarab" },
];

/** A `DELETE /v1/secrets` of `name` at a scope removes it from the left-over
 *  values when it is one of them. */
export function forgetOrphanedSecret(name: string, environment: string, project: string | null) {
  for (const g of orphanedSecrets) {
    if (g.environment === environment && (g.project ?? null) === project) {
      g.keys = g.keys.filter((k) => k !== name);
    }
  }
}

export function orphanedSecretsList() {
  return orphanedSecrets.filter((g) => g.keys.length > 0);
}

// "Check a leaked value" (`POST /v1/orgs/{org}/secrets/match`). Three stored
// values the mock knows, matched by the server's rules: a value of 20 bytes or
// more anywhere in the paste, a shorter one only as the whole paste. A paste
// holding `MOCK_RATE_LIMIT` is refused as the 21st check in an hour. With
// either leak-check limit at 0 every check is refused as turned off.
const mockMatchValues: { value: string; match: Record<string, unknown> }[] = [
  {
    value: "ghcr_mock_7Hq2Lw9xPzR4tYv8NbK3",
    match: { kind: "secret", key: "GHCR_TOKEN", scope: "org", overridden_in: [], in_use: true },
  },
  {
    // scarab sets its own AWS_DEPLOY_ROLE for production, so no Run gets this one.
    value: "arn:aws:iam::123456789012:role/mock-deploy",
    match: {
      kind: "secret",
      key: "AWS_DEPLOY_ROLE",
      scope: "org_environment",
      environment: "production",
      overridden_in: ["scarab · production"],
      in_use: false,
    },
  },
  {
    value: "forgejo_mock_token_4c1d9e3f0b4a2d6c",
    match: {
      kind: "connection",
      connection: "forge",
      id: "forgejo-7f3a91c2",
      // The server names a forge connection by its account, else its host.
      name: "git.acme.dev",
      base_url: "https://git.acme.dev",
    },
  },
];
export function mockSecretMatch(org: string, body: string): Response {
  if (leakCheckLimits.per_hour === 0 || leakCheckLimits.per_day === 0) {
    return json(
      { code: "leak_checks_off", message: `Leak checks are turned off for ${org}.` },
      { status: 403 },
    );
  }
  const text = (JSON.parse(body || "{}") as { text?: string }).text ?? "";
  if (new TextEncoder().encode(text).length > 4096) {
    return json(
      { code: "too_long", message: "the text is longer than 4096 bytes", max_bytes: 4096 },
      { status: 413 },
    );
  }
  const paste = text.replace(/^[\t\n\f\r ]+|[\t\n\f\r ]+$/g, "");
  if (!paste) return json({ code: "empty", message: "There is no text to compare." }, { status: 400 });
  if (paste.includes("MOCK_RATE_LIMIT")) {
    const retry_at = Date.now() + 23 * min;
    return json(
      { code: "rate_limited", message: "the hourly limit on checks is reached", retry_at },
      { status: 429, headers: { "content-type": "application/json", "retry-after": String(23 * 60) } },
    );
  }
  const matches = mockMatchValues
    .filter(({ value }) => (value.length >= 20 ? paste.includes(value) : paste === value))
    .map(({ match }) => match);
  return json({ matches, searched: { secrets: 9, repositories: 2, connections: 3 } });
}

// ── Cloud identities ─────────────────────────────────────────────────────

type CloudIdentityDto = components["schemas"]["CloudIdentityDto"];

const day = 24 * 60 * min;

/** The aws plugin's settings for one of Acme's staging accounts. */
const stagingAccount = (account: string) => ({
  role_arn: `arn:aws:iam::${account}:role/app-secrets-read`,
  profile_arn: `arn:aws:rolesanywhere:eu-west-1:${account}:profile/1c2d3e4f-5061-7283-94a5-b6c7d8e9f0a1`,
  trust_anchor_arn: `arn:aws:rolesanywhere:eu-west-1:${account}:trust-anchor/8e7d6c5b-4a39-2817-06f5-e4d3c2b1a09f`,
  region: "eu-west-1",
});

type DefinedIdentity = Omit<CloudIdentityDto, "etag" | "usable_before_approval"> &
  Partial<Pick<CloudIdentityDto, "usable_before_approval">>;

const definedIdentities: DefinedIdentity[] = [
  {
    id: "ciq7m2k4x9p3w6r5t8v2n4b7c3",
    org: "acme",
    project: null,
    environment: null,
    name: "gcp-artifacts",
    form: "token",
    audience: "//iam.googleapis.com/projects/123456789012/locations/global/workloadIdentityPools/scarab/providers/acme",
    plugin: null,
    settings: {},
    created_at: ago(20 * day),
    created_by: "a.kim",
    updated_at: ago(6 * day),
    only_library: null,
  },
  {
    id: "cia3d5f7h2j4l6n3p5r7t2v4x6",
    org: "acme",
    project: null,
    environment: "production",
    name: "deploy-aws",
    form: "certificate",
    audience: null,
    plugin: "aws",
    settings: {
      role_arn: "arn:aws:iam::123456789012:role/scarab-deploy",
      profile_arn: "arn:aws:rolesanywhere:eu-west-1:123456789012:profile/0b1c2d3e-4f50-6172-8394-a5b6c7d8e9f0",
      trust_anchor_arn:
        "arn:aws:rolesanywhere:eu-west-1:123456789012:trust-anchor/9f8e7d6c-5b4a-3928-1706-f5e4d3c2b1a0",
      region: "eu-west-1",
    } as unknown as Record<string, never>,
    created_at: ago(9 * day),
    created_by: "j.lee",
    updated_at: ago(2 * day),
    only_library: { source: "github.com/acme/scarab-libs//deploy-helm.yaml", repository_id: SCARAB_LIBS },
  },
  {
    id: "cim4n6p2r3s5t7u2v4w6x3y5z7",
    org: "acme",
    project: "scarab",
    environment: null,
    name: "vault-read",
    form: "token",
    audience: "vault.acme.internal",
    plugin: null,
    settings: {},
    created_at: ago(4 * day),
    created_by: "a.kim",
    updated_at: ago(4 * day),
    only_library: null,
  },
  {
    // One identity for two accounts: the Pipeline names the target.
    id: "cit4g7e2t5s3a6c4c7o2u5n3t6",
    org: "acme",
    project: null,
    environment: "staging",
    name: "aws-app-secrets-read",
    form: "certificate",
    audience: null,
    plugin: "aws",
    settings: {},
    targets: {
      data: stagingAccount("444455556666"),
      web: stagingAccount("111122223333"),
    } as unknown as Record<string, never>,
    usable_before_approval: true,
    created_at: ago(8 * day),
    created_by: "a.kim",
    updated_at: ago(1 * day),
    only_library: null,
  },
  {
    // A Project's, in an Environment it may deploy into.
    id: "cie5k7s2q4w6r3t5y7u2p4a6d3",
    org: "acme",
    project: "scarab",
    environment: "production",
    project_eligible: true,
    name: "deploy-eks",
    form: "token",
    audience: "sts.eks.acme.internal",
    plugin: null,
    settings: {},
    created_at: ago(3 * day),
    created_by: "a.kim",
    updated_at: ago(3 * day),
    only_library: null,
  },
  {
    // A Project's, in an Environment it may no longer deploy into: not used.
    id: "cio2r4d6e3r5s7a2p4i6x3c5v7",
    org: "acme",
    project: "orders-api",
    environment: "staging",
    project_eligible: false,
    name: "orders-db",
    form: "token",
    audience: "vault.acme.internal",
    plugin: null,
    settings: {},
    created_at: ago(12 * day),
    created_by: "j.lee",
    updated_at: ago(12 * day),
    only_library: null,
  },
];

/** A new entity tag for each time an identity was written. */
const identityTag = (updatedAt: number) => `"${updatedAt}"`;

export const cloudIdentities: CloudIdentityDto[] = definedIdentities.map((i) => ({
  usable_before_approval: false,
  ...i,
  etag: identityTag(i.updated_at),
}));

/** The identities defined at Environment `env`'s scopes, as a delete's 409
 *  lists them. */
export function identitiesIn(env: string) {
  return cloudIdentities
    .filter((i) => i.environment === env)
    .map((i) => ({ id: i.id, name: i.name, project: i.project ?? null }));
}

// A trust material of the server's shape. Public material: no key.
const trust = {
  issuer: "https://scarab.acme.internal",
  jwks: {
    keys: [{ kty: "RSA", use: "sig", alg: "RS256", kid: "2026-12-01", n: "u1SU1LfVLPHCozMxH2Mo4l…", e: "AQAB" }],
  },
  ca_bundle_pem:
    "-----BEGIN CERTIFICATE-----\nMIIBszCCAVmgAwIBAgIUQ2xvdWQgaWRlbnRpdHkgQ0EgbW9jazAKBggqhkjOPQQD\n-----END CERTIFICATE-----\n",
  steps_lose_service_account: false,
};

const ID_ALPHABET = "abcdefghijklmnopqrstuvwxyz234567";
const newId = () =>
  `ci${Array.from({ length: 24 }, () => ID_ALPHABET[Math.floor(Math.random() * 32)]).join("")}`;

/** The server's answer to a read of `org`'s secrets or cloud identities by
 *  someone who does not administer it (`?admin_orgs=globex` on an acme page):
 *  a 403. `null` for an admin. */
export function adminOnlyRead(org: string, repo?: string): Response | null {
  if (me.admin_orgs.includes(org) || (repo !== undefined && repoAdminOf.has(repo))) return null;
  return new Response("you need the Administer capability here", { status: 403 });
}

/** `/v1/cloud-identities/trust`, `/v1/orgs/{org}/cloud-identities/plugins`
 *  and `/v1/orgs/{org}/cloud-identities[/{id}]`;
 *  `null` for any other path. */
export function cloudIdentityRoute(p: string, search: string, method: string, body: string): Response | null {
  if (p === "/v1/cloud-identities/trust") return json(trust);
  if (/^\/v1\/orgs\/[^/]+\/cloud-identities\/plugins$/.test(p)) return json(cloudIdentityPlugins());
  let m = p.match(/^\/v1\/orgs\/([^/]+)\/cloud-identities$/);
  if (m) {
    const org = decodeURIComponent(m[1]!);
    if (method === "POST") {
      const req = JSON.parse(body || "{}") as Partial<CloudIdentityDto>;
      const project = req.project ?? null;
      const environment = req.environment ?? null;
      if (
        cloudIdentities.some(
          (i) => i.name === req.name && (i.project ?? null) === project && (i.environment ?? null) === environment,
        )
      ) {
        return new Response(`this scope already has a cloud identity named \`${req.name}\``, { status: 409 });
      }
      const at = Date.now();
      const made: CloudIdentityDto = {
        id: newId(),
        org,
        project,
        environment,
        name: req.name ?? "",
        form: req.form ?? "token",
        audience: req.audience ?? null,
        plugin: req.plugin ?? null,
        settings: req.settings ?? {},
        targets: req.targets ?? null,
        created_at: at,
        created_by: "a.kim",
        updated_at: at,
        etag: identityTag(at),
        only_library: req.only_library ?? null,
        usable_before_approval: req.usable_before_approval ?? false,
      };
      cloudIdentities.push(made);
      return json(made, { status: 201 });
    }
    // Without a query, every identity of the org; with one, those at exactly
    // that scope; with a project and every_environment, the Project's in
    // every scope.
    const refused = adminOnlyRead(org);
    if (refused) return refused;
    const q = new URLSearchParams(search);
    const project = q.get("project");
    const environment = q.get("environment");
    const all = project === null && environment === null;
    const every = project !== null && q.get("every_environment") === "true";
    return json(
      cloudIdentities.filter(
        (i) =>
          all ||
          (every && i.project === project) ||
          ((i.project ?? null) === project && (i.environment ?? null) === environment),
      ),
    );
  }
  m = p.match(/^\/v1\/orgs\/[^/]+\/cloud-identities\/([^/]+)$/);
  if (m) {
    const at = cloudIdentities.findIndex((i) => i.id === decodeURIComponent(m![1]!));
    if (at < 0) return new Response("not found", { status: 404 });
    if (method === "DELETE") {
      cloudIdentities.splice(at, 1);
      return new Response(null, { status: 204 });
    }
    if (method === "PUT") {
      const req = JSON.parse(body || "{}") as Partial<CloudIdentityDto>;
      const held = cloudIdentities[at]!;
      const now = Date.now();
      cloudIdentities[at] = {
        ...held,
        audience: req.audience ?? null,
        plugin: req.plugin ?? null,
        settings: req.settings ?? {},
        targets: req.targets ?? null,
        only_library: req.only_library ?? null,
        updated_at: now,
        etag: identityTag(now),
      };
    }
    return json(cloudIdentities[at]);
  }
  return null;
}
