// Who is signed in: the session, issued API tokens, sign-in identities,
// members and their roles.
import type { components } from "./schema";
import { api, csrfToken, errorText, RefusedError, send, setUnauthenticated } from "./http";

/** The authenticated principal (`GET /v1/me`) — the identity menu. */
export type Me = components["schemas"]["MeResponse"];
export async function getMe(): Promise<Me> {
  const { data, error } = await api.GET("/v1/me");
  if (error || !data) {
    throw new Error("failed to load identity");
  }
  return data;
}

/** End the session (`POST /v1/auth/logout`), then send the user to login. */
export async function logout(): Promise<void> {
  await api.POST("/v1/auth/logout");
  // The doc comment above promised this for a while and the code did not do it:
  // the POST cleared the cookie server-side and the user was left looking at a
  // shell still rendering their name. Flip the shell over deliberately rather
  // than waiting for the next request to 401.
  setUnauthenticated(true);
}

// --- Issued API tokens — the credential a machine can hold. ---
//
// The plaintext exists in exactly ONE response, the mint 201, and nowhere else.
// Scarab stores only its SHA-256, so a token that is not copied out of the
// dialog that reveals it is re-minted, never re-read: there is deliberately no
// call here that can fetch an existing token's secret, because the server has
// nothing to answer with.
//
// A record's `role` is the granted CEILING, not the effective role — what the
// token may actually do is that ceiling ∩ what its owner holds at the moment of
// each request, so display it as "up to" and never as a promise.

/** One issued token's record — never the secret. */
export type ApiToken = components["schemas"]["ApiTokenDto"];
/** The mint response: the plaintext, once, plus the record it just created. */
export type MintedToken = components["schemas"]["MintedTokenDto"];
/** The personal mint body: the org, a name, a ceiling role and a lifetime are
 * all required; the project is optional. */
export type MintOwnTokenRequest = components["schemas"]["MintOwnTokenRequest"];
/** How the org's list is ordered: by last use (the default), calls, or creation. */
export type TokenSort = components["schemas"]["TokenSort"];

/**
 * Every token issued in an org (`GET /v1/orgs/{org}/tokens`), whoever holds
 * it, ordered by the server.
 *
 * Returns `null` when the deployment has no token store — every token endpoint
 * answers 404 before it authorizes anything, so that is "this server cannot
 * issue tokens", not "you have none" and not a failure. The caller renders the
 * difference; collapsing the three would tell an admin their tokens vanished.
 */
export async function listApiTokens(org: string, sort?: TokenSort): Promise<ApiToken[] | null> {
  const { data, error, response } = await api.GET("/v1/orgs/{org}/tokens", {
    params: { path: { org }, query: sort ? { sort } : {} },
  });
  if (response.status === 404) return null;
  if (error || !data) {
    throw new Error(errorText(error) || "failed to load API tokens");
  }
  return data;
}

/**
 * The caller's own tokens, in every org (`GET /v1/me/tokens`). `null` when the
 * deployment has no token store, as for {@link listApiTokens}.
 */
export async function listMyApiTokens(): Promise<ApiToken[] | null> {
  const { data, error, response } = await api.GET("/v1/me/tokens");
  if (response.status === 404) return null;
  if (error || !data) {
    throw new Error(errorText(error) || "failed to load your API tokens");
  }
  return data;
}

/** The `code` of a mint whose token an earlier request with the same key
 * created, and which was used, revoked or has expired since. */
const TOKEN_ALREADY_CREATED = "token_already_created";

/**
 * Mint a token for yourself (`POST /v1/me/tokens`). The answer carries the
 * plaintext — the only time it exists outside the caller's hands.
 *
 * `key` is the request's `Idempotency-Key`, the same for the same request
 * (`requestKeys` in request-keys.ts): when the answer to the first one was
 * lost, the second gives that token a new value, and there is one token.
 *
 * The 400s are worth surfacing verbatim rather than flattening to "invalid":
 * the server explains *which* ceiling was exceeded and what the minter actually
 * holds, which is the whole answer to "why can I not mint this".
 */
