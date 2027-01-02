// Gate predicates, shared so the DAG's label and the approve action
// can never disagree about what "this gate is waiting" means.
//
// A gate launches no Pod. It holds its step status until something releases it,
// and `scheduler::release_gate` records the transition Pending -> Succeeded — so
// the server's own definition of "awaiting a decision" is the pair
// (is a gate, status is not yet terminal). `scheduler::GateNotPending` rejects
// approving anything else.
//
// Three statuses are accepted rather than just `pending`:
//   - `pending`  — what the server actually emits today (verified against a live
//                  suspended run).
//   - `ready`    — a real `StepStatus` variant, so a gate can legitimately hold
//                  it; matching only `pending` would silently miss that.
//   - `waiting`  — NOT a server status. No `Waiting` variant exists in
//                  `StepStatus`, and nothing in the engine emits it; it appears
//                  only in the UI mock fixtures. Tolerated so mock mode renders,
//                  and kept here (rather than rediscovered per call site) with
//                  this note attached.

/** The step shape these predicates need — structural, so both the DAG's own
 * `DagStep` and the API's `StepStatus` satisfy it. */
export type GateLike = {
  status: string;
  /** `manual` / `timer` / `external` when this step is a gate, else absent. */
  gate?: string | null;
  needs?: string[];
};

/** Is this step a gate that has not yet been released or settled? */
export function isGateOpen(s: GateLike): boolean {
  return (
    !!s.gate && (s.status === "pending" || s.status === "waiting" || s.status === "ready")
  );
}

/** Is this gate one a human can approve? Only `manual` gates are: a `timer`
 * gate releases itself and an `external` one is released by a signed token
 * so offering an Approve button for either would always 40x. */
export function isApprovable(s: GateLike): boolean {
  return isGateOpen(s) && s.gate === "manual";
}

/** What a need's step tells about it (`StepStatusDto`): its status, and
 * whether it is a failure its author allowed. */
export type NeedLike = { status: string; allowed_failure?: boolean | null };

/** Looks a step up by id; `undefined` for one the page does not know. */
export type NeedOf = (step: string) => NeedLike | undefined;

/** Whether a need lets the steps after it start, as the server decides it:
 * it succeeded, or it failed with an exit code its author allowed. A
 * skipped, cancelled or unknown need does not. */
export function needMet(n: NeedLike | undefined): boolean {
  return n?.status === "succeeded" || (n?.status === "failed" && n.allowed_failure === true);
}

/** Upstream ids that are not met yet ({@link needMet}).
 *
 * An open gate means one of two quite different things, and conflating them is
 * what makes a gate UI lie: either it is genuinely your turn, or it is simply
 * not reachable yet because something it needs is still running. Naming the
 * unmet needs keeps those apart — and an empty list is the only state in which
 * approving is meaningful. */
export function gateBlockers(s: GateLike, needOf: NeedOf): string[] {
  return (s.needs ?? []).filter((n) => !needMet(needOf(n)));
}

/** Every gate in a run that a human could act on, in step order.
 *
 * Returns a LIST because a run can be suspended on several gates at once — a
 * fan-out where two branches each end in their own approval, say. Any
 * run-level "approve" affordance would be ambiguous about which one it meant. */
export function approvableGates<T extends GateLike>(steps: readonly T[]): T[] {
  return steps.filter(isApprovable);
}

// --- Verdicts ---------------------------------------------------------------
// The server says, per step, how a gate's latest wait resolved
// (`gate_resolution`, the journal's GateResolved). This turns it into the one
// line the DAG node and the step pane both show.

/** The reason the engine journals when a gate's wait runs past its
 * `expires_after`: "not released within 1800s of its needs finishing". */
const EXPIRY_REASON = /^not released within (\d+)s of its needs finishing$/;

/** Whether a failed gate's reason says its wait expired. */
export function isGateExpiry(reason: string | null | undefined): boolean {
  return EXPIRY_REASON.test(reason?.trim() ?? "");
}

/** The wait an expired gate allowed, in seconds, read from its expiry
 *  reason; null when the reason is not one. */
export function expiryWaitSecs(reason: string | null | undefined): number | null {
  const m = EXPIRY_REASON.exec(reason?.trim() ?? "");
  return m ? Number(m[1]) : null;
}

/** A wait in its largest units: `45s`, `1m30s`, `30m`, `1h30m`, `24h`. */
export function waitText(secs: number): string {
  const h = Math.floor(secs / 3600);
  const m = Math.floor((secs % 3600) / 60);
  const s = secs % 60;
  const out = `${h ? `${h}h` : ""}${m ? `${m}m` : ""}${s ? `${s}s` : ""}`;
  return out || "0s";
}

/** The kinds a human can REJECT (fail with a reason): every gate kind. */
const REJECTABLE_KINDS: ReadonlySet<string> = new Set(["manual", "timer", "external", "plugin"]);

/** A gate verdict as the server journals it (`GateResolutionDto`). */
export type GateResolutionLike = {
  passed: boolean;
  reason?: string | null;
  /** The gate Attempt the verdict closed. */
  attempt: string;
  /** Who rejected it, for a rejection by request. */
  by?: string | null;
};

