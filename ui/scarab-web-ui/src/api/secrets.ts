// Secrets: names at a scope, the leaked-value check, and the coverage
// matrix.
import type { components } from "./schema";
import { withStepUp } from "./step-up";
import { api, csrfToken, errorText, send, setUnauthenticated, stepUpCeremony } from "./http";

// --- Secrets. Values are write-only; the API never returns them. ---

export type SecretScope = { org: string; repo?: string; environment?: string };

/** List secret NAMES at a scope (`GET /v1/secrets`). Never returns values. */
export async function listSecrets(scope: SecretScope): Promise<string[]> {
  const { data, error, response } = await api.GET("/v1/secrets", { params: { query: scope } });
  if (error || !data) {
    throw new Error(errorText(error) || `could not list secrets (${response.status})`);
  }
  return data.names;
}

/** Define/overwrite a secret (`POST /v1/secrets`). Answers the repositories
 *  that have a value of their own in front of it: only for an org's value. */
export async function putSecret(req: SecretScope & { name: string; value: string }): Promise<string[]> {
  const { data, error, response } = await api.POST("/v1/secrets", { body: req });
  // A refusal with no body (a proxy's 502) carries no `error`.
  if (error !== undefined || !response.ok) {
    // The server's own text: "environment `prod` does not exist in `acme`:
    // create it before setting its secrets" is what the admin needs.
    throw new Error(errorText(error) || `could not save the secret (${response.status})`);
  }
  return data?.repositories_with_own ?? [];
}

/** Delete a secret (`DELETE /v1/secrets`). */
export async function deleteSecret(scope: SecretScope, name: string): Promise<void> {
  const { error, response } = await api.DELETE("/v1/secrets", {
    params: { query: { ...scope, name } },
  });
  if (error !== undefined || !response.ok) {
    throw new Error(errorText(error) || `could not delete the secret (${response.status})`);
  }
}

/** The org's secrets under Environment names that no longer exist
 *  (`GET /v1/orgs/{org}/secrets/orphaned`). Names only. */
export async function listOrphanedSecrets(
  org: string,
): Promise<components["schemas"]["OrphanedSecretsDto"][]> {
  const { data, error, response } = await api.GET("/v1/orgs/{org}/secrets/orphaned", {
    params: { path: { org } },
  });
  if (error || !data) {
    throw new Error(errorText(error) || `could not list left-over secrets (${response.status})`);
  }
  return data;
}

/** `POST /v1/orgs/{org}/secrets/match`. */
export type SecretMatchAnswer = components["schemas"]["SecretMatchResponse"];

/** A refused check: its status, and what the server's body said. */
export type MatchRefusal = {
  status: number;
  /** The body's `code`: `rate_limited`, `step_up_required`, … */
  code?: string;
  /** The server's own message, when it sent one. */
  message?: string;
  /** For a 429: when the next check is allowed (unix ms). */
  retryAt?: number;
  /** The org checked against, for a refusal that names it. */
  org?: string;
};

/** A refused match check, with what the dialog needs to word it
 * (`refusalText` in secret-match.ts). */
export class SecretMatchRefusedError extends Error {
  constructor(readonly refusal: MatchRefusal) {
    super(`refused (${refusal.status})`);
    this.name = "SecretMatchRefusedError";
  }
}

/**
 * Check pasted text against every current secret value of the org and its
 * connections (`POST /v1/orgs/{org}/secrets/match`). Answers with names and
 * scopes only. Browser only, and each check asks for its own passkey
 * confirmation: the same retry `send` does, so a refusal opens the
 * StepUpDialog and the same request goes again once confirmed. The text rides
 * in the body only, never in the URL.
 */
export async function checkSecretMatch(org: string, text: string): Promise<SecretMatchAnswer> {
  const path = `/v1/orgs/${encodeURIComponent(org)}/secrets/match`;
  const headers: Record<string, string> = { "content-type": "application/json" };
  const csrf = csrfToken();
  if (csrf) headers["x-csrf-token"] = csrf;
  const init: RequestInit = { method: "POST", headers, body: JSON.stringify({ text }) };
  const res = await withStepUp(await fetch(path, init), () => fetch(path, init), stepUpCeremony);
  if (res.status === 401) setUnauthenticated(true);
  if (res.ok) return (await res.json()) as SecretMatchAnswer;
  const raw = await res.text().catch(() => "");
  let body: { code?: unknown; message?: unknown; retry_at?: unknown } = {};
  try {
    const parsed = JSON.parse(raw) as unknown;
    if (parsed && typeof parsed === "object") body = parsed as typeof body;
  } catch {
    /* plain text */
  }
  const retryAfter = Number(res.headers.get("retry-after"));
  const retryAt =
    typeof body.retry_at === "number"
      ? body.retry_at
      : Number.isFinite(retryAfter) && retryAfter > 0
        ? Date.now() + retryAfter * 1000
        : undefined;
  throw new SecretMatchRefusedError({
    status: res.status,
    code: typeof body.code === "string" ? body.code : undefined,
    message: typeof body.message === "string" && body.message ? body.message : raw.trim() || undefined,
    retryAt,
    org,
  });
}