export async function mintMyApiToken(body: MintOwnTokenRequest, key: string): Promise<MintedToken> {
  const lost =
    "No answer from the server, so the token may or may not exist. Mint it again without changing the form: that replaces the lost one. Then check that your list has one token.";
  let sent;
  try {
    sent = await api.POST("/v1/me/tokens", { body, headers: { "Idempotency-Key": key } });
  } catch {
    throw new Error(lost);
  }
  const { data, error, response } = sent;
  // A gateway's answer: the server may have minted the token.
  if (!data && [502, 503, 504].includes(response.status)) throw new Error(lost);
  if ((error as { code?: unknown } | undefined)?.code === TOKEN_ALREADY_CREATED) {
    throw new Error(
      `“${body.name}” was already created from this form, and has been used, revoked or expired since. Close this dialog to see it in your list. If it still works and you do not have its value, revoke it. Then create another token.`,
    );
  }
  if (error || !data) {
    throw new Error(errorText(error) || `could not mint the token (${response.status})`);
  }
  return data;
}

/** Revoke one of your own tokens (`DELETE /v1/me/tokens/{id}`). */
export async function revokeMyApiToken(id: string): Promise<void> {
  const { error, response } = await api.DELETE("/v1/me/tokens/{id}", {
    params: { path: { id } },
  });
  if (error) {
    throw new Error(errorText(error) || `could not revoke the token (${response.status})`);
  }
}

/** End every session of yours except this one
 * (`DELETE /v1/me/sessions/others`). Answers how many ended. */
export async function endMyOtherSessions(): Promise<number> {
  const { data, error, response } = await api.DELETE("/v1/me/sessions/others");
  if (error || !data) {
    throw new Error(errorText(error) || `could not end your other sessions (${response.status})`);
  }
  return data.ended;
}

/** Sign a person out everywhere, as a global administrator
 * (`DELETE /v1/principals/{id}/sessions`, by Principal id); asks for a
 * passkey. Answers how many sessions ended. */
export async function endSessionsOf(id: string): Promise<number> {
  const { data, error, response } = await api.DELETE("/v1/principals/{id}/sessions", {
    params: { path: { id } },
  });
  if (error || !data) {
    throw new Error(errorText(error) || `could not end their sessions (${response.status})`);
  }
  return data.ended;
}

/**
 * Revoke any token issued in an org, as its admin
 * (`DELETE /v1/orgs/{org}/tokens/{id}`) — permanent, and
 * effective on the very next request that presents it. `id` is the record's id,
 * never the credential.
 */
export async function revokeApiToken(org: string, id: string): Promise<void> {
  const { error, response } = await api.DELETE("/v1/orgs/{org}/tokens/{id}", {
    params: { path: { org, id } },
  });
  if (error) {
    throw new Error(errorText(error) || `could not revoke the token (${response.status})`);
  }
}

// --- Identity links — sign-in accounts, members, imports. ---

/** A configured login provider, for the sign-in page. */
export type AuthProvider = components["schemas"]["AuthProviderDto"];
/** A user, as the grant/approver typeahead offers them. */
export type PrincipalMatch = components["schemas"]["PrincipalDto"];
/** One role binding — enriched with the person's name and whether they have
 * signed in yet. */
export type Binding = components["schemas"]["BindingDto"];
export type Member = components["schemas"]["MemberDto"];

/** The configured login providers (`GET /v1/auth/providers`) — readable before
 * sign-in. Best-effort: an older server without the route yields `[]`, which
 * the sign-in page treats as "one provider, the default". */
export async function listAuthProviders(): Promise<AuthProvider[]> {
  const res = await fetch("/v1/auth/providers").catch(() => null);
  if (!res || !res.ok) return [];
  return (await res.json()) as AuthProvider[];
}

/** Start linking another provider's account (`POST /v1/me/identities/link`):
 * the browser is then sent to the returned authorize URL, and the callback
 * lands back on `/account` with the outcome in the query string. */
export async function beginLinkIdentity(provider: string): Promise<string> {
  const res = await send("/v1/me/identities/link", "POST", { provider });
  const body = (await res.json()) as components["schemas"]["LinkIdentityResponse"];
  return body.authorize_url;
}

/** A merge waiting for a passkey of the account it folds in
 * (`GET /v1/me/identities/merges/{id}`). */
export type IdentityMerge = components["schemas"]["IdentityMergeDto"];