export type GateStatusLike = GateLike & {
  attempt_list?: { id: string }[];
  gate_resolution?: GateResolutionLike | null;
  /** A waiting plugin gate: why its plugin has not answered yet. */
  gate_note?: { note: string; at: number } | null;
  /** A `manual` gate's `approve_when`, as written. */
  approve_when?: string | null;
  /** How `approve_when` decided the gate's current reach. */
  gate_condition?: GateConditionLike | null;
  /** How `skip_when` decided it: a gate asked anyway, or one rejected
   *  earlier in the run, waits for a person without its `approve_when`. */
  skip_condition?: SkipConditionLike | null;
};

// --- Approved by condition ---------------------------------------------------
// A `manual` gate's `approve_when` is decided once when the gate is reached.
// Only a true value approves it: the gate passes with the condition, never a
// person, as its approver. Anything else leaves it waiting for a person, with
// the reason when the condition did not come out a plain false.

/** How a gate's condition decided its current reach (`GateConditionDto`). */
export type GateConditionLike = {
  approved: boolean;
  expression: string;
  /** The values it read, by the path it read them at. */
  values: Record<string, unknown>;
  reason?: string | null;
};

/** The reason the engine journals on a gate its condition approved. */
export const APPROVED_BY_CONDITION_REASON = "approved by its condition";

/** The values a condition read, each as `path = value`:
 *  `outputs.coverage.percent = 91.2`, `run.steps.trivy.status = "failed"`. */
export function conditionReads(values: Record<string, unknown> | null | undefined): string[] {
  return Object.entries(values ?? {}).map(([read, v]) => `${read} = ${JSON.stringify(v)}`);
}

/** The longest value, as compact JSON, the gate bar keeps on one line. */
export const CONDITION_READ_INLINE_MAX = 60;

/** One value a condition read, for the gate bar. A value that fits on one
 *  line is compact JSON; a longer one (a matrix need's whole list of
 *  instances, say) is indented JSON with `long` set, which the bar shows in
 *  its own box that scrolls. */
export type ConditionRead = { path: string; text: string; long: boolean };

export function conditionReadItems(values: Record<string, unknown> | null | undefined): ConditionRead[] {
  return Object.entries(values ?? {}).map(([path, v]) => {
    const compact = JSON.stringify(v) ?? String(v);
    const long = compact.length > CONDITION_READ_INLINE_MAX;
    return { path, text: long ? (JSON.stringify(v, null, 2) ?? compact) : compact, long };
  });
}

/** Why a condition did not approve its gate, or that it did. */
export function conditionVerdictText(c: Pick<GateConditionLike, "approved" | "reason">): string {
  if (c.approved) return "approved by condition";
  const why = c.reason?.trim();
  return `not approved by its condition: ${why || "it is false"}`;
}

/** A condition in one line: the expression, then the values it read. */
export function conditionText(c: Pick<GateConditionLike, "expression" | "values">): string {
  const reads = conditionReads(c.values);
  return reads.length ? `${c.expression} · ${reads.join(", ")}` : c.expression;
}

/** The condition of an open `manual` gate that did not approve it, or null:
 *  the gate bar shows it beside Approve and Reject. */
export function conditionNotApproved(s: GateStatusLike): GateConditionLike | null {
  const c = s.gate_condition;
  return s.gate === "manual" && isGateOpen(s) && c && !c.approved ? c : null;
}

/** What the step pane says about a `manual` gate's `approve_when`, or null
 *  for a gate without one. `verdict` is null when the gate's status line
 *  already says it was approved by condition, and for a settled gate the
 *  condition never decided (a need failed). */
export type GateConditionLines = {
  expression: string;
  /** The values it read (`conditionReadItems`). */
  reads: ConditionRead[];
  verdict: string | null;
};

export function gateConditionLines(s: GateStatusLike): GateConditionLines | null {
  if (s.gate !== "manual") return null;
  const c = s.gate_condition;
  const expression = c?.expression ?? s.approve_when;
  if (!expression) return null;
  const sc = s.skip_condition;
  let verdict: string | null = null;
  if (c && !c.approved) verdict = conditionVerdictText(c);
  else if (!c && sc?.state === "asked_again") verdict = `not decided for this wait: ${askedAgainText(sc)}`;
  else if (!c && sc?.state === "asked_anyway") verdict = "not decided for this wait: a person was asked";
  else if (!c && isGateOpen(s)) verdict = "decided when the gate is reached";
  return { expression, reads: conditionReadItems(c?.values), verdict };
}

// --- Skipped by condition ----------------------------------------------------
// A Step's `skip_when` is decided once when the Step is reached. True skips
// it, and the Steps after it are skipped. On a gate, anything else leaves the
// gate to be decided as without the key; on a container Step, a condition
// with no value fails the Step. Ask anyway re-arms a skipped manual gate
// without the condition, so a person decides. A manual gate rejected once
// asks a person, without its conditions, for the rest of the run.

