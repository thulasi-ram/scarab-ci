// The dashboard's "Waiting on you" inbox (git-bug ffedf7e): the gates waiting
// on the viewer's approval, one row per Run with its gates under it, and one line at the
// foot of the card for the gates rejected or expired in the last 7 days. Show
// opens those rows in the card, each with its outcome. With nothing waiting the All clear card keeps its
// place and gains the same line; with nothing failed either, it is the All
// clear card alone.
//
// Both lists are polled every 10s while the page is visible. Rows are keyed by
// string ids, so a poll keeps a row (and its open reason) on screen; a row
// whose id the last poll did not hold fades in from a tint.
import { For, Show, createMemo, createSignal, onCleanup, untrack } from "solid-js";
import { useNavigate } from "@solidjs/router";
import {
  listFailedGates,
  listWaitingGates,
  type GateFailure,
  type GateFailuresPage,
  type GateWait,
  type GateWaitsPage,
} from "../api/client";
import {
  FAILED_WINDOW_MS,
  FAILED_WINDOW_TEXT,
  arrivedKeys,
  gateKindLabel,
  gateWaitParts,
  groupWaitingByRun,
  listedGateKey,
  failedOutcomeSegments,
  failedSummarySegments,
  waitingCutText,
  type InboxRun,
  type ListedGateRunLike,
  type Segment,
} from "../gates";
import { absTime, relTime } from "../fmt";
import BusyButton, { useAction } from "./BusyButton";
import Icon from "./Icon";
import Pill from "./Pill";

/** How often both lists are read again: the cadence of a repository's Runs list. */
const POLL_MS = 10_000;
/** Runs shown before "N more Runs", gates per Run before "and N more gates",
 *  and failed gates before "N more". */
const RUNS_SHOWN = 3;
const GATES_PER_RUN = 2;
const FAILED_SHOWN = 5;
/** A reason longer than this gets a "more" toggle (it is clamped to two lines). */
const LONG_REASON = 140;

type Load<T> = { state: "loading" } | { state: "error"; message: string } | { state: "ok"; data: T };

const runHref = (r: ListedGateRunLike) => `/${r.org}/${r.project}/runs/${r.run_id}`;
const plural = (n: number, one: string, many: string) => `${n} ${n === 1 ? one : many}`;

/** A line of segments, each styled by what it is. */
function Segments(props: { segs: Segment[] }) {
  return (
    <For each={props.segs}>
      {(s) =>
        s.role === "id" ? (
          <span class="mono subtle">{s.text}</span>
        ) : s.role ? (
          <span class={s.role}>{s.text}</span>
        ) : (
          <>{s.text}</>
        )
      }
    </For>
  );
}

/** The gate kind's chip, or its name as text for a kind this UI does not know. */
export function GateKindChip(props: { kind: string }) {
  return (
    <Show when={gateKindLabel(props.kind)} fallback={<span class="gi-step">{props.kind}</span>}>
      {(label) => <Pill>{label()}</Pill>}
    </Show>
  );
}

function ErrorRow(props: { what: string; message: string; retry: () => Promise<unknown> }) {
  const retry = useAction(() => props.retry());
  return (
    <div class="gi-err" role="alert">
      <Icon icon="circle-alert" size={16} />
      <span class="msg">
        Could not load {props.what}. <span class="mono">{props.message}</span>
      </span>
      <BusyButton class="btn btn-sm btn-ghost" busy={retry.busy()} busyLabel="Retrying…" onClick={() => void retry.run()}>
        Retry
      </BusyButton>
      <Show when={retry.failure()}>{(msg) => <span class="msg mono">{msg()}</span>}</Show>
    </div>
  );
}

function MoreButton(props: { n: number; noun?: string; onClick: () => void }) {
  return (
    <button class="gi-more" onClick={() => props.onClick()}>
      <Icon icon="chevron-down" size={14} /> {props.n} more{props.noun ? ` ${props.noun}` : ""}
    </button>
  );
}

