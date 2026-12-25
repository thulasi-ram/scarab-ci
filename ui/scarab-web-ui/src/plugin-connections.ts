// The Connections section of a plugin's page, as the UI has to reason about
// it. Pure — no DOM, no fetch — so the section and its tests agree.
//
// A manifest declares connection slots. Each slot holds named connections:
// `default` only, or, when the slot declares `multiple`, up to 32 names. A
// step picks one per slot with `connections: { <slot>: <name> }` under
// `invoke:`; a step that names none uses `default`. Each connection is one
// destination and one write-only credential; a suspended one keeps both, and
// the broker refuses the plugin's calls on it until it is resumed.

/** A slot holds at most this many connections, as the server counts. */
export const MAX_CONNECTIONS_PER_SLOT = 32;

/** The connection a step that names none uses. */
export const DEFAULT_CONNECTION = "default";

const DNS1123_LABEL = /^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$/;

/** The fields of a slot this module reads (`PluginConnectionDto`). */
export type SlotFields = {
  slot: string;
  multiple: boolean;
  auth_schemes: readonly string[];
  read_rules: readonly { method: string; path: string; query: readonly string[] }[];
  connections: readonly { name: string }[];
};

/** One slot as the section shows it: its header line and whether it takes
 *  another connection. */
export type SlotView = {
  /** No credential: only the requests of a step credential exchange. */
  passthrough: boolean;
  /** `holds several connections · 3 of 32 · bearer`. */
  summary: string;
  count: number;
  /** At the cap: Add is off. */
  full: boolean;
  /** Add is offered: a `multiple` slot takes new names; any other slot
   *  only its `default`, while it has none. */
  canAdd: boolean;
};

export function slotView(s: SlotFields): SlotView {
  const passthrough = s.auth_schemes.includes("none");
  const count = s.connections.length;
  const scheme = s.auth_schemes.join(", ");
  const summary = s.multiple
    ? `holds several connections · ${count} of ${MAX_CONNECTIONS_PER_SLOT} · ${scheme}`
    : `holds one connection, ${DEFAULT_CONNECTION} · ${scheme}`;
  const full = s.multiple && count >= MAX_CONNECTIONS_PER_SLOT;
  return { passthrough, summary, count, full, canAdd: s.multiple ? !full : count === 0 };
}

/** The fields of a slot that say what host its manifest declares. */
export type SlotHostFields = { auth_schemes: readonly string[]; base_url_template?: string | null };

/** Whether `base_url`, bound in passthrough slot `s`, is a host template its
 *  manifest no longer declares: the broker refuses the slot's requests until
 *  it is bound again. */
export function hostChanged(s: SlotHostFields, base_url: string): boolean {
  return s.auth_schemes.includes("none") && base_url.includes("{") && base_url !== s.base_url_template;
}

/** The setting a host template's placeholder names: `region` in
 *  `https://sessions.{region}.example.com`. */
export function templateSetting(template: string): string {
  return /\{([^{}]*)\}/.exec(template)?.[1] ?? "";
}

/** The base URL the bind form starts with: what is bound now, unless the
 *  manifest no longer declares it, else the host the manifest declares. */
export function initialBaseUrl(s: SlotHostFields, bound: string | undefined): string {
  return bound !== undefined && !hostChanged(s, bound) ? bound : (s.base_url_template ?? "");
}

/** Why `name` cannot be a new connection's name in a slot that already
 *  holds `taken`, as a field error (`field`) or a footer message (`taken`);
 *  both `null` when it can be saved. An empty name is not yet an error. */
export function connectionNameError(
  name: string,
  slot: string,
  taken: readonly string[],
): { field: string | null; taken: string | null } {
  const n = name.trim();
  if (n === "") return { field: null, taken: null };
  if (!DNS1123_LABEL.test(n)) {
    return { field: `${n} is not a valid name: use lowercase letters, digits and -.`, taken: null };
  }
  if (taken.includes(n)) {
    return {
      field: null,
      taken: `${n} already exists in ${slot}. To change its destination or credential, rebind it.`,
    };
  }
  return { field: null, taken: null };
}

/** The fields of an open wait this module reads (`PluginOpenWaitDto`). */
export type OpenWaitFields = { connections: Record<string, string> };

/** The open waits that chose `name` in `slot`. A wait whose step named none
 *  chose `default`. */
export function waitsChoosing<W extends OpenWaitFields>(waits: readonly W[], slot: string, name: string): W[] {
  return waits.filter((w) => (w.connections[slot] ?? DEFAULT_CONNECTION) === name);
}

/** The page of the Run an open wait belongs to. */
export function openWaitRunHref(org: string, project: string, runId: string): string {
  return `/${encodeURIComponent(org)}/${encodeURIComponent(project)}/runs/${encodeURIComponent(runId)}`;
}

/** The first 8 characters of a Run id, as a list shows it (the whole id is
 *  its title). */
export function shortRunId(runId: string): string {
  return runId.slice(0, 8);
}

/** `<n> wait` / `<n> waits`; `<n> or more waits` when the list was cut
 *  short (`more`). */
export function waitCount(n: number, more = false): string {
  if (more) return `${n} or more waits`;
  return `${n} ${n === 1 ? "wait" : "waits"}`;
}

/** The connection filter of the broker journal: `<slot>/<name>`, or `""`
 *  for every connection. Slot and connection names hold no `/`. */
export function journalConnectionKey(slot: string, name: string): string {
  return `${slot}/${name}`;
}

/** The slot and connection of a filter key; `null` for `""` or a key that
 *  names no connection. */