/** How a Step's `skip_when` decided its current reach (`SkipConditionDto`). */
export type SkipConditionLike = {
  state: "skipped" | "not_skipped" | "asked_anyway" | "asked_again";
  expression: string;
  values: Record<string, unknown>;
  reason?: string | null;
  error?: boolean;
  by?: string | null;
};

export type SkipConditionStepLike = {
  status: string;
  gate?: string | null;
  /** The Step's `skip_when`, as written. */
  skip_when?: string | null;
  skip_condition?: SkipConditionLike | null;
};

/** Why a gate asks a person again: who rejected it earlier in the run (a
 *  person, or a token acting for one). */
function askedAgainText(c: Pick<SkipConditionLike, "by">): string {
  return `asks a person: ${c.by ? `${c.by} rejected it` : "it was rejected"} earlier in this run`;
}

/** What the step pane says about a Step's `skip_when`, or null for a Step
 *  without one. */
export function skipConditionLines(s: SkipConditionStepLike): GateConditionLines | null {
  const c = s.skip_condition;
  const expression = c?.expression || s.skip_when;
  if (!expression) return null;
  let verdict: string | null = null;
  if (c?.state === "skipped") verdict = "skipped by condition";
  // A container Step whose condition had no value failed when it was
  // reached, before any attempt started: a config failure.
  else if (c?.state === "not_skipped" && c.error && s.status === "failed")
    verdict = `failed (config) before it started: ${c.reason?.trim() || "the condition has no value"}`;
  else if (c?.state === "not_skipped") verdict = `not skipped: ${c.reason?.trim() || "it is false"}`;
  else if (c?.state === "asked_anyway") verdict = c.by ? `asked anyway by ${c.by}` : "asked anyway";
  else if (c?.state === "asked_again") verdict = askedAgainText(c);
  else if (s.status === "pending") verdict = "decided when the step is reached";
  const asked = c?.state === "asked_anyway" || c?.state === "asked_again";
  return { expression, reads: asked ? [] : conditionReadItems(c?.values), verdict };
}

/** Can a person Ask anyway on this Step now? A `manual` gate its
 *  `skip_when` skipped, while it is still skipped. Only a manual gate asks a
 *  person; the server refuses any other kind. */
export function canAskAnyway(s: SkipConditionStepLike): boolean {
  return s.gate === "manual" && s.status === "skipped" && s.skip_condition?.state === "skipped";
}

/** What a waiting plugin gate shows: its plugin's latest note, when it
 * posted one. */
export function pluginGateWaitText(s: Pick<GateStatusLike, "gate_note">): string {
  return s.gate_note?.note ? `waiting for its plugin · ${s.gate_note.note}` : "waiting for its plugin";
}

/** The tone a status line renders with, its text, and the full account for
 *  a hover title when the text shortens it. */
export type GateStatus = { tone: "passed" | "failed" | "waiting"; text: string; detail?: string };

/** The verdict that speaks for the gate as it is NOW, or null.
 *
 * The server sends the LATEST `GateResolved`, which outlives a re-arm: a retry
 * or rerun puts the gate back to `pending` (and later mints a new Attempt), and
 * showing the old "passed" then would lie. So a verdict counts only while the
 * gate is settled (`succeeded`/`failed`) AND it closed the gate's latest
 * Attempt. */
export function currentResolution(s: GateStatusLike): GateResolutionLike | null {
  const r = s.gate_resolution;
  if (!r || !s.gate) return null;
  if (s.status !== "succeeded" && s.status !== "failed") return null;
  const last = s.attempt_list?.[s.attempt_list.length - 1];
  if (last && last.id !== r.attempt) return null;
  return r;
}

// The reasons the engine journals on a pass that an approval caused: the
// Approve button (or an external gate's token) releases with "released"; an
// Environment approval gate whose approvals were in releases when its wait
// timer runs out.
const APPROVED_REASONS: ReadonlySet<string> = new Set([
  "released",
  "approved; the Environment's wait timer ran out",
]);

/** A pass in words when an approval caused it: "approved by a.kim, b.lee",
 * "approved" when the approvers are not known (yet), or "approved by
 * condition" for a gate its `approve_when` approved. Null for a pass no
 * approval caused (a timer, a plugin's verdict). */
export function approvalWords(
  reason: string | null | undefined,
  approvers: readonly string[] | undefined,
): string | null {
  if (reason?.trim() === APPROVED_BY_CONDITION_REASON) return "approved by condition";
  if (!APPROVED_REASONS.has(reason?.trim() ?? "")) return null;
  return approvers?.length ? `approved by ${approvers.join(", ")}` : "approved";
}

/** The one status line for a step's gate, or null when there is nothing to
 * say beyond its status:
 *
 *   approved by <who>, <who>             a manual gate an approval released
 *   approved by condition                a manual gate its approve_when released
 *   passed: <reason>                     any other settled gate's verdict
 *   failed: <reason> (rejected by <who>) a settled gate's verdict
 *
 * `approvers` are the people who approved the wait the verdict closed
 * (`waitApprovers` over the run's events). */
