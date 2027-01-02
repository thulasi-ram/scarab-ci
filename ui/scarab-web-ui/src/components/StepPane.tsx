// The step pane: one pane for the selected step. The step's name and its
// actions (Retry step, Rerun from here, Debug pod, handed in by the page) sit
// on the page above the card. The card opens with the tries band, drawn like
// the versions band: every try of the step, one included, then how the
// selected try is doing, what holds it back, or where a step that did not run
// in this version was reused from. A failed try adds an Error tab, first and
// open by default: how it failed, why, how long it waited before it ran, when
// it started and the last lines of its log. The step's artifacts link sits at
// the right of the tab row. Every content tab (Logs, Results, Workspace) is
// scoped to the selected try; Outputs reads the try of record and names it
// when it is a different one. Causes (first run, automatic retry, retried by,
// rerun of) and outcomes come from the event log; a crash re-adoption is a
// marker inside its try, never a new execution.
import {
  createSignal,
  createEffect,
  createMemo,
  createResource,
  on,
  For,
  Index,
  Match,
  Switch,
  Show,
  onCleanup,
  untrack,
  type JSX,
} from "solid-js";
import {
  getStepResults,
  getConsumed,
  listWorkspace,
  workspaceFileUrl,
  probeLogStream,
  stepLogStreamUrl,
  streamStepLogs,
  streamStepSidecarLogs,
  stepLogsRawUrl,
  stepOrigin,
  type StepStatus,
  type Attempt,
} from "../api/client";
import type { RunEvent } from "../api/client";
import { attemptPlaces, ofRecordAttemptId, reusedOfRecord, tryLabel } from "../takes";
import {
  windowAttemptList,
  scopedAttempt,
  stepNotRun,
  ofRecordIndexOf,
  causeText,
} from "../attempts";
import { heldBeforeStart } from "../events";
import { notLatestNote, tryLine, statusWord, stepName, tryStatusWords } from "../run-page";
import { levelOf, logBodyState } from "../logs";
import {
  addMarker,
  appendLog,
  DEFAULT_TAIL_BYTES,
  emptyLogBuffer,
  followLog,
  FULL_LOG_BYTES,
  logNotice,
  STORING_TEXT,
  STORING_WAIT_OVER_TEXT,
  tailRows,
  truncateLog,
  type LogBuffer,
  type LogFollower,
  type StoreState,
} from "../log-stream";
import { approvalReleaseIn, pluginGateWaitText, type GateConditionLines, type GateStatus } from "../gates";
import {
  boundSourceText,
  boundValueText,
  gateInputText,
  clock,
  clockLow,
  expiryPercent,
  gateConnections,
  GATE_CONNECTION_TITLE,
  isYankRefusal,
  pluginGateState,
} from "../run-origin";
import { shortHash } from "../libraries";
import { idSegments } from "../dag-layout";
import { waitApprovers, type WaitResolution } from "../run-tabs";
import { copyText } from "../clipboard";
import { absTime, clockTime, duration, relTime } from "../fmt";
import ClockTime from "./ClockTime";
import { resultView } from "../result-value";
import BusyButton from "./BusyButton";
import Icon from "./Icon";
import { loadRunManifest } from "./RunManifest";
import { pipelineShortName } from "../schedules";
import TryStrip from "./TryStrip";
import GivenCredentials from "./GivenCredentials";
import { StepWithheld } from "./Withheld";
import { type FilmstripTry } from "../attempts";
import Pill from "./Pill";
import ConditionReads from "./ConditionReads";
import type { FileDeletion } from "../api/runs";
import { deletionOf, type DeletedKind } from "../file-deletions";
import { LogError, LogLoading, LogMarkerRow, LogSkeleton } from "./LogStates";
import { FilesDeleted } from "./RunFileDeletions";

export type PaneTab = "error" | "logs" | "results" | "workspace" | "source" | "gate";

// Cap rendered lines so a giant attempt can't blow up the DOM (windowing v1).
const MAX_LINES = 1500;

/** A memo that notifies only when its value changes by content, for a fetch
 * key rebuilt as a new object on every poll. */
function sameKey<T>(fn: () => T): () => T {
  return createMemo(fn, undefined, { equals: (a, b) => JSON.stringify(a) === JSON.stringify(b) });
}

/** A compact display of a result value — scalars inline, structures as JSON. */
/** One row of the Results tab. */
function ResultRow(props: { name: string; expr: string; type: string; value: unknown }) {
  const view = resultView(props.value);
  const [open, setOpen] = createSignal(false);
  const [copied, setCopied] = createSignal(false);
  const copy = async (json: string) => {
    // Not copied: the JSON is on screen to select.
    if (!(await copyText(json))) return;
    setCopied(true);
    setTimeout(() => setCopied(false), 2000);
  };
  return (
    <div class="res-row">
      <span class="res-name">
        <span class="mono">{props.name}</span>
        <code class="res-expr mono" title="How a later step reads it">
          {props.expr}
        </code>
      </span>
      <span class="res-type">
        <Pill tone="copper">{props.type}</Pill>
      </span>
      {view.kind === "plain" ? (
        <span class="res-val mono">{view.text}</span>
      ) : (
        <>
          <button
            type="button"
            class="res-val res-tree mono"
            aria-expanded={open()}
            onClick={() => setOpen((o) => !o)}
            title={open() ? "Hide the value" : "Show the whole value"}
          >
            <Icon icon={open() ? "chevron-down" : "chevron-right"} size={13} />
            <span class="res-size">{view.size}</span>
            <span class="res-preview">{view.preview}</span>
          </button>
          <Show when={open()}>
            <div class="res-json">
              <div class="res-json-bar">
                <span class="mono">{props.name}</span>
                <button type="button" class="btn btn-ghost btn-sm res-copy" onClick={() => void copy(view.json)}>
                  <Icon icon={copied() ? "check" : "copy"} size={13} /> {copied() ? "Copied" : "Copy"}
                </button>
              </div>
              <pre class="mono">{view.json}</pre>
            </div>
          </Show>
        </>
      )}
    </div>
  );
}

/** After a line worked out from the placement config when the page is read. */
function NotARecord() {
  return <>This is what the placement config says now, not a record of where an attempt ran.</>;
}

/** Where a step with a privileged grant runs, as the operator's placement
 *  config says now. Nothing for any other step. */
function PrivilegedPlacement(props: { step: StepStatus }) {
  const grants = (because: string[]) => (
    <For each={because}>
      {(grant, i) => (
        <>
          {i() === 0 ? "" : i() === because.length - 1 ? " and " : ", "}
          <code>{grant}</code>
        </>
      )}
    </For>
  );
  return (
    <>
      <Show when={props.step.privileged_placement}>
        {(p) => (
          <p class="subtle">
            <Show
              when={p().added}
              fallback={
                <>
                  Is placed by the privileged-only profile <code>{p().profile}</code>, because the step uses{" "}
                  {grants(p().because)}.
                </>
              }
            >
              Is placed by the profile <code>{p().profile}</code>, which Scarab adds because the step uses{" "}
              {grants(p().because)}.
            </Show>{" "}
            <NotARecord />
          </p>
        )}
      </Show>
      <Show when={props.step.privileged_on_shared_nodes}>
        <p class="subtle">
          Runs on shared nodes, beside other Pods: the operator's placement config allows it for a step with{" "}
          <code>privileged</code> or a capability beyond Docker's default set. <NotARecord />
        </p>
      </Show>
    </>
  );
}

