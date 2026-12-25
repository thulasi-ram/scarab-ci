// Takes: the run-level version view, derived ENTIRELY client-side
// from the event log — no take is stored anywhere. A Take is the span of a
// run between two human interventions (`RunRerunRequested` events); Take N's
// view is a pure replay of the log up to its closing boundary, so a closed
// Take shows the run exactly as it stood the instant Rerun was pressed
// (snapshot-at-boundary). An attempt that straddles a boundary — started in
// Take N, still in flight when Rerun was pressed — shows as `superseded` when
// that Rerun re-armed its step (it was cut short), else as `running`.
import type { RunEvent, Artifact } from "./api/client";
import { eventStatus } from "./events";
import { relTime } from "./fmt";
import { isAllowedFailure } from "./run-page";

/** The tag + payload of a structured event, or null for unit variants. */
function kindOf(e: RunEvent): { tag: string; v: Record<string, unknown> } | null {
  if (typeof e.kind === "string") return null;
  const tag = Object.keys(e.kind)[0];
  return { tag, v: e.kind[tag] ?? {} };
}

export type Take = {
  /** 1-based take number. */
  n: number;
  /** Exclusive end index into the event array: the boundary event that CLOSED
   * this take, or events.length for the latest (open) take. */
  endIdx: number;
  /** The step whose rerun closed this take (null for the latest take). */
  closedByTarget: string | null;
  /** Who pressed the rerun that closed this take (null = unknown/latest). */
  closedBy: string | null;
  /** Timestamp of the closing boundary, or null for the latest take. */
  closedAt: number | null;
};

/** Split the event log at its `RunRerunRequested` boundaries. Always returns
 * at least one take (the whole log). Take N ends where rerun N happens. */
export function deriveTakes(events: RunEvent[]): Take[] {
  const takes: Take[] = [];
  events.forEach((e, i) => {
    const k = kindOf(e);
    if (k?.tag === "RunRerunRequested") {
      takes.push({
        n: takes.length + 1,
        endIdx: i,
        closedByTarget: (k.v.target as string) ?? null,
        closedBy: (k.v.by as string) ?? null,
        closedAt: e.at,
      });
    }
  });
  takes.push({
    n: takes.length + 1,
    endIdx: events.length,
    closedByTarget: null,
    closedBy: null,
    closedAt: null,
  });
  return takes;
}

export type TakeView = {
  /** Per-step status as of the boundary instant — replayed cumulatively from
   * run birth, so a step NOT re-run in this Take keeps its carried-forward
   * verdict (steps absent = never seen). */
  status: Record<string, string>;
  /** Per-step latest attempt id **within this Take's window** — the evidence
   * frontier the attempt-scoped reads (`?attempt=`) are keyed with. Absent for a
   * step not re-armed in this Take. */
  frontier: Record<string, string>;
  /** Per-step attempt COUNT **within this Take's window** (drives the ×N badge).
   * 0 for a step carried forward untouched (a partial rerun left it alone). */
  attempts: Record<string, number>;
  /** Per-step attempt ids started **within this Take's window**, in order — the
   * exact set the tries strip renders (so a carried-forward step shows none,
   * and a re-run step shows only THIS Take's tries, numbered per-Take). */
  windowAttempts: Record<string, string[]>;
  /** Per-step latest attempt id started at any point up to this Take's
   * boundary, earlier Takes included: what existed as of then. A step this
   * Take reused keeps the attempt an earlier Take ran. */
  asOf: Record<string, string>;
  /** Per-step: up to this Take's boundary, the step's last status change was
   * a failure that does not fail the Run: the exit code its author allowed
   * (`AttemptFinished.allowed_failure`, then its transition), or any failure
   * of a step that counts toward a Check lane. Any later status change of the
   * step drops the mark, as the server does. Absent: not allowed. */
  allowed: Record<string, boolean>;
};

/** Replay the event log up to `take`'s boundary. Pure function of the log —
 * the same replay the durable engine could do, done in the browser. `inLane`:
 * the ids of the steps that count toward a Check lane (the log does not name
 * a step's lane). */