export function gateStatus(s: GateStatusLike, approvers?: readonly string[]): GateStatus | null {
  if (!s.gate) return null;
  const r = currentResolution(s);
  if (!r) return null;
  const reason = r.reason?.trim();
  if (r.passed) {
    // Only a plugin's verdict names who released a passing gate.
    const approved = s.gate === "manual" && !r.by ? approvalWords(reason, approvers) : null;
    const c = s.gate_condition;
    if (approved && c?.approved) {
      return { tone: "passed", text: approved, detail: `${approved}: ${conditionText(c)}` };
    }
    if (approved) return { tone: "passed", text: approved };
    return { tone: "passed", text: reason ? `passed: ${reason}` : "passed" };
  }
  const by = r.by ? ` (rejected by ${r.by})` : "";
  return { tone: "failed", text: `failed: ${reason || "no reason given"}${by}` };
}

/** {@link gateStatus}'s text alone. */
export function gateStatusText(s: GateStatusLike, approvers?: readonly string[]): string | null {
  return gateStatus(s, approvers)?.text ?? null;
}
/** Can a human reject this gate right now? Any gate kind, while it waits on a
 * verdict: open, and REACHED — every need met ({@link needMet}). The server 409s a gate
 * whose needs are unmet ("not reached yet"), so offering Reject there would
 * always fail. */
export function isRejectable(s: GateLike, needOf: NeedOf): boolean {
  return isGateOpen(s) && REJECTABLE_KINDS.has(s.gate ?? "") && gateBlockers(s, needOf).length === 0;
}

/** The gates the run page's gate bar lists, in step order: every open gate a
 * human can act on — approve (manual) or reject (any kind). A blocked one is
 * listed too, with its actions disabled, so "not your turn yet" is visible. */
export function actionableGates<T extends GateLike>(steps: readonly T[]): T[] {
  return steps.filter((s) => isGateOpen(s) && REJECTABLE_KINDS.has(s.gate ?? ""));
}

/** {@link actionableGates} as step IDs — what the gate bar iterates. A poll
 * replaces every step object, so a list keyed by object rebuilds each row
 * (and re-mounts an open Reject form, losing its caret) once a poll; IDs are
 * strings, equal across polls, so a row lives as long as its gate is open. */
export function actionableGateIds(steps: readonly (GateLike & { id: string })[]): string[] {
  return actionableGates(steps).map((s) => s.id);
}

/** The server's bound on a reject reason, in UTF-8 bytes. */
export const REJECT_REASON_MAX_BYTES = 1024;

/** Why a reject reason would be refused (400), or null when it is fine. The
 * server trims it, then requires 1..=1024 bytes. */
export function rejectReasonError(reason: string): string | null {
  const t = reason.trim();
  if (!t) return "a reason is required";
  if (new TextEncoder().encode(t).length > REJECT_REASON_MAX_BYTES) {
    return `at most ${REJECT_REASON_MAX_BYTES} bytes`;
  }
  return null;
}

/** The gate bar's hint for an open gate: what it is waiting for. */
export function gateWaitHint(
  s: GateStatusLike & EnvironmentGateLike,
  needOf: NeedOf,
): string {
  const blockers = gateBlockers(s, needOf);
  if (blockers.length > 0) return `waiting on ${blockers.join(", ")}`;
  if (isEnvironmentApprovalGate(s) || addedByEnvironment(s) !== null) {
    if (s.approval_release_at != null) return "approvals in · waiting for the wait timer";
    // With no approvers the Environment's gate is released by the first
    // approval, as a plain gate is.
    if (s.approvers_needed === true) return "waiting for the environment's approvers";
    if (s.self_approval != null) return "waiting for somebody who did not start the run";
  }
  switch (s.gate) {
    case "timer":
      return "waiting for its timer";
    case "external":
      return "waiting for an external release";
    case "plugin":
      return pluginGateWaitText(s);
    default:
      return "waiting for a decision";
  }
}

// --- Environment approval gates --------------------------------------------
// In a Run that names an Environment, a `manual` gate with a Step after it
// that uses the Environment's authority (its secrets, a privilege grant, a
// k8s_overlay, a write forge token or the deploy mark) is an
// Environment approval gate: it needs the Environment's approvers. Run
// creation decides which gates are, and the server sends the mark on each
// gate (`environment_approval_gate`). When the pipeline wrote no such gate,
// the Environment added one: its origin is the Environment. Every other
// `manual` gate is plain, released by anyone with write.

/** What the server says of a gate whose Environment does not count the approval
 *  of whoever started or reran the Run (`SelfApprovalDto`). */
export type SelfApprovalLike = {
  asked_by: readonly string[];
  you_asked: boolean;
  starter_unknown: boolean;
  two_people_needed: boolean;
  nobody_left: boolean;
};

/** Does the viewer's own approval of this gate not count? */
export function isOwnRun(s: EnvironmentGateLike): boolean {
  return s.self_approval?.you_asked === true;
}

