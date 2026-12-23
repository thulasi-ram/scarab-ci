// Security: passkeys and step-up confirmations, the security event log,
// leak-check and fork-run settings, org Policies, and connected apps.
import type { components } from "./schema";
import { errorMessage } from "./step-up";
import { api, errorText, RefusedError, send, setUnauthenticated } from "./http";

export type ForkRunApprovalSetting = components["schemas"]["ForkRunApprovalDto"];
export type ForkRunApprovalChoice = components["schemas"]["ForkRunApprovalSettingDto"];

// --- Step-up confirmation: passkeys, confirmations, the event log,
// and the StepUpConfirmationRequest a machine raises for its human. ---
//
// Every governed call here goes through `api`, so a refusal is handled by the
// step-up middleware in http.ts like any other: removing a passkey or adding a
// second one is always-ask, and the dialog appears in the middle of the call.

export type MeSecurity = components["schemas"]["MeSecurityResponse"];
export type Passkey = components["schemas"]["PasskeyDto"];
export type SecurityEvent = components["schemas"]["SecurityEventDto"];
export type SecurityEvents = components["schemas"]["SecurityEventsResponse"];
export type OrgSecuritySummary = components["schemas"]["OrgSecuritySummary"];
export type StepUpRequestInfo = components["schemas"]["StepUpRequestDto"];
export type StepUpRequestResult = components["schemas"]["StepUpRequestResultDto"];
export type PasskeyReset = components["schemas"]["PasskeyResetDto"];
export type WebauthnChallenge = components["schemas"]["WebauthnChallengeDto"];

/**
 * A `403 fresh_login_required`: a FIRST passkey needs a browser login from
 * the last 5 minutes. Carries where to log in again (a login that lands back
 * on enrollment).
 */
export class FreshLoginRequiredError extends Error {
  constructor(
    message: string,
    readonly loginUrl: string,
  ) {
    super(message);
    this.name = "FreshLoginRequiredError";
  }
}

/** A refusal with its HTTP status, for the pages that word each status
 * differently (the confirm page's 404/409/410). */
export class HttpError extends Error {
  constructor(
    message: string,
    readonly status: number,
    readonly body: string,
  ) {
    super(message);
    this.name = "HttpError";
  }
}

/** `error` as openapi-fetch hands it back (parsed JSON, or the raw text), as
 * the text it was. */
function bodyText(error: unknown): string {
  if (error == null) return "";
  return typeof error === "string" ? error : JSON.stringify(error);
}

/** My passkeys and step-up state (`GET /v1/me/security`). */
export async function getMySecurity(): Promise<MeSecurity> {
  const { data, error } = await api.GET("/v1/me/security");
  if (error || !data) throw new Error(errorText(error) || "failed to load your security settings");
  return data;
}

/** My own security events (`GET /v1/me/security/events`), newest first. */
export async function listMySecurityEvents(before?: number): Promise<SecurityEvents> {
  const { data, error } = await api.GET("/v1/me/security/events", {
    params: { query: { before, limit: 50 } },
  });
  if (error || !data) throw new Error(errorText(error) || "failed to load your security events");
  return data;
}

/**
 * Begin enrolling a passkey (`POST /v1/me/passkeys/registration/options`).
 * A first passkey needs a fresh login (→ `FreshLoginRequiredError`); a later
 * one is always-ask, which the middleware confirms in-line.
 */
export async function beginPasskeyRegistration(label?: string): Promise<WebauthnChallenge> {
  const { data, error, response } = await api.POST("/v1/me/passkeys/registration/options", {
    body: { label: label ?? null },
  });
  if (error || !data) {
    const e = error as { code?: unknown; message?: unknown; login_url?: unknown } | undefined;
    if (e && e.code === "fresh_login_required" && typeof e.login_url === "string") {
      throw new FreshLoginRequiredError(
        typeof e.message === "string" ? e.message : "Log in again to enroll your first passkey.",
        e.login_url,
      );
    }
    // No login URL: the account is on a link-only provider, and the
    // message says which provider to sign in with first.
    if (e && e.code === "fresh_login_required" && typeof e.message === "string") {
      throw new Error(e.message);
    }
    if (response.status === 404) throw new Error("Step-up is off on this server: passkeys are not in use.");
    throw new Error(errorText(error) || `could not start enrolling (${response.status})`);
  }
  return data;
}