export function replayTake(
  events: RunEvent[],
  takes: Take[],
  take: Take,
  inLane: ReadonlySet<string> = new Set(),
): TakeView {
  const status: Record<string, string> = {};
  const frontier: Record<string, string> = {};
  const attempts: Record<string, number> = {};
  const windowAttempts: Record<string, string[]> = {};
  const asOf: Record<string, string> = {};
  const allowed: Record<string, boolean> = {};
  // An allowed `AttemptFinished` whose transition has not been read yet: the
  // engine journals the two together, the attempt first.
  const allowedNext: Record<string, boolean> = {};
  const inFlight = new Map<string, string>(); // step -> attempt currently running

  // This Take's window opens at the previous Take's closing boundary (0 for
  // Take 1). Status replays cumulatively from birth (a step untouched by this
  // Take keeps its carried verdict), but attempts/frontier are scoped to the
  // window — so the latest Take reads THIS Take's tries, not every Take's summed
  // (the pre-2026-07-22 bug counted from index 0 for every Take).
  const startIdx = take.n > 1 ? (takes[take.n - 2]?.endIdx ?? 0) : 0;

  for (let i = 0; i < take.endIdx; i++) {
    const k = kindOf(events[i]);
    if (!k) continue;
    const step = (k.v.step as string) ?? null;
    const inWindow = i >= startIdx;
    switch (k.tag) {
      case "StepTransitioned":
        if (step) {
          status[step] = eventStatus(k.v.to);
          if ((allowedNext[step] || inLane.has(step)) && status[step] === "failed") allowed[step] = true;
          else delete allowed[step];
          delete allowedNext[step];
        }
        break;
      case "AttemptStarted":
        if (step) {
          const attempt = String(k.v.attempt ?? "");
          if (inWindow) {
            frontier[step] = attempt;
            attempts[step] = (attempts[step] ?? 0) + 1;
            (windowAttempts[step] ??= []).push(attempt);
          }
          asOf[step] = attempt;
          delete allowed[step];
          delete allowedNext[step];
          inFlight.set(step, attempt);
          // Admission's ready→running claim is not a logged transition — the
          // attempt start IS the "running" fact; the verdict arrives as a
          // later StepTransitioned.
          status[step] = "running";
        }
        break;
      case "AttemptFinished":
        if (step) {
          inFlight.delete(step);
          if (k.v.allowed_failure === true) allowedNext[step] = true;
          else delete allowedNext[step];
        }
        break;
    }
  }

  // Closed take: the boundary event that closed it (a RunRerunRequested) re-arms
  // some steps for the NEXT take. From THIS take's snapshot: a re-armed step that
  // was still in flight was cut short → `superseded`; a re-armed step that never
  // ran in this window (and carries no succeeded/failed verdict) simply never ran
  // → `not_run`; a re-armed step it DID run keeps its verdict. An in-flight step
  // NOT re-armed genuinely straddles the boundary and stays `running`. On
  // pre-amendment logs (no `invalidated`/`target`) skip this → today's behavior.
  if (take.endIdx < events.length) {
    const bk = kindOf(events[take.endIdx]);
    const target = bk?.v.target as string | undefined;
    const invalidated = bk?.v.invalidated as string[] | undefined;
    if (typeof target === "string" && Array.isArray(invalidated)) {
      const rearmed = new Set<string>([target, ...invalidated]);
      for (const step of rearmed) {
        if (inFlight.has(step)) status[step] = "superseded";
        else if ((attempts[step] ?? 0) === 0 && !["succeeded", "failed"].includes(status[step] ?? ""))
          status[step] = "not_run";
        // else: keep the step's carried verdict.
      }
    }
  }

  return { status, frontier, attempts, windowAttempts, asOf, allowed };
}

/** The "of-record" attempt id for a step from its ordered attempt list: the one
 * whose Outputs/Artifacts a consumer should see. Prefers the LAST succeeded
 * attempt; failing that, the last attempt with a real verdict (not superseded /
 * running / cancelled); null when nothing is worth showing of-record. */
export function ofRecordAttemptId(
  list: { id: string; outcome: string; failed: boolean }[],
): string | null {
  for (let i = list.length - 1; i >= 0; i--) {
    if (list[i].outcome === "succeeded") return list[i].id;
  }
  for (let i = list.length - 1; i >= 0; i--) {
    const a = list[i];
    if (!a.failed && !["superseded", "running", "cancelled"].includes(a.outcome)) return a.id;
  }
  return null;
}

