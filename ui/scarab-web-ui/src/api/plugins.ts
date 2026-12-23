// An org's Libraries and Plugins: installs, trust, upgrades, storage,
// connections and link slots.
import type { components } from "./schema";
import { api, errorText } from "./http";

// --- Plugins — an org's PluginInstallations: approvals of one image digest
// and one reviewed manifest, with a kill switch. Every plugin installs the
// same way: fetch its manifest from a git source, review it, then install.
// Every write's refusal text (409 name taken or retired, or the source no
// longer reads as the reviewed manifest) is passed through verbatim — it is
// the answer to "why will this not install". ---

/** An org's approval to run one pinned digest of a plugin. */
export type PluginInstallation = components["schemas"]["PluginInstallationDto"];

/** One the server can read, with the manifest it was approved with. */
export type ReadablePluginInstallation = PluginInstallation & {
  manifest: components["schemas"]["PluginManifestDto"];
};

export function isReadable(p: PluginInstallation): p is ReadablePluginInstallation {
  return p.manifest != null;
}
/** What a plugin asks for: what an install approves with the image digest. */
export type PluginManifest = components["schemas"]["PluginManifestDto"];
/** A manifest read for review (`POST …/plugin-fetch`); nothing is stored. */
export type FetchedPluginManifest = components["schemas"]["FetchedPluginManifestDto"];
/** What an uninstall returns. */
export type UninstalledPlugin = components["schemas"]["UninstalledPluginDto"];
/** A manifest read for an upgrade, with its diff against the installed one
 *  (`POST …/plugins/{name}/upgrade-fetch`); nothing is stored. */
export type FetchedPluginUpgrade = components["schemas"]["FetchedPluginUpgradeDto"];

// --- Libraries ---------------------------------------------------

export type OrgLibraries = components["schemas"]["OrgLibrariesDto"];
export type LibraryInstallation = components["schemas"]["LibraryInstallationDto"];
export type FetchedLibrary = components["schemas"]["FetchedLibraryDto"];
/** What a library asks the org for, and what its source holds of it. */
export type LibraryPermissions = components["schemas"]["LibraryPermissionsDto"];
export type LibraryPermission = components["schemas"]["LibraryPermissionDto"];
export type TrustedSource = components["schemas"]["TrustedSourceDto"];
/** What trust in a library source grants: forge credentials, or the build
 *  sandbox. Each is trusted on its own. */
export type TrustGrant = components["schemas"]["TrustGrantDto"];

/** The org's libraries (`GET …/libraries`); `null` = this server does not
 *  manage libraries (404). */
export async function listLibraries(org: string): Promise<OrgLibraries | null> {
  const { data, error, response } = await api.GET("/v1/orgs/{org}/libraries", {
    params: { path: { org } },
  });
  if (response.status === 404) return null;
  if (error || !data) throw new Error(errorText(error) || "failed to load the org's libraries");
  return data;
}

/** One installation of the org by its id (`GET …/library-installations/{id}`);
 *  `null` = no installation with this id in the org, or this server does not
 *  manage libraries (404). */
export async function getLibraryInstallation(org: string, id: string): Promise<LibraryInstallation | null> {
  const { data, error, response } = await api.GET("/v1/orgs/{org}/library-installations/{id}", {
    params: { path: { org, id } },
  });
  if (response.status === 404) return null;
  if (error || !data) throw new Error(errorText(error) || "failed to load the library");
  return data;
}

/** Fetch a version to review (`POST …/libraries/fetch`): stored, not installed. */
export async function fetchLibrary(
  org: string,
  body: components["schemas"]["FetchLibraryRequest"],
): Promise<FetchedLibrary> {
  const { data, error, response } = await api.POST("/v1/orgs/{org}/libraries/fetch", {
    params: { path: { org } },
    body,
  });
  if (error || !data) throw new Error(errorText(error) || `could not fetch ${body.source} (${response.status})`);
  return data;
}

/** Install or upgrade to a fetched version (`POST …/library-installations`).
 *  Asks for a step-up. */
export async function installLibrary(
  org: string,
  body: components["schemas"]["InstallLibraryRequest"],
): Promise<LibraryInstallation> {
  const { data, error, response } = await api.POST("/v1/orgs/{org}/library-installations", {
    params: { path: { org } },
    body,
  });
  if (error || !data) {
    throw new Error(errorText(error) || `could not install lib:${body.name} (${response.status})`);
  }
  return data;
}

