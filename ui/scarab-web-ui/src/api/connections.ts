// Forge connections, the server's About, and the repositories bound as
// Projects; the GitHub Apps an org registers for its connections (the private
// key goes up once and never comes back); and the Diagnoses of an org's
// repositories with their Repairs.
import type { components } from "./schema";
import { api, errorText, send } from "./http";

export type Project = components["schemas"]["ProjectDto"];

/** List the registered projects (`GET /v1/repos`) — the dashboard's
 * repo cards, most-recently-active first. Scoped server-side to what the caller
 * may Read. */
export async function listProjects(): Promise<Project[]> {
  const { data, error } = await api.GET("/v1/repos");
  if (error || !data) {
    throw new Error("failed to list projects");
  }
  return data;
}

/** The forge web base for a repo (e.g. `https://github.com/owner/name`), from
 * the project registry — for building commit/PR deep links. `null` if the repo
 * isn't in the registry or has no connection. */
export async function repoForgeUrl(org: string, repo: string): Promise<string | null> {
  const projects = await listProjects().catch(() => [] as Project[]);
  return projects.find((p) => p.org === org && p.project === repo)?.repo_url ?? null;
}

// --- Forge connections. Read + a re-sync heal action,
// plus the manual create/delete path that makes Forgejo onboardable.
//
// The credential is **write-only** end to end: it goes up in a create body and
// is never in a response — `Connection` reports only whether the handle
// resolves, so there is nothing here to render a token from even by accident. ---

export type Connection = components["schemas"]["ConnectionDto"];
export type ResyncResult = components["schemas"]["ResyncResultDto"];
export type CreatedConnection = components["schemas"]["CreatedConnectionDto"];

/**
 * The forge connections the caller may administer, with their bound Projects
 * and health. With `org`, only the connections serving that org; without it,
 * every org the caller administers, plus the unassigned ones (`org` null) for
 * a global admin.
 */
export async function listConnections(org?: string): Promise<Connection[]> {
  const { data, error } = await api.GET("/v1/connections", {
    params: { query: org ? { org } : {} },
  });
  if (error || !data) throw new Error("failed to load connections");
  return data;
}

/**
 * Ask the forge which repos this connection reaches and bind any that are
 * missing (`POST /v1/connections/{id}/resync`). Heals a registry left stale by a
 * dropped installation webhook. Never unbinds.
 */
export async function resyncConnection(id: string): Promise<ResyncResult> {
  const { data, error, response } = await api.POST("/v1/connections/{id}/resync", {
    params: { path: { id } },
  });
  if (response.status === 501) {
    throw new Error("this forge can't list its repositories, so there's nothing to re-sync");
  }
  if (error || !data) throw new Error(errorText(error) || `re-sync failed (${response.status})`);
  return data;
}

export type ConnectionPreflight = components["schemas"]["ConnectionPreflightDto"];
export type CapabilityRequirement = components["schemas"]["CapabilityRequirementDto"];

/**
 * Check a connection's forge app against what Scarab needs
 * (`GET /v1/connections/{id}/preflight`) — granted permissions and subscribed
 * events, diffed.
 *
 * This is the deeper cut of the credential health line: an App whose event
 * subscription is empty, or which lacks `statuses:write`, looks perfectly
 * healthy from everywhere else in the product while no run triggers and no check
 * is ever posted.
 *
 * A live forge round-trip, so it is fetched per connection rather than folded
 * into the list. It never 501s: an adapter that cannot look answers
 * `status: "unknown"`, which the caller must render as *unchecked*, not as
 * healthy.
 */
export type GithubApp = components["schemas"]["GithubAppDto"];

/**
 * Whether this server runs a GitHub App, and the page it is installed from
 * (`GET /v1/forges/github/app`). The server asks GitHub for the page, so this
 * is a live call: the Add forge connection dialog asks only when GitHub is
 * picked.
 */
export type About = components["schemas"]["AboutDto"];

