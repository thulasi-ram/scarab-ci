// Run detail, top to bottom:
// - the run header: breadcrumb, `#N` and the run's title, status, New run or
//   Cancel run, a ⋯ menu (Keep workspace snapshots, Copy run ID), and a
//   provenance line (trigger, branch and commit, pipeline, timing, and the
//   version selector);
// - a notice slot: gate approvals, the read-only banner of an older version,
//   the yank note, the retention note and the run's policy decisions;
// - a summary line: which steps failed first, or what is running and waiting;
// - the run tabs: Pipeline, Artifacts, Activity and Manifest;
// - in Pipeline, the step graph or the step list, then the step pane for the
//   selected step: its header and actions, its try tabs, the selected try's
//   status line, and its content tabs. The step pane stays mounted while
//   another run tab is open, so a log stream does not restart;
// - in Artifacts, the run's files grouped by step; in Activity, its events;
//   in Manifest, the Pipeline file it was created from, each step's result
//   beside the line that defines it.
// Versions and tries are derived from the event log; "Take" and "Attempt"
// never show. Picking an older version turns the page into a read-only view
// of the run as it stood then. The selected step, version, try and tab live in
// the URL (steps by index, never by name).
import {
  batch,
  createSignal,
  createEffect,
  createMemo,
  createResource,
  on,
  onMount,
  onCleanup,
  untrack,
  For,
  Show,
} from "solid-js";
import { useParams, useNavigate, useSearchParams } from "@solidjs/router";
import {
  getRun,
  fetchEvents,
  rerunStep,
  retryStep,
  cancelRun,
  approveGate,
  rejectGate,
  isTerminal,
  relaunchParams,
  runParams,
  listArtifacts,
  artifactUrl,
  repoForgeUrl,
  listServices,
  fetchRerunPlan,
  pinSnapshots,
  unpinSnapshots,
  type RunStatus,
  type RunEvent,
  type StepStatus,
  type Artifact,
  type Service,
  type RerunPlan,
  type RetentionInfo,
} from "../api/client";
import { activeInfraConditions, infraReasonText, NODE_WAIT_REASONS, type ActiveInfraCondition } from "../events";
import {
  deriveTakes,
  replayTake,
  versionRows,
  stepTiming,
  attemptPlaces,
  visibleArtifacts as visibleArtifactsIn,
  type Take,
  type TakeView,
  versionChanges,
} from "../takes";
import { stripTries as stripTriesOf } from "../attempts";
import {
  actionableGateIds,
  actionableGates,
  addedByEnvironment,
  addedByLabel,
  approvalNote,
  approvalReleaseIn,
  environmentGateLabel,
  stepGateEnvironment,
  stepGateKind,
  gateBlockers,
  gateNoteFor,
  gateNoteOn,
  gateStatus,
  gateWaitHint,
  isApprovable,
  isRejectable,
  openWait,
  rejectReasonError,
  type GateNote,
} from "../gates";
import { isWidened, rerunLabel, rerunTitle, retentionNote, widenedNote } from "../snapshot-retention";
import { planDivergence, type ConfirmKind } from "../rerun-confirm";
import { clock, clockLow, isYankRefusal, rerunYank, yankNote } from "../run-origin";
import {
  clampRunUrl,
  defaultSelection,
  parseRunUrl,
  runSummary,
  runUrlParams,
  stepDisplayName,
  type PaneTabParam,
  type RunTabParam,
  type RunUrlState,
  statusWord,
  allowedFailuresText,
  allowedTryOf,
  failedSteps,
  isAllowedFailure,
  versionStatus,
} from "../run-page";
import {
  activityView,
  artifactFilterCounts,
  artifactsInScope,
  triggerLine,
  waitApprovers,
  type WaitResolution,
} from "../run-tabs";
import { triggerText } from "../trigger";
import RunFacts from "../components/RunFacts";
import { pipelineShortName } from "../schedules";
import StatusBadge from "../components/StatusBadge";
import RunPolicies, { useRunPolicyDecisions } from "../components/RunPolicies";
import { RunWithheldNotices } from "../components/Withheld";
import { GateKindChip } from "../components/GateInbox";
import Icon from "../components/Icon";
import { HomeCrumb, RepoCrumb } from "../components/PageCrumbs";
import Doodle from "../components/Doodle";
import Dag, { type DagStep, type DagService, type DagControls } from "../components/Dag";
import StepList from "../components/StepList";
import VersionRibbon from "../components/VersionRibbon";
import { reusedOfRecord, type VersionRow } from "../takes";
import StepPane, { type PaneTab } from "../components/StepPane";
import ServicePane from "../components/ServicePane";
import PluginSpace from "../components/PluginSpace";
import { type PluginFrameDto, pluginFramesOf } from "../api/pluginFrames";
import { type FrameDownState, frameKey, gatesOf, goneState, namesStep } from "../plugin-frame";
import { type FilmstripTry } from "../attempts";
import DebugShell from "../components/DebugShell";
import RerunConfirm from "../components/RerunConfirm";
import CancelRunConfirm from "../components/CancelRunConfirm";
import BusyButton, { useAction, useBusy } from "../components/BusyButton";
import { failureText } from "../busy";
import RunMoreMenu from "../components/RunMoreMenu";
import RunArtifacts from "../components/RunArtifacts";
import RunActivity from "../components/RunActivity";
import RunManifest, { loadRunManifest } from "../components/RunManifest";
import RunInputs from "../components/RunInputs";
import RunPipelineDialog from "../components/RunPipelineDialog";
import { relaunchAt, relaunchPipeline, type FormRef } from "../dispatch-request";

const POLL_MS = 1200;

/** The step tab as the URL names it (absent = Logs; a gate's tab is not kept). */
const paneTabParam = (t: PaneTab): PaneTabParam | undefined =>
  t === "results" || t === "workspace" || t === "source" ? t : undefined;

/** A run tab: Pipeline (absent from the URL), Artifacts, Activity, Inputs or Manifest. */
type RunTab = "pipeline" | RunTabParam;