export async function getIdentityMerge(id: string): Promise<IdentityMerge> {
  const { data, error, response } = await api.GET("/v1/me/identities/merges/{id}", {
    params: { path: { id } },
  });
  if (error || !data) {
    if (response.status === 404) throw new Error("This merge has expired or was already used. Link the account again.");
    throw new Error(errorText(error) || `could not load the merge (${response.status})`);
  }
  return data;
}

/** Confirm a merge with the merged account's passkey
 * (`POST /v1/me/identities/merges/{id}`). */
export async function confirmIdentityMerge(
  id: string,
  credential: Record<string, unknown>,
): Promise<components["schemas"]["IdentityMergedDto"]> {
  const { data, error, response } = await api.POST("/v1/me/identities/merges/{id}", {
    params: { path: { id } },
    body: { credential: credential as Record<string, never> },
  });
  if (error || !data) throw new Error(errorText(error) || `the merge failed (${response.status})`);
  return data;
}

/** Unlink this person's account on `provider` (`DELETE /v1/me/identities/…`);
 * the roles imported through it go with it. */
export async function unlinkIdentity(provider: string): Promise<void> {
  await send(`/v1/me/identities/${encodeURIComponent(provider)}`, "DELETE");
}

/** One member of an org by Principal id (`GET /v1/orgs/{org}/members/{id}`):
 * who they are and the roles they hold there. `null` when no such Principal
 * exists or the deployment has no RBAC store (dev). */
export async function getMember(org: string, id: string): Promise<Member | null> {
  const { data, error, response } = await api.GET("/v1/orgs/{org}/members/{id}", {
    params: { path: { org, id } },
  });
  if (response.status === 404) return null;
  if (response.status === 401) setUnauthenticated(true);
  if (error || !data) throw new Error(errorText(error) || `failed to load the member (${response.status})`);
  return data;
}

/** Give a person a role on all orgs, in place of the one they hold
 * (`PUT /v1/all-orgs-roles/{id}`), as an owner of the server; asks for a
 * passkey. */
export async function giveAllOrgsRole(id: string, role: string): Promise<void> {
  const { error, response } = await api.PUT("/v1/all-orgs-roles/{id}", {
    params: { path: { id } },
    body: { role },
  });
  if (!response.ok) throw new Error(errorText(error) || `could not give the role (${response.status})`);
}

/** Take a person's role on all orgs (`DELETE /v1/all-orgs-roles/{id}`), as an
 * owner of the server. */
export async function takeAllOrgsRole(id: string): Promise<void> {
  const { error, response } = await api.DELETE("/v1/all-orgs-roles/{id}", {
    params: { path: { id } },
  });
  if (!response.ok) throw new Error(errorText(error) || `could not take the role (${response.status})`);
}

/** What a person has across the server, and why they cannot be removed if
 * they cannot (`GET /v1/principals/{id}/access`); for an owner of the server. */
export type PersonAccess = components["schemas"]["PersonAccessDto"];
/** A list that names a person. */
export type NamedIn = components["schemas"]["NamedInDto"];
/** What a removal ended, and the lists that still name the person. */
export type AccessRemoved = components["schemas"]["AccessRemovedDto"];
export type RemovedPerson = components["schemas"]["RemovedPersonDto"];

export async function personAccess(id: string): Promise<PersonAccess> {
  const { data, error, response } = await api.GET("/v1/principals/{id}/access", {
    params: { path: { id } },
  });
  if (error || !data) throw new Error(errorText(error) || `could not read their access (${response.status})`);
  return data;
}

/** End a person's access to the whole server
 * (`DELETE /v1/principals/{id}/access`); asks for a passkey. Sent again it
 * finishes what a first one left. */
export async function removePerson(id: string): Promise<AccessRemoved> {
  const { data, error, response } = await api.DELETE("/v1/principals/{id}/access", {
    params: { path: { id } },
  });
  if (error || !data) throw new Error(errorText(error) || `could not remove their access (${response.status})`);
  return data;
}

/** Let a removed person sign in again, with no role
 * (`POST /v1/principals/{id}/access/restore`); asks for a passkey. */