export function parseJournalConnectionKey(key: string | null | undefined): { slot: string; connection: string } | null {
  if (!key) return null;
  const at = key.indexOf("/");
  if (at <= 0 || at === key.length - 1) return null;
  return { slot: key.slice(0, at), connection: key.slice(at + 1) };
}

/** The query parameter that carries the journal's connection filter, so a
 *  connection's Last call links to its recent calls. */
export const JOURNAL_CONNECTION_PARAM = "calls";

/** The tabs of a plugin installation's page, in order. */
export const PLUGIN_TABS = [
  ["overview", "Overview"],
  ["connections", "Connections"],
  ["journal", "Journal"],
] as const;
export type PluginTab = (typeof PLUGIN_TABS)[number][0];

/** The anchor the journal had when the page was one column. */
const OLD_JOURNAL_HASH = "#broker-journal";

/** The tab an address opens: the one it names. An address that names none
 *  but filters the journal, or has the journal's old anchor, was sent before
 *  the page had tabs and opens the Journal. */
export function pluginTab(search: string, hash: string): PluginTab {
  const q = new URLSearchParams(search);
  const named = PLUGIN_TABS.find(([id]) => id === q.get("tab"));
  if (named) return named[0];
  return q.has(JOURNAL_CONNECTION_PARAM) || hash === OLD_JOURNAL_HASH ? "journal" : "overview";
}

/** The href of `tab` on the page at `pathname`: without the journal's filter
 *  or an anchor, which belong to the tab being left. */
export function pluginTabHref(pathname: string, search: string, tab: PluginTab): string {
  const q = new URLSearchParams(search);
  q.delete(JOURNAL_CONNECTION_PARAM);
  if (tab === "overview") q.delete("tab");
  else q.set("tab", tab);
  const query = q.toString();
  return query ? `${pathname}?${query}` : pathname;
}

/** The href of the journal filtered to one connection, on the page at
 *  `pathname`. */
export function journalConnectionHref(pathname: string, slot: string, name: string): string {
  const q = new URLSearchParams({ tab: "journal", [JOURNAL_CONNECTION_PARAM]: journalConnectionKey(slot, name) });
  return `${pathname}?${q.toString()}`;
}

/** The fields of a link slot this module reads (`PluginLinkDto`). */
export type LinkFields = {
  slot: string;
  per_connection_of?: string | null;
  connections: readonly {
    connection: string;
    binding?: { base_url: string } | null;
    last_base_url?: string | null;
  }[];
};

/** The link slots set once per connection of `slot`: a Link column each in
 *  that slot's table. */
export function perConnectionLinks<L extends LinkFields>(links: readonly L[], slot: string): L[] {
  return links.filter((l) => l.per_connection_of === slot);
}

/** One connection's cell of a per-connection link column. */
export type LinkCell = {
  /** The base URL it opens under now, or `null`. */
  url: string | null;
  /** Its host, as the cell shows it. */
  host: string | null;
  /** The base URL it had last, when it has none now. */
  last: string | null;
};

export function linkCell(link: LinkFields, name: string): LinkCell {
  const c = link.connections.find((x) => x.connection === name);
  const url = c?.binding?.base_url ?? null;
  let host: string | null = null;
  if (url) {
    try {
      host = new URL(url).host;
    } catch {
      host = url;
    }
  }
  return { url, host, last: url ? null : (c?.last_base_url ?? null) };
}

/** A destination as a table cell shows it: without `https://`, which is
 *  every address but a plain `http://` one (flagged beside it). The whole
 *  URL is the cell's title. */
export function shownUrl(url: string): string {
  return url.replace(/^https:\/\//i, "");
}

/** `argocd / qa`: how a connection is named across slots. */
export function connectionLabel(slot: string, name: string): string {
  return `${slot} / ${name}`;
}

/** What the section says after each change. */
export const connectionNotice = {
  bound: (slot: string, name: string, url: string) => `${connectionLabel(slot, name)} is bound to ${url}.`,
  suspended: (slot: string, name: string) =>
    `${connectionLabel(slot, name)} is suspended: the broker refuses the plugin's calls on it until it is resumed.`,
  resumed: (slot: string, name: string) =>
    `${connectionLabel(slot, name)} is resumed: the broker forwards the plugin's calls on it again.`,
  removed: (slot: string, name: string) => `${connectionLabel(slot, name)} is removed and its credential is deleted.`,
  linkSet: (link: string, name: string, url: string) => `The ${link} link for ${name} opens under ${url}.`,
  linkCleared: (link: string, name: string) => `The ${link} link for ${name} is cleared.`,
};

/** The Remove dialog's line when the server refused because open waits
 *  chose the connection. */
export function removeRefusedLine(name: string, waits: number, more = false): string {
  const who = waits > 0 ? `${waitCount(waits, more)} chose ${name}` : `open waits chose ${name}`;
  return `Refused: ${who}. Remove it when they close, or reject them from their Runs. To stop its calls now, suspend it.`;
}

/** The suspend dialog's line on the open waits that chose it. */
export function suspendWaitsLine(name: string, waits: number): string {
  if (waits === 0) return `none chose ${name}`;
  return `kept: the ${waits === 1 ? "wait" : `${waits} waits`} that chose ${name} ${waits === 1 ? "carries" : "carry"} on after a resume`;
}

/** The resume dialog's line on the open waits that chose it. */
export function resumeWaitsLine(name: string, waits: number): string {
  if (waits === 0) return `none chose ${name}`;
  return `${waits} chose ${name}; the plugin answers ${waits === 1 ? "it" : "them"} again`;
}