/** Remove an installation by its id (`DELETE …/library-installations/{id}`). */
export async function removeLibrary(org: string, l: { id: string; name: string }): Promise<void> {
  const { error, response } = await api.DELETE("/v1/orgs/{org}/library-installations/{id}", {
    params: { path: { org, id: l.id } },
  });
  if (!response.ok) {
    throw new Error(errorText(error) || `could not remove lib:${l.name} (${response.status})`);
  }
}

export type YankImpact = components["schemas"]["YankImpactDto"];
export type LibraryYank = components["schemas"]["LibraryYankDto"];

/** The Runs in progress that use a version (`GET …/library-yanks/{hash}/impact`). */
export async function yankImpact(org: string, hash: string): Promise<YankImpact> {
  const { data, error, response } = await api.GET("/v1/orgs/{org}/library-yanks/{hash}/impact", {
    params: { path: { org, hash } },
  });
  if (error || !data) throw new Error(errorText(error) || `could not count the Runs (${response.status})`);
  return data;
}

/** Yank a version in this org (`POST …/library-yanks`); `cancel_runs` also
 *  cancels the Runs in progress that use it. */
export async function yankLibrary(
  org: string,
  content_hash: string,
  reason: string,
  cancel_runs = false,
): Promise<LibraryYank> {
  const { data, error, response } = await api.POST("/v1/orgs/{org}/library-yanks", {
    params: { path: { org } },
    body: { content_hash, reason, cancel_runs },
  });
  if (error || !data) throw new Error(errorText(error) || `could not yank the version (${response.status})`);
  return data;
}

/** Lift a yank (`DELETE …/library-yanks/{hash}`). Asks for a step-up. */
export async function unyankLibrary(org: string, hash: string): Promise<void> {
  const { error, response } = await api.DELETE("/v1/orgs/{org}/library-yanks/{hash}", {
    params: { path: { org, hash } },
  });
  if (!response.ok) throw new Error(errorText(error) || `could not lift the yank (${response.status})`);
}

/** Trust a library source with `grant` (`POST …/library-trust`), for the
 *  repository `repositoryId`; without it, the installed version's. The commit is
 *  dropped: trust holds for every version from the source. Asks for a
 *  step-up. */
export async function trustLibrarySource(
  org: string,
  source: string,
  grant: TrustGrant,
  repositoryId?: number | null,
): Promise<TrustedSource> {
  const { data, error, response } = await api.POST("/v1/orgs/{org}/library-trust", {
    params: { path: { org } },
    body: { source, grant, repository_id: repositoryId ?? null },
  });
  if (error || !data) throw new Error(errorText(error) || `could not trust ${source} (${response.status})`);
  return data;
}

/** Stop trusting a library source with `grant` (`DELETE
 *  …/library-trust?source=&grant=`); its other grants stay. */
export async function untrustLibrarySource(
  org: string,
  source: string,
  grant: TrustGrant = "forge_credentials",
): Promise<void> {
  const { error, response } = await api.DELETE("/v1/orgs/{org}/library-trust", {
    params: { path: { org }, query: { source, grant } },
  });
  if (error) throw new Error(errorText(error) || `could not stop trusting ${source} (${response.status})`);
}

/** Choose the cloud identity the entry `request` of the library from
 *  `source` gets (`PUT …/library-cloud-identities`), for every installation
 *  of that file. Asks for a step-up. */
export async function chooseLibraryIdentity(
  org: string,
  source: string,
  request: string,
  identity: string,
  repositoryId?: number | null,
): Promise<void> {
  const { error, response } = await api.PUT("/v1/orgs/{org}/library-cloud-identities", {
    params: { path: { org } },
    body: { source, request, identity, repository_id: repositoryId ?? null },
  });
  if (error || !response.ok) {
    throw new Error(errorText(error) || `could not choose the cloud identity (${response.status})`);
  }
}

/** Take back an entry's cloud identity (`DELETE
 *  …/library-cloud-identities?source=&request=`). Asks for nothing. */
export async function clearLibraryIdentity(org: string, source: string, request: string): Promise<void> {
  const { error, response } = await api.DELETE("/v1/orgs/{org}/library-cloud-identities", {
    params: { path: { org }, query: { source, request } },
  });
  if (error || !response.ok) {
    throw new Error(errorText(error) || `could not clear the cloud identity (${response.status})`);
  }
}

