// The Run page's side of a Plugin frame: which messages from the frame it
// takes, how tall it lets the frame be, which links it opens, and the
// context it sends. Pure (no DOM), so the component and its tests agree.
//
// The frame is a sandboxed iframe with an opaque origin. It talks to the page
// only by postMessage, in the `scarab-frame/1` bridge:
//
//   frame → page   {type:"scarab:ready", v:1}
//                  {type:"scarab:resize", v:1, height}
//                  {type:"scarab:open-link", v:1, url}
//   page → frame   {type:"scarab:context", v:1, context}
//
// The page sends what its viewer already sees on the page, and the token the
// frame's own page sends on each call to its data route
// (`Authorization: Bearer <token>`). Before the token ends the page mints
// another and sends the context again; the frame is not reloaded.
import type { PluginFramePoint } from "./api/pluginFrames";
import { pluginGateState, type PluginGateLike } from "./run-origin";

/** The bridge version every message carries. A message with another
 *  version is ignored. */
export const BRIDGE_VERSION = 1;

/** The heights, in CSS pixels, a frame at each point may have. */
export const HEIGHT_RANGE: Record<PluginFramePoint, readonly [number, number]> = {
  step_panel: [80, 1200],
  run_panel: [48, 480],
};

/** `height` held to the range of `point`, rounded; `null` when it is not a
 *  finite number. */
export function clampHeight(point: PluginFramePoint, height: unknown): number | null {
  if (typeof height !== "number" || !Number.isFinite(height)) return null;
  const [lo, hi] = HEIGHT_RANGE[point];
  return Math.min(hi, Math.max(lo, Math.round(height)));
}

/** A message from a frame the page acts on. */
export type FrameMessage =
  | { type: "scarab:ready" }
  | { type: "scarab:resize"; height: number }
  | { type: "scarab:open-link"; url: string };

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
      return typeof m.url === "string" ? { type: "scarab:open-link", url: m.url } : null;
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

/** The URL to open for a frame's `scarab:open-link`, or `null` when the
 *  page must ignore it: not an absolute http(s) URL, or its origin is not
 *  exactly one of `origins` (the installation's connection hosts). */
export function linkTarget(url: string, origins: readonly string[]): string | null {
  let u: URL;
  try {
    u = new URL(url);
  } catch {
    return null;
  }
  if (u.protocol !== "https:" && u.protocol !== "http:") return null;
  if (u.username || u.password) return null;
  const allowed = origins.flatMap((o) => {
    try {
      const p = new URL(o);
      return p.protocol === "https:" || p.protocol === "http:" ? [p.origin] : [];
    } catch {
      return [];
    }
  });
  return allowed.includes(u.origin) ? u.href : null;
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

/** Where a plugin gate stands, in the words a frame is told. */
export type FrameGateState = "open" | "passed" | "failed" | "expired" | "not_reached";

/** A gate step as the frame context needs it. */
export type FrameStepLike = PluginGateLike & {
  id: string;
  key?: string | null;
  plugin_gate?: (PluginGateLike["plugin_gate"] & { waiting_since?: number | null; releaser?: string }) | null;
};

/** Where gate step `s` stands: `not_reached` while it waits for its needs,
 *  `open` while it waits for its plugin. */
export function frameGateState(s: FrameStepLike): FrameGateState {
  switch (pluginGateState(s)) {
    case "waiting":
    case "killed":
      return s.plugin_gate?.waiting_since == null ? "not_reached" : "open";
    case "released":
      return "passed";
    case "expired":
      return "expired";
    case "rejected":
      return "failed";
  }
}

/** One step as a frame is told about it. */
export type FrameStepContext = { id: string; status: string; gate_state: FrameGateState };

/** What the page tells a frame. */
export type FrameContext = {
  point: PluginFramePoint;
  run: { id: string; status: string };
  /** `step_panel`: the gate step the frame sits under. */
  step?: FrameStepContext;
  /** `run_panel`: every gate of the Run this installation releases. */
  gates?: FrameStepContext[];
  theme: { mode: string; palette: string; tokens: Record<string, string> };
  /** The bearer token for the frame's data route, and when it ends (Unix ms). */
  token: string;
  token_expires_at: number;
};

/** The gate steps of `steps` whose releaser is installation `name`. */
export function gatesOf<T extends FrameStepLike>(steps: readonly T[], name: string): T[] {
  return steps.filter((s) => s.plugin_gate?.releaser === `plugin:${name}`);
}

/** The context for a frame of installation `name` at `point`. */
export function frameContext(args: {
  point: PluginFramePoint;
  name: string;
  run: { id: string; status: string; steps: readonly FrameStepLike[] };
  step: FrameStepLike | null;
  theme: FrameContext["theme"];
  session: { token: string; expires_at: number };
}): FrameContext {
  const one = (s: FrameStepLike): FrameStepContext => ({ id: s.id, status: s.status, gate_state: frameGateState(s) });
  const ctx: FrameContext = {
    point: args.point,
    run: { id: args.run.id, status: args.run.status },
    theme: args.theme,
    token: args.session.token,
    token_expires_at: args.session.expires_at,
  };
  if (args.point === "step_panel" && args.step) ctx.step = one(args.step);
  if (args.point === "run_panel") ctx.gates = gatesOf(args.run.steps, args.name).map(one);
  return ctx;
}

/** The `scarab:context` message for `context`. */
export function contextMessage(context: FrameContext): { type: "scarab:context"; v: number; context: FrameContext } {
  return { type: "scarab:context", v: BRIDGE_VERSION, context };
}

/** The key a frame keeps across polls: its installation, point and step. */
export function frameKey(f: { installation_id: string; point: string; step?: string | null }): string {
  return `${f.installation_id}|${f.point}|${f.step ?? ""}`;
}

/** Does frame entry `step` name step `s`? The entry may carry the step's
 *  id or its key. */
export function namesStep(step: string | null | undefined, s: { id: string; key?: string | null }): boolean {
  return step != null && (step === s.id || (!!s.key && step === s.key));
}

/** How long before its session ends the page re-mints a frame. */
export const REMINT_LEAD_MS = 60_000;

/** Milliseconds from `now` until the frame whose session ends at
 *  `expiresAt` is re-minted: a minute before, and never in the past. */
export function remintDelay(expiresAt: number, now: number): number {
  return Math.max(0, expiresAt - REMINT_LEAD_MS - now);
}

/** Why a frame shows no page. */
export type FrameDownState = "off" | "uninstalled";

/** A frame the Run detail listed and no longer lists: its installation is
 *  turned off, unless its gate says it is gone. `pluginState` is the gate's
 *  `plugin_state` (`enabled`, `killed`, or absent once uninstalled). */
export function goneState(pluginState: string | null | undefined, hasGate: boolean): FrameDownState {
  if (hasGate && (pluginState == null || pluginState === "")) return "uninstalled";
  return "off";
}

/** The status a frame's page answered, when the frame never said it was
 *  ready: turned off on 503, else broken. */
export function probeVerdict(status: number): "off" | "error" {
  return status === 503 ? "off" : "error";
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
