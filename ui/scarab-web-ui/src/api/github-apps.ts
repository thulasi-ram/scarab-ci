// GitHub Apps an organization registers: its own App, whose connections
// mint tokens with the App's key and whose webhook deliveries are verified
// with the App's own secret. The private key goes up once and never comes
// back; no response carries it or the webhook secret.
import type { components } from "./schema";
import { api, errorText } from "./http";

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

/** Register the installations GitHub lists for the App. */
export async function syncGithubApp(org: string, appId: number): Promise<GithubAppInstallations> {
  const { data, error, response } = await api.POST("/v1/orgs/{org}/github-apps/{app_id}/sync", {
    params: { path: { org, app_id: appId } },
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
