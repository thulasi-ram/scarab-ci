// Secrets in the mock: secret names, the coverage matrix, the values left
// under removed Environments, and the leaked-value check.
import type { components } from "../api/schema";
import { json, min } from "./base";
import { leakCheckLimits } from "./identity";
import { orgEnvironments } from "./environments";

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
const orgSecretReposWithOwn: Record<string, Record<string, string[]>> = {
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
