// The readable addresses of an org's plugin endpoints, as the UI reasons
// about them. Pure: no DOM, no fetch.
//
// A plugin endpoint always answers at a long address that names its
// installation, so that address changes when the plugin is removed and
// installed again. An org admin can also give the endpoint a readable
// address, `…/v1/plugins/<org>/<label>`, and later point the same address at
// another endpoint. Whatever was granted at it ends then, and people
// authorize again. An address is never deleted: one that is no longer in use
// is free, stays the org's, and answers nothing until it points at a plugin
// again.

const LABEL = /^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$/;

/** The fields of a listed address this module reads. */
export type AddressFields = {
  label: string;
  installation_id: string;
  installation_name: string;
  endpoint_path: string;
  version: number;
  ended_at?: number | null;
  people: number;
};

/** The fields of an installation this module reads. */
export type EndpointOwner = {
  id: string;
  name: string;
  plugin: string;
  manifest: { endpoints: readonly string[] };
};

/** One endpoint of one installation. */
export type EndpointTarget = { installation_id: string; endpoint_path: string };

const pointsAt = (a: AddressFields, t: EndpointTarget) =>
  a.installation_id === t.installation_id && a.endpoint_path === t.endpoint_path;

export const inUse = (a: AddressFields) => a.ended_at == null;

/** The address in use for an endpoint, if it has one: at most one does. */
export function addressOf<A extends AddressFields>(addresses: readonly A[], t: EndpointTarget): A | undefined {
  return addresses.find((a) => inUse(a) && pointsAt(a, t));
}

/** The org's addresses that answer nothing now. */
export function freeAddresses<A extends AddressFields>(addresses: readonly A[]): A[] {
  return addresses.filter((a) => !inUse(a));
}

/** The endpoints an installation's page has something to say about: those
 *  its manifest registers, and any an address in use still names after an
 *  upgrade dropped it. */
export function endpointsShown(
  p: EndpointOwner,
  addresses: readonly AddressFields[],
): { path: string; registered: boolean }[] {
  const registered = p.manifest.endpoints;
  const dropped = addresses
    .filter((a) => inUse(a) && a.installation_id === p.id && !registered.includes(a.endpoint_path))
    .map((a) => a.endpoint_path);
  return [
    ...registered.map((path) => ({ path, registered: true })),
    ...[...new Set(dropped)].map((path) => ({ path, registered: false })),
  ];
}

/** The endpoints a free address can point at: every one that no address in
 *  use points at already. */
export function endpointsWithoutAddress(
  plugins: readonly EndpointOwner[],
  addresses: readonly AddressFields[],
): (EndpointTarget & { name: string; plugin: string })[] {
  return plugins.flatMap((p) =>
    p.manifest.endpoints
      .map((endpoint_path) => ({ installation_id: p.id, endpoint_path, name: p.name, plugin: p.plugin }))
      .filter((t) => !addressOf(addresses, t)),
  );
}

/** Why `label` cannot end a new address, or null. */
export function labelError(label: string, addresses: readonly AddressFields[]): string | null {
  if (!LABEL.test(label)) {
    return "Use 1 to 63 lowercase letters, digits or -, starting and ending with a letter or digit.";
  }
  if (addresses.some((a) => a.label === label)) return "The org has this address already. Choose it below.";
  return null;
}

/** The long address of an endpoint, from what every readable address of the
 *  org starts with. */
export function longAddress(urlPrefix: string, org: string, t: EndpointTarget): string {
  const server = urlPrefix.slice(0, -`/v1/plugins/${org}/`.length);
  return `${server}/v1/orgs/${org}/plugin-installations/${t.installation_id}/endpoints/${t.endpoint_path}`;
}

/** An address without its scheme, as the forms show it. */
export const withoutScheme = (url: string) => url.replace(/^https?:\/\//, "");

/** How many people are connected through an address in use. */
export function peopleConnected(n: number): string {
  if (n === 0) return "Nobody is connected through this one.";
  return n === 1 ? "1 person is connected through this one." : `${n} people are connected through this one.`;
}

/** What pointing an address elsewhere asks of the people who use it, or
 *  used it when it is free. */
export function peopleAuthorizeAgain(a: AddressFields): string {
  if (a.people === 0) return "Nobody was connected through it.";
  const who = a.people === 1 ? "1 person has" : `${a.people} people have`;
  return `${who} to authorize again. Their app keeps the same address.`;
}
