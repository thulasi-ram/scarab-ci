// Copy derivations for the rerun/retry CONFIRM dialog (git-bug 4afaa3e): the
// affordance names the WHOLE cascade before the click lands, from the engine's
// own plan — never a client-side DAG estimate that could drift.
//
// Everything here is a pure function over the plan (no DOM), per the no-DOM
// vitest tier. Design rules baked in:
// - Smart never means mysterious — the common case is ONE sentence,
//   the long/widened case an explicit grouped list.
// - Amendment F4: a gate member "pauses for approval" — the copy never claims
//   a gate will run.
// - Amendment F9: retention is named GENERICALLY ("past retention"), never a
//   day count — the flat configured number is not the number that expired a
//   profiled run's packs, and a wrong number is worse than none.
// - Honesty note (design §2): the set is the MAXIMAL scope; skip-if-unchanged
//   may skip a re-armed descendant, so the footnote says so.

import {
  isWidened,
  nameList,
  type PlannedStepInfo,
  type RerunPlan,
} from "./snapshot-retention";

/** Which button opened the dialog. Retry stays in the current version
 * (another attempt, no fork); rerun forks a new one. Ask anyway is a rerun
 * of a manual gate its `skip_when` skipped, without the condition, so a
 * person decides. */
export type ConfirmKind = "rerun" | "retry" | "ask_anyway";

/** The plan's step list, tolerant of a fixture/mock that predates `steps[]`. */
function stepsOf(plan: RerunPlan): PlannedStepInfo[] {
  return plan.steps ?? [];
}

/** The plan as the given button would run it. The server previews a rerun: in
 * a run of fork code a rerun puts the released Fork Run approval gate back in
 * front of the step (members with reason `fork_run_approval`). A retry stays
 * in the current version and leaves them out, so they are dropped here. */
export function planForKind(plan: RerunPlan, kind: ConfirmKind): RerunPlan {
  if (kind !== "retry") return plan;
  const fork = new Set(
    stepsOf(plan)
      .filter((s) => s.reason === "fork_run_approval")
      .map((s) => s.step),
  );
  if (fork.size === 0) return plan;
  const keep = (id: string) => !fork.has(id);
  const startsFrom = plan.starts_from.filter(keep);
  return {
    ...plan,
    invalidated: plan.invalidated.filter(keep),
    starts_from: startsFrom.length > 0 ? startsFrom : [plan.target],
    steps: plan.steps?.filter((s) => keep(s.step)),
  };
}

/** Above this many steps the one-sentence form gives way to the grouped list
 * (design §3); any widening forces the list too — regeneration deserves rows. */
export const LIST_THRESHOLD = 4;

/** The dialog's headline: what is being asked. */
export function confirmHeadline(kind: ConfirmKind, target: string): string {
  if (kind === "ask_anyway") return `Ask a person to decide ${target}?`;
  return kind === "retry" ? `Retry ${target}?` : `Rerun from ${target}?`;
}

/** The widened warning line under the headline, or null. Generic retention
 * wording (amendment F9): no day count, ever. */
export function confirmWarning(plan: RerunPlan | null | undefined): string | null {
  if (!plan || !isWidened(plan)) return null;
  return `Inputs past retention — this re-runs from ${nameList(plan.starts_from)}.`;
}

/** The one-sentence common case (the ticket's literal form):
 *  - "This re-runs `push`."
 *  - "This re-runs `push`, which also re-runs `deploy-staging`."
 *  - widened: "This re-runs from `clone`, which also re-runs `build` and `test`."
 *  - retry: "This retries `push` — another attempt in this version." (+cascade)
 */
export function confirmSentence(plan: RerunPlan, kind: ConfirmKind): string {
  const widened = isWidened(plan);
  const roots = widened ? plan.starts_from : [plan.target];
  // Gates never join the "re-runs" claim (amendment F4): the run PAUSES at a
  // gate, and saying it re-runs would contradict the gate note right below.
  const gates = new Set(stepsOf(plan).filter((s) => s.is_gate).map((s) => s.step));
  const others = plan.invalidated.filter((s) => !roots.includes(s) && !gates.has(s));
  const also = others.length > 0 ? `, which also re-runs ${nameList(others)}` : "";
  if (kind === "retry") {
    return `This retries ${plan.target} — another attempt in this version${
      also ? ` —${also.slice(1)}` : ""
    }.`;
  }
  if (kind === "ask_anyway") {
    const back = others.length > 0 ? ` ${nameList(others)} come${others.length === 1 ? "s" : ""} back after it.` : "";
    return `This re-arms ${plan.target} without its skip_when, so a person approves or rejects it.${back}`;
  }
  if (widened) return `This re-runs from ${nameList(roots)}${also}.`;
  return `This re-runs ${plan.target}${also}.`;
}