/** Why one try (Attempt) of a step exists:
 * - `initial`      — the step's first-ever execution.
 * - `auto-retry`   — the engine retrying a not-yet-succeeded step within its
 *                    retry budget; same version, no fork.
 * - `manual-retry` — a human pressed Retry on this step (`StepRetryRequested`):
 *                    another try in the same version. `by` names who.
 * - `rerun`        — a human reran THIS step (it was the rerun target): a new
 *                    version. `by` names who.
 * - `cascade`      — a human reran or retried an UPSTREAM step and this one was
 *                    re-armed with it. `upstream` names that step and `via`
 *                    says which action it was.
 * A control-plane re-adoption is not a cause: it is the same try, so it stays
 * a marker (`readopted` below). Everything is read off the event log; nothing
 * is stored. */
export type AttemptCauseKind = "initial" | "auto-retry" | "manual-retry" | "rerun" | "cascade";

export type AttemptCause = {
  kind: AttemptCauseKind;
  /** Who pressed Retry or Rerun (`manual-retry`, `rerun`, `cascade`); null
   * when the server recorded no actor (auth off). */
  by?: string | null;
  /** `cascade` only: the step the human acted on. */
  upstream?: string;
  /** `cascade` only: whether that action was a rerun or a retry. */
  via?: "rerun" | "retry";
};

/** Attempt-grain derivations for one step, all from the event log:
 * - `causes`     — per-attempt cause (above).
 * - `readopted`  — attempts a resumed control plane re-adopted (a visibility
 *                  marker, never a new execution).
 * - `superseded` — attempts CUT SHORT while running by a rerun of an ancestor
 *                  (started, never finished, then the step was re-armed by a
 *                  later RunRerunRequested). Distinct from failed/cancelled.
 * - `shadowed`   — succeeded attempts that are no longer the of-record latest
 *                  (a newer successful attempt replaced their role).
 * NOTE: the backend's `AttemptDto.outcome` is now authoritative for
 * running/succeeded/failed/superseded (the fan reads it directly); this
 * derivation stays as the fallback for older events/servers, and `shadowed`
 * (an of-record view over successes) remains client-derived here. */
export function attemptCauses(
  events: RunEvent[],
  step: string,
): {
  causes: Record<string, AttemptCause>;
  readopted: Set<string>;
  superseded: Set<string>;
  shadowed: Set<string>;
} {
  const causes: Record<string, AttemptCause> = {};
  const readopted = new Set<string>();
  const superseded = new Set<string>();
  const shadowed = new Set<string>();

  const started: string[] = []; // attempt ids of this step, in order
  const finished = new Set<string>(); // ids that got an AttemptFinished
  const succeeded: string[] = []; // ids that finished WITHOUT a failure, in order

  // A human rerun or retry naming this step arms the NEXT attempt of it: as a
  // `rerun` / `manual-retry` when this step IS the target, else as a `cascade`
  // (re-armed through `invalidated`). An attempt that starts with nothing armed
  // is the engine's own automatic retry.
  let armedBy: AttemptCause | null = null;
  let seen = 0;
  for (const e of events) {
    const k = kindOf(e);
    if (!k) continue;
    // A rerun (new version) OR a retry (same version) both re-arm the target
    // and its dependent cascade. Either way, an attempt still in flight is cut
    // short, so it is superseded.
    if (k.tag === "RunRerunRequested" || k.tag === "StepRetryRequested") {
      const invalidated = (k.v.invalidated as string[]) ?? [];
      const target = k.v.target as string;
      const by = (k.v.by as string | null | undefined) ?? null;
      const via = k.tag === "StepRetryRequested" ? "retry" : "rerun";
      if (target === step) armedBy = { kind: via === "retry" ? "manual-retry" : "rerun", by };
      else if (invalidated.includes(step)) armedBy = { kind: "cascade", by, upstream: target, via };
      else continue;
      for (const id of started) if (!finished.has(id)) superseded.add(id);
      continue;
    }
    if ((k.v.step as string) !== step) continue;
    if (k.tag === "AttemptStarted") {
      const id = String(k.v.attempt ?? "");
      seen += 1;
      causes[id] = seen === 1 ? { kind: "initial" } : (armedBy ?? { kind: "auto-retry" });
      armedBy = null;
      started.push(id);
    } else if (k.tag === "AttemptFinished") {
      const id = String(k.v.attempt ?? "");
      finished.add(id);
      const failure = k.v.failure;
      if (failure === null || failure === undefined) succeeded.push(id);
    } else if (k.tag === "AttemptReadopted") {
      readopted.add(String(k.v.attempt ?? ""));
    }
  }

  // Of-record = the latest successful attempt; earlier successes are shadowed.
  for (let i = 0; i < succeeded.length - 1; i++) shadowed.add(succeeded[i]);

  return { causes, readopted, superseded, shadowed };
}