/** Finish enrolling (`POST /v1/me/passkeys/registration`) with the browser's
 * `RegistrationResponseJSON`. */
export async function finishPasskeyRegistration(
  challengeId: string,
  credential: Record<string, unknown>,
): Promise<Passkey> {
  const { data, error, response } = await api.POST("/v1/me/passkeys/registration", {
    body: { challenge_id: challengeId, credential: credential as Record<string, never> },
  });
  if (error || !data) throw new Error(errorText(error) || `could not enroll the passkey (${response.status})`);
  return data;
}

/** Remove one of my passkeys (`DELETE /v1/me/passkeys/{id}`) — always-ask. */
export async function removePasskey(id: string): Promise<void> {
  const { error, response } = await api.DELETE("/v1/me/passkeys/{id}", {
    params: { path: { id } },
  });
  if (error) throw new Error(errorText(error) || `could not remove the passkey (${response.status})`);
}

/** Answer a step-up challenge (`POST /v1/me/step-up`) with the browser's
 * `AuthenticationResponseJSON`. The caller then retries what was refused. */
export async function confirmStepUp(
  challengeId: string,
  credential: Record<string, unknown>,
): Promise<components["schemas"]["StepUpConfirmResponse"]> {
  const { data, error, response } = await api.POST("/v1/me/step-up", {
    body: { challenge_id: challengeId, credential: credential as Record<string, never> },
  });
  if (error || !data) throw new Error(errorText(error) || `the confirmation failed (${response.status})`);
  return data;
}

/** An Org's step-up posture (`GET /v1/orgs/{org}/security/summary`); `null`
 * when the caller may not see it (not an admin there) or the server has no
 * such route — the banner simply does not show. */
export async function getOrgSecuritySummary(org: string): Promise<OrgSecuritySummary | null> {
  const { data, response } = await api.GET("/v1/orgs/{org}/security/summary", {
    params: { path: { org } },
  });
  if (!response.ok || !data) return null;
  return data;
}

/** An Org's security event log (`GET /v1/orgs/{org}/security/events`), newest
 * first: one page, filtered by kind, actor (subject), target text and time
 * range (unix ms, `to` exclusive); `cursor` is the previous page's
 * `next_cursor`. */
export async function listOrgSecurityEvents(
  org: string,
  opts: {
    kind?: string;
    actor?: string;
    target?: string;
    from?: number;
    to?: number;
    cursor?: string;
    limit?: number;
  } = {},
): Promise<SecurityEvents> {
  const { data, error, response } = await api.GET("/v1/orgs/{org}/security/events", {
    params: {
      path: { org },
      query: {
        kind: opts.kind || undefined,
        actor: opts.actor || undefined,
        target: opts.target || undefined,
        from: opts.from,
        to: opts.to,
        cursor: opts.cursor || undefined,
        limit: opts.limit ?? 50,
      },
    },
  });
  if (error || !data) throw new Error(errorText(error) || `failed to load security events (${response.status})`);
  return data;
}

/** `GET`/`PUT /v1/orgs/{org}/security/leak-checks`. */
export type LeakCheckLimits = components["schemas"]["LeakCheckLimitsDto"];

/** The org's leak-check limits (`GET /v1/orgs/{org}/security/leak-checks`):
 * how many "Check a leaked value" runs each person gets per hour and per day.
 * `null` when the caller may not read them or the server has no such route. */
export async function getLeakCheckLimits(org: string): Promise<LeakCheckLimits | null> {
  const res = await fetch(`/v1/orgs/${encodeURIComponent(org)}/security/leak-checks`);
  if (res.status === 401) setUnauthenticated(true);
  if (!res.ok) return null;
  return (await res.json()) as LeakCheckLimits;
}

/** An Owner sets the org's leak-check limits (`PUT …/security/leak-checks`).
 * Each change asks for its own passkey confirmation, through the same
 * step-up retry `send` does. A refusal (`out_of_bounds`, not an Owner, a
 * cancelled confirmation) throws the server's own message. */