/** The gate disclosure (amendment F4): "Pauses for approval at `X`." for every
 * in-set gate — the plan never claims a gate will run. Null when none. */
export function gateNote(plan: RerunPlan | null | undefined): string | null {
  if (!plan) return null;
  const gates = stepsOf(plan)
    .filter((s) => s.is_gate)
    .map((s) => s.step);
  if (gates.length === 0) return null;
  return `Pauses for approval at ${nameList(gates)}.`;
}

/** Long cascades and any widening render the grouped list instead of (well,
 * under) the sentence. */
export function useExpandedList(plan: RerunPlan | null | undefined): boolean {
  if (!plan) return false;
  return isWidened(plan) || plan.invalidated.length > LIST_THRESHOLD;
}

/** One row of the expanded list. */
export type PlanRow = { step: string; note: string };
/** One group of the expanded list. */
export type PlanGroup = { title: string; rows: PlanRow[] };

/** Per-row note, from the engine's reason + attribution. Generic retention
 * wording only (amendment F9); gates append their pause (amendment F4). */
function rowNote(s: PlannedStepInfo, kind: ConfirmKind): string {
  let note: string;
  switch (s.reason) {
    case "target":
      note =
        kind === "retry"
          ? "the step you are retrying"
          : kind === "ask_anyway"
            ? "the gate a person decides"
            : "the step you picked";
      break;
    case "regenerate":
      note = s.because_of
        ? `inputs past retention · regenerates data for ${s.because_of}`
        : "inputs past retention";
      break;
    case "regenerate_cascade":
      note = s.because_of ? `re-runs because ${s.because_of} re-runs` : "re-runs to regenerate";
      break;
    case "fork_run_approval":
      // A gate here asks again in the new version: the Fork Run approval
      // gate, and any other gate on the path (an Environment's approvers, a
      // plugin gate).
      note = s.is_gate
        ? "asks again in the new version"
        : "between the Fork Run approval gate and the step you picked";
      break;
    default:
      note = s.because_of ? `depends on ${s.because_of}` : "downstream of the target";
  }
  if (s.is_gate) note += " · pauses for approval";
  return note;
}

/** The grouped, execution-ordered list: the Fork Run approval gate and the
 * steps behind it first (a rerun in a run of fork code), then expired
 * regeneration (when any), then the rerun the user actually asked for. */
export function planGroups(plan: RerunPlan, kind: ConfirmKind): PlanGroup[] {
  const steps = stepsOf(plan);
  const fork = steps.filter((s) => s.reason === "fork_run_approval");
  const regen = steps.filter(
    (s) => s.reason === "regenerate" || s.reason === "regenerate_cascade",
  );
  const asked = steps.filter((s) => s.reason === "target" || s.reason === "cascade");
  const groups: PlanGroup[] = [];
  if (fork.length > 0) {
    groups.push({
      title: `Waits for Fork Run approval again (${fork.length})`,
      rows: fork.map((s) => ({ step: s.step, note: rowNote(s, kind) })),
    });
  }
  if (regen.length > 0) {
    groups.push({
      title: `Regenerating expired inputs (${regen.length})`,
      rows: regen.map((s) => ({ step: s.step, note: rowNote(s, kind) })),
    });
  }
  const what = kind === "ask_anyway" ? "the gate and the steps after it" : `the ${kind} you asked for`;
  groups.push({
    title:
      regen.length > 0 || fork.length > 0
        ? `Then ${what} (${asked.length})`
        : `${what[0].toUpperCase()}${what.slice(1)} (${asked.length})`,
    rows: asked.map((s) => ({ step: s.step, note: rowNote(s, kind) })),
  });
  return groups;
}

/** The confirm button: the last thing under the cursor names the blast radius.
 * A missing plan (fetch failed) still allows confirm — disclosure must never
 * become prevention — but then the button claims no count. */
export function confirmLabel(plan: RerunPlan | null | undefined, kind: ConfirmKind): string {
  if (kind === "ask_anyway") return "Ask anyway";
  const verb = kind === "retry" ? "Retry" : "Rerun";
  if (!plan) return verb;
  const n = plan.invalidated.length;
  return `${verb} ${n} step${n === 1 ? "" : "s"}`;
}

/** The footnote: maximal-scope honesty (skip-if-unchanged may skip), plus the
 * version framing (rerun forks, retry does not). */