/** Read a plugin manifest from a git source for review (`POST
 *  …/plugin-fetch`). Stores and installs nothing. */
export async function fetchPluginManifest(
  org: string,
  body: components["schemas"]["FetchPluginManifestRequest"],
): Promise<FetchedPluginManifest> {
  const { data, error, response } = await api.POST("/v1/orgs/{org}/plugin-fetch", {
    params: { path: { org } },
    body,
  });
  if (error || !data) throw new Error(errorText(error) || `could not read ${body.source} (${response.status})`);
  return data;
}

/** The org's installations (`GET …/plugins`); `null` = plugins not
 *  configured on this server (404) — not "none installed". */
export async function listPlugins(org: string): Promise<PluginInstallation[] | null> {
  const { data, error, response } = await api.GET("/v1/orgs/{org}/plugins", {
    params: { path: { org } },
  });
  if (response.status === 404) return null;
  if (error || !data) throw new Error(errorText(error) || "failed to load the org's plugins");
  return data;
}

/** One installation of the org by its id (`GET …/plugin-installations/{id}`);
 *  `null` = no installation with this id in the org, or this server does not
 *  run plugins (404). */
export async function getPluginInstallation(org: string, id: string): Promise<PluginInstallation | null> {
  const { data, error, response } = await api.GET("/v1/orgs/{org}/plugin-installations/{id}", {
    params: { path: { org, id } },
  });
  if (response.status === 404) return null;
  if (error || !data) throw new Error(errorText(error) || "failed to load the plugin installation");
  return data;
}

/** Install a plugin from a reviewed manifest, its image pinned by digest
 *  (`POST …/plugins`). The server reads the source again and refuses (409)
 *  when it no longer has the reviewed hash. Asks for a step-up. */
export async function installPlugin(
  org: string,
  body: components["schemas"]["InstallPluginRequest"],
): Promise<PluginInstallation> {
  const { data, error, response } = await api.POST("/v1/orgs/{org}/plugins", {
    params: { path: { org } },
    body,
  });
  if (error || !data) {
    throw new Error(errorText(error) || `could not install ${body.name} (${response.status})`);
  }
  return data;
}

/** Kill an installation at once (`POST …/plugins/{name}/kill`): its broker
 *  calls are refused from the next request on. */
export async function killPlugin(org: string, name: string): Promise<PluginInstallation> {
  const { data, error, response } = await api.POST("/v1/orgs/{org}/plugins/{name}/kill", {
    params: { path: { org, name } },
  });
  if (error || !data) throw new Error(errorText(error) || `could not kill ${name} (${response.status})`);
  return data;
}

/** Re-enable a killed installation (`POST …/plugins/{name}/enable`). */
export async function enablePlugin(org: string, name: string): Promise<PluginInstallation> {
  const { data, error, response } = await api.POST("/v1/orgs/{org}/plugins/{name}/enable", {
    params: { path: { org, name } },
  });
  if (error || !data) throw new Error(errorText(error) || `could not enable ${name} (${response.status})`);
  return data;
}

/** Uninstall (`DELETE …/plugins/{name}`). The name is retired for good. */
export async function uninstallPlugin(org: string, name: string): Promise<UninstalledPlugin> {
  const { data, error, response } = await api.DELETE("/v1/orgs/{org}/plugins/{name}", {
    params: { path: { org, name } },
  });
  if (error || !data) throw new Error(errorText(error) || `could not uninstall ${name} (${response.status})`);
  return data;
}

/** Mount an operator-made PersistentVolumeClaim into the installation's Pod
 *  (`PUT …/plugins/{name}/storage`). Moving existing storage to
 *  another claim or path asks for a step-up. */
export async function putPluginStorage(
  org: string,
  name: string,
  body: components["schemas"]["PluginStorageRequest"],
): Promise<PluginInstallation> {
  const { data, error, response } = await api.PUT("/v1/orgs/{org}/plugins/{name}/storage", {
    params: { path: { org, name } },
    body,
  });
  if (error || !data) {
    throw new Error(errorText(error) || `could not set ${name}'s storage (${response.status})`);
  }
  return data;
}

/** Stop mounting the installation's claim (`DELETE …/plugins/{name}/storage`).
 *  The claim and its data stay in the cluster. */