export async function setLeakCheckLimits(
  org: string,
  limits: { per_hour: number; per_day: number },
): Promise<LeakCheckLimits> {
  const res = await send(`/v1/orgs/${encodeURIComponent(org)}/security/leak-checks`, "PUT", limits);
  return (await res.json()) as LeakCheckLimits;
}

/** The org's Fork Run approval setting
 * (`GET /v1/orgs/{org}/security/fork-run-approval`): which Runs of fork code
 * wait at an approval gate, and whether the caller may change it.
 * `null` when the caller may not read it or the server has no such route. */
export async function getForkRunApproval(org: string): Promise<ForkRunApprovalSetting | null> {
  const res = await fetch(`/v1/orgs/${encodeURIComponent(org)}/security/fork-run-approval`);
  if (res.status === 401) setUnauthenticated(true);
  if (!res.ok) return null;
  return (await res.json()) as ForkRunApprovalSetting;
}

/** An org admin changes the Fork Run approval setting
 * (`PUT …/security/fork-run-approval`). A change that gates fewer Runs asks
 * for a passkey confirmation, through the same step-up retry `send` does. A
 * refusal (not an admin, a cancelled confirmation) throws the server's own
 * message. */
export async function setForkRunApproval(
  org: string,
  setting: ForkRunApprovalChoice,
): Promise<ForkRunApprovalSetting> {
  const res = await send(
    `/v1/orgs/${encodeURIComponent(org)}/security/fork-run-approval`,
    "PUT",
    { setting },
  );
  return (await res.json()) as ForkRunApprovalSetting;
}

/** An Owner resets a member's passkeys
 * (`POST /v1/orgs/{org}/members/{id}/passkeys/reset`, by Principal id) —
 * always-ask. */
export async function resetMemberPasskeys(org: string, id: string): Promise<PasskeyReset> {
  const { data, error, response } = await api.POST("/v1/orgs/{org}/members/{id}/passkeys/reset", {
    params: { path: { org, id } },
  });
  if (error || !data) throw new Error(errorText(error) || `could not reset passkeys (${response.status})`);
  return data;
}

/** A StepUpConfirmationRequest (`GET /v1/step-up/requests/{id}`). */
export async function getStepUpRequest(id: string): Promise<StepUpRequestInfo> {
  const { data, error, response } = await api.GET("/v1/step-up/requests/{id}", {
    params: { path: { id } },
  });
  if (error || !data) {
    throw new HttpError(errorText(error) || "failed to load the request", response.status, bodyText(error));
  }
  return data;
}

/** Begin confirming a request (`POST /v1/step-up/requests/{id}/options`). */
export async function beginRequestConfirmation(id: string): Promise<WebauthnChallenge> {
  const { data, error, response } = await api.POST("/v1/step-up/requests/{id}/options", {
    params: { path: { id } },
  });
  if (error || !data) {
    throw new HttpError(errorText(error) || "could not start confirming", response.status, bodyText(error));
  }
  return data;
}

/** Confirm a request (`POST /v1/step-up/requests/{id}/confirm`): it runs
 * once, and its result body is returned this once and never stored. */
export async function confirmStepUpRequest(
  id: string,
  challengeId: string,
  credential: Record<string, unknown>,
): Promise<StepUpRequestResult> {
  const { data, error, response } = await api.POST("/v1/step-up/requests/{id}/confirm", {
    params: { path: { id } },
    body: { challenge_id: challengeId, credential: credential as Record<string, never> },
  });
  if (error || !data) {
    throw new HttpError(errorText(error) || "the confirmation failed", response.status, bodyText(error));
  }
  return data;
}

// ── Org Policies ──────────────────────────────────────────────────────────────

/** A stored org Policy (`GET /v1/orgs/{org}/policies`). */
export type PolicyRecord = components["schemas"]["PolicyDto"];
/** A page of the org's decision log, newest first. */
export type PolicyDecisionPage = components["schemas"]["PolicyDecisionPageDto"];

/** The org's own Policies, CEL and typed settings alike. `null` when the
 *  server has no policy store (404). */
