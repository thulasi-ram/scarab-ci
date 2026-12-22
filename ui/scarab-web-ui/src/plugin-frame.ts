// The Run page's side of a Plugin frame: which messages from the frame it
// takes, how tall it lets the frame be, which links it opens, and the
// context it sends. Pure (no DOM), so the component and its tests agree.
//
// The frame is a sandboxed iframe with an opaque origin. It talks to the page
// only by postMessage, in the `scarab-frame/1` bridge:
//
//   frame → page   {type:"scarab:ready", v:1}
//                  {type:"scarab:resize", v:1, height}
//                  {type:"scarab:open-link", v:1, link, path, connection?}
//                  {type:"scarab:token-refused", v:1}
//   page → frame   {type:"scarab:context", v:1, context}
//
// The page sends what its viewer already sees on the page, and the token the
// frame's own page sends on each call to its data route
// (`Authorization: Bearer <token>`). Before the token ends the page mints
// another and sends the context again; the frame is not reloaded. When the
// data route refuses the token (401), the frame sends `scarab:token-refused`
// and the page mints a new one at once, at most once every 10 seconds.
//
// A frame opens a link by naming one of its installation's link slots and a
// path under it, never a whole URL. An org admin binds each slot to a base
// URL; the mint hands the page the bound ones, and the context tells the
// frame their names (never the URLs). A slot that is not bound is ignored.
// A run panel's Run can have gates that chose different connections, so a
// link slot bound once per connection is opened by naming the connection
// too; the mint hands the page those bindings, for the connections the
// installation's gates in the Run chose, apart from the plain ones.
import type { PluginFramePoint } from "./api/pluginFrames";

/** The bridge version every message carries. A message with another
 *  version is ignored. */
export const BRIDGE_VERSION = 1;

/** The heights, in CSS pixels, a frame at each point may have. */
export const HEIGHT_RANGE: Record<PluginFramePoint, readonly [number, number]> = {
  step_panel: [80, 1200],
  run_panel: [48, 480],
};

/** `height` held to the range of `point`, rounded; `null` when it is not a
 *  finite number, or `point` is not one this page knows. */
export function clampHeight(point: string, height: unknown): number | null {
  if (typeof height !== "number" || !Number.isFinite(height)) return null;
  if (point !== "step_panel" && point !== "run_panel") return null;
  const [lo, hi] = HEIGHT_RANGE[point];
  return Math.min(hi, Math.max(lo, Math.round(height)));
}

/** A message from a frame the page acts on. */
export type FrameMessage =
  | { type: "scarab:ready" }
  | { type: "scarab:resize"; height: number }
  | { type: "scarab:open-link"; link: string; path: string; connection?: string }
  | { type: "scarab:token-refused" };

/** `data` as a bridge message, or `null` for anything else: another
 *  version, an unknown type, or a field of the wrong type. */
export function parseFrameMessage(data: unknown): FrameMessage | null {
  if (typeof data !== "object" || data === null || Array.isArray(data)) return null;
  const m = data as Record<string, unknown>;
  if (m.v !== BRIDGE_VERSION) return null;
  switch (m.type) {
    case "scarab:ready":
      return { type: "scarab:ready" };
    case "scarab:resize":
      return typeof m.height === "number" && Number.isFinite(m.height)
        ? { type: "scarab:resize", height: m.height }
        : null;
    case "scarab:open-link":
      if (typeof m.link !== "string" || typeof m.path !== "string") return null;
      if (m.connection === undefined) return { type: "scarab:open-link", link: m.link, path: m.path };
      return typeof m.connection === "string"
        ? { type: "scarab:open-link", link: m.link, path: m.path, connection: m.connection }
        : null;
    case "scarab:token-refused":
      return { type: "scarab:token-refused" };
    default:
      return null;
  }
}

/** The message `event` carries, only when it came from `frame` (the
 *  iframe's own window). Any other window's message, the page's own
 *  included, is ignored: an opaque origin has no origin to check, so the
 *  source window is the only test. */
export function acceptFrameMessage(
  event: { source: unknown; data: unknown },
  frame: unknown,
): FrameMessage | null {
  if (frame == null || event.source !== frame) return null;
  return parseFrameMessage(event.data);
}