/** What a gate row says of who may not approve, or `null`. */
export function selfApprovalText(s: EnvironmentGateLike): string | null {
  const own = s.self_approval;
  if (own == null || s.approval_release_at != null) return null;
  const said: string[] = [];
  if (own.you_asked) {
    said.push("You started or reran this run, so your approval does not count.");
  } else if (own.asked_by.length > 0) {
    const names = own.asked_by.join(", ");
    said.push(`${names} started or reran this run, so an approval from ${own.asked_by.length > 1 ? "them" : names} does not count.`);
  }
  if (own.two_people_needed) {
    said.push("Scarab does not know who started this run, so two different people must approve.");
  } else if (own.starter_unknown) {
    said.push("Scarab does not know who started this run. Whoever approves it may have started it.");
  }
  if (own.nobody_left) said.push("No other approver can release this gate. An admin has to add one.");
  return said.length > 0 ? said.join(" ") : null;
}

/** The step fields these helpers read (`StepStatusDto`). */
export type EnvironmentGateLike = GateLike & {
  environment_approval_gate?: boolean | null;
  /** Unix ms: the approvals are in and the wait timer runs out then. */
  approval_release_at?: number | null;
  /** A waiting Environment approval gate waits on the Environment's
   *  approvers; absent when the Environment has none. */
  approvers_needed?: boolean | null;
  /** Whose approval does not count; absent where everyone's does. */
  self_approval?: SelfApprovalLike | null;
  origin?: readonly { kind: string; name: string }[] | null;
};

/** The Run's Environment (`RunEnvironmentDto`). */
export type RunEnvironmentLike = { name: string; display_name?: string | null };

/** Is this gate an Environment approval gate? */
export function isEnvironmentApprovalGate(s: EnvironmentGateLike): boolean {
  return s.gate === "manual" && s.environment_approval_gate === true;
}

/** The Environment that added this gate to the Run, by name, or `null` for
 *  a gate the pipeline wrote. */
export function addedByEnvironment(s: EnvironmentGateLike): string | null {
  return s.origin?.find((o) => o.kind === "environment")?.name ?? null;
}

/** What to call Environment `name`: its display name with the name beside
 *  it when the Run's Environment is that one and has a display name other
 *  than the name, else the name. The name is always shown: anyone who edits
 *  an Environment may set its display name, and it need not be unique, so an
 *  approver reads the name to know which Environment the gate guards. */
function environmentShown(name: string, env: RunEnvironmentLike | null | undefined): string {
  const display = env && env.name === name ? env.display_name?.trim() : undefined;
  return display && display !== name ? `${display} (${name})` : name;
}

/** Is this the gate Fork Run approval added in front of a Run of fork code?
 *  A plain `manual` gate: anyone with write releases it. */
export function addedByForkRunApproval(s: { origin?: readonly { kind: string }[] | null }): boolean {
  return s.origin?.some((o) => o.kind === "fork_run_approval_gate") ?? false;
}

/** "added by Production (production)" for the gate the Environment added,
 *  "added by Fork Run approval" for the gate that setting added, else
 *  `null`. */
export function addedByLabel(
  s: EnvironmentGateLike,
  env: RunEnvironmentLike | null | undefined,
): string | null {
  const added = addedByEnvironment(s);
  if (added !== null) return `added by ${environmentShown(added, env)}`;
  return addedByForkRunApproval(s) ? "added by Fork Run approval" : null;
}

/** The label a gate carries on its card, its DAG node and its pane, or
 *  `null` for a gate that is not an Environment approval gate:
 *
 *    Environment approval gate · Production (production)
 *    Environment approval gate · added by Production (production)
 */
export function environmentGateLabel(
  s: EnvironmentGateLike,
  env: RunEnvironmentLike | null | undefined,
): string | null {
  const added = addedByEnvironment(s);
  if (added !== null) return `Environment approval gate · added by ${environmentShown(added, env)}`;
  if (!isEnvironmentApprovalGate(s)) return null;
  return env ? `Environment approval gate · ${environmentShown(env.name, env)}` : "Environment approval gate";
}

/** A gate step's kind in the inbox's words (`gateKindLabel` names its
 *  chip): an Environment approval gate, the gate Fork Run approval added, or
 *  the step's own gate kind. */
export function stepGateKind(s: EnvironmentGateLike): string {
  if (isEnvironmentApprovalGate(s) || addedByEnvironment(s) !== null) return "environment_approval";
  if (addedByForkRunApproval(s)) return "fork_approval";
  return s.gate ?? "manual";
}

/** The text after a Run page gate row's kind chip: "added by Production
 *  (production)" for the gate an Environment added, the Environment for an
 *  approval gate the pipeline wrote, else `null`. The chip already says the
 *  kind, so the text does not repeat it. */
export function stepGateEnvironment(
  s: EnvironmentGateLike,
  env: RunEnvironmentLike | null | undefined,
): string | null {
  const added = addedByEnvironment(s);
  if (added !== null) return `added by ${environmentShown(added, env)}`;
  return isEnvironmentApprovalGate(s) && env ? environmentShown(env.name, env) : null;
}