export async function listOrgPolicies(org: string): Promise<PolicyRecord[] | null> {
  const { data, error, response } = await api.GET("/v1/orgs/{org}/policies", {
    params: { path: { org } },
  });
  if (response.status === 404) return null;
  if (error || !data) throw new Error(errorText(error) || "failed to load the org's policies");
  return data;
}

/** The newest `limit` decisions of the org's log (at most 200); with
 *  `policyId`, only those with a result for that Policy. `null` when the
 *  server has no policy store (404). */
export async function listOrgPolicyDecisions(
  org: string,
  limit = 200,
  policyId?: string,
): Promise<PolicyDecisionPage | null> {
  const { data, error, response } = await api.GET("/v1/orgs/{org}/policy-decisions", {
    params: { path: { org }, query: { limit, ...(policyId ? { policy_id: policyId } : {}) } },
  });
  if (response.status === 404) return null;
  if (error || !data) throw new Error(errorText(error) || "failed to load the org's policy decisions");
  return data;
}

/** A recorded decision (`PolicyDecisionRecordDto`). */
export type PolicyDecisionRecord = components["schemas"]["PolicyDecisionRecordDto"];

/** A Run's decisions, oldest first (`GET /v1/runs/{id}/policy-decisions`). */
export async function listRunPolicyDecisions(runId: string): Promise<PolicyDecisionRecord[]> {
  const { data, error, response } = await api.GET("/v1/runs/{id}/policy-decisions", {
    params: { path: { id: runId } },
  });
  if (error || !data) {
    throw new Error(errorText(error) || `failed to load the run's policy decisions (${response.status})`);
  }
  return data;
}

/** Where a Policy is stored: the org's own, or one project's typed settings. */
export type PolicyScope = { org: string; project?: string };

// The schema leaves an authored Policy opaque (`Record<string, never>`).
type OpaquePolicy = Record<string, never>;

/** The Policies stored at exactly `scope`. `null` when the server has no
 *  policy store (404). */
export async function listPolicies(scope: PolicyScope): Promise<PolicyRecord[] | null> {
  if (scope.project === undefined) return listOrgPolicies(scope.org);
  const { data, error, response } = await api.GET("/v1/orgs/{org}/projects/{project}/policies", {
    params: { path: { org: scope.org, project: scope.project } },
  });
  if (response.status === 404) return null;
  if (error || !data) throw new Error(errorText(error) || "failed to load the project's policies");
  return data;
}

/** A Policy to save: its body as JSON, or YAML text, which the server
 *  parses and keeps (comments included). A `policy` save drops the YAML a
 *  Policy was saved from. */
export type PolicyDraft = { policy: unknown } | { yaml: string };

const draftBody = (draft: PolicyDraft) =>
  "yaml" in draft ? { yaml: draft.yaml } : { policy: draft.policy as OpaquePolicy };

/** Add a Policy at `scope`. Adding an enforced plugin list asks for a
 *  step-up, which the client's middleware handles; any other add tightens
 *  and needs none. */
export async function createPolicy(scope: PolicyScope, draft: PolicyDraft, reason?: string): Promise<PolicyRecord> {
  const body = { ...draftBody(draft), reason: reason || null };
  const { data, error, response } =
    scope.project === undefined
      ? await api.POST("/v1/orgs/{org}/policies", { params: { path: { org: scope.org } }, body })
      : await api.POST("/v1/orgs/{org}/projects/{project}/policies", {
          params: { path: { org: scope.org, project: scope.project } },
          body,
        });
  if (error || !data) throw new Error(errorText(error) || `could not add the policy (${response.status})`);
  return data;
}

/** Replace a Policy, judged against `expectedVersion`. Changing an enforced
 *  Policy asks for a step-up, which the client's middleware handles. The
 *  server refuses a save that changes nothing with a 409 whose text starts
 *  "nothing changed". */
export async function updatePolicy(
  scope: PolicyScope,
  id: string,
  draft: PolicyDraft,
  expectedVersion: number,
  reason?: string,
): Promise<PolicyRecord> {
  const body = { ...draftBody(draft), expected_version: expectedVersion, reason: reason || null };
  const { data, error, response } =
    scope.project === undefined
      ? await api.PUT("/v1/orgs/{org}/policies/{id}", { params: { path: { org: scope.org, id } }, body })
      : await api.PUT("/v1/orgs/{org}/projects/{project}/policies/{id}", {
          params: { path: { org: scope.org, project: scope.project, id } },
          body,
        });
  if (error || !data) throw new Error(errorText(error) || `could not save the policy (${response.status})`);
  return data;
}