export default function RunDetail() {
  const params = useParams();
  const nav = useNavigate();
  const [searchParams, setSearchParams] = useSearchParams();
  const id = () => params.id!;
  const org = () => params.org!;
  const repo = () => params.repo!;

  // The URL's selection, read once: it beats the default selection on load.
  const urlInit: RunUrlState = parseRunUrl(searchParams);
  // The open run tab, and the step the Artifacts tab is narrowed to (set by a
  // step header's "N artifacts" link or the URL's `from`, cleared by "Show
  // all").
  const [runTab, setRunTab] = createSignal<RunTab>(urlInit.tab ?? "pipeline");
  const [artifactStep, setArtifactStep] = createSignal<string | null>(null);
  const openArtifacts = (step: string | null) => {
    setArtifactStep(step);
    setRunTab("artifacts");
  };

  const [run, setRun] = createSignal<RunStatus | null>(null);
  // A 1s tick for plugin gate expiry clocks and the step header's timers.
  const [nowTick, setNowTick] = createSignal(Date.now());
  const clockTimer = setInterval(() => setNowTick(Date.now()), 1000);
  onCleanup(() => clearInterval(clockTimer));
  /** Time left on an open plugin gate's wait, in ms, or null. */
  const gateLeft = (s: StepStatus): number | null => {
    const at = s.plugin_gate?.expires_at;
    return at != null ? at - nowTick() : null;
  };
  /** The Environment the Run names, with its display name. */
  const runEnv = () => run()?.environment ?? null;
  const [events, setEvents] = createSignal<RunEvent[]>([]);
  const [live, setLive] = createSignal(true);
  const [sel, setSel] = createSignal<string | null>(null);
  // Each gate's last approve/reject note, kept with its wait (gateNoteFor).
  const [gateNotes, setGateNotes] = createSignal<Record<string, GateNote>>({});
  // Reject: the gate whose in-page reason form is open, its draft reason, and
  // the gate a reject is in flight for. Confirmation is the form itself (a
  // required reason and an explicit second click), never a browser
  // `confirm()`, which the embedded viewers refuse.
  const [rejectFor, setRejectFor] = createSignal<string | null>(null);
  const [rejectReason, setRejectReason] = createSignal("");
  // The wait the open reason form rejects, taken when the form opened: a
  // poll that brings a new wait while the reason is typed does not move it.
  const [rejectWait, setRejectWait] = createSignal<string | null>(null);
  // Approve and Reject run per gate, keyed by its id: a request on one gate
  // leaves the other gates' buttons alone.
  const gateActs = useBusy();
  // The try the user picked, or null to follow the latest.
  const [selAttempt, setSelAttempt] = createSignal<string | null>(null);
  // A step's docked sidecar the user clicked: its `services:` index, or null.
  // Focuses that container in the StepPane Logs tab. Cleared whenever the
  // selection moves to a node or the version changes.
  const [focusSidecar, setFocusSidecar] = createSignal<number | null>(null);
  // Graph or List in the Pipeline panel.
  const [view, setView] = createSignal<"graph" | "list">("graph");
  // The List view's filter, switched from the pipeline bar.
  const [listFilter, setListFilter] = createSignal<"all" | "failed">("all");
  // The step tab, mirrored from StepPane for the URL.
  const [paneTab, setPaneTab] = createSignal<PaneTab>(urlInit.ptab ?? "logs");
  // The initial selection (URL, else default) has been applied; the URL is
  // written only after that.
  const [loaded, setLoaded] = createSignal(false);
  // A try to select once the step/version change below has reset the try.
  let pendingTry: string | null = null;
  // A shared service the URL named, applied once the services list loads.
  let pendingService: number | null = null;
  // The user picked a node or a version before the first selection was
  // applied: the URL's and the default selection then leave it alone.
  let userPicked = false;

  // Selecting a node (step OR shared service) clears any sidecar focus;
  // clicking a docked sidecar chip selects its step AND focuses that container.
  const selectNode = (target: string) => {
    userPicked = true;
    setSel(target);
    setFocusSidecar(null);
  };
  const selectSidecar = (stepId: string, index: number) => {
    userPicked = true;
    setSel(stepId);
    setFocusSidecar(index);
  };
  // The graph's zoom controls, handed up by <Dag> on mount so the panel
  // header's fit / ＋ / － buttons can drive them.
  const [dagControls, setDagControls] = createSignal<DagControls | null>(null);
  // The rerun PREVIEW for the selected step: whether expired workspace
  // snapshots widen the rerun upstream, resolved before the click so the
  // button can say which it is.
  const [plan, setPlan] = createSignal<RerunPlan | null>(null);
  // "Preview still loading" vs "preview FAILED", for the confirm popover: both
  // still allow confirm (disclosure, never prevention).
  const [planFailed, setPlanFailed] = createSignal(false);
  // The workspace-snapshot pin, mirrored locally so the toggle re-renders from
  // what the pin endpoint returned.
  const [pinState, setPinState] = createSignal<RetentionInfo | null>(null);
  const [shellOpen, setShellOpen] = createSignal(false);
  // The viewed version (1-based), or null = latest. Only a CLOSED version is a
  // read-only view; picking the latest clears back to live.
  const [viewTake, setViewTake] = createSignal<number | null>(null);

  const stepList = (): StepStatus[] => run()?.steps ?? [];

  // --- Versions: derived from the event log, stored nowhere. ---
  const takes = (): Take[] => deriveTakes(events());
  const latestTakeN = () => takes().length;
  const viewing = (): Take | null => {
    const n = viewTake();
    if (n === null || n >= latestTakeN()) return null;
    return takes().find((t) => t.n === n) ?? null;
  };
  const timeTraveling = () => viewing() !== null;
  // Pick a version from the header or the graph strip; null is the latest.
  const pickVersion = (n: number | null) => {
    userPicked = true;
    setViewTake(n);
    setFocusSidecar(null);
  };
  // A closed version's view is a replay of the log up to the rerun that
  // closed it. Null on the latest version.
  const takeView = (): TakeView | null => {
    const t = viewing();
    return t ? replayTake(events(), takes(), t) : null;
  };
  // The version whose tries the page shows, the latest included.
  const selectedTake = (): Take | null => {
    const ts = takes();
    if (!ts.length) return null;
    const n = viewTake();
    if (n === null) return ts[ts.length - 1];
    return ts.find((t) => t.n === n) ?? ts[ts.length - 1];
  };
  // The selected version's replay, computed for the latest version too: its
  // window runs from the last rerun to now, so streaming tries fold in live.
  const scopedView = (): TakeView | null => {
    const t = selectedTake();
    return t ? replayTake(events(), takes(), t) : null;
  };
  // The selected version's tries of a step: `[]` for a step carried forward
  // untouched, so it reads as "didn't run in this version".
  const stepWindow = (stepId: string | null): string[] | null =>
    stepId ? (scopedView()?.windowAttempts[stepId] ?? []) : null;
  // Events as of the version in view: truncated at the boundary while viewing
  // an older version.
  const visibleEvents = () => {
    const t = viewing();
    return t ? events().slice(0, t.endIdx) : events();
  };

  // Selection id space: a step is `"<stepId>"`; a shared service is
  // `"service:<name>"`. A service selection routes to ServicePane.
  const SERVICE_PREFIX = "service:";
  const isServiceSel = () => sel()?.startsWith(SERVICE_PREFIX) ?? false;
  const selectedService = (): DagService | null => {
    if (!isServiceSel()) return null;
    const name = sel()!.slice(SERVICE_PREFIX.length);
    return dagServices().find((s) => s.name === name) ?? { name, status: "pending" };
  };

  const selectedStep = () => stepList().find((s) => s.id === sel()) ?? null;

  // Plugin frames: every frame the Run detail has listed while this page is
  // open, by key. A frame the detail stops listing keeps its space, which
  // then says the plugin is turned off or uninstalled.
  // The page may be reused for another Run, so the memory names its Run, and
  // every key holds the Run id: a frame space is never reused for another Run.
  const [frameMemory, setFrameMemory] = createSignal<{ run: string; frames: Record<string, PluginFrameDto> }>({
    run: "",
    frames: {},
  });
  const seenFrames = () => {
    const m = frameMemory();
    return m.run === run()?.id ? m.frames : {};
  };
  createEffect(() => {
    const r = run();
    if (!r) return;
    const m = untrack(frameMemory);
    const seen = m.run === r.id ? m.frames : {};
    const fresh = pluginFramesOf(r).filter((f) => !seen[frameKey(r.id, f)]);
    if (fresh.length > 0 || m.run !== r.id) {
      setFrameMemory({ run: r.id, frames: { ...seen, ...Object.fromEntries(fresh.map((f) => [frameKey(r.id, f), f])) } });
    }
  });
  const frameGone = (key: string): FrameDownState | null => {
    const r = run();
    if (pluginFramesOf(r).some((f) => r && frameKey(r.id, f) === key)) return null;
    const gates = gatesOf(run()?.steps ?? [], seenFrames()[key]?.installation_name ?? "");
    return goneState(gates[0]?.plugin_gate?.plugin_state, gates.length > 0);
  };
  // The frames below the selected step's pane, and below the step graph.
  const stepFrameKeys = () => {
    const s = selectedStep();
    return s
      ? Object.entries(seenFrames())
          .filter(([, f]) => f.point === "step_panel" && namesStep(f.step, s))
          .map(([k]) => k)
      : [];
  };
  const runFrameKeys = () =>
    Object.entries(seenFrames())
      .filter(([, f]) => f.point === "run_panel")
      .map(([k]) => k);
  // The selected step's try that its allowed mark is about, in the version in
  // view: an older version reads the mark from its own replay.
  const selectedAllowedTry = (): string | null => {
    const s = selectedStep();
    if (!s) return null;
    const tv = takeView();
    return tv
      ? allowedTryOf({ status: tv.status[s.id] ?? "pending", allowed_failure: tv.allowed[s.id], lastTry: tv.asOf[s.id] })
      : allowedTryOf({ ...s, lastTry: s.attempt_list?.[s.attempt_list.length - 1]?.id });
  };
  const selectedStatus = () => {
    const tv = takeView();
    const s = sel();
    if (tv && s) return tv.status[s];
    return selectedStep()?.status;
  };
  const selectedRunning = () => selectedStatus() === "running" && !timeTraveling();
  // Rerun/retry are blocked when a prerequisite FAILED: only {succeeded,
  // skipped} prerequisites permit the action. Uses live statuses (the action
  // targets the latest version).
  const prereqBlocker = (stepId: string | null): string | null => {
    if (!stepId) return null;
    const by = new Map(stepList().map((s) => [s.id, s.status]));
    const s = stepList().find((x) => x.id === stepId);
    return (
      (s?.needs ?? []).find((d) => {
        const st = by.get(d);
        return st !== "succeeded" && st !== "skipped";
      }) ?? null
    );
  };
  // A running step attaches to its live Pod; a finished one is reproduced in a
  // fresh debug Pod. Debug pod is the ONE action allowed while viewing an older
  // version (it mutates nothing durable).
  const shellMode = (): "attach" | "debug-pod" => (selectedRunning() ? "attach" : "debug-pod");
  const canShell = () =>
    !!sel() && ["running", "succeeded", "failed"].includes(String(selectedStatus() ?? ""));

  // Per-step wall-clock from the event log, scoped to the version in view.
  const timingOf = (): Record<string, { start?: number; end?: number }> =>
    stepTiming(visibleEvents(), scopedView()?.windowAttempts ?? null);

  // The infra conditions holding a running step's current try back right now
  // (no node, an image that will not pull). Live view only.
  const heldNow = createMemo((): Record<string, ActiveInfraCondition> => {
    if (timeTraveling()) return {};
    const infra = activeInfraConditions(events());
    const out: Record<string, ActiveInfraCondition> = {};
    for (const s of stepList()) {
      const h = infra[s.id];
      const latest = s.attempt_list?.[s.attempt_list.length - 1]?.id;
      if (s.status === "running" && h && (!latest || h.attempt === latest)) out[s.id] = h;
    }
    return out;
  });

  // Reused: a step with a carried-forward verdict but no tries in the version
  // in view (a partial rerun left it alone). A step with no tries that is
  // pending (re-armed by a rerun, not started yet) was not reused.
  const isReused = (status: string | undefined, attempts: number): boolean =>
    !!scopedView() && attempts === 0 && ["succeeded", "failed", "skipped"].includes(status ?? "");
  const selectedReused = (): boolean => {
    const id = sel();
    if (!id) return false;
    const sv = scopedView();
    const tv = takeView();
    const status = tv ? (tv.status[id] ?? "pending") : selectedStep()?.status;
    return isReused(status, sv ? (sv.attempts[id] ?? 0) : (selectedStep()?.attempts ?? 0));
  };

  // The selected step's Pod has no node yet: there is nothing to shell into.
  const unscheduled = (): boolean => {
    const h = sel() ? heldNow()[sel()!] : undefined;
    return !!h && NODE_WAIT_REASONS.has(h.reason);
  };

  // Graph nodes: the graph shape + status. Live: the run object. An older
  // version: the replayed statuses and try counts as of its boundary.
  const dagSteps = (): DagStep[] => {
    const timing = timingOf();
    const tv = takeView();
    const sv = scopedView();
    const held = heldNow();
    return stepList().map((s) => {
      const t = timing[s.id];
      const h = held[s.id];
      const status = tv ? (tv.status[s.id] ?? "pending") : s.status;
      // Tries in the version in view only.
      const win = sv ? (sv.windowAttempts[s.id] ?? []) : null;
      const attempts = sv ? (sv.attempts[s.id] ?? 0) : s.attempts;
      const failedTries = (s.attempt_list ?? []).filter(
        (a) => (win === null || win.includes(a.id)) && a.outcome === "failed",
      ).length;
      const reused = isReused(status, attempts);
      return {
        id: s.id,
        status,
        attempts,
        failedTries,
        reused,
        needs: s.needs ?? [],
        gate: s.gate,
        deploy: s.deploy,
        // An older version reads the mark from its own last try's verdict.
        allowedFailure: isAllowedFailure({ status, allowed_failure: tv ? tv.allowed[s.id] : s.allowed_failure }),
        // The gate verdict line describes the run NOW, so it is dropped while
        // viewing an older version.
        note: tv
          ? null
          : ((h
              ? {
                  tone: "warning" as const,
                  text: infraReasonText(h.reason),
                  detail: h.message ? `${h.reason}: ${h.message}` : h.reason,
                  since: h.since,
                }
              : null) ??
            gateStatus(s) ??
            (s.attempt_list?.[s.attempt_list.length - 1]?.failure === "config" &&
            isYankRefusal(s.attempt_list[s.attempt_list.length - 1]!.failure_detail)
              ? { tone: "failed" as const, text: "refused · yanked" }
              : null) ??
            (s.plugin_gate && gateLeft(s) != null && ["pending", "ready"].includes(s.status)
              ? { tone: "waiting" as const, text: `${clock(gateLeft(s)!)} left` }
              : null) ??
            (approvalReleaseIn(s, nowTick()) != null
              ? { tone: "waiting" as const, text: `releases in ${clock(approvalReleaseIn(s, nowTick())!)}` }
              : null)),
        approvalGate: environmentGateLabel(s, runEnv()) !== null,
        addedBy: addedByLabel(s, runEnv()),
        runningSince:
          !tv && s.status === "running" ? (s.attempt_list?.[s.attempt_list.length - 1]?.started_at ?? null) : null,
        durationMs: t?.start != null && t?.end != null ? t.end - t.start : null,
        services: s.services,
        uses: s.uses,
        origin: s.origin,
      };
    });
  };

  // A library version this Run uses that is yanked now: a Rerun or Retry
  // that would launch a Step from it is refused every time.
  const yanks = () => run()?.yanked_libraries ?? [];
  const rerunBlockedByYank = () =>
    rerunYank(sel(), stepList().map((s) => ({ id: s.id, needs: s.needs ?? [] })), yanks());

  // The selected step's tries in the version in view, from the event log.
  const stripTries = (): FilmstripTry[] => {
    const s = selectedStep();
    if (!s) return [];
    return stripTriesOf(visibleEvents(), s.id, s.attempt_list ?? [], stepWindow(sel()));
  };
  // The try scoping the step pane: the picked one, else the version's
  // frontier, else the latest. The same resolution StepPane uses.
  const stripActiveAttempt = (): string | null => {
    const ts = stripTries();
    if (!ts.length) return null;
    const want = selAttempt() ?? (sel() ? (scopedView()?.frontier[sel()!] ?? null) : null);
    return ts.find((t) => t.id === want)?.id ?? ts[ts.length - 1].id;
  };
  // An older try is selected: Debug pod reproduces the latest one, so it is
  // disabled until the latest is selected.
  const olderTrySelected = () => {
    const ts = stripTries();
    return ts.length > 1 && stripActiveAttempt() !== ts[ts.length - 1].id;
  };

  // The repo's forge web base (for commit/PR deep links), from the registry.
  const [repoUrl] = createResource(
    () => [org(), repo()] as const,
    ([o, r]) => repoForgeUrl(o, r).catch(() => null),
  );

  const [artifacts, { refetch: refetchArtifacts }] = createResource(id, (rid) =>
    listArtifacts(rid).catch(() => [] as Artifact[]),
  );

  // Shared services render as peer nodes in the graph. Polled alongside a
  // live run; a terminal run's set is fixed.
  const [svcTick, setSvcTick] = createSignal(0);
  createEffect(() => {
    if (!(live() && !timeTraveling())) return;
    const t = setInterval(() => setSvcTick((n) => n + 1), 2000);
    onCleanup(() => clearInterval(t));
  });
  const [services] = createResource(
    () => [id(), svcTick()] as const,
    ([rid]) => listServices(rid).catch(() => [] as Service[]),
  );

  // The graph's shared-service nodes: the `/services` projection UNION every
  // name a step declares in `uses:`, so a declared but unstarted service still
  // shows as pending.
  const dagServices = (): DagService[] => {
    const fromApi = services() ?? [];
    const byName = new Map(fromApi.map((s) => [s.name, s]));
    const names: string[] = fromApi.map((s) => s.name);
    for (const s of stepList()) {
      for (const u of s.uses ?? []) if (!names.includes(u)) names.push(u);
    }
    return names.map((name) => ({ name, status: byName.get(name)?.status ?? "pending" }));
  };

  // Artifact copies visible in the version in view (pure, in takes.ts).
  const visibleArtifacts = (): Artifact[] => visibleArtifactsIn(artifacts() ?? [], takeView());
  const distinctNames = (rows: Artifact[]) => new Set(rows.map((a) => a.name)).size;
  // The step header's count: what the Artifacts tab shows when narrowed to
  // that step (one copy per file of that step).
  const stepArtifacts = (stepId: string | null): number =>
    stepId ? artifactFilterCounts(artifactsInScope(visibleArtifacts(), stepId)).record : 0;

  let poll: ReturnType<typeof setInterval> | undefined;

  // Timing from the event log: first event = created; the view's end is the
  // boundary instant while viewing an older version, else the latest event.
  const startedAt = () =>
    visibleEvents().length ? Math.min(...visibleEvents().map((e) => e.at)) : null;
  const finishedAt = () => {
    const t = viewing();
    if (t) return t.closedAt;
    return run() && isTerminal(run()!.status) && events().length
      ? Math.max(...events().map((e) => e.at))
      : null;
  };

  // Gates a person can act on now: open, and nothing before them unfinished.
  const readyGates = (steps: StepStatus[]): string[] => {
    const need = (sid: string) => steps.find((s) => s.id === sid);
    return actionableGates(steps)
      .filter((g) => gateBlockers(g, need).length === 0)
      .map((g) => g.id);
  };

  // The first selection: the URL's, where it exists in this run, else the
  // default (a gate waiting for a decision, the first root failure, …). A
  // node or version the user picked while the page waited stays as it is.
  function applyInitialSelection(status: RunStatus, evs: RunEvent[]) {
    const ts = deriveTakes(evs);
    const triesIn = (stepIdx: number, version: number): string[] => {
      const t = ts[version - 1];
      const step = status.steps[stepIdx];
      return t && step ? (replayTake(evs, ts, t).windowAttempts[step.id] ?? []) : [];
    };
    const want = clampRunUrl(urlInit, {
      steps: status.steps.length,
      services: null,
      versions: ts.length,
      triesOf: (i, v) => triesIn(i, v).length,
    });
    if (want.from !== undefined && artifactStep() === null) setArtifactStep(status.steps[want.from]!.id);
    if (userPicked) return;
    if (want.v !== undefined) setViewTake(want.v);
    if (want.step !== undefined) {
      if (want.try !== undefined) pendingTry = triesIn(want.step, want.v ?? ts.length)[want.try - 1] ?? null;
      setSel(status.steps[want.step]!.id);
      return;
    }
    if (want.service !== undefined) pendingService = want.service;
    const infra = activeInfraConditions(evs);
    const held = status.steps.filter((s) => s.status === "running" && infra[s.id]).map((s) => s.id);
    setSel(defaultSelection({ steps: status.steps, gates: readyGates(status.steps), held }));
  }

  // How many tries have finished, last time the run was read: the artifact
  // list is read again when it changes, since a finished try may have
  // published files.
  let finishedTries: number | null = null;

  // Failed reads of the events in a row. After EVENTS_TRIES of them the page
  // stops waiting: it applies the first selection without the events and
  // writes the URL. A live run's polls still read the events later.
  const EVENTS_TRIES = 3;
  let eventFailures = 0;

  async function refresh() {
    const [status, evs] = await Promise.all([
      getRun(id()),
      // A failed read keeps the events already shown (null), rather than
      // replacing them with none.
      fetchEvents(id()).catch(() => null),
    ]);
    eventFailures = evs ? 0 : eventFailures + 1;
    const gaveUp = eventFailures >= EVENTS_TRIES;
    batch(() => {
      setRun(status);
      if (evs) setEvents(evs);
      // First load only: later polls never move the selection. It waits for
      // the events: without them the run has one version and no tries, and
      // the URL's version and try would be dropped. The next poll tries
      // again, up to EVENTS_TRIES reads.
      if (!loaded() && status.steps.length && (evs || gaveUp)) {
        applyInitialSelection(status, evs ?? []);
        setLoaded(true);
      }
    });
    const finished = status.steps.reduce(
      (n, s) => n + (s.attempt_list ?? []).filter((a) => a.outcome !== "running").length,
      0,
    );
    let readArtifacts = finishedTries !== null && finished !== finishedTries;
    finishedTries = finished;
    if (isTerminal(status.status)) {
      if (live()) readArtifacts = true;
      setLive(false);
      // Keep polling until the first selection is applied (the events
      // loaded, or the page stopped waiting for them).
      if (poll && (loaded() || !status.steps.length)) {
        clearInterval(poll);
        poll = undefined;
      }
    }
    if (readArtifacts) void refetchArtifacts();
  }

  onMount(async () => {
    await refresh();
    if (live() || !loaded()) poll = setInterval(() => void refresh(), POLL_MS);
  });
  onCleanup(() => {
    if (poll) clearInterval(poll);
  });

  // Selecting a step or switching versions resets the try to follow the
  // latest, unless a link asked for a particular try (`pendingTry`).
  createEffect(
    on([sel, viewTake], () => {
      setSelAttempt(pendingTry);
      pendingTry = null;
    }),
  );

  // A shared service the URL named: selected once the list has loaded, or
  // dropped when the run has no service at that index.
  createEffect(() => {
    if (pendingService === null || services.state !== "ready") return;
    const list = dagServices();
    const n = pendingService;
    pendingService = null;
    if (n < list.length) selectNode(`${SERVICE_PREFIX}${list[n]!.name}`);
  });

  // The URL follows the selection, with `replace` so a click adds no history
  // entry. Compared as a string so a poll that changes nothing writes nothing.
  // A key to remove is `undefined`, which JSON drops, so it travels as `null`
  // and turns back into `undefined` for the router.
  const urlState = createMemo((): string => {
    if (!loaded()) return "";
    const r = run();
    if (!r) return "";
    const s = sel();
    const st: RunUrlState = {};
    const rt = runTab();
    if (rt !== "pipeline") st.tab = rt;
    const only = artifactStep();
    if (rt === "artifacts" && only) {
      const i = r.steps.findIndex((x) => x.id === only);
      if (i >= 0) st.from = i;
    }
    const pt = paneTabParam(paneTab());
    if (pt) st.ptab = pt;
    if (s?.startsWith(SERVICE_PREFIX)) {
      const i = dagServices().findIndex((x) => `${SERVICE_PREFIX}${x.name}` === s);
      if (i >= 0) st.service = i;
    } else if (s) {
      const i = r.steps.findIndex((x) => x.id === s);
      if (i >= 0) st.step = i;
      const a = selAttempt();
      if (a) {
        const ti = stripTries().findIndex((t) => t.id === a);
        if (ti >= 0) st.try = ti + 1;
      }
    }
    const v = viewing();
    if (v) st.v = v.n;
    return JSON.stringify(runUrlParams(st), (_k, v: unknown) => (v === undefined ? null : v));
  });
  createEffect(
    on(urlState, (json) => {
      if (!json) return;
      const parsed = JSON.parse(json) as Record<string, string | null>;
      const next: Record<string, string | undefined> = {};
      for (const [k, v] of Object.entries(parsed)) next[k] = v ?? undefined;
      setSearchParams(next, { replace: true, scroll: false });
    }),
  );

  // Fetch the rerun PREVIEW for the selected step. Lazy and per selection: the
  // preview asks the object store whether each input snapshot is still there,
  // far too expensive for a 1.2s poll. Fetched for live runs too: the cascade
  // exists there as well, and the confirm popover has to name it.
  createEffect(() => {
    const step = sel();
    // Clear unconditionally, so a previous step's plan never renders under
    // this step's headline.
    setPlan(null);
    setPlanFailed(false);
    if (!step || isServiceSel() || timeTraveling()) {
      return;
    }
    const forRun = id();
    void fetchRerunPlan(forRun, step)
      .then((p) => {
        if (sel() === step && id() === forRun) setPlan(p);
      })
      // A failed preview must NOT relabel or block the rerun: unknown is not
      // "expired".
      .catch(() => {
        if (sel() === step && id() === forRun) setPlanFailed(true);
      });
  });

  // The retention promise: the server's value, overlaid by whatever the pin
  // endpoint last returned.
  const retention = (): RetentionInfo | null => pinState() ?? run()?.snapshot_retention ?? null;

  // Keyed by run: a request, and its refusal, belong to the run it was sent
  // for, so another run's menu shows neither.
  const pin = useBusy();
  const togglePin = async (): Promise<string | null> => {
    const forRun = id();
    const out = await pin.run(forRun, async () => {
      const r = retention();
      if (!r) return;
      const next = r.pinned ? await unpinSnapshots(forRun) : await pinSnapshots(forRun);
      if (id() === forRun) setPinState(next);
    });
    return out.kind === "failed" ? failureText(out.error) : null;
  };
  // A different run drops the local overlay.
  createEffect(() => {
    void id();
    setPinState(null);
  });

  // The executed plan was wider than the one the user confirmed (a snapshot
  // expired between preview and click): say so after the fact.
  const [toast, setToast] = createSignal<string | null>(null);
  let toastTimer: ReturnType<typeof setTimeout> | undefined;
  function showToast(msg: string) {
    setToast(msg);
    if (toastTimer) clearTimeout(toastTimer);
    toastTimer = setTimeout(() => setToast(null), 10_000);
  }
  onCleanup(() => {
    if (toastTimer) clearTimeout(toastTimer);
  });

  // The confirm popover: the first click on Rerun/Retry opens it; the POST
  // fires only from its confirm button.
  const [confirming, setConfirming] = createSignal<{
    kind: ConfirmKind;
    step: string;
    top: number;
    left: number;
  } | null>(null);
  function openConfirm(kind: ConfirmKind, step: string, e: MouseEvent) {
    const r = (e.currentTarget as HTMLElement).getBoundingClientRect();
    setAgainError(null);
    setConfirming({ kind, step, top: r.bottom + 6, left: r.left });
  }
  // The plan FOR this step, or null: a plan for another step is a stale
  // leftover mid-fetch.
  const planFor = (step: string): RerunPlan | null => {
    const p = plan();
    return p && p.target === step ? p : null;
  };
  // A moved selection or version switch invalidates what the popover named.
  createEffect(() => {
    void sel();
    void viewTake();
    setConfirming(null);
  });

  // Rerun, or Retry: another try in the CURRENT version, no fork (failed
  // steps only). One runs at a time. The confirm popover stays open, its
  // button busy, until the request and the refresh after it end; a failure
  // stays in the popover. If the popover is closed meanwhile, the button
  // that opened it shows the request running.
  const againAct = useAction(async (kind: ConfirmKind, step: string) => {
    const previewed = planFor(step);
    const executed = kind === "retry" ? await retryStep(id(), step) : await rerunStep(id(), step);
    // Sent: the popover closes even if reading the run again fails, so a
    // second confirm cannot send it twice.
    try {
      const note = planDivergence(previewed, executed, kind);
      if (note) showToast(note);
      setLive(true);
      await refresh().catch(() => undefined);
      if (!poll && live()) poll = setInterval(() => void refresh(), POLL_MS);
    } finally {
      setConfirming(null);
    }
  });
  // What the running request is for: its button shows it running only while
  // that step is the one selected.
  const [againFor, setAgainFor] = createSignal<{ kind: ConfirmKind; step: string } | null>(null);
  // The refusal shown in the popover; opening it again clears it.
  const [againError, setAgainError] = createSignal<string | null>(null);
  const runAgain = async (kind: ConfirmKind, step: string) => {
    if (againAct.busy()) return;
    setAgainFor({ kind, step });
    setAgainError(null);
    const out = await againAct.run(kind, step);
    if (out.kind !== "failed") return;
    const msg = failureText(out.error);
    // In the popover when it is still open for this request; otherwise it
    // was closed meanwhile, and the refusal shows as a toast.
    const c = confirming();
    if (c && c.kind === kind && c.step === step) setAgainError(msg);
    else showToast(msg);
  };
  /** Whether a `kind` request for the selected step runs and no popover
   *  shows it. */
  const againBusyOutside = (kind: ConfirmKind) => {
    const f = againFor();
    return againAct.busy() && f?.kind === kind && f.step === sel() && !confirming();
  };

  // --- Gate approval ---
  // A manual gate holds StepStatus::Pending until release flips it to
  // Succeeded. A run can suspend on SEVERAL gates, so this is a list and every
  // gate carries its own action; there is no run-level "approve" button, which
  // would be ambiguous about what it approved. Reject is offered for every gate
  // kind; a gate whose needs are unmet lists with both disabled.
  const pendingGates = () => actionableGates(run()?.steps ?? []);
  // The Run's policy decisions: the notices card's Policies line.
  const policyViews = useRunPolicyDecisions(id, live);
  // The gate bar iterates IDs, which survive a poll that replaces every step
  // object, so an open row (and its Reject form) is never re-mounted.
  const pendingGateIds = () => actionableGateIds(run()?.steps ?? []);
  const gateStep = (gid: string) => pendingGates().find((s) => s.id === gid);

  const needOf = (step: string) => (run()?.steps ?? []).find((s) => s.id === step);

  const blockersOf = (g: StepStatus) => gateBlockers(g, needOf);

  const noteGate = (step: string, text: string) =>
    setGateNotes({ ...gateNotes(), [step]: gateNoteOn(gateStep(step) ?? {}, text) });

  // The wait a decision names: the open wait the page shows. With none (a
  // Rerun armed the gate and its new wait has not opened yet) nothing is
  // sent.
  const NO_OPEN_WAIT = "its wait has not opened yet; try again in a moment";

  function onApprove(step: string) {
    const wait = openWait(gateStep(step) ?? {});
    if (wait === null) {
      noteGate(step, NO_OPEN_WAIT);
      return;
    }
    void gateActs.run(step, async () => {
      try {
        const res = await approveGate(id(), step, wait);
        // `released: false` is normal: the approval counted, and either more
        // approvals are needed or the wait timer still runs.
        noteGate(step, approvalNote(res, (ms) => new Date(ms).toLocaleTimeString()));
      } catch (e) {
        noteGate(step, e instanceof Error ? e.message : "approve failed");
        return;
      }
      // The approval is recorded whether or not this read works: a failed
      // read leaves the note, and the poll reads again.
      try {
        setLive(true);
        await refresh();
      } catch {
        // The poll below reads the run again.
      } finally {
        if (!poll && live()) poll = setInterval(() => void refresh(), POLL_MS);
      }
    });
  }

  function openReject(step: string) {
    setRejectFor(step);
    setRejectReason("");
    setRejectWait(openWait(gateStep(step) ?? {}));
  }

  function onReject(step: string) {
    const reason = rejectReason();
    const invalid = rejectReasonError(reason);
    if (invalid) {
      noteGate(step, invalid);
      return;
    }
    const wait = rejectWait() ?? openWait(gateStep(step) ?? {});
    if (wait === null) {
      noteGate(step, NO_OPEN_WAIT);
      return;
    }
    void gateActs.run(step, async () => {
      try {
        await rejectGate(id(), step, wait, reason.trim());
      } catch (e) {
        // The server's own words; the reason form stays open to fix and retry.
        noteGate(step, e instanceof Error ? e.message : "reject failed");
        return;
      }
      noteGate(step, "rejected");
      // The form closes once the run is read again, so its button shows the
      // request running until then. The gate is rejected whether or not that
      // read works: a failed read leaves the note, and the poll reads again.
      try {
        setLive(true);
        await refresh();
      } catch {
        // The poll below reads the run again.
      } finally {
        if (!poll && live()) poll = setInterval(() => void refresh(), POLL_MS);
        setRejectFor(null);
        setRejectReason("");
      }
    });
  }

  // Cancel run asks first, like Rerun and Retry.
  const [confirmingCancel, setConfirmingCancel] = createSignal<{ top: number; left: number } | null>(
    null,
  );
  // The popover stays open, its button busy, until the request and the
  // refresh after it end. A refusal shows in the popover, or as a toast when
  // the popover has closed (a run that finished meanwhile closes it).
  const cancelAct = useAction(async () => {
    try {
      await cancelRun(id());
    } finally {
      // Read the run again either way: a refused cancel may mean it already
      // finished.
      await refresh().catch(() => undefined);
    }
    setConfirmingCancel(null);
  });
  const [cancelError, setCancelError] = createSignal<string | null>(null);
  async function onCancel() {
    setCancelError(null);
    const out = await cancelAct.run();
    if (out.kind !== "failed") return;
    const msg = failureText(out.error, "Could not cancel the run.");
    if (confirmingCancel()) setCancelError(msg);
    else showToast(msg);
  }
  // A run that finished while the confirm was open has nothing to cancel.
  createEffect(() => {
    const r = run();
    if (r && isTerminal(r.status)) setConfirmingCancel(null);
  });

  // Run provenance lives in the event log's trigger event (a `Raw` payload).
  const triggerInfo = (): {
    kind?: string;
    actor?: string;
    branch?: string;
    ref?: string;
    sha?: string;
    /** The tag a tag push or a release recorded. */
    tag?: string;
    owner?: string;
    name?: string;
    /** PR number, when the trigger was a pull request. */
    pr?: number;
  } | null => {
    for (const e of events()) {
      const k = e.kind as unknown;
      if (k && typeof k === "object" && "Raw" in (k as Record<string, unknown>)) {
        // eslint-disable-next-line @typescript-eslint/no-explicit-any
        const t = (k as any).Raw?.trigger?.event;
        if (!t) continue;
        return {
          kind: t.kind,
          actor: t.actor,
          branch: t.branch,
          ref: t.ref,
          sha: t.sha,
          tag: t.tag,
          owner: t.repo?.owner,
          name: t.repo?.name,
          pr: t.pr ?? t.pr_number ?? t.number ?? undefined,
        };
      }
    }
    return null;
  };
  // The trigger in words: "PR #131", "push", "manual".
  const triggerWords = (): string | null => {
    const t = triggerInfo();
    if (!t?.kind) return null;
    return t.kind === "pull_request" && t.pr != null ? `PR #${t.pr}` : triggerText(t.kind);
  };

  // A PR run's head branch for the "base ← head" fact; a branch that is only
  // the sha is not repeated.
  const headBranch = (t: { branch?: string; sha?: string }): string | null =>
    t.branch && t.branch !== t.sha ? t.branch : null;

  // "New run with these inputs": the run form for this run's pipeline at the
  // latest commit on this run's branch (the run's own commit when it names no
  // branch; the default branch when the run's branch has since been deleted),
  // filled in with this run's inputs; a tag push's or a release's run, at its
  // tag. Without a pipeline name (an inline run), or with nothing recorded to
  // start from (a comment's run), the launcher page instead, saying the inputs
  // were not carried over. The form names the file the run's manifest
  // recorded, since the run's pipeline name is the file's `name:` when it has
  // one; the manifest is read with the page so the click need not wait.
  createEffect(() => void loadRunManifest(id()).catch(() => undefined));
  const [relaunch, setRelaunch] = createSignal<{
    pipeline: string;
    label: string;
    gitRef: string;
    refName: string | null;
    at: FormRef;
    branchMayBeGone: boolean;
    params: Record<string, unknown>;
  } | null>(null);
  const newRunWithInputs = async () => {
    const r = run();
    const t = triggerInfo();
    const start = t ? relaunchAt(t) : null;
    if (r?.pipeline && start) {
      const manifest = await loadRunManifest(r.id).catch(() => null);
      const pipeline = relaunchPipeline(r.pipeline, manifest) ?? r.pipeline;
      setRelaunch({ pipeline, label: r.pipeline, ...start, params: relaunchParams(r) });
      return;
    }
    // The launcher says why the inputs did not come along.
    const dropped = !!r?.pipeline && Object.keys(runParams(r)).length > 0;
    nav(`/${org()}/${repo()}/run`, dropped ? { state: { inputsNotCarried: true } } : undefined);
  };

  // Every attempt's version and try number, so an artifact names the try that
  // published it the way the step pane does ("plan · try 2").
  const places = createMemo(() => attemptPlaces(events()));

  // The version a step carried over from an earlier version was reused
  // from (the List view's "from v2" tag); null for a step that ran here.
  const carriedFrom = (stepId: string): number | null => {
    const d = dagSteps().find((x) => x.id === stepId);
    if (!d?.reused) return null;
    const s = stepList().find((x) => x.id === stepId);
    return (
      reusedOfRecord({
        reused: true,
        list: s?.attempt_list ?? [],
        places: places()[stepId],
        viewedTake: selectedTake()?.n ?? null,
      })?.take ?? null
    );
  };

  // The version selector's rows: one per version.
  const versions = (): VersionRow[] =>
    versionRows(
      events(),
      takes(),
      stepList(),
      viewTake(),
      startedAt(),
      triggerWords(),
    );

  // What the older version in view did differently from the latest.
  const changes = () =>
    versionChanges(
      dagSteps().map((s) => ({ id: s.id, status: s.status, reused: s.reused })),
      stepList().map((s) => ({ id: s.id, status: s.status })),
    );

  // The header badge: the run's status, or how the older version in view
  // ended (see `versionStatus`).
  const shownStatus = (): string => {
    const now = run()?.status ?? "";
    if (!timeTraveling()) return now;
    return versionStatus(
      dagSteps().map((s) => ({ id: s.id, status: s.status, allowed_failure: s.allowedFailure })),
      now,
    );
  };

  // The first allowed failure in the version in view, and opening a step from
  // the header or the tab row: select it and show the Pipeline tab.
  const firstAllowedFailure = (): string | null => dagSteps().find((s) => s.allowedFailure)?.id ?? null;
  const openStep = (sid: string) => {
    selectNode(sid);
    setRunTab("pipeline");
  };

  // The summary line's counts, over the version in view.
  const summary = () => {
    const held: Record<string, string> = {};
    for (const [sid, h] of Object.entries(heldNow())) held[sid] = infraReasonText(h.reason);
    return runSummary(
      dagSteps().map((s) => ({ id: s.id, status: s.status, needs: s.needs, allowed_failure: s.allowedFailure })),
      held,
    );
  };

  // A step's tries in the version in view, for the List view. Only a step
  // with more than one try is worth the event-log walk.
  const triesOfStep = (stepId: string): FilmstripTry[] => {
    const s = stepList().find((x) => x.id === stepId);
    if (!s || (s.attempt_list?.length ?? 0) < 2) return [];
    return stripTriesOf(visibleEvents(), s.id, s.attempt_list ?? [], stepWindow(stepId));
  };
  // Open one try of a step (a List view try row): the try is kept like a pick
  // in the try tabs.
  const selectTry = (stepId: string, attempt: string) => {
    if (sel() === stepId) {
      setSelAttempt(attempt);
      return;
    }
    pendingTry = attempt;
    selectNode(stepId);
  };

  // The Activity tab: its count (Run and steps), and on a live run a dot
  // while a condition holds a step back.
  const activityCount = createMemo(() => activityView(visibleEvents(), heldNow(), "steps").counts.steps);
  const activeCondition = () => Object.keys(heldNow()).length > 0;
  // The trigger event in words, for the Activity tab.
  const triggerSentence = (): string | null => {
    const t = triggerInfo();
    if (!t) return null;
    return triggerLine({ words: triggerWords(), branch: headBranch(t), sha: t.sha, actor: t.actor });
  };

  // A gate's latest verdict, with who approved that wait.
  const waitResolutionOf = (stepId: string): WaitResolution | null => {
    const r = stepList().find((x) => x.id === stepId)?.gate_resolution;
    return r ? { ...r, approvers: waitApprovers(visibleEvents(), stepId, r.attempt) } : null;
  };

  // Show an earlier version's try (the step pane's "Reused from" link).
  const showTry = (take: number, attempt: string) => {
    pendingTry = attempt;
    setViewTake(take >= latestTakeN() ? null : take);
  };

  return (
    <section class="page page-run">
      <Doodle icon="container" size={230} rotate={14} opacity={0.16} top="52px" right="48px" />

      <Show when={run()} fallback={<p class="empty">loading…</p>}>
        {(r) => (
          <>
            {/* ── Run header ── */}
            {/* Stacked lines from one left edge, in the order they matter:
                the repository and the Run's number (the page's Title line,
                with how the version in view ended and whether it is live),
                the pipeline, then the headline. At the right of line 1 the
                actions; on a phone they come last. Under the lines, the facts
                with their labels. */}
            <div class="rh">
              <div class="rh-l1">
                <nav class="crumb-head rh-crumbs" aria-label="Breadcrumb">
                  <HomeCrumb size={20} sepClass="crumb-head-sep" />
                  <RepoCrumb org={org()} repo={repo()} link />
                  <Icon icon="chevron-right" size={20} class="crumb-head-sep" />
                  {/* The per-repo run number `#N` is the human handle; the
                      short internal id for untenanted runs. The full ID is
                      the last fact. */}
                  <span class="rh-num">
                    {r().run_number != null ? `#${r().run_number}` : `run ${id().slice(0, 8)}`}
                  </span>
                </nav>
                <span class="rh-state">
                  {/* A Run that succeeded with allowed failures: the green
                      badge with a dashed copper edge, a button to the first
                      of them. The count is in the tab row. */}
                  <Show
                    when={shownStatus() === "succeeded" && firstAllowedFailure()}
                    fallback={<StatusBadge status={shownStatus()} />}
                  >
                    {(sid) => (
                      <button
                        type="button"
                        class="rh-status-btn"
                        title={`${allowedFailuresText(summary().allowed)}: show`}
                        onClick={() => openStep(sid())}
                      >
                        <StatusBadge status={shownStatus()} allowedFailures />
                      </button>
                    )}
                  </Show>
                  <Show when={live() && !timeTraveling()}>
                    <span class="live-dot" title="live">
                      <span class="dot" /> Live
                    </span>
                  </Show>
                  {/* A kept or expired workspace mark. */}
                  <Show when={retention()} keyed>
                    {(wr) => (
                      <Show when={wr.pinned || wr.expired}>
                        <span class="rh-keep" title={retentionNote(wr, isTerminal(run()!.status))}>
                          <Icon icon={wr.pinned ? "pin" : "clock"} size={12} />
                          {wr.pinned ? (wr.pinned_by ? `kept by ${wr.pinned_by}` : "kept") : "snapshots expired"}
                        </span>
                      </Show>
                    )}
                  </Show>
                </span>
              </div>
              <span class="rh-actions">
                {/* An active run's useful action is to stop it; a finished
                    run (or an older version, where cancel means nothing)
                    offers a new run pre-filled with these parameters. */}
                <Show
                  when={run() && !isTerminal(run()!.status) && !timeTraveling()}
                  fallback={
                    <button
                      class="btn btn-ghost btn-sm"
                      onClick={newRunWithInputs}
                      title="Start a new run of this pipeline with this run's inputs"
                    >
                      <Icon icon="play" size={13} /> New run
                    </button>
                  }
                >
                  <BusyButton
                    class="btn btn-danger btn-sm"
                    onClick={(e) => {
                      const b = (e.currentTarget as HTMLElement).getBoundingClientRect();
                      setCancelError(null);
                      setConfirmingCancel({ top: b.bottom + 6, left: b.left });
                    }}
                    busy={cancelAct.busy() && !confirmingCancel()}
                    busyLabel="Cancelling run…"
                    disabled={cancelAct.busy() && !!confirmingCancel()}
                    title="Cancel this run and tear down its steps"
                  >
                    Cancel run
                  </BusyButton>
                </Show>
                <RunMoreMenu
                  onNewRun={newRunWithInputs}
                  retention={retention()}
                  pinning={pin.busy(id())}
                  pinError={pin.failure(id())}
                  onTogglePin={togglePin}
                  onClosedRefusal={showToast}
                />
              </span>

              {/* The pipeline (Mono, ink), then the headline (Body, up to two
                  lines). A Run with neither (an inline pipeline started by
                  hand) still has a heading, for screen readers. */}
              <h1 class="rh-ident">
                <Show when={r().pipeline}>
                  {(p) => (
                    <span class="rh-pipe" title={`pipeline ${p()}`}>
                      {pipelineShortName(p())}
                    </span>
                  )}
                </Show>
                <Show when={r().trigger_title}>
                  {(t) => (
                    <span class="rh-title" title={t()}>
                      {t()}
                    </span>
                  )}
                </Show>
                <Show when={!r().pipeline && !r().trigger_title}>
                  <span class="sr-only">{r().run_number != null ? `Run #${r().run_number}` : "Run"}</span>
                </Show>
              </h1>

              <RunFacts
                runId={id()}
                run={r()}
                trigger={triggerInfo()}
                head={r().origin_pr_head ?? (triggerInfo() ? headBranch(triggerInfo()!) : null)}
                repoUrl={repoUrl()}
                startedAt={startedAt() ?? null}
                finishedAt={finishedAt() ?? null}
                live={live() && !timeTraveling()}
              />
            </div>

            {/* ── Notices ── */}
            {/* One card under the header: the gates awaiting a decision, one
                row per gate (a run can suspend on more than one and "approve"
                has to say WHICH), then the Policies line. With neither, no
                card. While an older version is in view (read-only) the gate
                rows are hidden but keep their space, so nothing below moves. */}
            <Show when={pendingGates().length > 0 || policyViews().length > 0}>
              <div class="rh-notices" classList={{ reserved: timeTraveling() && policyViews().length === 0 }}>
                <Show when={pendingGates().length > 0}>
                  <div
                    class="gate-bar"
                    classList={{ reserved: timeTraveling() }}
                    aria-hidden={timeTraveling() ? "true" : undefined}
                  >
                    {/* Keyed by gate ID: a poll replaces every step object, and a
                        row keyed by object would re-mount an open Reject form. */}
                    <For each={pendingGateIds()}>
                      {(gid) => (
                        <Show when={gateStep(gid)}>
                          {(g) => (
                            <div class="gate-row" classList={{ blocked: blockersOf(g()).length > 0 }}>
                              <Icon icon="shield-check" size={14} class="gate-ico" />
                              <GateKindChip kind={stepGateKind(g())} />
                              {/* The step says which gate, so it shows only
                                  when two or more wait. */}
                              <Show when={pendingGates().length > 1}>
                                <span class="gate-step mono">{g().id}</span>
                              </Show>
                              <Show when={stepGateEnvironment(g(), runEnv())}>
                                {(text) => (
                                  <span
                                    class="gate-env"
                                    title={
                                      addedByEnvironment(g()) !== null
                                        ? "The pipeline has no approval gate here: the environment added this one. Its approvers release it."
                                        : "A step after this gate uses the environment's authority (its secrets, a privilege grant, a k8s_overlay, a write forge token or the deploy mark): its approvers release it."
                                    }
                                  >
                                    {text()}
                                  </span>
                                )}
                              </Show>
                              <span class="gate-hint" title={gateWaitHint(g(), needOf)}>
                                {gateWaitHint(g(), needOf)}
                              </span>
                              <Show when={approvalReleaseIn(g(), nowTick())}>
                                {(left) => (
                                  <span class="gate-clock">
                                    releases at{" "}
                                    <b class="mono">{new Date(g().approval_release_at!).toLocaleTimeString()}</b> · in{" "}
                                    <b class="mono">{clock(left())}</b>
                                  </span>
                                )}
                              </Show>
                              <Show when={g().plugin_gate}>
                                {(pg) => (
                                  <>
                                    <span class="gate-who">
                                      {pg().releaser}/{pg().gate}
                                    </span>
                                    <Show when={gateLeft(g()) != null}>
                                      <span class="gate-clock" classList={{ low: clockLow(gateLeft(g())!) }}>
                                        expires in <b class="mono">{clock(gateLeft(g())!)}</b>
                                      </span>
                                    </Show>
                                    <Show when={pg().plugin_state === "killed"}>
                                      <span class="gate-note" style={{ color: "var(--danger)" }}>
                                        {pg().installation} is killed: this gate waits for its expiry or a
                                        reject
                                      </span>
                                    </Show>
                                  </>
                                )}
                              </Show>
                              <Show when={gateNoteFor(g(), gateNotes()[g().id])}>
                                {(note) => <span class="gate-note">{note()}</span>}
                              </Show>
                              <Show
                                when={rejectFor() === g().id}
                                fallback={
                                  <span class="gate-actions">
                                    <button
                                      class="btn btn-sm btn-ghost"
                                      onClick={() => openReject(g().id)}
                                      disabled={gateActs.busy(g().id) || !isRejectable(g(), needOf)}
                                      title={
                                        blockersOf(g()).length > 0
                                          ? `blocked — ${blockersOf(g()).join(", ")} has not succeeded`
                                          : `reject ${g().id} — fail it with a reason; the run fails`
                                      }
                                    >
                                      Reject
                                    </button>
                                    <Show when={isApprovable(g())}>
                                      <BusyButton
                                        class="btn btn-sm btn-primary"
                                        onClick={() => onApprove(g().id)}
                                        busy={gateActs.busy(g().id)}
                                        busyLabel="Approving…"
                                        disabled={blockersOf(g()).length > 0}
                                        title={
                                          blockersOf(g()).length > 0
                                            ? `blocked — ${blockersOf(g()).join(", ")} has not succeeded`
                                            : `approve ${g().id}`
                                        }
                                      >
                                        Approve
                                      </BusyButton>
                                    </Show>
                                  </span>
                                }
                              >
                                {/* The in-page confirm: a required reason, then an
                                    explicit "Reject gate". */}
                                <form
                                  class="gate-reject"
                                  onSubmit={(e) => {
                                    e.preventDefault();
                                    onReject(g().id);
                                  }}
                                >
                                  <input
                                    class="input input-sm"
                                    type="text"
                                    required
                                    maxlength={1024}
                                    placeholder="why reject? (required)"
                                    aria-label={`reason for rejecting ${g().id}`}
                                    value={rejectReason()}
                                    onInput={(e) => setRejectReason(e.currentTarget.value)}
                                    ref={(el) => queueMicrotask(() => el.focus())}
                                  />
                                  <BusyButton
                                    type="submit"
                                    class="btn btn-sm btn-danger"
                                    busy={gateActs.busy(g().id)}
                                    busyLabel="Rejecting gate…"
                                    disabled={rejectReasonError(rejectReason()) !== null}
                                  >
                                    Reject gate
                                  </BusyButton>
                                  <button
                                    type="button"
                                    class="btn btn-sm btn-ghost"
                                    onClick={() => setRejectFor(null)}
                                    disabled={gateActs.busy(g().id)}
                                  >
                                    Cancel
                                  </button>
                                </form>
                              </Show>
                            </div>
                          )}
                        </Show>
                      )}
                    </For>
                  </div>
                </Show>
                <RunPolicies views={policyViews()} />
              </div>
            </Show>
            {/* What steps got less of than the pipeline declares: for fork
                code, with what to start instead; then the rest. */}
            <RunWithheldNotices run={r()} />
            {/* A version this Run uses was yanked: say what ran, what was
                refused, and offer a new run, which compiles against the
                installed version. */}
            <Show when={yankNote(yanks(), stepList(), (ms) => new Date(ms).toLocaleTimeString())}>
              {(note) => (
                <div
                  class="rd-toast rd-yank"
                  classList={{ reserved: timeTraveling() }}
                  aria-hidden={timeTraveling() ? "true" : undefined}
                  role="status"
                >
                  <Icon icon="ban" size={13} /> <span>{note()}</span>
                  <button
                    class="btn btn-primary btn-sm"
                    onClick={newRunWithInputs}
                  >
                    <Icon icon="rotate-cw" size={13} /> New run
                  </button>
                </div>
              )}
            </Show>

            {/* ── The version frame ── */}
            {/* The run's versions as a thin line; while an older version is
                in view the line is the top edge of a grey frame around
                everything below it, which is the run as it stood then and
                read-only. The notices above (approvals first) stay outside:
                they act on the present. */}
            <div class="vframe" classList={{ framed: versions().length > 1, older: timeTraveling() }}>
            <VersionRibbon rows={versions()} onSelect={pickVersion} />
            {/* ── Run tabs, and at their right only what needs attention in
                the version in view: how many steps failed, and what holds
                steps back. Nothing for a run that is fine. ── */}
            <div class="run-tabs-row">
            <div class="run-tabs" role="tablist" aria-label="Run">
              <button
                type="button"
                role="tab"
                class="run-tab"
                aria-selected={runTab() === "pipeline"}
                onClick={() => setRunTab("pipeline")}
              >
                Pipeline <span class="run-tab-n">{r().steps.length} {r().steps.length === 1 ? "step" : "steps"}</span>
              </button>
              <button
                type="button"
                role="tab"
                class="run-tab"
                aria-selected={runTab() === "inputs"}
                onClick={() => setRunTab("inputs")}
              >
                Inputs{" "}
                <span class="run-tab-n" classList={{ zero: Object.keys(runParams(r())).length === 0 }}>
                  {Object.keys(runParams(r())).length}
                </span>
              </button>
              <button
                type="button"
                role="tab"
                class="run-tab"
                aria-selected={runTab() === "artifacts"}
                onClick={() => openArtifacts(null)}
              >
                Artifacts{" "}
                <span class="run-tab-n" classList={{ zero: distinctNames(visibleArtifacts()) === 0 }}>
                  {distinctNames(visibleArtifacts())}
                </span>
              </button>
              <button
                type="button"
                role="tab"
                class="run-tab"
                aria-selected={runTab() === "activity"}
                onClick={() => setRunTab("activity")}
              >
                Activity{" "}
                <Show
                  when={!(live() && !timeTraveling())}
                  fallback={
                    <Show when={activeCondition()}>
                      <span class="run-tab-dot" role="img" aria-label="warning" title="A step is held back right now" />
                    </Show>
                  }
                >
                  <span class="run-tab-n">{activityCount()}</span>
                </Show>
              </button>
              <button
                type="button"
                role="tab"
                class="run-tab"
                aria-selected={runTab() === "manifest"}
                onClick={() => setRunTab("manifest")}
              >
                Manifest
              </button>
            </div>
            <Show when={summary().failed > 0 || summary().allowed > 0 || summary().held.length > 0}>
              <span class="rd-attn" role="status" aria-label="Needs attention">
                <Show when={summary().failed > 0}>
                  <span class="rd-attn-part failed">
                    ✕ {summary().failed} {summary().failed === 1 ? "step" : "steps"} failed
                  </span>
                </Show>
                <Show when={firstAllowedFailure()}>
                  {(sid) => (
                    <button
                      type="button"
                      class="rd-attn-part allowed"
                      title="These steps failed, and their failures were allowed: they do not fail the Run"
                      onClick={() => openStep(sid())}
                    >
                      ✕ {allowedFailuresText(summary().allowed)}
                    </button>
                  )}
                </Show>
                <For each={summary().held}>
                  {(h) => (
                    <span class="rd-attn-part warning">
                      ◷ {h.count} {h.text}
                    </span>
                  )}
                </For>
              </span>
            </Show>
            </div>

            {/* ── Pipeline panel: the graph or the list ── */}
            <Show when={runTab() === "pipeline"}>
              <div class="panel pipeline-panel" classList={{ readonly: timeTraveling() }}>
                {/* One dark bar: what this version did differently on the
                    left; the view's own controls, then the Graph | List switch,
                    on the right. */}
                <div class="pipeline-bar">
                  <Show when={versions().length > 1 ? changes() : null}>
                    {(c) => (
                      <span class="dag-changes" role="status">
                        <Show when={!timeTraveling()}>
                          <span class="dc-same">Latest version</span>
                        </Show>
                        <Show
                          when={!timeTraveling() || c().changes.length > 0}
                          fallback={<span class="dc-same">Same outcomes as the latest (v{latestTakeN()})</span>}
                        >
                          <For each={c().changes.slice(0, 3)}>
                            {(ch, i) => (
                              <span class="dc-change">
                                <Show when={i() > 0}>
                                  <span class="dc-sep">·</span>
                                </Show>
                                <span class="mono">{ch.id}</span>{" "}
                                <span class={`dc-st ${ch.here}`}>{statusWord(ch.here).toLowerCase()} here</span>
                                <span class="dc-arrow"> → </span>
                                <span class={`dc-st ${ch.latest}`}>
                                  {statusWord(ch.latest).toLowerCase()} in the latest (v{latestTakeN()})
                                </span>
                              </span>
                            )}
                          </For>
                          <Show when={c().changes.length > 3}>
                            <span class="dc-more">and {c().changes.length - 3} more</span>
                          </Show>
                        </Show>
                        <Show when={c().carried > 0}>
                          <span class="dc-sep">·</span>
                          <span class="dc-carried" title="Carried over from an earlier version">
                            <span class="ds-dash" aria-hidden="true" />
                            {c().carried} carried over
                          </span>
                        </Show>
                      </span>
                    )}
                  </Show>
                  <span class="grow1" />
                  <Show
                    when={view() === "graph"}
                    fallback={
                      <span class="pv-seg" role="group" aria-label="Which steps">
                        <button type="button" aria-pressed={listFilter() === "all"} onClick={() => setListFilter("all")}>
                          All <span class="pv-n">{dagSteps().length}</span>
                        </button>
                        <button
                          type="button"
                          aria-pressed={listFilter() === "failed"}
                          onClick={() => setListFilter("failed")}
                        >
                          Failed <span class="pv-n">{failedSteps(dagSteps()).length}</span>
                        </button>
                      </span>
                    }
                  >
                    <span class="dag-zoomctl">
                      <button type="button" title="Back to 100% and the start of the graph" aria-label="Reset the zoom" onClick={() => dagControls()?.fit()}>
                        <Icon icon="maximize" size={13} />
                      </button>
                      <button type="button" title="Zoom in" aria-label="Zoom in" onClick={() => dagControls()?.zoomIn()}>
                        <Icon icon="plus" size={13} />
                      </button>
                      <button type="button" title="Zoom out" aria-label="Zoom out" onClick={() => dagControls()?.zoomOut()}>
                        <Icon icon="minus" size={13} />
                      </button>
                    </span>
                  </Show>
                  <span class="pv-seg" role="group" aria-label="Pipeline view">
                    <button type="button" aria-pressed={view() === "graph"} onClick={() => setView("graph")}>
                      <Icon icon="workflow" size={13} /> Graph
                    </button>
                    <button type="button" aria-pressed={view() === "list"} onClick={() => setView("list")}>
                      <Icon icon="list" size={13} /> List
                    </button>
                  </span>
                </div>
                <Show
                  when={view() === "graph"}
                  fallback={
                    <StepList
                      filter={listFilter()}
                      carriedFrom={carriedFrom}
                      steps={dagSteps()}
                      services={dagServices()}
                      selected={sel()}
                      onSelect={selectNode}
                      now={nowTick()}
                      triesOf={triesOfStep}
                      activeTry={stripActiveAttempt()}
                      onSelectTry={selectTry}
                      resolutionOf={waitResolutionOf}
                    />
                  }
                >
                  {/* Shared services are copper peers in a lane at the top with
                      dotted `uses` edges; a step's own sidecars are chips on its
                      node. */}
                  <div class="dag-band">
                    <Dag
                      steps={dagSteps()}
                      services={dagServices()}
                      selected={sel()}
                      onSelect={selectNode}
                      onSelectSidecar={selectSidecar}
                      sidecarFocus={focusSidecar()}
                      onControls={setDagControls}
                    />
                  </div>
                </Show>
                {/* A plugin's page for the whole Run, below the graph or the list. */}
                <For each={runFrameKeys()}>
                  {(k) => (
                    <PluginSpace runId={r().id} frame={seenFrames()[k]!} run={r()} step={null} gone={frameGone(k)} />
                  )}
                </For>
              </div>
            </Show>

            {/* ── Step pane: a shared service opens ServicePane; a step,
                StepPane with its actions. Hidden, never unmounted, while
                another run tab is open. ── */}
            <div
              class="rd-evidence"
              classList={{ readonly: timeTraveling() }}
              style={{ display: runTab() === "pipeline" ? undefined : "none" }}
            >
              <Show
                when={isServiceSel()}
                fallback={
                  <StepPane
                    runId={id()}
                    step={selectedStep()}
                    allowedTry={selectedAllowedTry()}
                    events={visibleEvents()}
                    attempt={selAttempt()}
                    tries={stripTries()}
                    activeAttempt={stripActiveAttempt()}
                    onAttemptSelect={setSelAttempt}
                    viewedTake={selectedTake()?.n ?? null}
                    window={stepWindow(sel())}
                    frontierAttempt={sel() ? (scopedView()?.frontier[sel()!] ?? null) : null}
                    deadLettered={r().status === "dead_lettered"}
                    canDebug={canShell() && !olderTrySelected() && !unscheduled()}
                    onDebugPod={() => setShellOpen(true)}
                    focusSidecar={focusSidecar()}
                    gateStatus={!timeTraveling() && selectedStep() ? gateStatus(selectedStep()!) : null}
                    pipeline={r().pipeline ?? null}
                    now={nowTick()}
                    gateLabel={
                      !timeTraveling() && selectedStep() ? environmentGateLabel(selectedStep()!, runEnv()) : null
                    }
                    artifacts={stepArtifacts(sel())}
                    onShowArtifacts={() => openArtifacts(sel())}
                    held={(() => {
                      const h = sel() ? heldNow()[sel()!] : undefined;
                      return h
                        ? { attempt: h.attempt, text: infraReasonText(h.reason), ...(h.message ? { message: h.message } : {}) }
                        : null;
                    })()}
                    initialTab={paneTab()}
                    onTabChange={setPaneTab}
                    onShowTry={showTry}
                    reused={selectedReused()}
                    note={
                      <Show when={widenedNote(plan())}>
                        {(note) => (
                          <p class="subtle rd-widened">
                            <Icon icon="alert-triangle" size={12} /> {note()}
                          </p>
                        )}
                      </Show>
                    }
                    actions={
                      <>
                        {/* Two "agains": Retry step gives a FAILED step another
                            try in this version; Rerun from here re-runs this
                            step and everything after it as a new version. Both
                            are blocked when a prerequisite failed, and while
                            viewing an older version. */}
                        <Show when={selectedStatus() === "failed" && !timeTraveling()}>
                          <BusyButton
                            class="btn btn-ghost btn-sm"
                            onClick={(e) => sel() && openConfirm("retry", sel()!, e)}
                            busy={againBusyOutside("retry")}
                            busyLabel="Retrying step…"
                            disabled={
                              (againAct.busy() && !againBusyOutside("retry")) ||
                              !!prereqBlocker(sel()) ||
                              !!rerunBlockedByYank()
                            }
                            title={
                              rerunBlockedByYank()
                                ? `refused: ${sel()} comes from lib:${rerunBlockedByYank()!.name}, which is yanked; start a new run`
                                : prereqBlocker(sel())
                                  ? `blocked — prerequisite ${prereqBlocker(sel())} failed; retry that first`
                                  : `retry ${sel()} — another try in this version (no new version)`
                            }
                          >
                            <Icon icon="rotate-cw" size={13} /> Retry step
                          </BusyButton>
                        </Show>
                        {/* The label changes when the step's input snapshots
                            have expired: rerunning it alone is impossible, so
                            the button says where the rerun starts. */}
                        <BusyButton
                          class="btn btn-ghost btn-sm"
                          classList={{ widened: isWidened(plan()) }}
                          onClick={(e) => sel() && openConfirm("rerun", sel()!, e)}
                          busy={againBusyOutside("rerun")}
                          busyLabel="Rerunning…"
                          disabled={
                            (againAct.busy() && !againBusyOutside("rerun")) ||
                            !sel() ||
                            timeTraveling() ||
                            !!prereqBlocker(sel()) ||
                            !!rerunBlockedByYank()
                          }
                          title={
                            rerunBlockedByYank()
                              ? `refused: it would launch a Step from lib:${rerunBlockedByYank()!.name}, which is yanked; start a new run`
                              : timeTraveling()
                                ? "read-only — pick the latest version to rerun"
                                : prereqBlocker(sel())
                                  ? `blocked — prerequisite ${prereqBlocker(sel())} failed; rerun that first`
                                  : rerunTitle(plan(), sel() ?? "")
                          }
                        >
                          <Icon icon="rotate-ccw" size={13} /> {rerunLabel(plan())}
                        </BusyButton>
                        <button
                          class="btn btn-ghost btn-sm"
                          onClick={() => setShellOpen(true)}
                          disabled={!canShell() || olderTrySelected() || unscheduled()}
                          title={
                            !canShell()
                              ? "Select a running or finished step"
                              : olderTrySelected()
                                ? "Select the latest try to debug; Debug pod reproduces the latest try."
                                : unscheduled()
                                  ? "The Pod has not been scheduled yet"
                                  : selectedRunning()
                                  ? `shell into the running ${sel()} Pod`
                                  : `reproduce ${sel()} in a fresh debug Pod and shell in`
                          }
                        >
                          <Icon icon="terminal" size={13} /> {selectedRunning() ? "Debug shell" : "Debug pod"}
                        </button>
                      </>
                    }
                  />
                }
              >
                <ServicePane runId={id()} service={selectedService()!} />
              </Show>
              {/* A plugin's page for the selected gate step, below its pane. */}
              <Show when={!isServiceSel()}>
                <For each={stepFrameKeys()}>
                  {(k) => (
                    <PluginSpace
                      runId={r().id}
                      frame={seenFrames()[k]!}
                      run={r()}
                      step={selectedStep()}
                      gone={frameGone(k)}
                    />
                  )}
                </For>
              </Show>
            </div>

            {/* The confirm popover: the whole cascade, named before the POST
                fires. Anchored under whichever button opened it. */}
            <Show when={confirming()} keyed>
              {(c) => (
                <RerunConfirm
                  kind={c.kind}
                  target={c.step}
                  plan={planFor(c.step)}
                  loading={!planFor(c.step) && !planFailed()}
                  anchor={{ top: c.top, left: c.left }}
                  busy={againAct.busy()}
                  error={againError()}
                  onCancel={() => setConfirming(null)}
                  onConfirm={() => void runAgain(c.kind, c.step)}
                />
              )}
            </Show>
            <Show when={confirmingCancel()}>
              {(anchor) => (
                <CancelRunConfirm
                  anchor={anchor()}
                  busy={cancelAct.busy()}
                  error={cancelError()}
                  onCancel={() => setConfirmingCancel(null)}
                  onConfirm={() => void onCancel()}
                />
              )}
            </Show>
            {/* The executed plan was wider than the previewed one. */}
            <Show when={toast()}>
              {(t) => (
                <div class="rd-toast" role="status">
                  <Icon icon="alert-triangle" size={13} /> {t()}
                  <button class="rd-toast-x" onClick={() => setToast(null)} title="dismiss">
                    ✕
                  </button>
                </div>
              )}
            </Show>

            <Show when={runTab() === "artifacts"}>
              <RunArtifacts
                runId={id()}
                artifacts={visibleArtifacts()}
                stepOrder={stepList().map((s) => s.id)}
                places={places()}
                viewedTake={selectedTake()?.n ?? null}
                onlyStep={artifactStep()}
                onShowAll={() => setArtifactStep(null)}
                outcomeOf={(step, attempt) =>
                  stepList()
                    .find((s) => s.id === step)
                    ?.attempt_list?.find((a) => a.id === attempt)?.outcome
                }
              />
            </Show>
            <Show when={runTab() === "activity"}>
              <RunActivity
                events={visibleEvents()}
                later={events().length - visibleEvents().length}
                active={heldNow()}
                trigger={triggerSentence()}
                needs={Object.fromEntries(stepList().map((s) => [s.id, s.needs ?? []]))}
              />
            </Show>
            <Show when={runTab() === "inputs"}>
              <RunInputs params={runParams(r())} pipeline={r().pipeline ?? null} onNewRun={newRunWithInputs} />
            </Show>
            <Show when={runTab() === "manifest"}>
              <RunManifest
                runId={id()}
                steps={dagSteps().map((s) => ({ id: s.id, status: s.status, addedBy: s.addedBy }))}
                yanks={yanks()}
                pipeline={r().pipeline ?? null}
                triggerSha={triggerInfo()?.sha ?? null}
                branch={(() => {
                  const t = triggerInfo();
                  return t ? headBranch(t) : null;
                })()}
                gitRef={triggerInfo()?.ref ?? null}
                repoUrl={repoUrl() ?? null}
                live={!isTerminal(r().status) && !timeTraveling()}
                onOpenStep={openStep}
                onShowPipeline={() => setRunTab("pipeline")}
              />
            </Show>
            </div>
            <Show when={relaunch()}>
              {(rl) => (
                <RunPipelineDialog
                  org={org()}
                  repo={repo()}
                  pipeline={rl().pipeline}
                  label={rl().label}
                  gitRef={rl().gitRef}
                  refName={rl().refName}
                  at={rl().at}
                  branchMayBeGone={rl().branchMayBeGone}
                  prefill={rl().params}
                  onClose={() => setRelaunch(null)}
                />
              )}
            </Show>
            <Show when={shellOpen() && sel()}>
              <DebugShell runId={id()} step={sel()!} mode={shellMode()} onClose={() => setShellOpen(false)} />
            </Show>
          </>
        )}
      </Show>
    </section>
  );
}