export async function deletePluginStorage(org: string, name: string): Promise<PluginInstallation> {
  const { data, error, response } = await api.DELETE("/v1/orgs/{org}/plugins/{name}/storage", {
    params: { path: { org, name } },
  });
  if (error || !data) {
    throw new Error(errorText(error) || `could not remove ${name}'s storage (${response.status})`);
  }
  return data;
}

/** Read the manifest an upgrade would install and compare it with the
 *  installed one (`POST …/plugins/{name}/upgrade-fetch`). Stores nothing. */
export async function fetchPluginUpgrade(
  org: string,
  name: string,
  body: components["schemas"]["FetchPluginUpgradeRequest"],
): Promise<FetchedPluginUpgrade> {
  const { data, error, response } = await api.POST("/v1/orgs/{org}/plugins/{name}/upgrade-fetch", {
    params: { path: { org, name } },
    body,
  });
  if (error || !data) {
    throw new Error(errorText(error) || `could not read the new manifest (${response.status})`);
  }
  return data;
}

/** Upgrade an installation to a reviewed manifest and image (`POST
 *  …/plugins/{name}/upgrade`). The server decides whether it needs a
 *  step-up, and refuses (409) when the installation or the source changed
 *  since the review. */
export async function upgradePlugin(
  org: string,
  name: string,
  body: components["schemas"]["UpgradePluginRequest"],
): Promise<PluginInstallation> {
  const { data, error, response } = await api.POST("/v1/orgs/{org}/plugins/{name}/upgrade", {
    params: { path: { org, name } },
    body,
  });
  if (error || !data) throw new Error(errorText(error) || `could not upgrade ${name} (${response.status})`);
  return data;
}

/** One connection slot of an installation and what is bound to it — never
 *  the credential. */
export type PluginConnection = components["schemas"]["PluginConnectionDto"];

/** An installation's connection slots, in manifest order
 *  (`GET …/plugins/{name}/connections`). */
export async function listPluginConnections(org: string, name: string): Promise<PluginConnection[]> {
  const { data, error, response } = await api.GET("/v1/orgs/{org}/plugins/{name}/connections", {
    params: { path: { org, name } },
  });
  if (error || !data) {
    throw new Error(errorText(error) || `failed to load ${name}'s connections (${response.status})`);
  }
  return data;
}

/** One named connection bound in a slot — never its credential. */
export type PluginSlotConnection = components["schemas"]["PluginSlotConnectionDto"];

/** An open wait of one of an installation's gates, and the connection it
 *  chose in each slot. */
export type PluginOpenWait = components["schemas"]["PluginOpenWaitDto"];

/** Bind connection `connection` of `slot`, replacing its previous binding
 *  whole (`PUT …/slots/{slot}/connections/{connection}`). A new name adds it
 *  to the slot; the server refuses (409) a slot that holds the most it may.
 *  The credential is write-only. */
export async function putPluginSlotConnection(
  org: string,
  name: string,
  slot: string,
  connection: string,
  body: components["schemas"]["PutPluginConnectionRequest"],
): Promise<PluginSlotConnection> {
  const { data, error, response } = await api.PUT("/v1/orgs/{org}/plugins/{name}/slots/{slot}/connections/{connection}", {
    params: { path: { org, name, slot, connection } },
    body,
  });
  if (error || !data) {
    throw new Error(errorText(error) || `could not bind ${slot} / ${connection} (${response.status})`);
  }
  return data;
}

/** A removal the server refused because open waits chose the connection
 *  (409 `connection_chosen_by_open_waits`): nothing was removed. */
export class ConnectionChosenError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "ConnectionChosenError";
  }
}

/** Remove connection `connection` of `slot` and delete its credential
 *  (`DELETE …/slots/{slot}/connections/{connection}`). Throws
 *  [`ConnectionChosenError`] while an open wait chose it. */
export async function deletePluginSlotConnection(
  org: string,
  name: string,
  slot: string,
  connection: string,
): Promise<void> {
  const { error, response } = await api.DELETE("/v1/orgs/{org}/plugins/{name}/slots/{slot}/connections/{connection}", {
    params: { path: { org, name, slot, connection } },
  });
  if (response.status === 409) {
    throw new ConnectionChosenError(errorText(error) || `open waits chose ${slot} / ${connection}`);
  }
  if (error || !response.ok) {
    throw new Error(errorText(error) || `could not remove ${slot} / ${connection} (${response.status})`);
  }
}