export async function restorePerson(id: string): Promise<void> {
  const { error, response } = await api.POST("/v1/principals/{id}/access/restore", {
    params: { path: { id } },
  });
  if (!response.ok) throw new Error(errorText(error) || `could not restore their access (${response.status})`);
}

/** Everyone whose access was removed (`GET /v1/removed-people`). */
export async function removedPeople(): Promise<RemovedPerson[]> {
  const { data, error, response } = await api.GET("/v1/removed-people");
  if (error || !data) throw new Error(errorText(error) || `could not load the removed people (${response.status})`);
  return data;
}

/** The address of an access review: of one org, or of the whole server. */
export function accessReviewPath(org: string | null, format: "csv" | "json"): string {
  const q = new URLSearchParams(org === null ? { format } : { org, format });
  return `/v1/access-review?${q}`;
}

/** Who has access to `org`, or to the whole server with `null`, as the CSV
 * file the server names (`GET /v1/access-review`). */
export async function accessReviewCsv(org: string | null): Promise<{ name: string; file: Blob }> {
  const res = await send(accessReviewPath(org, "csv"), "GET");
  const name = /filename="([^"]+)"/.exec(res.headers.get("content-disposition") ?? "")?.[1];
  const file = await res.blob();
  if (!isWholeReview(await file.slice(-500).text())) {
    throw new Error("The download was cut off, so the list is not whole. Try again.");
  }
  return { name: name ?? "scarab-access.csv", file };
}

/** Whether a review's CSV ends with the row the server writes last, when it
 * has written all the others. `end`: the end of the file. */
export function isWholeReview(end: string): boolean {
  return /(^|\r\n)"end_of_review",[^\r\n]*\r\n$/.test(end);
}

/** One row of an org's Members list (`GET /v1/orgs/{org}/members`): a
 * person who holds a role in the org, or whom the forge listed as a member
 * of an account the org's connections serve when they last signed in, with
 * their linked accounts on the org's forge (`forge_accounts`). */
export type OrgMember = components["schemas"]["OrgMemberDto"];

/** An org's members (`GET /v1/orgs/{org}/members`); `null` when the
 * deployment has no RBAC store (dev). */
export async function listMembers(org: string): Promise<OrgMember[] | null> {
  const res = await fetch(`/v1/orgs/${encodeURIComponent(org)}/members`, {
    headers: csrfToken() ? { "x-csrf-token": csrfToken()! } : {},
  });
  if (res.status === 404) return null;
  if (res.status === 401) setUnauthenticated(true);
  if (!res.ok) throw new Error((await res.text()).trim() || "failed to load members");
  return (await res.json()) as OrgMember[];
}

/** A person who signed in and opened the org and holds no role in it, nor
 * is listed by the forge as its member (`GET /v1/orgs/{org}/visitors`). */
export type OrgVisitor = components["schemas"]["OrgVisitorDto"];

/** The org's signed-in people with no role, newest visit first; `null` when
 * the deployment has no role or identity store (authorization off). */
export async function listVisitors(org: string): Promise<OrgVisitor[] | null> {
  const res = await fetch(`/v1/orgs/${encodeURIComponent(org)}/visitors`, {
    headers: csrfToken() ? { "x-csrf-token": csrfToken()! } : {},
  });
  if (res.status === 404) return null;
  if (res.status === 401) setUnauthenticated(true);
  if (!res.ok) throw new Error((await res.text()).trim() || "failed to load who signed in");
  return (await res.json()) as OrgVisitor[];
}

/** An org's role bindings (`GET /v1/orgs/{org}/bindings`); `null` when the
 * deployment has no RBAC store (dev). */
export async function listBindings(org: string): Promise<Binding[] | null> {
  const res = await fetch(`/v1/orgs/${encodeURIComponent(org)}/bindings`, {
    headers: csrfToken() ? { "x-csrf-token": csrfToken()! } : {},
  });
  if (res.status === 404) return null;
  if (res.status === 401) setUnauthenticated(true);
  if (!res.ok) throw new Error((await res.text()).trim() || "failed to load members");
  return (await res.json()) as Binding[];
}

/** Natively grant `subject` a role, org-wide or on one project. `subject` is
 * a handle (or a Principal id) of an existing user — pick it from
 * `searchPrincipals`. */