/** The server's version, build commit and how it runs, for the About page
 *  (`GET /v1/about`). */
export async function aboutServer(): Promise<About> {
  const { data, error, response } = await api.GET("/v1/about");
  if (error || !data) {
    throw new Error(errorText(error) || `could not read the server's version (${response.status})`);
  }
  return data;
}

export async function githubAppInfo(): Promise<GithubApp> {
  const { data, error, response } = await api.GET("/v1/forges/github/app");
  if (error || !data) {
    throw new Error(errorText(error) || `could not ask about the GitHub App (${response.status})`);
  }
  return data;
}

export async function connectionPreflight(id: string): Promise<ConnectionPreflight> {
  const { data, error, response } = await api.GET("/v1/connections/{id}/preflight", {
    params: { path: { id } },
  });
  if (error || !data) {
    throw new Error(errorText(error) || `could not check the connection (${response.status})`);
  }
  return data;
}

export type ConnectionInstallation = components["schemas"]["ConnectionInstallationDto"];

/**
 * Ask GitHub whether the App a connection mints with reaches the connection's
 * installation (`GET /v1/connections/{id}/installation`). A live GitHub call;
 * the connection list shows the last answer without asking.
 */
export async function connectionInstallation(id: string): Promise<ConnectionInstallation> {
  const { data, error, response } = await api.GET("/v1/connections/{id}/installation", {
    params: { path: { id } },
  });
  if (error || !data) {
    throw new Error(errorText(error) || `could not check the installation (${response.status})`);
  }
  return data;
}

/**
 * Create a forge connection (`POST /v1/connections`), writing its credential
 * through to the secret store. The token leaves the browser once and never comes
 * back — the response is only the new id and the generated handle.
 */
export async function createConnection(body: {
  kind: string;
  base_url: string;
  credential: string;
  /** The org it serves: the forge account that owns its repositories. */
  org: string;
}): Promise<CreatedConnection> {
  const { data, error, response } = await api.POST("/v1/connections", { body });
  if (error || !data) {
    throw new Error(errorText(error) || `could not create the connection (${response.status})`);
  }
  return data;
}

/**
 * Delete a connection (`DELETE /v1/connections/{id}`). `unbindRepos` is the
 * server's required acknowledgement that the connection's repositories are
 * disabled with it (their overlays, grants, secrets and role bindings are kept);
 * without it a connection that still has bindings answers 409.
 */
export async function deleteConnection(id: string, unbindRepos = false): Promise<void> {
  const { error, response } = await api.DELETE("/v1/connections/{id}", {
    params: { path: { id }, query: { unbind_repos: unbindRepos } },
  });
  if (error) {
    throw new Error(errorText(error) || `could not delete the connection (${response.status})`);
  }
}

/**
 * Assign a connection to an org (`PUT /v1/connections/{id}/org`), a global
 * admin's act. The server answers 409, with the reason, when a repository
 * bound through it is owned by another account, or when an org of that name
 * is served by another forge or by no connection.
 */
export async function assignConnectionOrg(id: string, org: string): Promise<void> {
  const { error, response } = await api.PUT("/v1/connections/{id}/org", {
    params: { path: { id } },
    body: { org },
  });
  if (error) {
    throw new Error(errorText(error) || `could not assign the connection (${response.status})`);
  }
}

// --- Repo binding = Project onboarding. There is no
// `projects` table: a Project IS a `forge_repos` binding, so these
// calls are what bring a repo into existence as a governed Project. ---

export type OrgRepo = components["schemas"]["OrgRepoDto"];
export type OrgReposPage = components["schemas"]["OrgReposPageDto"];

/**
 * One page of an org's repositories (`GET /v1/orgs/{org}/repos`): every
 * enabled one and every one its connections reach that is not enabled,
 * sorted by name. The server pages and filters, so `q` narrows the whole
 * list, not only the page.
 */