function AllClear(props: { class?: string }) {
  return (
    <div class={`allclear${props.class ? ` ${props.class}` : ""}`}>
      <Icon icon="shield-check" size={22} class="ac-ico" />
      <div>
        <div class="ac-title">Nothing waits on you</div>
        <div class="ac-sub">No Run waits on a gate you can approve. Gates that need you appear here.</div>
      </div>
    </div>
  );
}

/** A row's first two lines: the repository and the Run's number, then the
 *  pipeline. Every line of a row starts at one left edge. */
function RunLines(props: { run: ListedGateRunLike }) {
  return (
    <>
      <div class="gi-repo">
        <span class="repo-org">{props.run.org} /</span> {props.run.project}
        <Show when={props.run.run_number != null}>
          <span class="gi-num">#{props.run.run_number}</span>
        </Show>
      </div>
      <Show when={props.run.pipeline}>
        <div class="gi-pipe">{props.run.pipeline}</div>
      </Show>
    </>
  );
}

/** One Run of the inbox, a line per item: repository and number, pipeline,
 *  headline, then one line per waiting gate. Age and Review at the right. */
function RunRow(props: { group: InboxRun<GateWait>; arrived: boolean }) {
  const nav = useNavigate();
  const r = () => props.group.run;
  const shown = () => props.group.gates.slice(0, GATES_PER_RUN);
  const rest = () => props.group.gates.length - shown().length;
  // The step name says which gate, so it shows only when there are two or more.
  const several = () => props.group.gates.length > 1;
  return (
    <div class="inbox-row" classList={{ "gi-arrived": props.arrived }} onClick={() => nav(runHref(r()))}>
      <div class="gi-main">
        <RunLines run={r()} />
        <Show when={r().run_title}>
          {(title) => (
            <div class="gi-title" title={title()}>
              {title()}
            </div>
          )}
        </Show>
        <div class="gi-gates">
          <For each={shown()}>
            {(g) => (
              <>
                <div class="gi-gate">
                  <GateKindChip kind={g.kind} />
                  <Show when={several()}>
                    <span class="gi-step">{g.step}</span>
                  </Show>
                  <For each={gateWaitParts(g)}>
                    {(part) => (
                      <span class="gi-what">
                        <Segments segs={part} />
                      </span>
                    )}
                  </For>
                </div>
                <Show when={g.gate_note?.note}>{(note) => <div class="gi-note">{note()}</div>}</Show>
              </>
            )}
          </For>
          <Show when={rest() > 0}>
            <div class="gi-gate">and {plural(rest(), "more gate", "more gates")}</div>
          </Show>
        </div>
      </div>
      <div class="gi-side">
        <span class="inbox-age" title={`waiting since ${absTime(props.group.since)}`}>
          {relTime(props.group.since)}
        </span>
        <button
          class="btn btn-sm btn-ghost"
          onClick={(e) => {
            e.stopPropagation();
            nav(runHref(r()));
          }}
        >
          Review
        </button>
      </div>
    </div>
  );
}

/** A failed gate, in a Run row's order: repository and number, pipeline,
 *  then the gate and its outcome on one line, then why. */
function FailedRow(props: { row: GateFailure; arrived: boolean }) {
  const nav = useNavigate();
  const [open, setOpen] = createSignal(false);
  const r = () => props.row;
  const reason = () => r().reason?.trim() || "no reason given";
  return (
    <div
      class="gi-rj"
      classList={{ "gi-rj-agent": !!r().via, "gi-arrived": props.arrived }}
      onClick={() => nav(runHref(r()))}
    >
      <div class="gi-main">
        <RunLines run={r()} />
        <div class="gi-gates">
          <div class="gi-gate">
            <GateKindChip kind={r().kind} />
            <span class="gi-step">{r().step}</span>
            <span class="gi-what gi-rj-by">
              <Show when={r().via}>
                <Pill tone="warn">agent</Pill>{" "}
              </Show>
              <Segments segs={failedOutcomeSegments(r())} />
            </span>
          </div>
        </div>
        <div class="gi-rj-reason" classList={{ open: open() }}>
          <span class="txt">{reason()}</span>
          <Show when={reason().length > LONG_REASON}>
            {" "}
            <button
              class="gi-reason-more"
              onClick={(e) => {
                e.stopPropagation();
                setOpen(!open());
              }}
            >
              {open() ? "less" : "more"}
            </button>
          </Show>
        </div>
      </div>
      <span class="inbox-age" title={absTime(r().failed_at)}>
        {relTime(r().failed_at)}
      </span>
    </div>
  );
}