/** When the open approval gate releases, as ms from `now`, or `null` when no
 *  wait timer is running (approvals not in yet, or the gate is settled). */
export function approvalReleaseIn(s: EnvironmentGateLike, now: number): number | null {
  if (!isGateOpen(s) || s.approval_release_at == null) return null;
  return Math.max(0, s.approval_release_at - now);
}

/** Time left on an open plugin gate's wait, in ms from `now`, or `null`
 *  when the gate has no expiry. */
export function pluginGateLeft(s: { plugin_gate?: { expires_at?: number | null } | null }, now: number): number | null {
  const at = s.plugin_gate?.expires_at;
  return at != null ? at - now : null;
}

/** What `POST …/gates/{step}/approve` answered (202). `releases_at` is set
 *  when the approvals are in and the wait timer still runs. */
export type GateApprovalLike = {
  released: boolean;
  approvals?: string[] | null;
  releases_at?: number | null;
  /** Approvals given through a forge team were not counted, and why. */
  note?: string | null;
};

/** The note an approval leaves on the gate's card. A 202 that did not
 *  release the gate is not a failure: the approval is recorded, and either
 *  more approvals are needed or the wait timer still runs. */
export function approvalNote(res: GateApprovalLike, time: (ms: number) => string): string {
  if (res.released) return "released";
  if (res.releases_at != null) {
    return `approval recorded · the gate releases at ${time(res.releases_at)}, when the wait timer runs out`;
  }
  if (res.note) return res.note;
  const n = res.approvals?.length ?? 0;
  return `${n} approval${n === 1 ? "" : "s"} recorded · awaiting more`;
}

/** A gate's open wait: its latest Attempt while that Attempt runs, else
 *  `null` (the gate is not reached yet, or it is settled). A Rerun or a retry
 *  puts the gate back to `pending` while its latest Attempt is still the
 *  closed one, so the latest Attempt alone does not say which wait is open. */
export function openWait(s: { attempt_list?: readonly { id: string; outcome?: string | null }[] | null }): string | null {
  const last = s.attempt_list?.[s.attempt_list.length - 1];
  return last?.outcome === "running" ? last.id : null;
}

type AttemptsLike = { attempt_list?: readonly { id: string; outcome?: string | null }[] | null };

/** A note the Run page leaves on a gate's row after an approve or a reject:
 *  the wait it was left on, and the gate's latest Attempt then (`null`: it
 *  had none). */
export type GateNote = { wait: string | null; latest?: string | null; text: string };

/** The note `text` left on gate `s` as it is now. */
export function gateNoteOn(s: AttemptsLike, text: string): GateNote {
  return { wait: openWait(s), latest: s.attempt_list?.[s.attempt_list.length - 1]?.id ?? null, text };
}

/** The note to show on gate `s`'s row, or `null`. A note left on an open
 *  wait shows while that wait is open: one left on an earlier wait (the gate
 *  was rejected, then a Rerun armed it again) does not speak for this one. A
 *  note left while no wait was open (a Rerun armed the gate and its new wait
 *  has not opened yet), an approve refused then for one, shows until the
 *  gate's Attempts change. */
export function gateNoteFor(s: AttemptsLike, note: GateNote | undefined): string | null {
  if (!note) return null;
  const wait = openWait(s);
  if (note.wait !== null) return note.wait === wait ? note.text : null;
  const latest = s.attempt_list?.[s.attempt_list.length - 1]?.id ?? null;
  return wait === null && (note.latest ?? null) === latest ? note.text : null;
}

// --- Runs waiting on a gate, from the run list (git-bug c489346) -------------
// The org page counts them. A waiting gate holds only its dependents: a Run whose gate is
// reached while an independent sibling still runs stays `running`. So "this
// run waits on a gate" is the server's `waiting_gates` (gate steps Pending,
// reached, with an open Attempt), never `status === "suspended"`.

/** A run's waiting gate as the run list sends it (`WaitingGateDto`). */
export type WaitingGateLike = { step: string; kind: string; since: number };

/** The run-list shape this needs (`RunSummaryDto`). */
export type InboxRunLike = { status: string; waiting_gates?: WaitingGateLike[] | null };

/** The runs that wait on a gate, in list order. A `suspended` run counts too —
 * suspension means only gate waits remain, and an older server sends no
 * `waiting_gates`. */
export function inboxRuns<T extends InboxRunLike>(runs: readonly T[]): T[] {
  return runs.filter((r) => (r.waiting_gates?.length ?? 0) > 0 || r.status === "suspended");
}

// --- The dashboard's gate lists (git-bug ffedf7e) ---------------------------
// The inbox reads two server lists: the gates waiting on the viewer's
// approval (`GET /v1/gates/waiting`: only the gates the viewer may approve,
// so every row is one to act on) and the gates that failed in the last 7 days,
// rejected by a person or expired (`GET /v1/gates/failed?since=`). These turn
// their rows into what the inbox shows: one row per Run with its waiting gates
// under it, and for each failed gate its outcome, with a by-line for a
// rejection that names the agent when a token or a plugin acted for the
// person (the DelegationTrail).

