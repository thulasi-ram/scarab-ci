// Where a Run's Steps come from, and a plugin gate's wait, as the
// Run page words them. Pure: the page and its tests agree.
import { idSegments, type OriginLink } from "./dag-layout";
import { shortHash } from "./libraries";

/** One part of the origin line under the step pane's stamp. */
export type OriginPart =
  | { kind: "file"; text: string }
  | { kind: "step"; text: string }
  | { kind: "lib"; text: string; hash: string; yanked: boolean };

/** The origin line: the Pipeline file, then each invoke Step and the library
 *  it invoked, then the Step's own id. Empty for a Step written in the
 *  Pipeline file. */
export function originParts(pipeline: string | null | undefined, s: { id: string; origin?: OriginLink[] | null }): OriginPart[] {
  const links = (s.origin ?? []).filter((o) => o.kind === "library" || o.kind === "file");
  const plugin = (s.origin ?? []).find((o) => o.kind === "plugin");
  if (links.length === 0 && !plugin) return [];
  const segs = idSegments(s.id);
  const out: OriginPart[] = [{ kind: "file", text: pipeline ? `.scarab/${pipeline}.yaml` : "the Pipeline file" }];
  segs.forEach((seg, i) => {
    out.push({ kind: "step", text: seg });
    const o = links[i];
    if (o && i < segs.length - 1) {
      out.push({ kind: "lib", text: `${o.kind === "library" ? "lib:" : "file:"}${o.name}`, hash: shortHash(o.content_hash), yanked: !!o.yanked });
    }
  });
  if (plugin) out.push({ kind: "lib", text: `plugin:${plugin.name}`, hash: shortHash(plugin.content_hash), yanked: false });
  return out;
}

/** Where a plugin gate's wait stands, as the Run page words it. `killed`
 *  is a waiting gate whose plugin an org admin turned off; `unknown` is a
 *  state the server sent that this page does not know, or none. */
export type PluginGateState =
  | "waiting"
  | "killed"
  | "released"
  | "expired"
  | "rejected"
  | "cancelled"
  | "skipped"
  | "unknown";

export type PluginGateLike = {
  gate_state?: string | null;
  plugin_gate?: { plugin_state?: string | null } | null;
};

/** The server's state of the gate's current wait (the step's `gate_state`)
 *  in the page's words. The page never works the state out itself: the
 *  server reads it from the same record that resolves the gate. */
export function pluginGateState(s: PluginGateLike): PluginGateState {
  switch (s.gate_state) {
    case "not_reached":
    case "open":
      return s.plugin_gate?.plugin_state === "killed" ? "killed" : "waiting";
    case "passed":
      return "released";
    case "failed":
      return "rejected";
    case "expired":
      return "expired";
    case "cancelled":
      return "cancelled";
    case "skipped":
      return "skipped";
    default:
      return "unknown";
  }
}

/** A plugin gate's chosen connections, as the Run page words them: one
 *  slot reads "connection qa"; several read "connections argocd: qa,
 *  vault: default", by slot. `default` shows like any name. */
export type GateConnections = { label: "connection" | "connections"; items: { slot: string | null; name: string }[] };

/** The chosen connections of a plugin gate (its `plugin_gate.connections`,
 *  slot to name); null when the installation has no connection slot, or
 *  the server sent none. */
export function gateConnections(c: Readonly<Record<string, string>> | null | undefined): GateConnections | null {
  const entries = Object.entries(c ?? {}).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0));
  if (entries.length === 0) return null;
  if (entries.length === 1) return { label: "connection", items: [{ slot: null, name: entries[0]![1] }] };
  return { label: "connections", items: entries.map(([slot, name]) => ({ slot, name })) };
}

/** The hover text beside a gate's chosen connection. */
export const GATE_CONNECTION_TITLE =
  "The connection the Run chose when it was created: the one the step names, or default. The plugin reads it on the wait.";

/** `m:ss`, or `h:mm:ss` from an hour, of a duration in ms (never negative). */
export function clock(ms: number): string {
  const t = Math.max(0, Math.floor(ms / 1000));
  const h = Math.floor(t / 3600);
  const m = Math.floor((t % 3600) / 60);
  const s = String(t % 60).padStart(2, "0");
  return h > 0 ? `${h}:${String(m).padStart(2, "0")}:${s}` : `${m}:${s}`;
}