export default function GateInbox() {
  const [waiting, setWaiting] = createSignal<Load<GateWaitsPage>>({ state: "loading" });
  const [failedList, setFailed] = createSignal<Load<GateFailuresPage>>({ state: "loading" });
  // What arrived since the previous poll; empty on the first load.
  const [arrivedWaiting, setArrivedWaiting] = createSignal<Set<string>>(new Set());
  const [arrivedFailed, setArrivedFailed] = createSignal<Set<string>>(new Set());
  const [summaryArrived, setSummaryArrived] = createSignal(false);
  const [openRuns, setOpenRuns] = createSignal(false);
  const [openFailed, setOpenFailed] = createSignal(false);
  const [openAllFailed, setOpenAllFailed] = createSignal(false);

  let seenWaiting: Set<string> | null = null;
  let seenFailed: Set<string> | null = null;
  let seenTotal: number | null = null;
  let inFlight = false;

  // A failed poll keeps the rows it has; only a list never loaded shows the error.
  const failed = <T,>(cur: Load<T>, e: unknown): Load<T> =>
    cur.state === "ok" ? cur : { state: "error", message: e instanceof Error ? e.message : String(e) };

  const load = async () => {
    if (inFlight) return;
    inFlight = true;
    const since = Date.now() - FAILED_WINDOW_MS;
    const [w, j] = await Promise.allSettled([listWaitingGates(), listFailedGates(since)]);
    inFlight = false;
    if (w.status === "fulfilled") {
      const keys = w.value.gates.map(listedGateKey);
      setArrivedWaiting(arrivedKeys(seenWaiting, keys));
      seenWaiting = new Set(keys);
      setWaiting({ state: "ok", data: w.value });
    } else {
      setWaiting(failed(untrack(waiting), w.reason));
    }
    if (j.status === "fulfilled") {
      const keys = j.value.gates.map(listedGateKey);
      setArrivedFailed(arrivedKeys(seenFailed, keys));
      seenFailed = new Set(keys);
      setSummaryArrived(seenTotal !== null && j.value.total > seenTotal);
      seenTotal = j.value.total;
      setFailed({ state: "ok", data: j.value });
    } else {
      setFailed(failed(untrack(failedList), j.reason));
    }
  };

  void load();
  const poll = () => {
    if (document.visibilityState === "visible") void load();
  };
  const timer = setInterval(poll, POLL_MS);
  document.addEventListener("visibilitychange", poll);
  onCleanup(() => {
    clearInterval(timer);
    document.removeEventListener("visibilitychange", poll);
  });

  const waitingPage = () => {
    const w = waiting();
    return w.state === "ok" ? w.data : null;
  };
  const waitingError = () => {
    const w = waiting();
    return w.state === "error" ? w.message : "";
  };
  const failedPage = () => {
    const j = failedList();
    return j.state === "ok" ? j.data : null;
  };

  // The Runs, keyed by id so a poll keeps each row.
  const groups = createMemo(() => groupWaitingByRun(waitingPage()?.gates ?? []));
  const groupById = createMemo(() => new Map(groups().map((g) => [g.run.run_id, g])));
  const shownRunIds = createMemo(() => {
    const ids = groups().map((g) => g.run.run_id);
    return openRuns() ? ids : ids.slice(0, RUNS_SHOWN);
  });
  const runArrived = (g: InboxRun<GateWait>) => g.gates.some((x) => arrivedWaiting().has(listedGateKey(x)));

  const failedById = createMemo(() => new Map((failedPage()?.gates ?? []).map((r) => [listedGateKey(r), r])));
  const shownFailedIds = createMemo(() => {
    const ids = (failedPage()?.gates ?? []).map(listedGateKey);
    return openAllFailed() ? ids : ids.slice(0, FAILED_SHOWN);
  });

  const failedError = () => {
    const j = failedList();
    return j.state === "error" ? j.message : null;
  };
  /** Whether the card has the failed line (or that line's error) to show. */
  const hasFailedLine = () => failedError() !== null || (failedPage()?.total ?? 0) > 0;

  /** The failed line and, when open, its rows; or the line's error. A
   *  component, so a poll updates it in place rather than building it again. */
  const FailedBlock = () => (
    <Show
      when={failedPage()}
      fallback={
        <ErrorRow what={`the gates rejected or expired ${FAILED_WINDOW_TEXT}`} message={failedError() ?? ""} retry={load} />
      }
    >
      {(page) => (
        <>
          <div class="gi-sum" classList={{ "gi-arrived": summaryArrived() }}>
            <Icon icon="circle-x" size={15} />
            <span class="gi-sum-text">
              <Segments segs={failedSummarySegments(page())} />
            </span>
            <button
              class="gi-toggle"
              aria-expanded={openFailed()}
              onClick={() => setOpenFailed(!openFailed())}
            >
              {openFailed() ? "Hide" : "Show"} <Icon icon="chevron-down" size={14} />
            </button>
          </div>
          <Show when={openFailed()}>
            <For each={shownFailedIds()}>
              {(id) => (
                <Show when={failedById().get(id)}>
                  {(row) => <FailedRow row={row()} arrived={arrivedFailed().has(id)} />}
                </Show>
              )}
            </For>
            <Show when={!openAllFailed() && page().gates.length > FAILED_SHOWN}>
              <MoreButton
                n={page().gates.length - FAILED_SHOWN}
                onClick={() => setOpenAllFailed(true)}
              />
            </Show>
            <Show when={openAllFailed() && page().total > page().gates.length}>
              <div class="gi-older">
                {plural(page().total - page().gates.length, "older one is", "older ones are")} on
                their Runs' pages.
              </div>
            </Show>
          </Show>
        </>
      )}
    </Show>
  );

  const label = (counts?: () => { gates: number; runs: number }) => (
    <div class="dash-label">
      Waiting on you{" "}
      <Show when={counts?.()}>
        {(c) => (
          <span class="count">
            · {plural(c().gates, "gate", "gates")} in {plural(c().runs, "Run", "Runs")}
          </span>
        )}
      </Show>
    </div>
  );

  return (
    <Show
      when={waiting().state !== "loading"}
      fallback={
        <>
          {label()}
          <div class="inbox" aria-busy="true">
            <For each={[0, 1]}>
              {() => (
                <div class="gi-skel">
                  <span class="col">
                    <i style={{ width: "58%" }} />
                    <i style={{ width: "34%" }} />
                  </span>
                  <i class="gi-skel-age" />
                </div>
              )}
            </For>
          </div>
        </>
      }
    >
      <Show
        when={waitingPage()}
        fallback={
          <>
            {label()}
            <div class="inbox">
              <ErrorRow what="the gates waiting on you" message={waitingError()} retry={load} />
            </div>
          </>
        }
      >
        {(page) => (
          <Show
            when={groups().length > 0}
            fallback={
              <Show when={hasFailedLine()} fallback={<AllClear />}>
                <div class="inbox">
                  <AllClear class="gi-ac" />
                  <FailedBlock />
                </div>
              </Show>
            }
          >
            {label(() => ({ gates: page().total, runs: groups().length }))}
            <div class="inbox">
              <For each={shownRunIds()}>
                {(id) => (
                  <Show when={groupById().get(id)}>
                    {(g) => <RunRow group={g()} arrived={runArrived(g())} />}
                  </Show>
                )}
              </For>
              <Show when={!openRuns() && groups().length > RUNS_SHOWN}>
                <MoreButton
                  n={groups().length - RUNS_SHOWN}
                  noun={groups().length - RUNS_SHOWN === 1 ? "Run" : "Runs"}
                  onClick={() => setOpenRuns(true)}
                />
              </Show>
              <Show when={waitingCutText(page())}>{(text) => <div class="gi-older">{text()}</div>}</Show>
              <Show when={hasFailedLine()}>
                <FailedBlock />
              </Show>
            </div>
          </Show>
        )}
      </Show>
    </Show>
  );
}