export function confirmFootnote(plan: RerunPlan, kind: ConfirmKind): string {
  const n = plan.invalidated.length;
  // Ask anyway is a rerun: a new version, and a settled run goes back to
  // running, so its commit status goes back to pending.
  if (kind === "ask_anyway") {
    const fork = stepsOf(plan).some((s) => s.reason === "fork_run_approval")
      ? " In a run of a pull request from a fork it asks for the Fork Run approval again."
      : "";
    return `Opens a new version and reopens the run, so its commit status goes back to pending.${fork}`;
  }
  const where = kind === "retry" ? "in this version" : "in a new version";
  return `Up to ${n} step${n === 1 ? "" : "s"} re-run ${where}. Steps whose inputs are unchanged are skipped.`;
}

/** The TOCTOU disclosure (design §5): the POST returns the EXECUTED plan; when
 * it is wider than the preview the user confirmed (a snapshot expired between
 * preview and click), say so — after the fact, but out loud. Null when nothing
 * diverged, or when there was no preview to diverge from. */
export function planDivergence(
  preview: RerunPlan | null | undefined,
  executed: RerunPlan | null | undefined,
  kind: ConfirmKind,
): string | null {
  if (!preview || !executed) return null;
  const promised = new Set(preview.invalidated);
  const extra = (executed.invalidated ?? []).filter((s) => !promised.has(s));
  if (extra.length === 0) return null;
  const verb = kind === "retry" ? "retry" : kind === "ask_anyway" ? "Ask anyway" : "rerun";
  return `The ${verb} widened while you confirmed: ${nameList(extra)} also re-run${
    extra.length === 1 ? "s" : ""
  }.`;
}

/** The `code` of the 409 a Rerun, a Retry, Ask anyway or the rerun preview
 * answers for a run whose file input has expired: a Rerun never takes a new
 * file, so only a new run can. */
export const RERUN_FILE_EXPIRED = "file_expired";

/** Whether a refused rerun request (`RunActionError`) was refused because the
 * run's file has expired. */
export function isFileExpired(e: unknown): boolean {
  return !!e && typeof e === "object" && (e as { code?: unknown }).code === RERUN_FILE_EXPIRED;
}

/** The `code` of the 409 they answer when a step that would run again uses a
 * secret input whose value was deleted. */
export const RERUN_SECRET_EXPIRED = "secret_expired";

/** Whether a refused rerun request (`RunActionError`) was refused because a
 * secret of the run was deleted. */
export function isSecretExpired(e: unknown): boolean {
  return !!e && typeof e === "object" && (e as { code?: unknown }).code === RERUN_SECRET_EXPIRED;
}

/** What the confirm dialog says in place of the plan then, naming the
 * deleted secret inputs when they are known. */
export function secretExpiredText(names: readonly string[]): string {
  const what =
    names.length === 0
      ? "A secret this run was started with was deleted"
      : names.length === 1
        ? `The secret given for ${names[0]} was deleted`
        : `The secrets given for ${nameList([...names])} were deleted`;
  return `${what}, so this step can't run again. Start a new run and enter ${names.length > 1 ? "them" : "it"} again.`;
}

/** The `code` of a refused rerun, retry or ask anyway whose tag no longer
 * holds (412): the run was changed since the page read it. The server's
 * answer is text, so the API client sets the code. */
export const RUN_CHANGED = "run_changed";

/** What the page says when a rerun, a retry or ask anyway is refused because
 * the run was changed since the dialog opened: by someone else, or by this
 * same request, whose first answer was lost. */
export const RUN_CHANGED_NOTE =
  "The run was changed since you opened this (a rerun, a retry, a cancel or another change). " +
  "Look at it as it is now, then ask again if it still needs it.";

/** Whether a refused rerun request (`RunActionError`) was refused because the
 * run was changed since it was read. */
export function isRunChanged(e: unknown): boolean {
  return !!e && typeof e === "object" && (e as { code?: unknown }).code === RUN_CHANGED;
}

/** What the confirm dialog says in place of the plan when the run's file has
 * expired, naming the run's file inputs when they are known. */
export function fileExpiredText(files: readonly { name: string; filename: string }[]): string {
  const tail = "so this run can't be rerun. Start a new run and upload the file again.";
  if (files.length === 0) return `The run's file has expired, ${tail}`;
  if (files.length === 1) return `The file in ${files[0]!.name} (${files[0]!.filename}) has expired, ${tail}`;
  const names = files.map((f) => `${f.name} (${f.filename})`).join(", ");
  return `The files in ${names} have expired, so this run can't be rerun. Start a new run and upload the files again.`;
}