// --- Secret coverage matrix — and the read model
// behind the repo/environment secret EDITOR. Each key's *effective* status per
// column after inheritance; never a value. Not in the generated OpenAPI client,
// so it goes through `send` — every route here authorizes as `Administer`, the
// GET included, and a cookie session needs the CSRF token for that (a bare
// `fetch` 403'd the whole editor under real login). ---

/** The column id of the repo-scope default — reserved, so no env can collide. */
export const REPO_DEFAULT_COLUMN = "";

export type SecretCellStatus = "set" | "inherited" | "unset" | "silenced";
export type SecretMatrix = {
  /** Render order: the repo default first, then each environment. */
  columns: string[];
  environments: string[];
  keys: {
    key: string;
    status: Record<string, SecretCellStatus>;
    /**
     * For `inherited` cells: what an edit would override. `"org_environment"` is
     * the org's value for that column's Environment; in the org's own list,
     * `"org"` is the Org default.
     */
    inherited_from: Record<string, SecretOrigin>;
    /** For `set` cells that hide a broader value: the scope hidden. */
    overrides?: Record<string, SecretOrigin>;
    /**
     * The org's list only: per column, the repositories that set their own
     * value in front of it.
     */
    repos_with_own?: Record<string, string[]>;
  }[];
};
export type SecretOrigin = "repo" | "org" | "org_environment";

/**
 * The org's secret list (`GET /v1/orgs/{org}/secrets/matrix`), in the shape of
 * a repository's matrix: the `""` column is the Org default, the others the
 * org's Environments. An Environment with no value of its own falls through to
 * the Org default.
 */
export async function fetchOrgSecretMatrix(org: string): Promise<SecretMatrix> {
  const res = await send(`/v1/orgs/${encodeURIComponent(org)}/secrets/matrix`, "GET");
  const raw = (await res.json()) as {
    columns: string[];
    environments: string[];
    keys: {
      key: string;
      status: Record<string, SecretCellStatus>;
      repos_with_own?: Record<string, string[]>;
    }[];
  };
  return {
    columns: raw.columns,
    environments: raw.environments,
    keys: raw.keys.map((k) => ({
      key: k.key,
      status: k.status,
      inherited_from: Object.fromEntries(
        Object.entries(k.status)
          .filter(([, s]) => s === "inherited")
          .map(([c]) => [c, "org" as const]),
      ),
      overrides: {},
      repos_with_own: k.repos_with_own ?? {},
    })),
  };
}

const matrixUrl = (org: string, repo: string) =>
  `/v1/repos/${encodeURIComponent(org)}/${encodeURIComponent(repo)}/secrets/matrix`;

/** Fetch a repo's secret coverage matrix (`GET …/secrets/matrix`). */
export async function fetchSecretMatrix(org: string, repo: string): Promise<SecretMatrix> {
  const res = await send(matrixUrl(org, repo), "GET");
  return (await res.json()) as SecretMatrix;
}

/**
 * The secret scope a matrix column addresses. The default column is the `Repo`
 * scope (the `Org` scope with no repo); every other column is that named
 * Environment, the repository's value for it or, with no repo, the org's.
 */
export function columnScope(org: string, repo: string | undefined, column: string): SecretScope {
  const base: SecretScope = repo ? { org, repo } : { org };
  return column === REPO_DEFAULT_COLUMN ? base : { ...base, environment: column };
}

/**
 * Mark/unmark a cell as **intentionally unset**. Advisory only — it
 * silences a gap in the matrix and changes nothing about resolution or deploys.
 */
export async function setSecretCellSilenced(
  org: string,
  repo: string,
  column: string,
  key: string,
  silenced: boolean,
): Promise<void> {
  const env = column === REPO_DEFAULT_COLUMN ? undefined : column;
  if (silenced) {
    await send(`${matrixUrl(org, repo)}/silenced`, "PUT", { key, environment: env });
  } else {
    await send(
      `${matrixUrl(org, repo)}/silenced?key=${encodeURIComponent(key)}` +
        (env ? `&environment=${encodeURIComponent(env)}` : ""),
      "DELETE",
    );
  }
}