export async function listOrgRepos(
  org: string,
  opts: { page?: number; perPage?: number; q?: string; connection?: string } = {},
): Promise<OrgReposPage> {
  const { data, error, response } = await api.GET("/v1/orgs/{org}/repos", {
    params: {
      path: { org },
      query: {
        page: opts.page,
        per_page: opts.perPage,
        q: opts.q?.trim() ? opts.q.trim() : undefined,
        connection: opts.connection || undefined,
      },
    },
  });
  if (error || !data) {
    throw new Error(errorText(error) || `could not list the repositories (${response.status})`);
  }
  return data;
}
export type BindRepoResult = components["schemas"]["BindRepoResultDto"];

/**
 * Bind a repo to a connection (`POST …/repos`) — **this creates the Project**,
 * and by default registers the forge-side webhook so pushes actually arrive. A
 * webhook that fails does not undo the binding; the result says so and
 * `registerRepoWebhook` retries.
 */
export async function bindRepo(
  id: string,
  repo: { owner: string; name: string; register_webhook?: boolean },
): Promise<BindRepoResult> {
  const { data, error, response } = await api.POST("/v1/connections/{id}/repos", {
    params: { path: { id } },
    body: repo,
  });
  if (error || !data) {
    throw new Error(errorText(error) || `could not add the repository (${response.status})`);
  }
  return data;
}

/** Retry the forge-side webhook for a bound repo (`POST …/repos/{owner}/{name}/webhook`). */
export async function registerRepoWebhook(
  id: string,
  owner: string,
  name: string,
): Promise<BindRepoResult> {
  const { data, error, response } = await api.POST(
    "/v1/connections/{id}/repos/{owner}/{name}/webhook",
    { params: { path: { id, owner, name } } },
  );
  if (error || !data) {
    throw new Error(errorText(error) || `could not register the webhook (${response.status})`);
  }
  return data;
}

/** Unbind a repo (`DELETE …/repos/{owner}/{name}`) — removes its Project. */
export async function unbindRepo(id: string, owner: string, name: string): Promise<void> {
  const { error, response } = await api.DELETE("/v1/connections/{id}/repos/{owner}/{name}", {
    params: { path: { id, owner, name } },
  });
  if (error) {
    throw new Error(errorText(error) || `could not remove the repository (${response.status})`);
  }
}

// ── GitHub Apps ──

export type OrgGithubApp = components["schemas"]["OrgGithubAppDto"];
export type OrgGithubApps = components["schemas"]["OrgGithubAppsDto"];
export type GithubAppInstallations = components["schemas"]["GithubAppInstallationsDto"];
export type AppInstallationResult = components["schemas"]["AppInstallationResultDto"];

/** The org's registered Apps, and the webhook URL an App must post to. */
export async function listGithubApps(org: string): Promise<OrgGithubApps> {
  const { data, error, response } = await api.GET("/v1/orgs/{org}/github-apps", {
    params: { path: { org } },
  });
  if (error || !data) {
    throw new Error(errorText(error) || `could not load the GitHub Apps (${response.status})`);
  }
  return data;
}

/** The App's webhook posts to another URL: registering it here would move
 *  it. The admin confirms, and the request is sent again with
 *  `replaceWebhookUrl`. */
export class WebhookUrlDiffers extends Error {
  constructor(
    readonly currentUrl: string,
    message: string,
  ) {
    super(message);
  }
}

/** Register the org's GitHub App. Throws WebhookUrlDiffers when the
 *  App's webhook posts elsewhere and `replaceWebhookUrl` is not set. */
export async function registerGithubApp(
  org: string,
  body: { appId: number; privateKey: string; replaceWebhookUrl: boolean },
): Promise<GithubAppInstallations> {
  const { data, error, response } = await api.POST("/v1/orgs/{org}/github-apps", {
    params: { path: { org } },
    body: {
      app_id: body.appId,
      private_key: body.privateKey,
      replace_webhook_url: body.replaceWebhookUrl,
    },
  });
  if (response.status === 409) {
    const e = error as { code?: string; current_url?: string; message?: string } | undefined;
    if (e?.code === "webhook_url_differs" && e.current_url) {
      throw new WebhookUrlDiffers(e.current_url, e.message ?? "");
    }
  }
  if (error || !data) {
    throw new Error(errorText(error) || `could not register the App (${response.status})`);
  }
  return data;
}