export default function StepPane(props: {
  runId: string;
  /** The run's files that an admin has had deleted. */
  deletions: FileDeletion[];
  step: StepStatus | null;
  /** The try the step's allowed mark is about in the version in view
   * (run-page `allowedTryOf`); its header says "Failed (allowed)", or names the
   * step's Check lane. */
  allowedTry?: string | null;
  /** Full event log — the attempt-cause and re-adoption source. */
  events: RunEvent[];
  /** The try scoping every tab — chosen in the header filmstrip; null = latest. */
  attempt: string | null;
  /** The selected step's tries, resolved by the caller from the event log — the
   * header filmstrip renders these (the try axis). */
  tries: FilmstripTry[];
  /** The try the filmstrip highlights as active (resolved to a concrete id). */
  activeAttempt: string | null;
  /** Pick a try in the filmstrip — scopes every tab to `(step, attempt)`. */
  onAttemptSelect: (id: string | null) => void;
  /** The number of the version (Take) in view, latest included. Attempt ids
   * are shown as tries counted within their version, and an attempt from
   * another version names that version. */
  viewedTake?: number | null;
  /** Viewing a closed Take: pin the strip's default to this frontier attempt
   * and mark attempts beyond it as from a later take. */
  frontierAttempt?: string | null;
  /** The SELECTED take's attempt-id window —
   * the exact set of tries that belong to this take, scoping EVERY tab's
   * evidence in every view (the latest/live take included). `[]` = the step was
   * carried forward untouched (nothing ran here); `null`/absent = unscoped
   * (fall back to the frontier filter). Keeps the pane consistent with the
   * caller's already-windowed `tries` strip. */
  window?: string[] | null;
  /** The run was dead-lettered — the step strip's terminal ⊘ marker. */
  deadLettered?: boolean;
  /** Open a Debug pod for this step. The Workspace tab offers it as the fallback
   * when no snapshot exists — a fresh reproduction is the robust way to explore
   * a filesystem the CAS can't hand back (note: it re-runs, so it's NOT the
   * attempt's immutable bytes). Absent/`canDebug:false` ⇒ the affordance hides. */
  onDebugPod?: () => void;
  /** The Debug pod is being opened. */
  debugPodBusy?: boolean;
  canDebug?: boolean;
  /** A sidecar container index to focus in the Logs tab on selection
   * — set when the user clicked this step's docked sidecar chip in the DAG.
   * `null`/absent = the step's main container. */
  focusSidecar?: number | null;
  /** The step's gate verdict (gates.ts `gateStatus`) — shown under the stamp. `null` = nothing to say (or viewing
   * an older version, which this line does not describe). */
  gateStatus?: GateStatus | null;
  /** A `manual` gate's `approve_when` (gates.ts `gateConditionLines`): the
   * condition, the values it read, and why it did not approve. `null` for a
   * gate without one, and while viewing an older version. */
  gateCondition?: GateConditionLines | null;
  /** A Step's `skip_when` (gates.ts `skipConditionLines`): the condition,
   * the values it read, and whether it skipped the Step. `null` for a Step
   * without one, and while viewing an older version. */
  skipCondition?: GateConditionLines | null;
  /** The Run's pipeline name, for the origin line when the Run kept no
   * file. */
  pipeline?: string | null;
  /** The page's clock tick, for a plugin gate's expiry countdown. */
  now?: number;
  /** For an Environment approval gate: "Environment approval gate · <Environment>"
   * (gates.ts `environmentGateLabel`). `null` for any other step. */
  gateLabel?: string | null;
  /** The step's actions (Retry step, Rerun from here, Debug pod), right-aligned
   * in the header. */
  actions?: JSX.Element;
  /** A note under the header (the widened-rerun note). */
  note?: JSX.Element;
  /** How many files this step published in the version in view. */
  artifacts?: number;
  /** Open the run's Artifacts tab filtered to this step. */
  onShowArtifacts?: () => void;
  /** The infra condition holding the step's current try back now (live view
   * only), in words, with the backend's message. */
  held?: { attempt: string; text: string; message?: string } | null;
  /** The tab to open on first mount (from the URL). */
  initialTab?: PaneTab;
  /** Told whenever the open tab changes, so the page can keep it in the URL. */
  onTabChange?: (t: PaneTab) => void;
  /** Show an earlier version's try: the "Reused from version 2, try 1" link. */
  onShowTry?: (take: number, attempt: string) => void;
  /** The version in view reused this step: it has a verdict carried forward
   * and no tries here. A step with no tries that is pending or did not run is
   * not reused. */
  reused?: boolean;
}) {
  const [tab, setTab] = createSignal<PaneTab>(props.initialTab ?? "logs");
  // Every step with a try gets the tries band, one try included, so the
  // outcome always sits in the same place.
  const tryTabs = () => props.tries.length > 0;
  createEffect(() => props.onTabChange?.(tab()));
  // A plugin gate opens on its Gate tab; any other step never
  // stays on one.
  const isPluginGate = () => !!props.step?.plugin_gate;
  // The selected step's id. A memo, so the 1.2s poll (a new `props.step`
  // object every tick) does not count as a new selection: the effects keyed on
  // it below keep the open tab, folder and file across polls.
  const stepId = createMemo(() => props.step?.id ?? null);
  createEffect(
    on(stepId, () => {
      if (!props.step) return;
      if (isPluginGate()) setTab("gate");
      else if (tab() === "gate" || (tab() === "source" && (props.step?.origin ?? []).length === 0)) setTab("logs");
    }),
  );
  // Where the step comes from: the chain, its bound inputs, and its render.
  // Read when the Source or Gate tab is open.
  const [origin] = createResource(
    sameKey(() => {
      const s = props.step;
      const t = tab();
      return s && (t === "source" || t === "gate") ? { run: props.runId, step: s.id, n: s.attempt_list?.length ?? 0 } : null;
    }),
    (k) => stepOrigin(k.run, k.step).catch(() => null),
  );
  // The path of the Pipeline file the Run was created from, for the chain's
  // first row: read once per Run, when the Source tab opens. Null while it
  // loads, and for a Run that kept no file.
  const [manifestPath] = createResource(
    () => (tab() === "source" ? props.runId : null),
    (run) =>
      loadRunManifest(run).then(
        (m) => (m.recorded ? (m.path ?? null) : null),
        () => null,
      ),
  );
  // A launch refused because a library version is yanked.
  const yankRefusal = () => {
    const a = props.step?.attempt_list?.[props.step.attempt_list.length - 1];
    return a?.failure === "config" && isYankRefusal(a.failure_detail) ? a.failure_detail : null;
  };
  const [wsPath, setWsPath] = createSignal("");
  const [openFile, setOpenFile] = createSignal<string | null>(null);
  const [wrap, setWrap] = createSignal(true);
  // Which container's logs the Logs tab shows: `null` = the step's main
  // container (default); a number = the sidecar at that `services:` index.
  // Reset per selection from `focusSidecar` below.
  const [container, setContainer] = createSignal<number | null>(null);

  // A sidecar chip's short label, matching the DAG chip: `redis:7.4` → `redis`.
  const shortImage = (image: string): string => {
    const lastSlash = image.lastIndexOf("/");
    const seg = lastSlash >= 0 ? image.slice(lastSlash + 1) : image;
    const colon = seg.indexOf(":");
    return colon >= 0 ? seg.slice(0, colon) : seg;
  };
  const sidecars = () => props.step?.services ?? [];

  // The attempts this pane's tabs are scoped to. Take-windowed in EVERY view:
  // when the caller hands a `window` (the
  // selected take's attempt-id set), keep only those tries — so a step carried
  // forward untouched (`[]`) reads as "didn't run in this version", and a
  // re-run step shows only THIS take's tries, on the latest/live take too. The
  // `frontierAttempt` ≤-filter stays as the fallback for callers that don't
  // pass a window (so a closed version never shows later tries).
  const attemptsOf = (): Attempt[] =>
    windowAttemptList(props.step?.attempt_list ?? [], props.window, props.frontierAttempt);

  // The attempt every tab is scoped to: explicit selection, else the Take
  // frontier (closed-take view), else the latest attempt.
  const scoped = (): Attempt | null =>
    scopedAttempt(attemptsOf(), props.attempt ?? props.frontierAttempt ?? null);

  // The selected step didn't run in the viewed version — the caller's filmstrip
  // (already windowed to this version's tries) is empty. Both a time-travel
  // `not_run` step (re-armed but never executed in a superseded version) and a
  // not-yet-launched step land here. Its tabs read a short "didn't run / nothing
  // of record" line instead of a stale or empty-looking shell (a blank tab
  // would read as success).
  const notRun = (): boolean => stepNotRun(props.step, props.tries);

  // Of-record: the Outputs tab shows the latest SUCCESSFUL attempt
  // WITHIN THE VIEWED VERSION, not the selected try — so a failed/superseded/
  // running selected try still surfaces the values a downstream step would read.
  // `attemptsOf()` is already windowed to this version; a not-run step (or one
  // with no success here) has nothing of record, except a carried-forward
  // step (below).
  //
  // Every attempt's version and try number, from the event log.
  const places = createMemo(() => attemptPlaces(props.events));
  // The gate's latest verdict, with who approved that wait.
  const waitResolution = (): WaitResolution | null => {
    const r = props.step?.gate_resolution;
    const s = stepId();
    return r && s ? { ...r, approvers: waitApprovers(props.events, s, r.attempt) } : null;
  };
  /** "plan · try 2", or "plan · version 1 · try 2" for another version. */
  const label = (step: string, attempt: string): string =>
    tryLabel(places(), step, attempt, props.viewedTake ?? null);
  // A step this version reused was carried forward: downstream steps read the
  // outputs of an earlier version's attempt, so the Outputs tab shows that
  // one, labelled with its version and try. A step that is pending or did not
  // run here has nothing of record.
  const carried = () => {
    const id = stepId();
    if (!id || !notRun()) return null;
    return reusedOfRecord({
      reused: !!props.reused,
      list: props.step?.attempt_list ?? [],
      places: places()[id],
      viewedTake: props.viewedTake ?? null,
    });
  };
  const ofRecordTry = (): string | null =>
    notRun() ? (carried()?.id ?? null) : ofRecordAttemptId(attemptsOf());
  const ofRecordIndex = (): number => ofRecordIndexOf(attemptsOf());

  // Why the selected try produced no output. A step whose Pod never
  // started — unschedulable, image unpullable, volume unmountable — has an
  // EMPTY log stream by construction: there was no process to print anything.
  // The diagnosis is on the attempt (`failure_detail`, the executor's own read
  // of the backend), and until now nothing rendered it, so the pane an operator
  // opens first said "no output for this try" and stopped there.
  const scopedFailure = (): { failure: string; detail?: string } | null => {
    const a = scoped();
    if (!a?.failed) return null;
    return {
      failure: a.failure ?? "failed",
      detail: a.failure_detail ?? undefined,
    };
  };

  // ── Header, status line and tab scope ──
  // A gate's tries are its waits.
  const noun = () => (props.step?.gate ? "Wait" : "Try");
  // The selected try's index in this version's tries, null when none ran.
  const selIndex = (): number | null => {
    if (!props.tries.length) return null;
    const i = props.tries.findIndex((t) => t.id === props.activeAttempt);
    return i >= 0 ? i : props.tries.length - 1;
  };
  const selTry = () => {
    const i = selIndex();
    return i === null ? null : props.tries[i];
  };
  // The held condition applies only while it holds the selected try.
  const heldHere = () => (props.held && props.held.attempt === selTry()?.id ? props.held : null);
  // What the selected try did; with no try in this version, the step's own
  // status (pending, waiting) or that it was reused from an earlier version.
  const status = () => {
    const t = selTry();
    if (t)
      return tryStatusWords(
        t,
        props.now ?? Date.now(),
        heldHere()?.text ?? null,
        props.allowedTry === t.id,
        props.step?.check_lane,
      );
    if (carried()) return { text: "○ Not run in this version", tone: "muted" };
    return { text: `○ ${statusWord(props.step?.status ?? "")}`, tone: "muted" };
  };
  const line = createMemo(() =>
    tryLine({
      tries: props.tries.map((t) => ({ outcome: t.outcome, failureDetail: t.failureDetail })),
      selected: selIndex(),
      heldBeforeMs: stepId() && selTry() ? heldBeforeStart(props.events, stepId()!, selTry()!.id) : null,
      held: heldHere(),
      carried: carried(),
    }),
  );
  const notLatest = () => notLatestNote(props.tries, selIndex(), noun());
  // A failed try opens on its Error tab, first in the row; a try that did not
  // fail has no Error tab. Keyed on a memo, so the poll (new objects every
  // tick) does not move the reader off a tab they picked.
  const errorTab = () => !isPluginGate() && selTry()?.outcome === "failed";
  const errorKey = createMemo(() => `${stepId() ?? ""} ${selTry()?.id ?? ""} ${errorTab()}`);
  createEffect(
    on(errorKey, () => {
      if (errorTab() && (tab() === "logs" || tab() === "error")) setTab("error");
      else if (!errorTab() && tab() === "error") setTab("logs");
    }),
  );
  // The Error tab's last lines of the log: the tail of the selected try's log,
  // the same stream the Logs tab reads.
  const ERROR_TAIL = 6;
  const errorTail = () => logRows().filter((r) => !r.marker).slice(-ERROR_TAIL);

  // Reset per-step view state when the selection moves to another step.
  createEffect(
    on(stepId, () => {
      setWsPath("");
      setOpenFile(null);
    }),
  );

  // The Logs container follows the selection: a clicked sidecar chip
  // (`focusSidecar` set) opens that sidecar's container in the Logs tab; any
  // other step selection resets to the main container. Tracks stepId so
  // re-selecting a step returns to `step`, and focusSidecar so clicking a chip
  // on the current step re-focuses it.
  createEffect(
    on([stepId, () => props.focusSidecar ?? null], ([, f]) => {
      setContainer(f);
      if (f != null) setTab("logs");
    }),
  );

  // A brief "changed / loading" pulse whenever the scoped (step, try) or tab
  // moves. The evidence pane no longer repeats the step name or try in a header
  // (the graph shows both, and highlights the active try in the fan) — this
  // spinner is the only cue that a switch took effect and fresh evidence is
  // arriving.
  const [switching, setSwitching] = createSignal(false);
  let switchTimer: ReturnType<typeof setTimeout> | undefined;
  // The selection identity — which step, which try, which tab — as a stable
  // string. The memo only notifies when that string actually changes, so the
  // 1.2s run-status poll (which hands us a fresh `props.step` object every tick
  // while the run is live, but with the same ids) no longer re-fires the pulse.
  // Tracking the reactive props objects directly made the log skeleton flicker
  // on every poll while a step was running.
  const selKey = createMemo(
    () => `${stepId() ?? ""} ${scoped()?.id ?? ""} ${tab()} ${container() ?? "main"}`,
  );
  createEffect(
    on(selKey, () => {
      setSwitching(true);
      clearTimeout(switchTimer);
      switchTimer = setTimeout(() => setSwitching(false), 450);
    }),
  );
  onCleanup(() => clearTimeout(switchTimer));

  // --- Logs: one followed SSE stream per (step, attempt, container); the
  // scoped attempt's buffer renders. Historical attempts replay and close; the
  // live one tails. A log opens on its last DEFAULT_TAIL_BYTES; the pane keeps
  // at most CLIENT_CAP_BYTES and says when part of a log is not shown. ---
  const [buffers, setBuffers] = createSignal<Record<string, LogBuffer>>({});
  // Streams the server has closed: nothing more will arrive for that key.
  const [ended, setEnded] = createSignal<Record<string, true>>({});
  // Logs the server says are still being stored after their try ended, or
  // that it stopped waiting for.
  const [storing, setStoring] = createSignal<Record<string, StoreState>>({});
  // Logs the server has answered for (see followLog's onLoaded); until then
  // the pane says it is loading the log.
  const [loadedLogs, setLoadedLogs] = createSignal<Record<string, true>>({});
  // Logs that could not be read, and why.
  const [logErrors, setLogErrors] = createSignal<Record<string, string>>({});
  const followers = new Map<string, LogFollower>();
  // Logs the user asked to read in full (Load full log): their tail.
  const tails = new Map<string, number>();
  // Keyed by (step, attempt, container) — the container axis (main vs a sidecar
  // index) keeps each container's tail in its own buffer/stream.
  const logKey = (step: string, attempt: string, c: number | null) =>
    `${step} ${attempt} ${c ?? "main"}`;
  // The deletion that covers files of the try in view, if an admin has had them
  // deleted: the pane says so and asks the server for none of them.
  const deletedHere = (kind: DeletedKind): FileDeletion | null => {
    const s = stepId();
    const a = scoped();
    return s && a ? deletionOf(props.deletions, kind, { step: s, attempt: a.id }) : null;
  };
  // The log in view, if the Logs tab shows one.
  const viewedKey = (): string | null => {
    const s = stepId();
    const a = scoped();
    if (!s || !a || notRun() || deletedHere("logs") || (tab() !== "logs" && tab() !== "error")) return null;
    return logKey(s, a.id, container());
  };
  const [streamGen, setStreamGen] = createSignal(0);
  const updateBuffer = (key: string, f: (b: LogBuffer) => LogBuffer) =>
    setBuffers((prev) => ({ ...prev, [key]: f(prev[key] ?? emptyLogBuffer()) }));
  const setEndedKey = (key: string, on: boolean) =>
    setEnded((prev) => {
      if (on) return { ...prev, [key]: true };
      const next = { ...prev };
      delete next[key];
      return next;
    });
  const setStoringKey = (key: string, on: StoreState | null) =>
    setStoring((prev) => {
      if (on) return { ...prev, [key]: on };
      if (!prev[key]) return prev;
      const next = { ...prev };
      delete next[key];
      return next;
    });
  const setLoadedKey = (key: string, on: boolean) =>
    setLoadedLogs((prev) => {
      if (on) return prev[key] ? prev : { ...prev, [key]: true };
      if (!prev[key]) return prev;
      const next = { ...prev };
      delete next[key];
      return next;
    });
  const setErrorKey = (key: string, reason: string | null) =>
    setLogErrors((prev) => {
      if (reason) return { ...prev, [key]: reason };
      if (!(key in prev)) return prev;
      const next = { ...prev };
      delete next[key];
      return next;
    });
  // Read a log again from scratch: Retry, and Load full log with a larger
  // tail.
  const reopenLog = (key: string, tail?: number) => {
    followers.get(key)?.close();
    followers.delete(key);
    if (tail != null) tails.set(key, tail);
    setBuffers((prev) => ({ ...prev, [key]: emptyLogBuffer() }));
    setEndedKey(key, false);
    setStoringKey(key, null);
    setLoadedKey(key, false);
    setErrorKey(key, null);
    setStreamGen((n) => n + 1);
  };
  // Load full log: read the log again from the start of its last
  // FULL_LOG_BYTES.
  const loadFull = (key: string) => reopenLog(key, FULL_LOG_BYTES);
  const retryLog = () => {
    const key = viewedKey();
    if (key) reopenLog(key);
  };

  createEffect(() => {
    void streamGen();
    const s = stepId();
    const a = scoped();
    const c = container();
    // A not-run step's `scoped()` may resolve to a stale attempt from a LATER
    // version — never stream it; the Logs tab shows the not-run line instead.
    const key = viewedKey();
    if (!s || !a || key === null) return;
    const existing = followers.get(key);
    if (existing) {
      // A decision that waited while this log was out of view.
      existing.inView();
      return;
    }
    const attemptId = a.id;
    followers.set(
      key,
      followLog({
        // Sidecar logs share the step's real attempt ids, so the attempt
        // scoping is identical — only the endpoint (`?sidecar=<index>`) differs.
        open: (q, h) =>
          c == null
            ? streamStepLogs(props.runId, s, { attempt: attemptId, ...q, ...h })
            : streamStepSidecarLogs(props.runId, s, c, { attempt: attemptId, ...q, ...h }),
        probe: (q) => probeLogStream(stepLogStreamUrl(props.runId, s, { attempt: attemptId, sidecar: c, ...q })),
        tail: tails.get(key) ?? DEFAULT_TAIL_BYTES,
        // The try's outcome now, only while its log is the one in view: the
        // pane does not reopen a log it switched away from until it is back.
        outcome: () =>
          untrack(() =>
            viewedKey() === key
              ? (props.step?.attempt_list?.find((x) => x.id === attemptId)?.outcome ?? a.outcome)
              : undefined,
          ),
        onChunk: (t) => updateBuffer(key, (b) => appendLog(b, t)),
        onTruncated: (t) => updateBuffer(key, (b) => truncateLog(b, t)),
        onMarker: (m) => updateBuffer(key, (b) => addMarker(b, m)),
        onStoring: (on, waitOver) => setStoringKey(key, waitOver ? "wait_over" : on ? "storing" : null),
        onEnd: () => setEndedKey(key, true),
        onReopen: () => {
          setEndedKey(key, false);
          setStoringKey(key, null);
        },
        onReset: () => updateBuffer(key, () => emptyLogBuffer()),
        onLoaded: () => setLoadedKey(key, true),
        onError: (reason) => setErrorKey(key, reason),
      }),
    );
  });
  onCleanup(() => followers.forEach((f) => f.close()));

  const logBuffer = (): LogBuffer | undefined => {
    const s = stepId();
    const a = scoped();
    return s && a && !deletedHere("logs") ? buffers()[logKey(s, a.id, container())] : undefined;
  };
  // With no lines: loading (the server has not answered yet), could not be
  // read, still waiting (try running), or nothing was captured.
  const logState = () => {
    const s = stepId();
    const a = scoped();
    if (!s || !a) return "loading" as const;
    const key = logKey(s, a.id, container());
    return logBodyState({
      text: buffers()[key]?.text,
      markers: buffers()[key]?.markers.length,
      ended: !!ended()[key],
      outcome: a.outcome,
      loaded: !!loadedLogs()[key],
      error: logErrors()[key],
      storing: !!storing()[key],
    });
  };
  // Why the log in view could not be read, if it could not.
  const logError = () => {
    const key = viewedKey();
    return key ? logErrors()[key] : undefined;
  };
  const logRows = () => {
    const b = logBuffer();
    return b ? tailRows(b, MAX_LINES).map((r) => ({ ...r, lvl: r.marker ? "" : levelOf(r.line) })) : [];
  };
  // "Showing the last 2.0 MiB of 14.3 MiB. Line numbers start here." when
  // part of the log is not shown; "so far" while more may be stored, and
  // "The log is still being stored." after the try ended.
  const notice = () => {
    const s = stepId();
    const a = scoped();
    const b = logBuffer();
    if (!s || !a || !b) return null;
    return logNotice(b, { outcome: a.outcome, store: storing()[logKey(s, a.id, container())] });
  };
  const storingText = () => {
    const s = stepId();
    const a = scoped();
    const st = s && a ? storing()[logKey(s, a.id, container())] : undefined;
    return st === "wait_over" ? STORING_WAIT_OVER_TEXT : STORING_TEXT;
  };
  // The whole log of the try in view, as a file.
  const rawUrl = () => {
    const s = stepId();
    const a = scoped();
    return s && a && !deletedHere("logs") ? stepLogsRawUrl(props.runId, s, a.id, container()) : null;
  };

  // --- Results / Logs / Workspace: fetches scoped to the SELECTED try
  // (`scoped()`). Outputs read a DIFFERENT (of-record) attempt below. ---
  // Each fetch key below is compared by value, so a poll that hands in a new
  // `props.step` with the same ids fetches nothing again. The outcome is part
  // of the key: a try that finishes is read once more.
  const evidenceArg = sameKey(() => {
    const s = stepId();
    const a = scoped();
    // Not-run in this version → no per-try evidence to fetch (the tabs render a
    // "didn't run" line); skip the request rather than pull a stale attempt.
    return s && !notRun() ? { run: props.runId, step: s, attempt: a?.id, outcome: a?.outcome } : null;
  });
  const [results] = createResource(evidenceArg, (a) =>
    getStepResults(a.run, a.step, a.attempt).catch(() => []),
  );

  // Which upstream tries the selected try was built on (the Results tab's
  // "built on …" line).
  const [consumed] = createResource(evidenceArg, (a) =>
    a.attempt ? getConsumed(a.run, a.step, a.attempt).catch(() => null) : Promise.resolve(null),
  );
  const wsArg = sameKey(() => {
    const base = evidenceArg();
    return base && !deletedHere("outputs") ? { ...base, path: wsPath() } : null;
  });
  // Swallow browse failures into an unavailable listing — an uncaught reject
  // here would re-throw while rendering and tear down the whole pane (tabs and
  // all), stranding the user with no way back to Logs/Results.
  const [ws] = createResource(wsArg, (a) =>
    listWorkspace(a.run, a.step, a.path, a.attempt).catch(
      () => ({ available: false, entries: [], path: a.path }),
    ),
  );

  const fileArg = sameKey(() => {
    const base = evidenceArg();
    return base && openFile() && !deletedHere("outputs") ? { ...base, path: openFile()! } : null;
  });
  const [fileBody] = createResource(fileArg, async (a) => {
    // Like the listing above, never let a failed read re-throw during render —
    // a file the CAS can no longer hand back would otherwise tear down the pane.
    try {
      const res = await fetch(workspaceFileUrl(a.run, a.step, a.path, a.attempt));
      if (!res.ok) return { binary: false, text: "", error: true };
      const ct = res.headers.get("content-type") ?? "";
      if (!ct.startsWith("text/")) return { binary: true, text: "", error: false };
      return { binary: false, text: await res.text(), error: false };
    } catch {
      return { binary: false, text: "", error: true };
    }
  });

  const crumbs = () => wsPath().split("/").filter(Boolean);
  const navTo = (path: string) => {
    setOpenFile(null);
    setWsPath(path);
  };
  const goto = (i: number) => navTo(crumbs().slice(0, i + 1).join("/"));
  const enter = (name: string) => navTo([...crumbs(), name].join("/"));
  const filePath = (name: string) => [...crumbs(), name].join("/");

  // Fresh evidence is on the way when the pulse is live or any tab's fetch is in
  // flight — drives the tab-bar spinner.
  const loading = () =>
    switching() ||
    (viewedKey() !== null && logState() === "loading") ||
    results.loading ||
    consumed.loading ||
    ws.loading;

  // The log skeleton (LogStates) stands in for the log body during a switch.
  // Cached tries swap instantly and often look near-identical (both cargo
  // output) — the skeleton makes it unmistakable that the content reloaded.

  const TabBtn = (p: { id: PaneTab; label: string; scope?: string | null }) => (
    <button class={`tab ${tab() === p.id ? "active" : ""}`} onClick={() => setTab(p.id)}>
      {p.label}
      <Show when={p.scope}>
        {" "}
        <span class="tscope">{p.scope}</span>
      </Show>
    </button>
  );

  return (
    <div class="steppane-wrap">
      {/* The step's name and its actions sit on the page, above the card. */}
      <Show when={props.step}>
        {(s) => (
          <div class="sp-head">
            <span class="sp-name" title={s().id}>
              {stepName(s().id).base}
              <Show when={stepName(s().id).cell}>
                {(cell) => <span class="sp-cell"> · {cell()}</span>}
              </Show>
            </span>
            <span class="grow1" />
            <span class="sp-actions">{props.actions}</span>
          </div>
        )}
      </Show>
    {/* `inspector` carries the shared tab styling; `steppane` adds the tries
        band and the in-pane log treatment. */}
    <div class="panel inspector steppane">
      <Show
        when={props.step}
        fallback={
          <div class="tabpane">
            <p class="empty">select a step to inspect it</p>
          </div>
        }
      >
        {(s) => (
          <>
            {/* The tries band, drawn like the versions band: the step's tries,
                then how the selected try is doing. A failed try's outcome is
                in its Error tab instead. */}
            <div class="sp-tries" role="status">
              <Show when={tryTabs()}>
                <TryStrip
                  tries={props.tries}
                  active={props.activeAttempt}
                  ofRecord={notRun() ? null : ofRecordTry()}
                  onSelect={props.onAttemptSelect}
                  noun={noun()}
                  now={props.now ?? Date.now()}
                  resolution={waitResolution()}
                />
              </Show>
              <Show when={!errorTab()}>
                <span class={`sp-status ${status().tone}`}>{status().text}</span>
                <Show when={line().reason}>
                  {(r) => (
                    <span class="sp-reason" title={r()}>
                      {r()}
                    </span>
                  )}
                </Show>
                <Show when={line().waited}>{(w) => <span class="sp-aside">· {w()}</span>}</Show>
              </Show>
              <Show when={line().reused}>
                {(r) => (
                  <span class="sp-aside">
                    {"· reused from "}
                    <Show
                      when={props.onShowTry}
                      fallback={`version ${r().take}, ${noun().toLowerCase()} ${r().try}`}
                    >
                      <button class="linklike" onClick={() => props.onShowTry!(r().take, carried()!.id)}>
                        version {r().take}, {noun().toLowerCase()} {r().try}
                      </button>
                    </Show>
                  </span>
                )}
              </Show>
              <Show when={notLatest()}>
                {(n) => (
                  <span class="sp-aside">
                    · {n().text} ·{" "}
                    <button class="linklike" onClick={() => props.onAttemptSelect(props.tries[n().latest].id)}>
                      Show {noun().toLowerCase()} {n().latest + 1}
                    </button>
                  </span>
                )}
              </Show>
            </div>
            {/* When the selected try ran, on every tab: start and end clock
                times, how long it ran, and why it started. A skipped or
                not-yet-started try has none. */}
            <Show when={selTry()?.startedAt}>
              {(at) => (
                <div class="sp-times">
                  <span>
                    Started <ClockTime ms={at()} now={props.now} />
                  </span>
                  <Show when={selTry()?.finishedAt}>
                    {(end) => (
                      <span>
                        Finished <ClockTime ms={end()} now={props.now} />
                      </span>
                    )}
                  </Show>
                  <span>
                    {selTry()?.finishedAt ? "ran for " : "running for "}
                    {duration(at(), selTry()?.finishedAt ?? props.now ?? Date.now())}
                  </span>
                  <Show when={selTry()?.cause}>
                    <span class="subtle">{causeText(selTry()!.cause)}</span>
                  </Show>
                </div>
              )}
            </Show>
            {props.note}
            <GivenCredentials step={s()} />
            <StepWithheld step={s()} />
            <PrivilegedPlacement step={s()} />
            <Show when={props.gateLabel}>
              {(label) => (
                <div class="gate-status gate-env-line">
                  {label()}
                  <Show when={approvalReleaseIn(s(), props.now ?? Date.now())}>
                    {(left) => (
                      <>
                        {" · approvals in, releases at "}
                        <span class="mono">{clockTime(s().approval_release_at!, { now: props.now })}</span>
                        {` (in ${clock(left())})`}
                      </>
                    )}
                  </Show>
                </div>
              )}
            </Show>
            <Show when={props.gateStatus}>
              {(g) => (
                <div class={`gate-status ${g().tone}`} role="status">
                  {g().text}
                </div>
              )}
            </Show>
            <Show when={props.gateCondition}>
              {(c) => (
                <div class="gate-status gate-cond-line">
                  <ConditionReads
                    lead={`approve_when: ${c().expression}`}
                    reads={c().reads}
                    readsLabel="read "
                    verdict={c().verdict}
                  />
                </div>
              )}
            </Show>
            <Show when={props.skipCondition}>
              {(c) => (
                <div class="gate-status gate-cond-line" role="status">
                  <ConditionReads
                    lead={`skip_when: ${c().expression}`}
                    reads={c().reads}
                    readsLabel="read "
                    verdict={c().verdict}
                  />
                </div>
              )}
            </Show>
            <Show
              when={!props.gateStatus && isPluginGate() && (pluginGateState(s()) === "waiting" || pluginGateState(s()) === "killed")}
            >
              <div class="gate-status" role="status">
                {pluginGateState(s()) === "killed"
                  ? "waiting for its plugin · the plugin is killed"
                  : pluginGateWaitText(s())}
              </div>
            </Show>
            <Show when={yankRefusal()}>
              {(d) => (
                <div class="gate-status failed" role="status">
                  config error · refused at launch: {d()}
                </div>
              )}
            </Show>
            <div class="pane-tabbar">
              <div class="tabs">
                <Show
                  when={isPluginGate()}
                  fallback={
                    <>
                      <Show when={errorTab()}>
                        <TabBtn id="error" label="Error" />
                      </Show>
                      <TabBtn id="logs" label="Logs" />
                      <TabBtn id="results" label="Results" />
                      <TabBtn id="workspace" label="Workspace" />
                      <Show when={(s().origin ?? []).length > 0}>
                        <TabBtn id="source" label="Source" />
                      </Show>
                    </>
                  }
                >
                  <TabBtn id="gate" label="Gate" />
                  <TabBtn id="results" label="Results" />
                </Show>
              </div>
              <span class="grow1" />
              <Show when={props.deadLettered && attemptsOf().some((a) => a.failed)}>
                <Pill tone="danger" class="adeadletter" title="no verdict obtainable — the operator signal">
                  ⊘ dead-lettered
                </Pill>
              </Show>
              <span class="pane-load" classList={{ on: loading() }} aria-hidden="true">
                <Icon icon="rotate-cw" size={13} />
              </span>
              <Show when={(props.artifacts ?? 0) > 0}>
                <button
                  type="button"
                  class="linklike sp-files"
                  onClick={() => props.onShowArtifacts?.()}
                  title="Open the Artifacts tab, showing this step's files"
                >
                  {props.artifacts} {props.artifacts === 1 ? "artifact" : "artifacts"} →
                </button>
              </Show>
            </div>

            {/* Error: how the selected try failed, why, how long it waited
                before it ran, when and why it started, and the last lines of
                its log. */}
            <Show when={tab() === "error" && errorTab()}>
              <div class="tabpane errpane">
                <div class="ep-what">
                  <span class={`sp-status ${status().tone}`}>{status().text}</span>
                  <Show when={line().reason}>{(r) => <p class="ep-reason">{r()}</p>}</Show>
                </div>
                <dl class="ep-facts">
                  <Show when={line().waited}>
                    {(w) => (
                      <>
                        <dt>Before it ran</dt>
                        <dd>{w()}</dd>
                      </>
                    )}
                  </Show>
                </dl>
                <div class="ep-tail">
                  <div class="ep-tail-h">
                    <span>Last lines of the log</span>
                    <span class="grow1" />
                    <button type="button" class="linklike" onClick={() => setTab("logs")}>
                      Open in Logs →
                    </button>
                  </div>
                  <Show
                    when={errorTail().length > 0}
                    fallback={
                      <Show
                        when={deletedHere("logs")}
                        fallback={
                          <p class="ep-tail-empty">
                            {logState() === "loading" ? "loading the log…" : "No log output was captured for this try."}
                          </p>
                        }
                      >
                        {(d) => <FilesDeleted deletion={d()} kind="logs" />}
                      </Show>
                    }
                  >
                    <div class="ep-lines">
                      <For each={errorTail()}>
                        {(r) => (
                          <div class={`lgrow ${r.lvl}`}>
                            <span class="lgln">{r.n}</span>
                            <span class="lgtx">{r.line}</span>
                          </div>
                        )}
                      </For>
                    </div>
                  </Show>
                </div>
              </div>
            </Show>

            {/* Logs — the scoped attempt's stream (per-try). */}
            <Show when={tab() === "logs"}>
              <Show
                when={!notRun()}
                fallback={
                  <div class="tabpane">
                    <p class="empty">this step didn't run in this version</p>
                  </div>
                }
              >
              <div class="tabpane logpane">
                <div class="steplogs-tools">
                  {/* Container selector: when the step declares
                      sidecars, choose whose logs the pane tails — the step's
                      main container (default) or one sidecar. Same (step,
                      attempt) scope; only the streamed container changes. */}
                  <Show when={sidecars().length > 0}>
                    <div class="logsrc-seg" role="group" aria-label="log source">
                      <button
                        class={`lseg ${container() == null ? "on" : ""}`}
                        onClick={() => setContainer(null)}
                        title="the step's main container"
                      >
                        step
                      </button>
                      <For each={sidecars()}>
                        {(svc) => (
                          <button
                            class={`lseg ${container() === svc.index ? "on" : ""}`}
                            onClick={() => setContainer(svc.index)}
                            title={`${svc.image} · service-${svc.index}`}
                          >
                            {shortImage(svc.image)}
                          </button>
                        )}
                      </For>
                    </div>
                  </Show>
                  <span class="grow1" />
                  <Show when={rawUrl()}>
                    {(href) => (
                      <a class="lgtog" href={href()} download="" title="The whole log of this try, as a text file">
                        Download
                      </a>
                    )}
                  </Show>
                  <button class={`lgtog ${wrap() ? "on" : ""}`} onClick={() => setWrap((v) => !v)}>
                    Wrap
                  </button>
                </div>
                {/* Part of the log is not shown: the server sent only its
                    end, or the pane dropped its start to stay under its cap. */}
                <Show when={!switching() && notice()}>
                  {(n) => (
                    <div class="lgnotice" role="status">
                      <span>{n().text}</span>
                      <Show when={n().loadFull}>
                        <button
                          type="button"
                          class="linklike"
                          onClick={() => {
                            const key = viewedKey();
                            if (key) loadFull(key);
                          }}
                        >
                          Load full log
                        </button>
                      </Show>
                      <Show when={rawUrl()}>
                        {(href) => (
                          <a class="linklike" href={href()} download="">
                            Download
                          </a>
                        )}
                      </Show>
                    </div>
                  )}
                </Show>
                <Show when={!switching()} fallback={<LogSkeleton />}>
                  <div class="lgbody" classList={{ nowrap: !wrap() }}>
                    {/* Part of the log arrived, then reading it failed. */}
                    <Show when={logState() === "output" && logError()}>
                      {(reason) => <LogError reason={reason()} onRetry={retryLog} rest />}
                    </Show>
                    {/* Rows by position: a new chunk updates the rows in
                        place instead of building every row again. */}
                    <Index
                      each={logRows()}
                      fallback={
                        <Switch
                          fallback={
                            <div class="lgrow empty">
                              <span class="lgln" />
                              <span class="lgtx">
                                {logState() === "storing"
                                  ? storingText()
                                  : heldHere()
                                    ? `Not started yet: ${heldHere()!.text}${heldHere()!.message ? `\n${heldHere()!.message}` : ""}`
                                    : "waiting for output…"}
                              </span>
                            </div>
                          }
                        >
                          <Match when={deletedHere("logs")}>
                            {(d) => <FilesDeleted deletion={d()} kind="logs" />}
                          </Match>
                          <Match when={logState() === "loading"}>
                            <LogLoading />
                          </Match>
                          <Match when={logState() === "error" && logError()}>
                            {(reason) => <LogError reason={reason()} onRetry={retryLog} />}
                          </Match>
                          <Match when={logState() === "none"}>
                            <div class="lgrow empty">
                              <span class="lgln" />
                              <span class="lgtx">No log output was captured for this try.</span>
                            </div>
                            {/* A Pod that never started (unschedulable, an image
                                that will not pull, a volume that will not mount)
                                printed nothing, so the reason is on the attempt:
                                its failure class and the executor's own account. */}
                            <Show when={scopedFailure()}>
                              {(f) => (
                                <div class="lgrow empty lgwhy">
                                  <span class="lgln" />
                                  <span class="lgtx">
                                    <span class="lgwhy-reason">{f().failure} failure</span>
                                    {f().detail ? `: ${f().detail}` : ""}
                                  </span>
                                </div>
                              )}
                            </Show>
                          </Match>
                        </Switch>
                      }
                    >
                      {(r) => (
                        <Show
                          when={r().marker}
                          fallback={
                            <div class={`lgrow ${r().lvl}`}>
                              <span class="lgln">{r().n}</span>
                              <span class="lgtx">{r().line}</span>
                            </div>
                          }
                        >
                          {(m) => <LogMarkerRow text={m().text} />}
                        </Show>
                      )}
                    </Index>
                  </div>
                </Show>
              </div>
              </Show>
            </Show>

            {/* Results — the scoped attempt's typed values (per-try). */}
            {/* Results: what the selected try wrote, and which try later
                steps read. A later step reads the try of record (the latest
                success in this version, or the version a carried-over step
                came from); when that is not the selected try, a note says so
                and jumps to it. */}
            <Show when={tab() === "results"}>
              <div class="tabpane">
                <Show
                  when={!notRun()}
                  fallback={<p class="empty">this step didn't run in this version</p>}
                >
                <div class="res-head mono">
                  <span>
                    from <b>{scoped() ? label(s().id, scoped()!.id) : s().id}</b>
                  </span>
                  <Show when={consumed() && Object.keys(consumed()!.consumed).length > 0}>
                    <span class="consumed">
                      built on{" "}
                      <For each={Object.entries(consumed()!.consumed)}>
                        {([up, at], i) => (
                          <>
                            <Show when={i() > 0}> · </Show>
                            <span class="consumed-edge">{label(up, at)}</span>
                          </>
                        )}
                      </For>
                    </span>
                  </Show>
                  <span class="grow1" />
                  <Show
                    when={carried()}
                    fallback={
                      <Show
                        when={ofRecordTry()}
                        fallback={<span class="res-rec none">no {noun().toLowerCase()} passed: later steps read nothing</span>}
                      >
                        <Show
                          when={ofRecordTry() === scoped()?.id}
                          fallback={
                            <button
                              type="button"
                              class="ofrec-jump"
                              onClick={() => props.onAttemptSelect(ofRecordTry())}
                              title={`Select the ${noun().toLowerCase()} later steps read`}
                            >
                              later steps read {noun().toLowerCase()} {ofRecordIndex() + 1} →
                            </button>
                          }
                        >
                          <span class="res-rec">later steps read these</span>
                        </Show>
                      </Show>
                    }
                  >
                    {(c) => (
                      <span class="res-rec">
                        later steps read version {c().take}, {noun().toLowerCase()} {c().try}
                      </span>
                    )}
                  </Show>
                </div>
                <Show
                  when={(results()?.length ?? 0) > 0}
                  fallback={<p class="empty">no results published by this try</p>}
                >
                  {/* One row per result: name (and the expression a later
                      step reads it by), type, value. A plain value shows in
                      full; an object or a list shows one line and opens to
                      its formatted JSON, so a large one (an image's build
                      metadata) never stretches the others. */}
                  <div class="res-list">
                    <For each={results()}>
                      {(r) => (
                        <ResultRow
                          name={r.name}
                          expr={`\${{ outputs.${s().id}.${r.name} }}`}
                          type={r.type_name}
                          value={r.value}
                        />
                      )}
                    </For>
                  </div>
                </Show>
                </Show>
              </div>
            </Show>

            {/* Workspace — the scoped attempt's immutable snapshot (per-try). */}
            <Show when={tab() === "workspace"}>
              <div class="tabpane">
                <Show
                  when={!notRun()}
                  fallback={<p class="empty">this step didn't run in this version</p>}
                >
                <Show
                  when={!deletedHere("outputs")}
                  fallback={<FilesDeleted deletion={deletedHere("outputs")!} kind="outputs" />}
                >
                <div class="ws-crumbs mono">
                  <button class="crumb" onClick={() => navTo("")}>
                    {scoped() ? label(s().id, scoped()!.id) : s().id}
                  </button>
                  <For each={crumbs()}>
                    {(c, i) => (
                      <>
                        <span class="sep">/</span>
                        <button class="crumb" onClick={() => goto(i())}>
                          {c}
                        </button>
                      </>
                    )}
                  </For>
                  <Show when={openFile()}>
                    <span class="sep">/</span>
                    <span class="crumb file">{openFile()!.split("/").pop()}</span>
                  </Show>
                </div>

                <Show when={openFile()}>
                  <div class="fileview">
                    <div class="fileview-h">
                      <span class="mono">{openFile()!.split("/").pop()}</span>
                      <a
                        class="fv-dl mono"
                        href={workspaceFileUrl(props.runId, s().id, openFile()!, scoped()?.id)}
                        download={openFile()!.split("/").pop()}
                      >
                        download ↓
                      </a>
                      <button class="fv-close" onClick={() => setOpenFile(null)} title="close">
                        ✕
                      </button>
                    </div>
                    <Show
                      when={!fileBody.loading}
                      fallback={
                        <div class="fileview-body">
                          <span class="lgln" />
                          loading…
                        </div>
                      }
                    >
                      <Show
                        when={!fileBody()?.error}
                        fallback={
                          <div class="fileview-body binary">
                            could not read this file — it may no longer exist in the snapshot
                          </div>
                        }
                      >
                      <Show
                        when={!fileBody()?.binary}
                        fallback={
                          <div class="fileview-body binary">binary file — use download</div>
                        }
                      >
                        <div class="fileview-body mono">
                          <For each={(fileBody()?.text ?? "").replace(/\n$/, "").split("\n")}>
                            {(line, i) => (
                              <div class="fvrow">
                                <span class="lgln">{i() + 1}</span>
                                <span class="lgtx">{line}</span>
                              </div>
                            )}
                          </For>
                        </div>
                      </Show>
                      </Show>
                    </Show>
                  </div>
                </Show>

                <Show when={!openFile()}>
                  <Show
                    when={ws()?.available}
                    fallback={
                      <Show when={!ws.loading} fallback={<p class="empty">loading…</p>}>
                        <div class="ws-fallback">
                          <p class="empty">
                            No snapshot for this try — it's still running, a gate,
                            a backend that doesn't snapshot, or the CAS was cleared.
                          </p>
                          <Show when={props.canDebug && props.onDebugPod}>
                            <BusyButton
                              class="btn btn-ghost btn-sm"
                              onClick={() => props.onDebugPod!()}
                              busy={!!props.debugPodBusy}
                              busyLabel="Opening debug pod…"
                            >
                              <Icon icon="terminal" size={13} /> Explore in a Debug pod →
                            </BusyButton>
                            <p class="subtle">
                              <small>
                                A Debug pod reproduces the step in a fresh Pod — it re-runs,
                                so it shows a reproduction, not this attempt's exact bytes.
                              </small>
                            </p>
                          </Show>
                        </div>
                      </Show>
                    }
                  >
                    <ul class="filelist">
                      <For
                        each={ws()?.entries}
                        fallback={<li class="filerow empty">empty directory</li>}
                      >
                        {(e) => (
                          <li class="filerow">
                            <Show
                              when={e.kind === "dir"}
                              fallback={
                                <button
                                  class="fname asdir"
                                  onClick={() => setOpenFile(filePath(e.name))}
                                >
                                  <Icon icon="file" size={14} class="fico-file" />
                                  {e.name}
                                </button>
                              }
                            >
                              <button class="fname asdir" onClick={() => enter(e.name)}>
                                <Icon icon="folder" size={14} class="fico-dir" />
                                {e.name}
                              </button>
                            </Show>
                            <span class="fsize mono">{e.kind}</span>
                            {/* A symlink's identity (git-bug 1344d1d):
                                the snapshot stores only the target PATH, so
                                show it — opening the entry streams that path,
                                not the target's content. */}
                            <span class="fmeta">
                              {e.kind === "symlink" && e.target ? `→ ${e.target}` : ""}
                            </span>
                          </li>
                        )}
                      </For>
                    </ul>
                  </Show>
                </Show>
                </Show>
                </Show>
              </div>
            </Show>

            {/* Source: the invoke chain, the inputs bound in this Step's
                invocation, and the Step as its launch renders it. */}
            <Show when={tab() === "source"}>
              <div class="tabpane">
                <Show when={origin()} fallback={<p class="empty">{origin.loading ? "loading…" : "Could not load where this Step comes from."}</p>}>
                  {(o) => (
                    <div class="split2">
                      <div>
                        <p class="pane-sub">Invoke chain</p>
                        <ol class="chain">
                          <li>
                            <span class="dot">
                              <Icon icon="file-code" size={12} />
                            </span>
                            <div class="t">
                              <div class="l1">
                                <Pill tone="muted" look="dotted">pipeline</Pill>
                                {/* The file's path; while it loads, a muted mark; for a
                                    Run that kept no file, the pipeline in words. */}
                                <Show
                                  when={manifestPath()}
                                  fallback={
                                    manifestPath.loading ? (
                                      <span class="subtle" aria-label="Loading the file's path">…</span>
                                    ) : (
                                      <span>
                                        {props.pipeline ? `the ${pipelineShortName(props.pipeline)} pipeline` : "the Run's pipeline"}
                                      </span>
                                    )
                                  }
                                >
                                  {(path) => <span class="mono">{path()}</span>}
                                </Show>
                              </div>
                              <div class="lib-src">the Run's own file</div>
                            </div>
                          </li>
                          <For each={o().chain}>
                            {(c, k) => (
                              <li>
                                <span class="dot">
                                  <Icon icon={c.kind === "plugin" ? "shield-check" : "package"} size={12} />
                                </span>
                                <div class="t">
                                  <div class="l1">
                                    <Pill tone="muted" look="dotted">{c.kind === "library" ? "lib" : c.kind}</Pill>
                                    <span class="mono">{c.name}</span>
                                    <span class="lib-hash">{shortHash(c.content_hash)}</span>
                                    <Show when={c.kind !== "plugin"}>
                                      <span class="subtle">
                                        invoked as <span class="mono">{idSegments(s().id).slice(0, k() + 1).join("/")}</span>
                                      </span>
                                    </Show>
                                  </div>
                                  <Show when={c.source}>{(src) => <div class="lib-src">{src()}</div>}</Show>
                                  <Show when={c.kind === "library"}>
                                    <div class="subtle">
                                      {c.yanked ? <span class="plg-killed">yanked in this org</span> : "not yanked"}
                                    </div>
                                  </Show>
                                </div>
                              </li>
                            )}
                          </For>
                          <li>
                            <span class="dot" style={{ "border-color": "var(--emerald)", color: "var(--emerald)" }}>
                              <Icon icon="container" size={12} />
                            </span>
                            <div class="t">
                              <div class="l1">
                                <Pill tone="muted" look="dotted">step</Pill>
                                <span class="mono">{idSegments(s().id).pop()}</span>
                                <span class="subtle">
                                  → <span class="mono">{s().id}</span> in this Run
                                </span>
                              </div>
                            </div>
                          </li>
                        </ol>
                      </div>
                      <div>
                        <p class="pane-sub">Inputs in this invocation's scope</p>
                        <Show when={o().inputs.length > 0} fallback={<p class="empty">none: a Step in the Pipeline file reads the Run's parameters</p>}>
                          <table class="table inputs-tbl">
                            <thead>
                              <tr>
                                <th>Input</th>
                                <th>Bound</th>
                                <th>Kind</th>
                              </tr>
                            </thead>
                            <tbody>
                              <For each={o().inputs}>
                                {(i) => (
                                  <tr>
                                    <td class="mono">{i.name}</td>
                                    <td class="mono">{boundValueText(i)}</td>
                                    <td class="subtle">{i.kind}</td>
                                  </tr>
                                )}
                              </For>
                            </tbody>
                          </table>
                        </Show>
                        <p class="pane-sub" style={{ "margin-top": "14px" }}>Rendered at launch</p>
                        <Show when={o().rendered} fallback={<p class="empty">{o().render_note ?? "not rendered"}</p>}>
                          {(r) => (
                            <pre class="rendered">
                              {`image    ${r().image}\ncommand  ${r().command.join(" ")}${r()
                                .env.map(([k, v], n) => `\n${n === 0 ? "env      " : "         "}${k}=${v}`)
                                .join("")}`}
                            </pre>
                          )}
                        </Show>
                      </div>
                    </div>
                  )}
                </Show>
              </div>
            </Show>

            {/* A plugin gate: who releases it, its expiry, the
                inputs rendered when it was reached, and its typed outputs. */}
            <Show when={tab() === "gate" ? s().plugin_gate : null}>
              {(g) => {
                const state = () => pluginGateState(s());
                const left = () => (g().expires_at != null ? g().expires_at! - (props.now ?? Date.now()) : null);
                const bound = (name: string) => origin()?.inputs.find((i) => i.name === name);
                return (
                  <div class="tabpane">
                    <div class="gp">
                      <div class="gp-card">
                        <h4>Who releases it</h4>
                        <div class="gp-big gp-name">
                          {g().releaser}
                        </div>
                        <div class="gp-line">
                          <Show
                            when={g().plugin_state === "killed"}
                            fallback={
                              <>
                                <span class={g().plugin_state === "unreadable" ? "plg-killed" : "plg-enabled"}>
                                  ● {g().plugin_state ?? "not installed"}
                                </span>{" "}
                                · gate{" "}
                                <span class="mono">{g().gate}</span>
                              </>
                            }
                          >
                            <span class="plg-killed">● killed</span>
                            {g().killed_by ? ` by ${g().killed_by}` : ""}
                            {g().killed_at ? ` · ${absTime(g().killed_at!)}` : ""}
                          </Show>
                        </div>
                        <Show when={gateConnections(g().connections)}>
                          {(c) => (
                            <div class="gp-line" title={GATE_CONNECTION_TITLE}>
                              {c().label}{" "}
                              <For each={c().items}>
                                {(it, i) => (
                                  <>
                                    {i() > 0 ? ", " : ""}
                                    {it.slot ? `${it.slot}: ` : ""}
                                    <span class="mono">{it.name}</span>
                                  </>
                                )}
                              </For>{" "}
                              · chosen when the Run was created
                            </div>
                          )}
                        </Show>
                        <div class="gp-line">
                          Only {g().installation} can pass this gate. Anyone with write access to the
                          Project can reject it with a reason. Nobody can approve it in the plugin's
                          place.
                        </div>
                      </div>
                      <div class="gp-card">
                        <h4>Expiry</h4>
                        <Show
                          when={g().expires_at != null}
                          fallback={<div class="gp-line">The wait has not started: the gate is not reached yet.</div>}
                        >
                          <div
                            class={`gp-big ${state() === "released" ? "good" : state() === "expired" || state() === "rejected" ? "bad" : state() === "waiting" || state() === "killed" ? "warn" : ""}`}
                          >
                            {state() === "waiting" || state() === "killed"
                              ? `${clock(left()!)} left`
                              : state() === "unknown"
                                ? "—"
                                : state()}
                          </div>
                          <div class="bar">
                            <i
                              style={{
                                width: `${state() === "expired" ? 100 : expiryPercent(g().waiting_since!, g().expires_at!, state() === "released" || state() === "rejected" ? (s().gate_resolution?.at ?? props.now ?? 0) : (props.now ?? Date.now()))}%`,
                                background: left() != null && clockLow(left()!) && state() === "waiting" ? "var(--danger)" : undefined,
                              }}
                            />
                          </div>
                          <div class="gp-line">
                            reached {absTime(g().waiting_since!)} ·{" "}
                            <span class="mono">expires_after: {g().expires_after}</span>
                            {state() === "waiting" || state() === "killed"
                              ? ` · fails at ${absTime(g().expires_at!)} if not released`
                              : s().gate_resolution && state() !== "unknown"
                                ? ` · ${state()} ${absTime(s().gate_resolution!.at)}`
                                : ""}
                          </div>
                        </Show>
                      </div>
                      <div class="gp-card">
                        <h4>Inputs · rendered when the gate was reached</h4>
                        <Show
                          when={g().inputs && typeof g().inputs === "object"}
                          fallback={<div class="gp-line">Rendered when the gate is reached.</div>}
                        >
                          <table class="table">
                            <tbody>
                              <For each={Object.entries((g().inputs ?? {}) as Record<string, unknown>)}>
                                {([k, v]) => (
                                  <tr>
                                    <td class="mono">{k}</td>
                                    <td class="mono">{gateInputText(v)}</td>
                                    <td class="subtle mono">
                                      {boundSourceText(bound(k))}
                                    </td>
                                  </tr>
                                )}
                              </For>
                            </tbody>
                          </table>
                        </Show>
                      </div>
                      <div class="gp-card">
                        <h4>Outputs</h4>
                        <Show when={g().outputs.length > 0} fallback={<div class="gp-line">This gate returns no outputs.</div>}>
                          <For each={g().outputs}>
                            {(o) => (
                              <div class="gp-line">
                                <span class="mono">{o.name}</span>{" "}
                                <Pill tone="copper" look="dotted">
                                  {o.type}
                                </Pill>
                                {o.value !== undefined && o.value !== null ? (
                                  <>
                                    {" "}= <span class="mono">{typeof o.value === "string" ? o.value : JSON.stringify(o.value)}</span> · by{" "}
                                    <b>{g().releaser}</b>
                                  </>
                                ) : state() === "waiting" || state() === "killed" ? (
                                  <>: set by {g().installation} when it releases the gate</>
                                ) : (
                                  <> was never set; Steps that read it did not run</>
                                )}
                                {" "}· read as <span class="mono">{`\${{ outputs.${s().id}.${o.name} }}`}</span>
                              </div>
                            )}
                          </For>
                        </Show>
                      </div>
                    </div>
                  </div>
                );
              }}
            </Show>
          </>
        )}
      </Show>
    </div>
    </div>
  );
}
