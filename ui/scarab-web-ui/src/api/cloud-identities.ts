// Cloud identities: named rights to act as one role in an outside cloud,
// defined at a secret scope, and the install's trust material a cloud is
// given once. Every write needs Administer on the scope and a step-up; the
// step-up retry is the `api` middleware's, as for secrets.
import type { components } from "./schema";
import { api, errorText } from "./http";

export type CloudIdentity = components["schemas"]["CloudIdentityDto"];
export type CloudIdentityForm = components["schemas"]["CloudIdentityFormDto"];
export type CloudIdentityTrust = components["schemas"]["CloudIdentityTrustDto"];
/** A plugin installation a certificate identity can name, with the
 *  settings its manifest declares. */
export type CloudIdentityPlugin = components["schemas"]["CloudIdentityPluginDto"];

/** A scope below the org: none is the Org scope. */
export type CloudIdentityScope = { project?: string; environment?: string };

/** What an identity serves: an audience (`token`) or a plugin and its
 *  settings (`certificate`). The only part an edit changes. */
export type CloudIdentityService =
  | { form: "token"; audience: string }
  | { form: "certificate"; plugin: string; settings: Record<string, string> };

/** The body of a create or an edit: the fields the form takes, the others
 *  left out (the server refuses an audience on a certificate identity). */
function serviceBody(s: CloudIdentityService) {
  return s.form === "token"
    ? { audience: s.audience }
    : // The schema types settings as an opaque object; core keeps them as strings.
      { plugin: s.plugin, settings: s.settings as unknown as Record<string, never> };
}

/**
 * The identities at each of `scopes`, in one list. `[{}]` alone asks for
 * every identity of the org (the server's answer without a query), which
 * needs Administer on the org. `null`: this server has no cloud identity store.
 */
export async function listCloudIdentities(
  org: string,
  scopes: readonly CloudIdentityScope[],
): Promise<CloudIdentity[] | null> {
  const lists = await Promise.all(
    scopes.map(async (scope) => {
      const { data, error, response } = await api.GET("/v1/orgs/{org}/cloud-identities", {
        params: { path: { org }, query: scope },
      });
      if (response.status === 404) return null;
      if (error !== undefined || !data) {
        throw new Error(errorText(error) || `could not list cloud identities (${response.status})`);
      }
      return data;
    }),
  );
  if (lists.some((l) => l === null)) return null;
  return lists.flatMap((l) => l ?? []);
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

/** Define an identity at `scope` (`POST …/cloud-identities`). */
export async function createCloudIdentity(
  org: string,
  scope: CloudIdentityScope,
  name: string,
  service: CloudIdentityService,
): Promise<CloudIdentity> {
  const { data, error, response } = await api.POST("/v1/orgs/{org}/cloud-identities", {
    params: { path: { org } },
    body: { ...scope, name, form: service.form, ...serviceBody(service) },
  });
  if (error !== undefined || !data) {
    throw new Error(errorText(error) || `could not create the cloud identity (${response.status})`);
  }
  return data;
}

/** Replace an identity's audience, or its plugin and settings
 *  (`PUT …/cloud-identities/{id}`). Scope, name and form stay. */
export async function updateCloudIdentity(
  org: string,
  id: string,
  service: CloudIdentityService,
): Promise<CloudIdentity> {
  const { data, error, response } = await api.PUT("/v1/orgs/{org}/cloud-identities/{id}", {
    params: { path: { org, id } },
    body: serviceBody(service),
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