/** Delete a Policy (its history stays). */
export async function deletePolicy(
  scope: PolicyScope,
  id: string,
  expectedVersion: number,
  reason?: string,
): Promise<PolicyRecord> {
  const query = { expected_version: expectedVersion, reason: reason || undefined };
  const { data, error, response } =
    scope.project === undefined
      ? await api.DELETE("/v1/orgs/{org}/policies/{id}", { params: { path: { org: scope.org, id }, query } })
      : await api.DELETE("/v1/orgs/{org}/projects/{project}/policies/{id}", {
          params: { path: { org: scope.org, project: scope.project, id }, query },
        });
  if (error || !data) throw new Error(errorText(error) || `could not delete the policy (${response.status})`);
  return data;
}

/** One saved version of a Policy (`PolicyVersionDto`). */
export type PolicyVersionRecord = components["schemas"]["PolicyVersionDto"];
/** What checking a draft found (`PolicyCheckResponse`). */
export type PolicyCheckResult = components["schemas"]["PolicyCheckResponse"];
/** One checkpoint's input schema, effects and `match` keys. */
export type PolicyCheckpointInfo = components["schemas"]["PolicyCheckpointDto"];
/** What a draft changes over the recorded decisions. */
export type PolicyReplayResult = components["schemas"]["PolicyReplayResponse"];
/** Each Policy's decision counts since a time. */
export type PolicyDecisionCounts = components["schemas"]["PolicyDecisionCountsDto"];

/** One org Policy by id, deleted or not. */
export async function getOrgPolicy(org: string, id: string): Promise<PolicyRecord> {
  const { data, error, response } = await api.GET("/v1/orgs/{org}/policies/{id}", {
    params: { path: { org, id } },
  });
  if (error || !data) throw new Error(errorText(error) || `could not load the policy (${response.status})`);
  return data;
}

/** Every version of an org Policy, oldest first. */
export async function listOrgPolicyVersions(org: string, id: string): Promise<PolicyVersionRecord[]> {
  const { data, error, response } = await api.GET("/v1/orgs/{org}/policies/{id}/versions", {
    params: { path: { org, id } },
  });
  if (error || !data) throw new Error(errorText(error) || `could not load the policy's history (${response.status})`);
  return data;
}

/** Check a draft org Policy without saving it: a body, or YAML as pasted. */
export async function checkPolicy(org: string, draft: PolicyDraft): Promise<PolicyCheckResult> {
  const { data, error, response } = await api.POST("/v1/orgs/{org}/policies/check", {
    params: { path: { org } },
    body: draftBody(draft),
  });
  if (error || !data) throw new Error(errorText(error) || `could not check the policy (${response.status})`);
  return data;
}

/** What importing a file of Policies would do (`PolicyImportPlanDto`). */
export type PolicyImportPlan = components["schemas"]["PolicyImportPlanDto"];
/** One document of an import plan. */
export type PolicyImportRow = PolicyImportPlan["documents"][number];

/** Plan an import: each `---`-separated document of `yaml` parsed, checked
 *  and matched by name against the org's live Policies. Nothing is saved. */
export async function planPolicyImport(org: string, yaml: string): Promise<PolicyImportPlan> {
  const { data, error, response } = await api.POST("/v1/orgs/{org}/policies/import/plan", {
    params: { path: { org } },
    body: { yaml },
  });
  if (error || !data) throw new Error(errorText(error) || `could not read the file (${response.status})`);
  return data;
}

/** Each checkpoint's input schema, effects and `match` keys. */
export async function listPolicyCheckpoints(): Promise<PolicyCheckpointInfo[]> {
  const { data, error, response } = await api.GET("/v1/policy-checkpoints");
  if (error || !data) throw new Error(errorText(error) || `could not load the checkpoints (${response.status})`);
  return data;
}