/** How far back the failed list looks. The copy below says the same. */
export const FAILED_WINDOW_MS = 7 * 24 * 60 * 60 * 1000;
export const FAILED_WINDOW_TEXT = "in the last 7 days";

/** A piece of a line, with what it is so the view can style it. Names,
 *  titles and ids are text; only gate kinds, actor kinds and verbs are chips. */
export type Segment = { text: string; role?: "n" | "who" | "val" | "mono" | "id" };

/** A line's plain text. */
export function segmentsText(segs: readonly Segment[]): string {
  return segs.map((s) => s.text).join("");
}

/** The Run a listed gate belongs to (`GateRunDto`). */
export type ListedGateRunLike = {
  run_id: string;
  run_number?: number | null;
  org: string;
  project: string;
  pipeline?: string | null;
  run_title?: string | null;
  environment?: string | null;
};

/** A waiting gate (`GateWaitDto`). */
export type WaitingGateRowLike = ListedGateRunLike & {
  step: string;
  kind: string;
  attempt: string;
  reached_at: number;
  approvals: { given: number; needed: number };
  fork_author?: string | null;
  plugin?: { name: string } | null;
  gate_note?: { note: string } | null;
};

/** How a token or a plugin installation acted for a person (`DelegationTrailDto`). */
export type DelegationTrailLike = {
  token_kind: string;
  token_id: string;
  token_name?: string | null;
  oauth_client?: string | null;
  plugin_installation?: string | null;
  plugin_name?: string | null;
};

/** A gate whose wait failed (`GET /v1/gates/failed`): a person rejected it
 *  (`by`, and `via` when a token or a plugin acted for them), or it expired
 *  (neither). */
export type FailedGateRowLike = ListedGateRunLike & {
  step: string;
  kind: string;
  attempt: string;
  outcome: string;
  failed_at: number;
  reason?: string | null;
  by?: string | null;
  via?: DelegationTrailLike | null;
};

/** The failed list's window totals. */
export type FailedTotalsLike = {
  total: number;
  expired_total: number;
  agent_total: number;
  latest_agent?: FailedGateRowLike | null;
  truncated?: boolean;
};

const GATE_KIND_LABELS: Record<string, string> = {
  manual: "manual",
  environment_approval: "Environment approval",
  fork_approval: "fork approval",
  plugin: "plugin",
  timer: "timer",
  external: "external",
};

/** The chip a gate kind shows, or null for a kind this UI does not know
 *  (shown as text). */
export function gateKindLabel(kind: string): string | null {
  return GATE_KIND_LABELS[kind] ?? null;
}

/** "1 of 2 approvals". */
function approvalsText(a: WaitingGateRowLike["approvals"]): string {
  return `${a.given} of ${a.needed} ${a.needed === 1 ? "approval" : "approvals"}`;
}

/** What a waiting gate waits for, the text after its kind and step, as
 *  separate items: a line that wraps breaks between them, so it never starts
 *  with a separator. A plugin's note is not here; it has its own line. */
export function gateWaitParts(g: WaitingGateRowLike): Segment[][] {
  switch (g.kind) {
    case "environment_approval":
      return [
        g.environment ? [{ text: g.environment, role: "val" }] : [{ text: "its Environment's approvers" }],
        [{ text: approvalsText(g.approvals) }],
      ];
    // The gate Fork Run approval added: the Run builds code from a fork
    // (a fork's pull request, or a commit no branch or tag names), started
    // by a webhook or by an app. `fork_author` is whoever started it.
    case "fork_approval":
      return [
        g.fork_author
          ? [{ text: "code from a fork, started by " }, { text: g.fork_author, role: "val" }]
          : [{ text: "code from a fork" }],
      ];
    case "plugin":
      return [[{ text: "waiting for " }, g.plugin ? { text: g.plugin.name, role: "val" } : { text: "its plugin" }]];
    case "timer":
      return [[{ text: "waiting for its timer" }]];
    case "external":
      return [[{ text: "waiting for an external release" }]];
    default:
      return [[{ text: "waiting for a decision" }]];
  }
}

/** One Run of the inbox and its waiting gates, in list order. */
export type InboxRun<T extends WaitingGateRowLike> = {
  run: T;
  gates: T[];
  /** The oldest wait's start: how long the Run has waited. */
  since: number;
};

/** The waiting gates grouped by Run. The server lists the newest wait first,
 *  so a Run takes the place of its newest gate. */
export function groupWaitingByRun<T extends WaitingGateRowLike>(gates: readonly T[]): InboxRun<T>[] {
  const byRun = new Map<string, T[]>();
  for (const g of gates) {
    const list = byRun.get(g.run_id);
    if (list) list.push(g);
    else byRun.set(g.run_id, [g]);
  }
  return [...byRun.values()].map((gs) => ({
    run: gs[0]!,
    gates: gs,
    since: Math.min(...gs.map((g) => g.reached_at)),
  }));
}