/** Replace the App's private key with one GitHub takes as the App's. */
export async function replaceGithubAppKey(org: string, appId: number, privateKey: string): Promise<void> {
  const { error, response } = await api.PUT("/v1/orgs/{org}/github-apps/{app_id}/key", {
    params: { path: { org, app_id: appId } },
    body: { private_key: privateKey },
  });
  if (error) throw new Error(errorText(error) || `could not replace the key (${response.status})`);
}

/** Rotate the App's webhook secret. A 502 means GitHub did not confirm:
 *  the old and the new secret both verify until a rotation it confirms. */
export async function rotateGithubAppWebhookSecret(org: string, appId: number): Promise<void> {
  const { error, response } = await api.POST("/v1/orgs/{org}/github-apps/{app_id}/webhook-secret", {
    params: { path: { org, app_id: appId } },
  });
  if (error) throw new Error(errorText(error) || `could not rotate the secret (${response.status})`);
}

/** Register the installations GitHub lists for the App. `confirm` names an
 *  installation the last answer held back as `needs_confirmation`. */
export async function syncGithubApp(
  org: string,
  appId: number,
  confirm?: number,
): Promise<GithubAppInstallations> {
  const { data, error, response } = await api.POST("/v1/orgs/{org}/github-apps/{app_id}/sync", {
    params: { path: { org, app_id: appId }, query: { confirm } },
  });
  if (error || !data) {
    throw new Error(errorText(error) || `could not look for installations (${response.status})`);
  }
  return data;
}

/** Remove the App, its key and its secrets. 409 while a connection mints
 *  with it. */
export async function deleteGithubApp(org: string, appId: number): Promise<void> {
  const { error, response } = await api.DELETE("/v1/orgs/{org}/github-apps/{app_id}", {
    params: { path: { org, app_id: appId } },
  });
  if (error) throw new Error(errorText(error) || `could not remove the App (${response.status})`);
}

/** Move a GitHub connection to a registered App, or back to the server's
 *  App (`null`). GitHub must list the installation for that App. */
export async function setConnectionGithubApp(id: string, appId: number | null): Promise<void> {
  const { error, response } = await api.PUT("/v1/connections/{id}/github-app", {
    params: { path: { id } },
    body: { app_id: appId },
  });
  if (error) throw new Error(errorText(error) || `could not move the connection (${response.status})`);
}

// ── Diagnoses and Repairs ──

export type Diagnosis = components["schemas"]["DiagnosisDto"];
export type DiagnosisFacts = components["schemas"]["DiagnosisFactsDto"];
export type DiagnosisList = components["schemas"]["DiagnosisListDto"];
export type DiagnosisDetail = components["schemas"]["DiagnosisDetailDto"];
export type RepairResult = components["schemas"]["RepairResultDto"];

/** `GET /v1/orgs/{org}/diagnoses`. */
export async function listDiagnoses(org: string): Promise<DiagnosisList> {
  const { data, error, response } = await api.GET("/v1/orgs/{org}/diagnoses", {
    params: { path: { org } },
  });
  if (error || !data) {
    throw new Error(errorText(error) || `could not list the Diagnoses (${response.status})`);
  }
  return data;
}

/** `GET /v1/orgs/{org}/diagnoses/{id}`: an open one comes with what the
 *  forge says now. */
export async function getDiagnosis(org: string, id: string): Promise<DiagnosisDetail> {
  const { data, error, response } = await api.GET("/v1/orgs/{org}/diagnoses/{id}", {
    params: { path: { org, id } },
  });
  if (error || !data) {
    throw new Error(errorText(error) || `could not read the Diagnosis (${response.status})`);
  }
  return data;
}