/** Where one attempt sits: the version (Take) it started in and its 1-based
 * try number within that version. */
export type AttemptPlace = { take: number; try: number };

/** Every attempt's version and try number, keyed `step -> attempt -> place`.
 * Tries are counted within a version, the same windows `replayTake` uses: a
 * version opens at the previous `RunRerunRequested`, and an `AttemptStarted`
 * at or after it belongs to that version. A manual retry stays in the current
 * version, so it only advances the try count. */
export function attemptPlaces(events: RunEvent[]): Record<string, Record<string, AttemptPlace>> {
  const out: Record<string, Record<string, AttemptPlace>> = {};
  const counts: Record<string, number> = {}; // per step, within the current take
  let take = 1;
  for (const e of events) {
    const k = kindOf(e);
    if (!k) continue;
    if (k.tag === "RunRerunRequested") {
      take += 1;
      for (const s of Object.keys(counts)) counts[s] = 0;
      continue;
    }
    if (k.tag !== "AttemptStarted") continue;
    const step = k.v.step as string | undefined;
    if (!step) continue;
    const id = String(k.v.attempt ?? "");
    counts[step] = (counts[step] ?? 0) + 1;
    (out[step] ??= {})[id] = { take, try: counts[step] };
  }
  return out;
}

/** An attempt named the way the run page counts tries: "plan · try 2" when it
 * belongs to the version in view, "plan · version 1 · try 2" when it belongs
 * to another one. Falls back to the raw id when the event log does not know
 * the attempt (an old run, or a log still loading). `viewedTake` null = no
 * version context, so the version is always named. `name` replaces the step
 * id in the label ("plan · acme-production · aws-cluster · try 2"). */
export function tryLabel(
  places: Record<string, Record<string, AttemptPlace>>,
  step: string,
  attempt: string,
  viewedTake: number | null,
  name: string = step,
): string {
  const p = places[step]?.[attempt];
  if (!p) return `${name} · ${attempt}`;
  if (viewedTake !== null && p.take === viewedTake) return `${name} · try ${p.try}`;
  return `${name} · version ${p.take} · try ${p.try}`;
}

/** The of-record attempt of a step that did not run in the version in view
 * (carried forward from an earlier one): the latest of-record attempt among
 * those started in EARLIER versions. Attempts from later versions never count,
 * so an older version's view does not borrow a newer version's outputs. Null
 * when no earlier attempt is of record. */
export function carriedOfRecord<A extends { id: string; outcome: string; failed: boolean }>(
  list: A[],
  places: Record<string, AttemptPlace> | undefined,
  viewedTake: number,
): { id: string; take: number; try: number } | null {
  if (!places) return null;
  const earlier = list.filter((a) => {
    const p = places[a.id];
    return p !== undefined && p.take < viewedTake;
  });
  const id = ofRecordAttemptId(earlier);
  if (!id) return null;
  const p = places[id]!;
  return { id, take: p.take, try: p.try };
}

/** The try a step that the version in view REUSED was carried forward from
 * (`carriedOfRecord`). Only a reused step has one: a step with a verdict
 * carried forward and no tries in this version. A step with no tries that is
 * still pending (a rerun re-armed it and it has not started) or that did not
 * run has nothing of record, even when an earlier version ran it. */
export function reusedOfRecord<A extends { id: string; outcome: string; failed: boolean }>(o: {
  reused: boolean;
  list: A[];
  places: Record<string, AttemptPlace> | undefined;
  viewedTake: number | null;
}): { id: string; take: number; try: number } | null {
  if (!o.reused || o.viewedTake === null) return null;
  return carriedOfRecord(o.list, o.places, o.viewedTake);
}

/** The Artifacts header count. A file published by several tries has one copy
 * per try, so the header counts distinct names and adds the copies only when
 * there are more of them: "3 files", "3 files · 5 copies". */
export function artifactCount(rows: { name: string }[]): string {
  const files = new Set(rows.map((r) => r.name)).size;
  const label = `${files} ${files === 1 ? "file" : "files"}`;
  return rows.length > files ? `${label} · ${rows.length} copies` : label;
}

/** Numeric part of an attempt id (`a3` → 3) for as-of-boundary comparisons. */
export const attemptN = (id: string): number => parseInt(id.replace(/^a/, ""), 10) || 0;