/** How far through its expiry window a wait is, 0-100. */
export function expiryPercent(since: number, expiresAt: number, now: number): number {
  const span = expiresAt - since;
  if (span <= 0) return 100;
  return Math.max(0, Math.min(100, Math.round((100 * (now - since)) / span)));
}

/** Under five minutes left: the clock turns red. */
export const clockLow = (leftMs: number) => leftMs < 5 * 60 * 1000;

/** The Steps a Rerun from `step` launches again: it and everything
 *  downstream of it. */
export function rerunScope(step: string, steps: { id: string; needs: string[] }[]): Set<string> {
  const scope = new Set([step]);
  let grew = true;
  while (grew) {
    grew = false;
    for (const s of steps) {
      if (!scope.has(s.id) && s.needs.some((n) => scope.has(n))) {
        scope.add(s.id);
        grew = true;
      }
    }
  }
  return scope;
}

export type RunYank = { name: string; content_hash: string; reason: string; yanked_at: number; steps: string[] };

/** The yanked version a Rerun from `step` would launch a Step of, if any:
 *  that Rerun is refused at launch every time, since it reuses the Steps the
 *  Run was compiled with. */
export function rerunYank(
  step: string | null,
  steps: { id: string; needs: string[] }[],
  yanked: RunYank[],
): RunYank | null {
  if (!step || yanked.length === 0) return null;
  const scope = rerunScope(step, steps);
  return yanked.find((y) => y.steps.some((s) => scope.has(s))) ?? null;
}

/** The note the Run page shows when a version it uses is yanked. */
export function yankNote(
  yanked: RunYank[],
  steps: { id: string; status: string }[],
  time: (ms: number) => string,
): string | null {
  const y = yanked[0];
  if (!y) return null;
  const lib = `lib:${y.name} ${shortHash(y.content_hash)}`;
  const statusOf = (id: string) => steps.find((s) => s.id === id)?.status;
  const ran = y.steps.filter((s) => statusOf(s) === "succeeded");
  const refused = y.steps.filter((s) => statusOf(s) === "failed");
  const parts = [`${lib} was yanked at ${time(y.yanked_at)}: ${y.reason}.`];
  if (ran.length) parts.push(`${ran.join(", ")} ${ran.length === 1 ? "had" : "have"} run.`);
  if (refused.length) parts.push(`${refused.join(", ")} ${refused.length === 1 ? "was" : "were"} refused at launch.`);
  parts.push("A Rerun reuses the Steps this Run was compiled with, so a Step from this version is refused every time. Start a new run to compile against the installed version.");
  return parts.join(" ");
}

/** Is an attempt's failure a yank refusal? */
export const isYankRefusal = (detail: string | null | undefined) => /yanked/i.test(detail ?? "");

/** A Step's bound input as the origin lists it (`GET …/origin`): `kind` is
 * `literal`, `template` or `file` (a file input bound to the Run's file
 * input, `bound: {input, path}`). */
type BoundInput = { kind: string; bound: unknown };

/** The file path a `file` binding places the Run's file at, else null. */
function filePath(i: BoundInput): string | null {
  if (i.kind !== "file" || !i.bound || typeof i.bound !== "object") return null;
  const path = (i.bound as { path?: unknown }).path;
  return typeof path === "string" ? path : null;
}

/** A bound input's value as text: a file binding as `file <path>`, a secret
 * as the name of the run's input, a string as it is, anything else as JSON. */
export function boundValueText(i: BoundInput): string {
  if (i.kind === "secret") return `secret input ${String(i.bound)}`;
  const path = filePath(i);
  if (path !== null) return `file ${path}`;
  return typeof i.bound === "string" ? i.bound : JSON.stringify(i.bound);
}

/** A gate input as the gate got it. The server answers a secret one with the
 * name of the run's input and never its value. */
export function gateInputText(v: unknown): string {
  const secret = (v as { secret_input?: unknown } | null)?.secret_input;
  if (typeof secret === "string") return `secret input ${secret}`;
  return typeof v === "string" ? v : JSON.stringify(v);
}

/** Where a rendered gate input came from: a template as its text, a file
 * binding as `file <path>`, a literal as `literal`; empty when unknown, and
 * for a secret, whose value already says. */
export function boundSourceText(i: BoundInput | undefined): string {
  if (!i || i.kind === "secret") return "";
  if (i.kind === "template") return String(i.bound);
  const path = filePath(i);
  return path !== null ? `file ${path}` : "literal";
}
