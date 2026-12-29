// Cloud identities: named rights to act as one role in an outside cloud,
// defined at a secret scope, and the install's trust material a cloud is
// given once. Every write needs Administer on the scope and a step-up; the
// step-up retry is the `api` middleware's, as for secrets.
import type { components } from "./schema";
import { api, errorText, RefusedError } from "./http";

export type CloudIdentity = components["schemas"]["CloudIdentityDto"];
export type CloudIdentityForm = components["schemas"]["CloudIdentityFormDto"];
export type CloudIdentityTrust = components["schemas"]["CloudIdentityTrustDto"];
/** A plugin installation a certificate identity can name, with the
 *  settings its manifest declares. */
export type CloudIdentityPlugin = components["schemas"]["CloudIdentityPluginDto"];

/** A scope below the org: none is the Org scope. */
export type CloudIdentityScope = { project?: string; environment?: string };

/** The one library whose Steps may have an identity: its file and the forge's
 *  id of its repository. */
export type LibraryLimit = components["schemas"]["LibraryLimitDto"];

/** What an identity serves: an audience (`token`) or a plugin and its
 *  settings (`certificate`), or those once for each of its targets, by the
 *  target's name. The only part an edit changes. */
export type CloudIdentityService =
  | { form: "token"; audience: string }
  | { form: "token"; targets: Record<string, { audience: string }> }
  | { form: "certificate"; plugin: string; settings: Record<string, string> }
  | { form: "certificate"; plugin: string; targets: Record<string, Record<string, string>> };

/** The schema types settings and targets as opaque objects; core keeps their
 *  values as strings. */
const opaque = (o: object) => o as unknown as Record<string, never>;

/** The body of a create or an edit: the fields the form takes, the others
 *  left out (the server refuses an audience on a certificate identity).
 *  `targets` is always sent, `null` for none: the server refuses a change to
 *  an identity with targets that does not name them. */
function serviceBody(s: CloudIdentityService) {
  const plugin = s.form === "certificate" ? { plugin: s.plugin } : {};
  if ("targets" in s) return { ...plugin, targets: opaque(s.targets) };
  return s.form === "token"
    ? { audience: s.audience, targets: null }
    : { ...plugin, settings: opaque(s.settings), targets: null };
}

/**
 * The identities a page lists. With no `project`, every identity of the
 * org, which needs Administer on the org. With one, the Project's own and
 * its identities in every Environment, those of an Environment it may no
 * longer deploy into included. `null`: this server has no cloud identity
 * store. A refusal keeps its status (`isForbidden`).
 */
export async function listCloudIdentities(org: string, project?: string): Promise<CloudIdentity[] | null> {
  const { data, error, response } = await api.GET("/v1/orgs/{org}/cloud-identities", {
    params: { path: { org }, query: project === undefined ? {} : { project, every_environment: true } },
  });
  if (response.status === 404) return null;
  if (error !== undefined || !data) {
    throw new RefusedError(
      errorText(error) || `could not list cloud identities (${response.status})`,
      response.status,
    );
  }
  return data;
}

/** The org's identities for a picker: none on a server that keeps none, and
 *  why when they could not be read. */
export async function identitiesToPick(org: string): Promise<{ list: CloudIdentity[]; failure?: string }> {
  try {
    return { list: (await listCloudIdentities(org)) ?? [] };
  } catch (e) {
    return { list: [], failure: e instanceof Error ? e.message : "the request failed" };
  }
}

/** The plugins a certificate identity at `scope` can name
 *  (`GET …/cloud-identities/plugins`). Whoever may write an identity at
 *  `scope` may read them: a repository's admin for its Project. */
export async function listCloudIdentityPlugins(
  org: string,
  scope: CloudIdentityScope,
): Promise<CloudIdentityPlugin[]> {
  const { data, error, response } = await api.GET("/v1/orgs/{org}/cloud-identities/plugins", {
    params: { path: { org }, query: scope },
  });
  if (error !== undefined || !data) {
    throw new Error(errorText(error) || `could not load the plugins (${response.status})`);
  }
  return data;
}

/** Define an identity at `scope` (`POST …/cloud-identities`).
 *  `usableBeforeApproval` is only for a scope with an Environment, and cannot
 *  be changed later. */
export async function createCloudIdentity(
  org: string,
  scope: CloudIdentityScope,
  name: string,
  service: CloudIdentityService,
  onlyLibrary: LibraryLimit | null,
  usableBeforeApproval: boolean,
): Promise<CloudIdentity> {
  const { data, error, response } = await api.POST("/v1/orgs/{org}/cloud-identities", {
    params: { path: { org } },
    body: {
      ...scope,
      name,
      form: service.form,
      ...serviceBody(service),
      only_library: onlyLibrary,
      usable_before_approval: usableBeforeApproval,
    },
  });
  if (error !== undefined || !data) {
    throw new Error(errorText(error) || `could not create the cloud identity (${response.status})`);
  }
  return data;
}

/** Replace an identity's audience, or its plugin and settings, its targets,
 *  and the library it is limited to (`PUT …/cloud-identities/{id}`). Scope, name,
 *  form and whether it is usable before approval stay. The limit is always sent: the server refuses a change to a
 *  limited identity that does not name it. `etag` is the identity's as the
 *  form read it: a Save after someone else's change is refused (412), and
 *  the server's text says to reload. */
export async function updateCloudIdentity(
  org: string,
  { id, etag }: Pick<CloudIdentity, "id" | "etag">,
  service: CloudIdentityService,
  onlyLibrary: LibraryLimit | null,
): Promise<CloudIdentity> {
  const { data, error, response } = await api.PUT("/v1/orgs/{org}/cloud-identities/{id}", {
    params: { path: { org, id }, header: { "If-Match": etag } },
    body: { ...serviceBody(service), only_library: onlyLibrary },
  });
  if (error !== undefined || !data) {
    throw new Error(errorText(error) || `could not save the cloud identity (${response.status})`);
  }
  return data;
}

/** Delete an identity (`DELETE …/cloud-identities/{id}`). */
export async function deleteCloudIdentity(org: string, id: string): Promise<void> {
  const { error, response } = await api.DELETE("/v1/orgs/{org}/cloud-identities/{id}", {
    params: { path: { org, id } },
  });
  if (error !== undefined || !response.ok) {
    throw new Error(errorText(error) || `could not delete the cloud identity (${response.status})`);
  }
}

/** The issuer, JWKS and CA bundle (`GET /v1/cloud-identities/trust`).
 *  `null`: cloud identities are off, the server has no signing keys. */
export async function getCloudIdentityTrust(): Promise<CloudIdentityTrust | null> {
  const { data, error, response } = await api.GET("/v1/cloud-identities/trust");
  if (response.status === 404) return null;
  if (error !== undefined || !data) {
    throw new Error(errorText(error) || `could not load the trust material (${response.status})`);
  }
  return data;
}