/** Per-step wall-clock from the event log: first AttemptStarted → last
 * AttemptFinished. When `windowAttempts` (the selected Take's per-step attempt
 * windows) is given, only THIS take's attempts count — a step's duration is the
 * current take's wall-clock, not summed across takes (a rerun must not keep
 * growing the displayed step time). Extracted from RunDetail. */
export function stepTiming(
  events: RunEvent[],
  windowAttempts: Record<string, string[]> | null,
): Record<string, { start?: number; end?: number }> {
  const m: Record<string, { start?: number; end?: number }> = {};
  for (const e of events) {
    const k = kindOf(e);
    if (!k) continue;
    const step = (k.v.step as string | undefined) ?? undefined;
    if (!step) continue;
    // Restrict to the selected take's attempts: skip an AttemptStarted/
    // AttemptFinished whose attempt belongs to another take.
    const attempt = (k.v.attempt as string | undefined) ?? undefined;
    if (windowAttempts && attempt !== undefined) {
      const win = windowAttempts[step];
      if (win && !win.includes(attempt)) continue;
    }
    const t = (m[step] ??= {});
    if (k.tag === "AttemptStarted" && (t.start === undefined || e.at < t.start)) t.start = e.at;
    if (k.tag === "AttemptFinished" && (t.end === undefined || e.at > t.end)) t.end = e.at;
  }
  return m;
}

/** Artifact versions visible in a view: on the latest view (`tv` null) all of
 * them, server flags intact. While time-traveling, only versions from attempts
 * that existed as of the boundary, a step's earlier versions included (a step
 * the version reused keeps its files) — and of-record is recomputed within that
 * horizon (the server's flag is latest-global). Extracted from RunDetail. */
export function visibleArtifacts(all: Artifact[], tv: TakeView | null): Artifact[] {
  if (!tv) return all;
  const rows = all.filter((a) => {
    if (!a.step) return true; // a row from before artifacts carried provenance
    const last = tv.asOf[a.step];
    return last !== undefined && attemptN(a.attempt) <= attemptN(last);
  });
  const ofRecord = new Map<string, number>();
  rows.forEach((a, i) => {
    if (a.succeeded) ofRecord.set(a.name, i);
  });
  return rows.map((a, i) => ({ ...a, of_record: ofRecord.get(a.name) === i }));
}

// --- Version rows: the run history is a row per Rerun,
// never surfacing "Take"/"attempt". Take 1 is the "original run"; every later
// Take is named by the Rerun that OPENED it — the previous Take's closing
// target and time. Extracted from RunDetail. ---

/** The step whose rerun OPENED take `t` (null for the original run). */
export const openedBy = (takes: Take[], t: Take): string | null =>
  t.n <= 1 ? null : (takes[t.n - 2]?.closedByTarget ?? null);

/** Primary row copy: "original run" / "you reran <step>". */
export const rowLabel = (takes: Take[], t: Take): string => {
  const by = openedBy(takes, t);
  return by ? `you reran ${by}` : "original run";
};

/** When take `t` opened: the run's start for take 1, else the opening rerun. */
export const rowTime = (takes: Take[], t: Take, startedAt: number | null): number | null =>
  t.n <= 1 ? startedAt : (takes[t.n - 2]?.closedAt ?? null);

/** Who pressed the Rerun that opened this Take (the acting principal, `null`
 * when auth is off or for the original run). */
export const rowActor = (takes: Take[], t: Take): string | null =>
  t.n <= 1 ? null : (takes[t.n - 2]?.closedBy ?? null);

/** Why a version exists: the trigger for the first ("PR #131", or "original
 * run" when the caller has no trigger words), "you reran from <step>" for a
 * later one. */
export const rowWhy = (takes: Take[], t: Take, trigger?: string | null): string => {
  const by = openedBy(takes, t);
  return by ? `you reran from ${by}` : (trigger ?? "original run");
};

/** The row's second line: who opened the version and when. */
export const rowSub = (takes: Take[], t: Take, startedAt: number | null): string => {
  const parts: string[] = [];
  const who = rowActor(takes, t);
  if (who) parts.push(`by ${who}`);
  const at = rowTime(takes, t, startedAt);
  if (at) parts.push(relTime(at));
  return parts.join(" · ");
};

/** How a version's steps landed, bucketed for its outcome. */
export type OutcomeCounts = {
  succeeded: number;
  /** Failed steps that fail the Run. */
  failed: number;
  /** Failed steps whose failure was allowed. */
  allowed: number;
  superseded: number;
  notRun: number;
  running: number;
  other: number;
};