/** `POST /v1/orgs/{org}/diagnoses/{id}/repair`, sending the facts the admin
 *  reviewed. Always asks for a passkey. */
export async function repairDiagnosis(
  org: string,
  id: string,
  expect: DiagnosisFacts,
): Promise<RepairResult> {
  const { data, error, response } = await api.POST("/v1/orgs/{org}/diagnoses/{id}/repair", {
    params: { path: { org, id } },
    body: { expect },
  });
  if (error || !data) {
    throw new Error(errorText(error) || `the Repair was not applied (${response.status})`);
  }
  return data;
}

/** `POST /v1/orgs/{org}/diagnoses/moves`: check a Project's move to
 *  another connection of the org on the forge, and record it as a
 *  Diagnosis to review and repair. Moves nothing. */
export async function checkMove(
  org: string,
  owner: string,
  name: string,
  toConnectionId: string,
): Promise<DiagnosisDetail> {
  const { data, error, response } = await api.POST("/v1/orgs/{org}/diagnoses/moves", {
    params: { path: { org } },
    body: { owner, name, to_connection_id: toConnectionId },
  });
  if (error || !data) {
    throw new Error(errorText(error) || `the move was not checked (${response.status})`);
  }
  return data;
}

// --- The moves of many Projects from one connection of the org to another.
// These types are written out here: schema.ts gets them the next time it is
// generated from the server's openapi.json. ---

/** One Project of a check. */
export interface CheckedMove {
  owner: string;
  name: string;
  outcome: "ready" | "refused" | "not_checked";
  /** The open move, when it is `ready`. */
  diagnosis?: Diagnosis | null;
  code?: string | null;
  message?: string | null;
}

/** What a check of a connection's Projects found: one page of them. */
export interface CheckMovesResult {
  /** How many Projects of the org are bound through the connection. */
  total: number;
  results: CheckedMove[];
  /** The next page's `after`. */
  resume_after?: string | null;
  /** Why the check stopped before the last Project. */
  stopped?: string | null;
  notes: string[];
  /** How many Projects one passkey moves at most. */
  moved_per_request: number;
}

/** What one passkey confirms: both connections, what the new one is, and
 *  each Project with its repository id. */
export interface RepairMovesBody {
  from_connection_id: string;
  to_connection_id: string;
  account_id: number;
  to_installation_id?: number | null;
  to_github_app_id?: number | null;
  projects: { diagnosis_id: string; owner: string; name: string; forge_repo_id: number }[];
}

/** How the Repair of one Project ended. */
export interface MovedProject {
  diagnosis_id: string;
  owner: string;
  name: string;
  outcome: "moved" | "refused" | "not_applied" | "unknown";
  code?: string | null;
  message?: string | null;
  follow_up: string[];
}

export interface RepairMovesResult {
  results: MovedProject[];
  stopped?: string | null;
  notes: string[];
}

/** `POST /v1/orgs/{org}/diagnoses/bulk-moves`: check the moves of the
 *  Projects bound through `from`, a page at a time by name. Moves nothing. */
export async function checkMoves(
  org: string,
  from: string,
  to: string,
  after?: string,
): Promise<CheckMovesResult> {
  const res = await send(`/v1/orgs/${encodeURIComponent(org)}/diagnoses/bulk-moves`, "POST", {
    from_connection_id: from,
    to_connection_id: to,
    ...(after ? { after } : {}),
  });
  return (await res.json()) as CheckMovesResult;
}

/** `POST /v1/orgs/{org}/diagnoses/bulk-moves/repair`: move exactly the
 *  Projects `body` names. Always asks for a passkey. */
export async function repairMoves(org: string, body: RepairMovesBody): Promise<RepairMovesResult> {
  const res = await send(`/v1/orgs/${encodeURIComponent(org)}/diagnoses/bulk-moves/repair`, "POST", body);
  return (await res.json()) as RepairMovesResult;
}