/** A draft over the newest recorded decisions at its checkpoint: the ones
 *  whose outcome for the Policy would change. `policyId` names the stored
 *  Policy the draft edits. */
export async function replayPolicy(
  org: string,
  policy: unknown,
  policyId?: string,
  limit = 200,
): Promise<PolicyReplayResult> {
  const { data, error, response } = await api.POST("/v1/orgs/{org}/policy-test/replay", {
    params: { path: { org } },
    body: { policy: policy as Record<string, never>, policy_id: policyId ?? null, limit },
  });
  if (error || !data) throw new Error(errorText(error) || `could not try the policy (${response.status})`);
  return data;
}

/** Each Policy's denies and would-denies since `since` (unix ms). `null`
 *  when the server has no policy store (404). */
export async function policyDecisionCounts(org: string, since: number): Promise<PolicyDecisionCounts | null> {
  const { data, error, response } = await api.GET("/v1/orgs/{org}/policy-decisions/counts", {
    params: { path: { org }, query: { since } },
  });
  if (response.status === 404) return null;
  if (error || !data) throw new Error(errorText(error) || "failed to count the org's policy decisions");
  return data;
}

// ── Connected apps and OAuth consent ──────────────────────────────────────
// Plain `send` calls: these routes are not in the generated client yet.

/** One of your connected apps: an OAuth grant an app such as claude.ai holds
 * to act for you at one plugin endpoint. */
export type ConnectedApp = {
  id: string;
  client_host: string;
  client_id: string;
  org: string;
  installation_id: string;
  resource: string;
  operations: string[];
  role: string;
  created_at: number;
  last_used_at: number;
  ends_at: number;
  revoked_at?: number | null;
};

/** Your connected apps, newest first; `null` when the server has no OAuth
 * authorization server. */
export async function listConnectedApps(): Promise<ConnectedApp[] | null> {
  const res = await fetch("/v1/me/connected-apps");
  if (res.status === 404) return null;
  if (res.status === 401) setUnauthenticated(true);
  if (!res.ok) {
    const text = await res.text().catch(() => "");
    throw new Error(errorMessage(text, `could not list connected apps (${res.status})`));
  }
  return (await res.json()) as ConnectedApp[];
}

/** Disconnect an app: its grant and token are revoked at once. */
export async function disconnectApp(id: string): Promise<void> {
  await send(`/v1/me/connected-apps/${encodeURIComponent(id)}`, "DELETE");
}

/** The query `/oauth/authorize` is opened with, passed on as is. */
export type OAuthAuthorizationParams = {
  response_type: string;
  client_id: string;
  redirect_uri: string;
  code_challenge: string;
  code_challenge_method: string;
  resource: string;
  state?: string;
  scope?: string;
};

/** What the consent page shows. */
export type OAuthAuthorization = {
  client_id: string;
  client_host: string;
  redirect_uri: string;
  org: string;
  installation_id: string;
  installation_name: string;
  plugin: string;
  endpoint_path: string;
  resource: string;
  operations: { id: string; label: string; selected: boolean }[];
  role: string;
};

/** Check an authorization request and get what to show for consent. */
export async function describeAuthorizationRequest(
  params: OAuthAuthorizationParams,
): Promise<OAuthAuthorization> {
  const res = await send("/v1/oauth/authorization-requests", "POST", params);
  return (await res.json()) as OAuthAuthorization;
}

/** The endpoint's address points at another plugin than the page showed:
 * nothing was granted. */
export class EndpointMovedError extends Error {}

/** Consent (a passkey confirmation each time) to what `shown` says: where to
 * send the browser. */
export async function consentToAuthorization(
  params: OAuthAuthorizationParams,
  shown: { installation_id: string; endpoint_path: string },
  operations: string[],
): Promise<string> {
  const body = {
    ...params,
    installation_id: shown.installation_id,
    endpoint_path: shown.endpoint_path,
    operations,
  };
  let res: Response;
  try {
    res = await send("/v1/oauth/consent", "POST", body);
  } catch (e) {
    if (e instanceof RefusedError && e.status === 409) throw new EndpointMovedError(e.message);
    throw e;
  }
  return ((await res.json()) as { redirect_to: string }).redirect_to;
}