/** Suspend connection `connection` of `slot`: the broker refuses the
 *  plugin's calls on it until it is resumed; its binding is kept
 *  (`POST …/suspend`). */
export async function suspendPluginConnection(
  org: string,
  name: string,
  slot: string,
  connection: string,
): Promise<PluginSlotConnection> {
  const { data, error, response } = await api.POST(
    "/v1/orgs/{org}/plugins/{name}/slots/{slot}/connections/{connection}/suspend",
    { params: { path: { org, name, slot, connection } } },
  );
  if (error || !data) {
    throw new Error(errorText(error) || `could not suspend ${slot} / ${connection} (${response.status})`);
  }
  return data;
}

/** Resume a suspended connection (`POST …/resume`); it asks for a step-up. */
export async function resumePluginConnection(
  org: string,
  name: string,
  slot: string,
  connection: string,
): Promise<PluginSlotConnection> {
  const { data, error, response } = await api.POST(
    "/v1/orgs/{org}/plugins/{name}/slots/{slot}/connections/{connection}/resume",
    { params: { path: { org, name, slot, connection } } },
  );
  if (error || !data) {
    throw new Error(errorText(error) || `could not resume ${slot} / ${connection} (${response.status})`);
  }
  return data;
}

/** An installation's open gate waits, by Run id then step, at most 100
 *  (`GET …/plugins/{name}/open-waits`). */
export async function listPluginOpenWaits(
  org: string,
  name: string,
): Promise<components["schemas"]["PluginOpenWaitsDto"]> {
  const { data, error, response } = await api.GET("/v1/orgs/{org}/plugins/{name}/open-waits", {
    params: { path: { org, name } },
  });
  if (error || !data) {
    throw new Error(errorText(error) || `failed to load ${name}'s open waits (${response.status})`);
  }
  return data;
}

/** A link slot of an installation's manifest and the base URL an org admin
 *  bound to it, if any. */
export type PluginLink = components["schemas"]["PluginLinkDto"];

/** An installation's link slots, in name order (`GET …/plugins/{name}/links`). */
export async function listPluginLinks(org: string, name: string): Promise<PluginLink[]> {
  const { data, error, response } = await api.GET("/v1/orgs/{org}/plugins/{name}/links", {
    params: { path: { org, name } },
  });
  if (error || !data) {
    throw new Error(errorText(error) || `failed to load ${name}'s links (${response.status})`);
  }
  return data;
}

/** A save of a link slot that someone else set, changed or cleared between
 *  the server's check and its write (a 409): nothing was saved, and the
 *  page reads the links again. */
export class LinkChangedError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "LinkChangedError";
  }
}

/** Bind a link slot to a base URL, replacing any earlier one
 *  (`PUT …/links/{slot}`). A base URL other than the one the slot has, or
 *  had last before a clear, asks for a step-up every time, the first one
 *  set on a slot included; the same URL does not. Throws
 *  [`LinkChangedError`] on a 409. */
export async function putPluginLink(
  org: string,
  name: string,
  slot: string,
  body: components["schemas"]["PutPluginLinkRequest"],
): Promise<PluginLink> {
  const { data, error, response } = await api.PUT("/v1/orgs/{org}/plugins/{name}/links/{slot}", {
    params: { path: { org, name, slot } },
    body,
  });
  if (response.status === 409) {
    throw new LinkChangedError(errorText(error) || `the ${slot} link changed while you saved it`);
  }
  if (error || !data) {
    throw new Error(errorText(error) || `could not set the ${slot} link (${response.status})`);
  }
  return data;
}

/** Clear a link slot's base URL (`DELETE …/links/{slot}`). `true` when it
 *  removed one; `false` when the slot had none (the 404 coded
 *  `link_not_set`: someone cleared it first), which the caller treats as
 *  cleared. Any other 404 (no such installation) is an error. */
export async function deletePluginLink(org: string, name: string, slot: string): Promise<boolean> {
  const { error, response } = await api.DELETE("/v1/orgs/{org}/plugins/{name}/links/{slot}", {
    params: { path: { org, name, slot } },
  });
  if (response.status === 404 && (error as { code?: unknown } | undefined)?.code === "link_not_set") return false;
  if (error || !response.ok) {
    throw new Error(errorText(error) || `could not clear the ${slot} link (${response.status})`);
  }
  return true;
}