/** One version, fully resolved by the caller from the event-log takes. */
export type VersionRow = {
  /** 1-based version number: the value emitted to `onSelect` (null when latest). */
  n: number;
  /** "latest" / "original run" / "you reran b". */
  label: string;
  /** Why the version exists: the trigger, or "you reran from b". */
  why: string;
  /** Who opened it and when ("by a.kim · 15m ago"); may be empty. */
  sub: string;
  /** Per-status tally: how the version's steps landed. */
  summary: OutcomeCounts;
  /** This is the newest (open) version. */
  isLatest: boolean;
  /** This version is the one in view. */
  isSelected: boolean;
};

/** Map a step into an outcome bucket for the rail's mini-summary. Only the
 * five named statuses and an allowed failure get their own bucket; everything
 * else (pending, skipped, ready, waiting, cancelled, …) falls to `other`. */
export function bucketOf(status: string, allowedFailure = false): keyof OutcomeCounts {
  if (isAllowedFailure({ status, allowed_failure: allowedFailure })) return "allowed";
  switch (status) {
    case "succeeded":
      return "succeeded";
    case "failed":
      return "failed";
    case "superseded":
      return "superseded";
    case "not_run":
      return "notRun";
    case "running":
      return "running";
    default:
      return "other";
  }
}

/** Tally steps into the per-bucket counts a version row displays. */
export function tally(steps: { status: string; allowed_failure?: boolean | null }[]): OutcomeCounts {
  const c: OutcomeCounts = {
    succeeded: 0,
    failed: 0,
    allowed: 0,
    superseded: 0,
    notRun: 0,
    running: 0,
    other: 0,
  };
  for (const s of steps) c[bucketOf(s.status, !!s.allowed_failure)] += 1;
  return c;
}

/** The version dropdown's rows: one per Take. The latest/open Take tallies the
 * caller's live statuses (backend-authoritative); a closed Take tallies its
 * snapshot-at-boundary replay. Takes are few — re-replaying per closed row each
 * render is cheap. `selectedN` null = viewing latest. */
/** How a version ended, from its step tally: "failed" when a step failed
 * that fails the Run, then "running", "superseded" (a rerun replaced a step),
 * "succeeded" when every step that ran passed or is an allowed failure, else
 * "other". Colours the version ribbon. */
export function versionOutcome(c: OutcomeCounts): "failed" | "running" | "superseded" | "succeeded" | "other" {
  if (c.failed > 0) return "failed";
  if (c.running > 0) return "running";
  if (c.superseded > 0) return "superseded";
  if (c.succeeded + c.allowed > 0 && c.other === 0) return "succeeded";
  return "other";
}

/** One step that ended differently in the older version in view than in the
 * latest version. */
export type VersionChange = { id: string; here: string; latest: string };

/**
 * What the older version in view did differently from the latest: each step
 * that ran in the viewed version (`reused` false) and ended differently in the
 * latest, in the viewed order, and how many steps the viewed version carried
 * over from an earlier one. A step the latest does not have is left out.
 */
export function versionChanges(
  viewed: { id: string; status: string; reused?: boolean }[],
  latest: { id: string; status: string }[],
): { changes: VersionChange[]; carried: number } {
  const now = new Map(latest.map((s) => [s.id, s.status]));
  const changes: VersionChange[] = [];
  for (const s of viewed) {
    if (s.reused) continue;
    const l = now.get(s.id);
    if (l !== undefined && l !== s.status) changes.push({ id: s.id, here: s.status, latest: l });
  }
  return { changes, carried: viewed.filter((s) => s.reused).length };
}

export function versionRows(
  events: RunEvent[],
  takes: Take[],
  latestSteps: { status: string; allowed_failure?: boolean | null }[],
  selectedN: number | null,
  startedAt: number | null,
  trigger?: string | null,
  inLane?: ReadonlySet<string>,
): VersionRow[] {
  const latest = takes.length;
  const selN = selectedN ?? latest;
  return takes.map((t) => {
    const isLatest = t.n === latest;
    const view = isLatest ? null : replayTake(events, takes, t, inLane);
    const steps = view
      ? Object.entries(view.status).map(([id, status]) => ({ status, allowed_failure: view.allowed[id] }))
      : latestSteps;
    return {
      n: t.n,
      label: isLatest ? "latest" : rowLabel(takes, t),
      why: rowWhy(takes, t, trigger),
      sub: rowSub(takes, t, startedAt),
      summary: tally(steps),
      isLatest,
      isSelected: selN === t.n,
    };
  });
}