/** The longest path a frame may ask to open under a link slot. */
export const MAX_LINK_PATH_CHARS = 2048;

/** The base URL bound to link slot `slot` in `links` (the mint's), or
 *  `null` when the slot is not bound. Only the map's own keys count, so a
 *  frame naming `__proto__` or `constructor` gets nothing. */
export function linkBase(links: Readonly<Record<string, string>> | null | undefined, slot: string): string | null {
  if (!links || !Object.hasOwn(links, slot)) return null;
  const base = links[slot];
  return typeof base === "string" ? base : null;
}

/** The base URL bound to link slot `slot` for connection `connection` in
 *  `connectionLinks` (the mint's, slot to connection to base URL), or
 *  `null` when that connection has none. Only the maps' own keys count. */
export function connectionLinkBase(
  connectionLinks: Readonly<Record<string, Readonly<Record<string, string>>>> | null | undefined,
  slot: string,
  connection: string,
): string | null {
  if (!connectionLinks || !Object.hasOwn(connectionLinks, slot)) return null;
  return linkBase(connectionLinks[slot], connection);
}

/** The base URL a frame's `scarab:open-link` names: with a `connection`,
 *  that connection's binding of the slot, else the slot's plain binding.
 *  The two never stand in for each other. */
export function openLinkBase(
  session: {
    links?: Readonly<Record<string, string>> | null;
    connection_links?: Readonly<Record<string, Readonly<Record<string, string>>>> | null;
  } | null | undefined,
  m: { link: string; connection?: string },
): string | null {
  return m.connection === undefined
    ? linkBase(session?.links, m.link)
    : connectionLinkBase(session?.connection_links, m.link, m.connection);
}

/** The URL to open for a frame's `scarab:open-link` with `path` under
 *  `base` (a bound slot's base URL), or `null` when the page must ignore
 *  it. `path` is at most 2048 characters, starts with one `/`, and holds no
 *  control character, whitespace or `\`; before its query or fragment it
 *  holds no `;` and no encoded `/`, `\`, `.` or `%` (`%2f`, `%5c`, `%2e`,
 *  `%25`, any case), which a server behind the base URL could decode into
 *  a path outside it. It may carry a query and a fragment. A `base` with a
 *  `?` or `#` anywhere, even an empty one, opens nothing. The URL is `base`
 *  + `path`, and it must stay on the base's origin, carry no user or
 *  password, and stay under the base's path: a `..` cannot walk out of
 *  it. */