/** Bind link slot `slot` to a base URL for one connection of the slot it
 *  is set per connection of (`PUT …/links/{slot}/connections/{connection}`).
 *  Throws [`LinkChangedError`] on a 409. */
export async function putPluginLinkConnection(
  org: string,
  name: string,
  slot: string,
  connection: string,
  body: components["schemas"]["PutPluginLinkRequest"],
): Promise<components["schemas"]["PluginLinkConnectionDto"]> {
  const { data, error, response } = await api.PUT("/v1/orgs/{org}/plugins/{name}/links/{slot}/connections/{connection}", {
    params: { path: { org, name, slot, connection } },
    body,
  });
  if (response.status === 409) {
    throw new LinkChangedError(errorText(error) || `the ${slot} link for ${connection} changed while you saved it`);
  }
  if (error || !data) {
    throw new Error(errorText(error) || `could not set the ${slot} link for ${connection} (${response.status})`);
  }
  return data;
}

/** Clear link slot `slot`'s base URL for one connection (`DELETE
 *  …/links/{slot}/connections/{connection}`). `false` when it had none
 *  (`link_not_set`), which the caller treats as cleared. */
export async function deletePluginLinkConnection(
  org: string,
  name: string,
  slot: string,
  connection: string,
): Promise<boolean> {
  const { error, response } = await api.DELETE("/v1/orgs/{org}/plugins/{name}/links/{slot}/connections/{connection}", {
    params: { path: { org, name, slot, connection } },
  });
  if (response.status === 404 && (error as { code?: unknown } | undefined)?.code === "link_not_set") return false;
  if (error || !response.ok) {
    throw new Error(errorText(error) || `could not clear the ${slot} link for ${connection} (${response.status})`);
  }
  return true;
}

export type BrokerJournalEntry = components["schemas"]["BrokerJournalEntryDto"];
export type BrokerJournalPage = components["schemas"]["BrokerJournalPage"];

/** A page of an installation's broker journal, newest first
 *  (`GET …/plugins/{name}/broker-journal`). */
export async function getPluginBrokerJournal(
  org: string,
  name: string,
  query: {
    limit?: number;
    before?: number;
    phase?: components["schemas"]["BrokerJournalPhaseDto"];
    denied?: boolean;
    slot?: string;
    connection?: string;
  },
): Promise<BrokerJournalPage> {
  const { data, error, response } = await api.GET("/v1/orgs/{org}/plugins/{name}/broker-journal", {
    params: { path: { org, name }, query },
  });
  if (error || !data) {
    throw new Error(errorText(error) || `failed to load ${name}'s broker journal (${response.status})`);
  }
  return data;
}

// ── Readable addresses of plugin endpoints ────────────────────────────────
// Setting, moving and stopping one each ask for a passkey.

export type PluginAddress = components["schemas"]["PluginEndpointAddressDto"];
export type PluginAddresses = components["schemas"]["PluginEndpointAddressesDto"];

/** The org's addresses, those not in use included; `null` when this server
 *  gives plugin endpoints none (404). */
export async function listPluginAddresses(org: string): Promise<PluginAddresses | null> {
  const { data, error, response } = await api.GET("/v1/orgs/{org}/plugin-addresses", {
    params: { path: { org } },
  });
  if (response.status === 404) return null;
  if (error || !data) throw new Error(errorText(error) || "could not list the org's plugin addresses");
  return data;
}

/** Point `label` at an endpoint. `version` is the address's as listed, 0 for
 *  one the org does not have yet; the server refuses (409) when it changed
 *  since. */
export async function setPluginAddress(
  org: string,
  label: string,
  body: components["schemas"]["SetPluginEndpointAddressRequest"],
): Promise<PluginAddress> {
  const { data, error, response } = await api.PUT("/v1/orgs/{org}/plugin-addresses/{label}", {
    params: { path: { org, label } },
    body,
  });
  if (error || !data) throw new Error(errorText(error) || `could not set the address ${label} (${response.status})`);
  return data;
}

/** Stop using an address: it answers nothing and stays the org's. */
export async function stopPluginAddress(org: string, a: { label: string; version: number }): Promise<PluginAddress> {
  const { data, error, response } = await api.POST("/v1/orgs/{org}/plugin-addresses/{label}/stop", {
    params: { path: { org, label: a.label } },
    body: { version: a.version },
  });
  if (error || !data) {
    throw new Error(errorText(error) || `could not stop using the address ${a.label} (${response.status})`);
  }
  return data;
}