export async function grantRole(
  org: string,
  body: { subject: string; role: string; project?: string },
): Promise<void> {
  await send(`/v1/orgs/${encodeURIComponent(org)}/bindings`, "PUT", body);
}

/** Natively revoke — a durable tombstone a later forge re-sync cannot undo.
 * `subject` is the Principal's id (a handle works too). */
export async function revokeRole(org: string, subject: string, project?: string): Promise<void> {
  const q = new URLSearchParams({ subject });
  if (project) q.set("project", project);
  await send(`/v1/orgs/${encodeURIComponent(org)}/bindings?${q}`, "DELETE");
}

/** Re-sync a repo's forge collaborators into roles: everyone the
 * forge lists is seeded (pinned by their forge id, so whoever signs in with
 * that account gets exactly these roles), and anyone it no longer lists loses
 * the role the forge gave them. */
export async function importFromForge(org: string, repo: string): Promise<Binding[]> {
  const res = await send(
    `/v1/repos/${encodeURIComponent(org)}/${encodeURIComponent(repo)}/bindings/import`,
    "POST",
    {},
  );
  return (await res.json()) as Binding[];
}

/** Find users for a grant or an approver entry (`GET /v1/orgs/{org}/principals`). */
export async function searchPrincipals(org: string, q: string): Promise<PrincipalMatch[]> {
  if (!q.trim()) return [];
  const res = await send(
    `/v1/orgs/${encodeURIComponent(org)}/principals?q=${encodeURIComponent(q.trim())}`,
    "GET",
  );
  return (await res.json()) as PrincipalMatch[];
}

// --- An org's service accounts, and the tokens an admin makes for them. ---

export type ServiceAccount = components["schemas"]["ServiceAccountDto"];
export type MintServiceAccountTokenRequest = components["schemas"]["MintServiceAccountTokenRequest"];

const serviceAccountsPath = (org: string, id?: string) =>
  `/v1/orgs/${encodeURIComponent(org)}/service-accounts${id === undefined ? "" : `/${encodeURIComponent(id)}`}`;

/** The org's service accounts, by name. `null`: this server keeps none. */
export async function listServiceAccounts(org: string): Promise<ServiceAccount[] | null> {
  const res = await fetch(serviceAccountsPath(org));
  if (res.status === 404) return null;
  if (res.status === 401) setUnauthenticated(true);
  if (!res.ok) {
    throw new RefusedError(
      (await res.text()).trim() || `could not list the service accounts (${res.status})`,
      res.status,
    );
  }
  return (await res.json()) as ServiceAccount[];
}

/** Create one, with no role. `contact`: a person's handle or a group's id. */
export async function createServiceAccount(org: string, name: string, contact: string): Promise<ServiceAccount> {
  return (await (await send(serviceAccountsPath(org), "POST", { name, contact })).json()) as ServiceAccount;
}

export async function setServiceAccountContact(org: string, id: string, contact: string): Promise<void> {
  await send(`${serviceAccountsPath(org, id)}/contact`, "PUT", { contact });
}

/** Let it read the org, or one `project` of it. */
export async function giveServiceAccountRole(org: string, id: string, project: string | null): Promise<void> {
  await send(`${serviceAccountsPath(org, id)}/roles`, "PUT", { role: "viewer", ...(project === null ? {} : { project }) });
}

export async function removeServiceAccountRole(org: string, id: string, project: string | null): Promise<void> {
  const query = project === null ? "" : `?project=${encodeURIComponent(project)}`;
  await send(`${serviceAccountsPath(org, id)}/roles${query}`, "DELETE");
}

/** Refuse its tokens until it is enabled again, or accept them again. */
export async function switchServiceAccount(org: string, id: string, to: "disable" | "enable"): Promise<void> {
  await send(`${serviceAccountsPath(org, id)}/${to}`, "POST");
}

export async function deleteServiceAccount(org: string, id: string): Promise<void> {
  await send(serviceAccountsPath(org, id), "DELETE");
}

/** Make a token for it. The answer has its value, this one time. */
export async function mintServiceAccountToken(
  org: string,
  id: string,
  body: MintServiceAccountTokenRequest,
): Promise<MintedToken> {
  return (await (await send(`${serviceAccountsPath(org, id)}/tokens`, "POST", body)).json()) as MintedToken;
}