/** A listed gate's identity, the same across polls. */
export function listedGateKey(g: { run_id: string; step: string; attempt: string }): string {
  return `${g.run_id}/${g.step}/${g.attempt}`;
}

/** The keys of `next` that `previous` did not hold: the rows that arrived
 *  since the last poll. Nothing has arrived on the first load. */
export function arrivedKeys(previous: ReadonlySet<string> | null, next: readonly string[]): Set<string> {
  if (!previous) return new Set();
  return new Set(next.filter((k) => !previous.has(k)));
}

/** Which agent acted for the person, from the DelegationTrail. */
export type Delegation =
  | { through: "plugin"; name: string }
  | { through: "removed plugin"; installation: string }
  | { through: "oauth"; client: string | null }
  | { through: "token" | "agent token"; name: string };

export function delegation(via: DelegationTrailLike | null | undefined): Delegation | null {
  if (!via) return null;
  if (via.plugin_installation) {
    return via.plugin_name
      ? { through: "plugin", name: via.plugin_name }
      : { through: "removed plugin", installation: via.plugin_installation };
  }
  if (via.token_kind === "oauth") return { through: "oauth", client: via.oauth_client ?? null };
  return { through: via.token_kind === "agent" ? "agent token" : "token", name: via.token_name || via.token_id };
}

/** "for <person> through <plugin>" and its kin. */
export function agentForSegments(by: string | null | undefined, via: DelegationTrailLike): Segment[] {
  const who: Segment = { text: by || "an unknown person", role: "who" };
  const d = delegation(via)!;
  switch (d.through) {
    case "plugin":
      return [{ text: "for " }, who, { text: " through " }, { text: d.name, role: "mono" }];
    case "removed plugin":
      return [
        { text: "for " },
        who,
        { text: " through a plugin since removed " },
        { text: `(${d.installation})`, role: "id" },
      ];
    case "oauth":
      return d.client
        ? [{ text: "for " }, who, { text: " through the app " }, { text: d.client, role: "mono" }]
        : [{ text: "for " }, who, { text: " through an app's token" }];
    case "token":
      return [{ text: "for " }, who, { text: " with the API token " }, { text: d.name, role: "mono" }];
    case "agent token":
      return [{ text: "for " }, who, { text: " with an agent's API token " }, { text: d.name, role: "mono" }];
  }
}

/** Who said no to a gate: a person (`a.kim`), an agent acting for one
 *  (`an agent for a.kim through deploy-guard`), or an external gate's token
 *  (`by` `external:<step>`: `an external check`). */
export function rejecterSegments(by: string | null | undefined, via: DelegationTrailLike | null | undefined): Segment[] {
  if (by?.startsWith("external:")) return [{ text: "an external check" }];
  if (via) return [{ text: "an agent " }, ...agentForSegments(by, via)];
  return [{ text: by || "an unknown person", role: "who" }];
}

/** A failed gate's outcome line: "Expired", "Rejected by <person>", or
 *  "Rejected by an agent for <person> through <plugin>". The view puts an
 *  `agent` chip in front of the last. */
export function failedOutcomeSegments(r: Pick<FailedGateRowLike, "outcome" | "by" | "via">): Segment[] {
  if (r.outcome === "expired") return [{ text: "Expired" }];
  if (!r.via) return [{ text: "Rejected by " }, { text: r.by || "an unknown person", role: "who" }];
  return [{ text: "Rejected by an agent " }, ...agentForSegments(r.by, r.via)];
}

/** The waiting list's totals. */
export type WaitingTotalsLike = {
  total: number;
  truncated?: boolean;
};

/** The quiet line under the waiting gates when the server cut the list at
 *  the most it reads in one request; null when it did not. */
export function waitingCutText(t: WaitingTotalsLike): string | null {
  if (!t.truncated) return null;
  return `Showing the newest ${t.total}. Older ones are on their Runs' pages.`;
}

/** The line at the foot of the inbox: "3 gates rejected or expired in the
 *  last 7 days, one of them by an agent for <person> through <plugin>". */
export function failedSummarySegments(t: FailedTotalsLike): Segment[] {
  const n = t.total;
  const a = t.agent_total;
  const count = `${n}${t.truncated ? "+" : ""} ${n === 1 ? "gate" : "gates"} rejected or expired`;
  const out: Segment[] = [{ text: count, role: "n" }, { text: ` ${FAILED_WINDOW_TEXT}` }];
  const latest = t.latest_agent?.via ? t.latest_agent : null;
  if (a === 0) return out;
  if (!latest) {
    return [...out, { text: a === 1 ? (n === 1 ? ", by an agent" : ", one of them by an agent") : `, ${a} of them by agents` }];
  }
  const agentFor = agentForSegments(latest.by, latest.via!);
  if (a === 1) {
    return [...out, { text: n === 1 ? ", by an agent " : ", one of them by an agent " }, ...agentFor];
  }
  return [...out, { text: `, ${a} of them by agents, the latest ` }, ...agentFor];
}