export function linkTarget(base: string, path: string): string | null {
  if (path.length > MAX_LINK_PATH_CHARS || !path.startsWith("/") || path.startsWith("//")) return null;
  // Control characters (tab and newline among them, which a URL parser
  // drops), any whitespace and `\` (which it reads as `/`).
  if (/[\u0000-\u001f\u007f\\]|\s/u.test(path)) return null;
  const pathPart = path.split(/[?#]/, 1)[0]!;
  if (/;|%2f|%5c|%2e|%25/i.test(pathPart)) return null;
  if (/[?#]/.test(base)) return null;
  const root = base.replace(/\/+$/, "");
  let b: URL;
  let u: URL;
  try {
    b = new URL(root);
    u = new URL(root + path);
  } catch {
    return null;
  }
  if (b.protocol !== "https:" && b.protocol !== "http:") return null;
  if (b.username || b.password) return null;
  if (u.protocol !== b.protocol || u.origin !== b.origin) return null;
  if (u.username || u.password) return null;
  const under = b.pathname === "/" ? `${b.origin}/` : `${b.href}/`;
  return u.href.startsWith(under) ? u.href : null;
}

/** The shortest time, in milliseconds, between two links one frame opens. */
export const LINK_OPEN_EVERY_MS = 1_000;

/** May a frame's `scarab:open-link` open a tab now? Only when its page said
 *  it is ready, the viewer just clicked in this frame (the browser's
 *  transient user activation, when it reports one, and the frame holding
 *  focus), and the frame opened no link in the last second. `activation`
 *  is `navigator.userActivation?.isActive`: `undefined` where the browser
 *  has no such API, and then focus alone decides. `lastOpenAt` is when
 *  this frame last opened a link (`null`: never). A message that fails is
 *  ignored. */
export function mayOpenLink(s: {
  ready: boolean;
  activation: boolean | undefined;
  focused: boolean;
  lastOpenAt: number | null;
  now: number;
}): boolean {
  if (!s.ready || !s.focused || s.activation === false) return false;
  return s.lastOpenAt == null || s.now - s.lastOpenAt >= LINK_OPEN_EVERY_MS;
}

/** The theme tokens the page sends a frame: every custom property
 *  styles.css declares for a mode or palette. A frame styles itself from
 *  these, so it matches the page in light, dark and mono. */
export const THEME_TOKENS: readonly string[] = [
  "--badge-ink",
  "--border",
  "--border-copper",
  "--border-soft",
  "--border-warn",
  "--carapace-black",
  "--copper",
  "--danger",
  "--display-ink",
  "--dot",
  "--ease-out",
  "--emerald",
  "--emerald-bright",
  "--emerald-elevated",
  "--emerald-surface",
  "--font-display",
  "--font-mono",
  "--font-ui",
  "--inset",
  "--muted-sage",
  "--ok",
  "--ok-ink",
  "--on-pine",
  "--pine",
  "--pine-deep",
  "--pine-hover",
  "--radius",
  "--radius-lg",
  "--radius-sm",
  "--run",
  "--running",
  "--running-ink",
  "--sage",
  "--soft-white",
  "--t-body",
  "--t-label",
  "--t-mono",
  "--t-title",
  "--terminal",
  "--terminal-accent",
  "--terminal-cursor",
  "--terminal-dim",
  "--terminal-elev",
  "--terminal-ink",
  "--terminal-line",
  "--warn",
  "--well",
  "--well-dot",
];

/** Every theme token's value, read through `read` (the page's computed
 *  style). A token that reads empty is left out. */
export function themeTokens(read: (name: string) => string): Record<string, string> {
  const out: Record<string, string> = {};
  for (const name of THEME_TOKENS) {
    const v = read(name).trim();
    if (v) out[name] = v;
  }
  return out;
}

/** Where a plugin gate's current wait stands, as the server says it (the
 *  step's `gate_state` on the Run detail): `not_reached`, `open`, `passed`,
 *  `failed`, `expired`, `cancelled` or `skipped`. The page passes the value
 *  on as it came, a state it does not know included; `null` when the server
 *  sent none. */
export type FrameGateState = string | null;

/** A gate step as the frame context needs it. */
export type FrameStepLike = {
  id: string;
  key?: string | null;
  status: string;
  gate_state?: string | null;
  plugin_gate?: {
    releaser?: string;
    plugin_state?: string | null;
    connections?: Readonly<Record<string, string>> | null;
  } | null;
};

/** The server's word for where gate step `s` stands. */
export function frameGateState(s: FrameStepLike): FrameGateState {
  return s.gate_state ?? null;
}

/** One step as a frame is told about it. `connections`: a plugin gate's
 *  chosen connection in each slot, when it has any. */
export type FrameStepContext = {
  id: string;
  status: string;
  gate_state: FrameGateState;
  connections?: Record<string, string>;
};

/** What the page tells a frame. */
export type FrameContext = {
  point: string;
  run: { id: string; status: string };
  /** `step_panel`: the gate step the frame sits under. */
  step?: FrameStepContext;
  /** `run_panel`: every gate of the Run this installation releases. */
  gates?: FrameStepContext[];
  theme: { mode: string; palette: string; tokens: Record<string, string> };
  /** The bearer token for the frame's data route, and when it ends (Unix ms). */
  token: string;
  token_expires_at: number;
  /** The names of the link slots an admin bound, which the frame may name
   *  in `scarab:open-link`. Never their URLs. */
  links: string[];
  /** A run panel's link slots bound per connection: each slot, with the
   *  connections the frame may name beside it in `scarab:open-link`.
   *  Never their URLs. Absent when there are none. */
  connection_links?: Record<string, string[]>;
};

/** The gate steps of `steps` whose releaser is installation `name`. */
export function gatesOf<T extends FrameStepLike>(steps: readonly T[], name: string): T[] {
  return steps.filter((s) => s.plugin_gate?.releaser === `plugin:${name}`);
}

/** The context for a frame of installation `name` at `point`. */
export function frameContext(args: {
  point: string;
  name: string;
  run: { id: string; status: string; steps: readonly FrameStepLike[] };
  step: FrameStepLike | null;
  theme: FrameContext["theme"];
  session: {
    token: string;
    expires_at: number;
    links?: Readonly<Record<string, string>> | null;
    connection_links?: Readonly<Record<string, Readonly<Record<string, string>>>> | null;
  };
}): FrameContext {
  const one = (s: FrameStepLike): FrameStepContext => {
    const c: FrameStepContext = { id: s.id, status: s.status, gate_state: frameGateState(s) };
    const chosen = s.plugin_gate?.connections;
    if (chosen && Object.keys(chosen).length > 0) c.connections = { ...chosen };
    return c;
  };
  const ctx: FrameContext = {
    point: args.point,
    run: { id: args.run.id, status: args.run.status },
    theme: args.theme,
    token: args.session.token,
    token_expires_at: args.session.expires_at,
    links: Object.keys(args.session.links ?? {}).sort(),
  };
  const byConnection = Object.entries(args.session.connection_links ?? {})
    .map(([slot, names]) => [slot, Object.keys(names).sort()] as const)
    .filter(([, names]) => names.length > 0)
    .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0));
  if (byConnection.length > 0) ctx.connection_links = Object.fromEntries(byConnection);
  if (args.point === "step_panel" && args.step) ctx.step = one(args.step);
  if (args.point === "run_panel") ctx.gates = gatesOf(args.run.steps, args.name).map(one);
  return ctx;
}

/** The `scarab:context` message for `context`. */
export function contextMessage(context: FrameContext): { type: "scarab:context"; v: number; context: FrameContext } {
  return { type: "scarab:context", v: BRIDGE_VERSION, context };
}

/** The key a frame keeps across polls: its Run, installation, point and
 *  step. The Run is in it, so a frame of one Run is never shown, nor its
 *  session used, for another. */
export function frameKey(run: string, f: { installation_id: string; point: string; step?: string | null }): string {
  return `${run}|${f.installation_id}|${f.point}|${f.step ?? ""}`;
}

/** Does frame entry `step` name step `s`? The entry may carry the step's
 *  id or its key. */
export function namesStep(step: string | null | undefined, s: { id: string; key?: string | null }): boolean {
  return step != null && (step === s.id || (!!s.key && step === s.key));
}

/** How long before its session ends the page re-mints a frame. */
export const REMINT_LEAD_MS = 60_000;
/** The shortest wait before any re-mint: a session that ends sooner than
 *  the lead, or a clock that runs ahead of the server's, never makes the
 *  page mint in a loop. */
export const REMINT_FLOOR_MS = 5_000;
/** The longest wait between two tries of a failing re-mint. */
export const REMINT_BACKOFF_CAP_MS = 5 * 60_000;
/** How many re-mints in a row may fail before the frame shows its error. */
export const REMINT_MAX_FAILURES = 6;
/** The shortest time between two re-mints a frame asks for with
 *  `scarab:token-refused`. */
export const REFUSED_REMINT_EVERY_MS = 10_000;

/** Is a session that ends at `expiresAt` still worth using at `now`: more
 *  than the lead away from its end? */
export function sessionUsable(expiresAt: number, now: number): boolean {
  return expiresAt - REMINT_LEAD_MS > now;
}

/** Milliseconds from `now` until the frame whose session ends at
 *  `expiresAt` is re-minted: a minute before, and never sooner than the
 *  floor. */
export function remintDelay(expiresAt: number, now: number): number {
  return Math.max(REMINT_FLOOR_MS, expiresAt - REMINT_LEAD_MS - now);
}

/** The wait before trying again after `failures` re-mints in a row failed
 *  (1 for the first): from the floor, doubling, up to the cap. `null` once
 *  too many failed: the frame then shows its error. */
export function remintRetryDelay(failures: number): number | null {
  if (failures < 1) return REMINT_FLOOR_MS;
  if (failures > REMINT_MAX_FAILURES) return null;
  return Math.min(REMINT_BACKOFF_CAP_MS, REMINT_FLOOR_MS * 2 ** (failures - 1));
}

/** The wait before the re-mint a frame asked for with
 *  `scarab:token-refused` at `now`, when its last such re-mint was at
 *  `last` (`null`: never). At once, unless one ran in the last 10 seconds. */
export function refusedRemintDelay(last: number | null, now: number): number {
  if (last == null) return 0;
  return Math.max(0, last + REFUSED_REMINT_EVERY_MS - now);
}

/** Why a frame shows no page:
 *  - `off`: an org admin turned the plugin off;
 *  - `held`: the plugin runtime holds the plugin and does not run it;
 *  - `unreadable`: this server cannot read the installation (a newer
 *    Scarab stored it), so it shows no page here;
 *  - `uninstalled`: the plugin is no longer installed in the org;
 *  - `signin`: the viewer has no browser login session, so no frame can be
 *    minted for them;
 *  - `forbidden`: the viewer is signed in but may not read this Run (any
 *    more), so this frame cannot be minted for them. */
export type FrameDownState = "off" | "held" | "unreadable" | "uninstalled" | "signin" | "forbidden";

/** A frame the Run detail listed and no longer lists. `pluginState` is its
 *  gate's `plugin_state`: `killed` is turned off, absent once uninstalled.
 *  An installation still `enabled` that shows no page is held by the plugin
 *  runtime: an enabled installation's frame is listed unless it is held. */
export function goneState(pluginState: string | null | undefined, hasGate: boolean): FrameDownState {
  if (hasGate && (pluginState == null || pluginState === "")) return "uninstalled";
  if (hasGate && pluginState === "enabled") return "held";
  if (hasGate && pluginState === "unreadable") return "unreadable";
  return "off";
}

/** What a refused mint means for the frame: a state it shows in place of
 *  its page, or `retry` for a failure that may pass (a network error, a
 *  limit, a server error), which a re-mint tries again. `status` is the
 *  answer's HTTP status (`0` when the request failed); `code` is the `code`
 *  of a JSON error body. */
export function mintRefusal(status: number, code: string | null): FrameDownState | "retry" | "error" {
  if (status === 401) return "signin";
  if (status === 403) return "forbidden";
  if (status === 503) {
    if (code === "plugin_held") return "held";
    if (code === "plugin_unreadable") return "unreadable";
    return code === "plugin_killed" ? "off" : "retry";
  }
  if (status === 0 || status === 429 || status >= 500) return "retry";
  return "error";
}

/** A frame's sessions, kept across remounts (switching steps or run tabs)
 *  for the viewer who minted them. A session is read back only for the same
 *  viewer; a session minted for one viewer is never handed to another, and
 *  nothing is kept for a viewer who is not known. */
export class FrameSessionCache<T> {
  private owner: string | null = null;
  private readonly entries = new Map<string, T>();

  get(viewer: string | null | undefined, key: string): T | undefined {
    if (!viewer || viewer !== this.owner) return undefined;
    return this.entries.get(key);
  }

  set(viewer: string | null | undefined, key: string, value: T): void {
    if (!viewer) return;
    if (viewer !== this.owner) {
      this.entries.clear();
      this.owner = viewer;
    }
    this.entries.set(key, value);
  }

  delete(key: string): void {
    this.entries.delete(key);
  }

  /** Forget every session: on sign-out, or when the session ends. */
  clear(): void {
    this.entries.clear();
    this.owner = null;
  }

  get size(): number {
    return this.entries.size;
  }
}

/** What the install and upgrade review say about a UI contribution. */
export function uiContributionLine(point: string): string {
  const where =
    point === "step_panel"
      ? "Adds UI below the panel of its gate steps."
      : point === "run_panel"
        ? "Adds UI below the step graph of Runs that use its gates."
        : `Adds UI at ${point}.`;
  return `${where} It runs sandboxed: it cannot act as you or read Scarab.`;
}
