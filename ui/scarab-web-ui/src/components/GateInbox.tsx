// The dashboard's "Waiting on you" inbox (git-bug ffedf7e): the gates waiting
// for a decision, one row per Run with its gates under it, and one line at the
// foot of the card for the gates rejected in the last 7 days. Show opens the
// rejected rows in the card. With nothing waiting the All clear card keeps its
// place and gains the same line; with nothing rejected either, it is the All
// clear card alone.
//
// Both lists are polled every 10s while the page is visible. Rows are keyed by
// string ids, so a poll keeps a row (and its open reason) on screen; a row
// whose id the last poll did not hold fades in from a tint.
import { For, Show, createMemo, createSignal, onCleanup, untrack } from "solid-js";
import { useNavigate } from "@solidjs/router";
import {
  listRejectedGates,
  listWaitingGates,
  type GateRejection,
  type GateRejectionsPage,
  type GateWait,
  type GateWaitsPage,
} from "../api/client";
import {
  REJECTED_WINDOW_MS,
  REJECTED_WINDOW_TEXT,
  arrivedKeys,
  gateKindLabel,
  gateWaitSegments,
  groupWaitingByRun,
  listedGateKey,
  rejectedBySegments,
  rejectedSummarySegments,
  type InboxRun,
  type ListedGateRunLike,
  type Segment,
} from "../gates";
import { absTime, relTime } from "../fmt";
import Icon from "./Icon";
import Pill from "./Pill";

/** How often both lists are read again: the cadence of a repository's Runs list. */
const POLL_MS = 10_000;
/** Runs shown before "N more Runs", gates per Run before "and N more gates",
 *  and rejected rows before "N more rejected". */
const RUNS_SHOWN = 3;
const GATES_PER_RUN = 2;
const REJECTED_SHOWN = 5;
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
function KindChip(props: { kind: string }) {
  return (
    <Show when={gateKindLabel(props.kind)} fallback={<span class="step">{props.kind}</span>}>
      {(label) => <Pill>{label()}</Pill>}
    </Show>
  );
}

function ErrorRow(props: { what: string; message: string; retry: () => void }) {
  return (
    <div class="gi-err" role="alert">
      <Icon icon="circle-alert" size={16} />
      <span class="msg">
        Could not load {props.what}. <span class="mono">{props.message}</span>
      </span>
      <button class="btn btn-sm btn-ghost" onClick={() => props.retry()}>
        Retry
      </button>
    </div>
  );
}

function MoreButton(props: { n: number; noun: string; onClick: () => void }) {
  return (
    <button class="gi-more" onClick={() => props.onClick()}>
      <Icon icon="chevron-down" size={14} /> {props.n} more {props.noun}
    </button>
  );
}

function AllClear(props: { class?: string }) {
  return (
    <div class={`allclear${props.class ? ` ${props.class}` : ""}`}>
      <Icon icon="shield-check" size={22} class="ac-ico" />
      <div>
        <div class="ac-title">Nothing waits on you</div>
        <div class="ac-sub">No Run waits on a gate you can act on. Gates that need you appear here.</div>
      </div>
    </div>
  );
}

/** One Run of the inbox: its line, and its waiting gates under it. */
function RunRow(props: { group: InboxRun<GateWait>; arrived: boolean }) {
  const nav = useNavigate();
  const r = () => props.group.run;
  const shown = () => props.group.gates.slice(0, GATES_PER_RUN);
  const rest = () => props.group.gates.length - shown().length;
  const quiet = () => props.group.verb !== "approve";
  return (
    <div
      class="inbox-row"
      classList={{ "gi-row-quiet": quiet(), "gi-arrived": props.arrived }}
      onClick={() => nav(runHref(r()))}
    >
      <Pill tone={quiet() ? "muted" : "ok"} class="inbox-verb">
        {props.group.verb}
      </Pill>
      <span class="inbox-what">
        <span class="inbox-msg gi-msg">
          <span class="repo">
            {r().org}/{r().project}
          </span>
          <Show when={r().run_number != null}>
            <span class="num">#{r().run_number}</span>
          </Show>
          <Show when={r().pipeline}>
            <span class="sep">·</span>
            <span class="pipe">{r().pipeline}</span>
          </Show>
          <Show when={r().run_title}>
            <span class="sep">{r().pipeline ? "/" : "·"}</span>
            {r().run_title}
          </Show>
        </span>
        <span class="gi-gates">
          <For each={shown()}>
            {(g) => (
              <span class="gi-gate">
                <KindChip kind={g.kind} />
                <span class="step">{g.step}</span>
                <span class="what">
                  <Segments segs={gateWaitSegments(g)} />
                </span>
              </span>
            )}
          </For>
          <Show when={rest() > 0}>
            <span class="gi-gate">and {plural(rest(), "more gate", "more gates")}</span>
          </Show>
        </span>
      </span>
      <span class="inbox-age" title={`waiting since ${absTime(props.group.since)}`}>
        {relTime(props.group.since)}
      </span>
      <button
        class={`btn btn-sm ${quiet() ? "btn-ghost" : "btn-primary"}`}
        onClick={(e) => {
          e.stopPropagation();
          nav(runHref(r()));
        }}
      >
        {quiet() ? "Open" : "Review"}
      </button>
    </div>
  );
}

/** A rejected gate, compact: what, where, who, why. */
function RejectedRow(props: { row: GateRejection; arrived: boolean }) {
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
      <div class="gi-rj-l1">
        <KindChip kind={r().kind} />
        <span class="step">{r().step}</span>
      </div>
      <span class="gi-rj-age" title={absTime(r().rejected_at)}>
        {relTime(r().rejected_at)}
      </span>
      <div class="gi-rj-run">
        {r().org}/{r().project}
        <Show when={r().run_number != null}>
          <span class="num">#{r().run_number}</span>
        </Show>
        <Show when={r().pipeline}>
          <span class="sep">·</span>
          <span class="pipe">{r().pipeline}</span>
        </Show>
      </div>
      <div class="gi-rj-by">
        <Show when={r().via}>
          <Pill tone="warn">agent</Pill>
        </Show>
        <Segments segs={rejectedBySegments(r())} />
      </div>
      <div class="gi-rj-reason" classList={{ open: open() }}>
        <span class="txt">{reason()}</span>
        <Show when={reason().length > LONG_REASON}>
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
  );
}

export default function GateInbox() {
  const [waiting, setWaiting] = createSignal<Load<GateWaitsPage>>({ state: "loading" });
  const [rejected, setRejected] = createSignal<Load<GateRejectionsPage>>({ state: "loading" });
  // What arrived since the previous poll; empty on the first load.
  const [arrivedWaiting, setArrivedWaiting] = createSignal<Set<string>>(new Set());
  const [arrivedRejected, setArrivedRejected] = createSignal<Set<string>>(new Set());
  const [summaryArrived, setSummaryArrived] = createSignal(false);
  const [openRuns, setOpenRuns] = createSignal(false);
  const [openRejected, setOpenRejected] = createSignal(false);
  const [openAllRejected, setOpenAllRejected] = createSignal(false);

  let seenWaiting: Set<string> | null = null;
  let seenRejected: Set<string> | null = null;
  let seenTotal: number | null = null;
  let inFlight = false;

  // A failed poll keeps the rows it has; only a list never loaded shows the error.
  const failed = <T,>(cur: Load<T>, e: unknown): Load<T> =>
    cur.state === "ok" ? cur : { state: "error", message: e instanceof Error ? e.message : String(e) };

  const load = async () => {
    if (inFlight) return;
    inFlight = true;
    const since = Date.now() - REJECTED_WINDOW_MS;
    const [w, j] = await Promise.allSettled([listWaitingGates(), listRejectedGates(since)]);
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
      setArrivedRejected(arrivedKeys(seenRejected, keys));
      seenRejected = new Set(keys);
      setSummaryArrived(seenTotal !== null && j.value.total > seenTotal);
      seenTotal = j.value.total;
      setRejected({ state: "ok", data: j.value });
    } else {
      setRejected(failed(untrack(rejected), j.reason));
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
  const rejectedPage = () => {
    const j = rejected();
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

  const rejectedById = createMemo(() => new Map((rejectedPage()?.gates ?? []).map((r) => [listedGateKey(r), r])));
  const shownRejectedIds = createMemo(() => {
    const ids = (rejectedPage()?.gates ?? []).map(listedGateKey);
    return openAllRejected() ? ids : ids.slice(0, REJECTED_SHOWN);
  });

  const rejectedError = () => {
    const j = rejected();
    return j.state === "error" ? j.message : null;
  };
  /** Whether the card has a rejected line (or that line's error) to show. */
  const hasRejectedLine = () => rejectedError() !== null || (rejectedPage()?.total ?? 0) > 0;

  /** The rejected line and, when open, its rows; or the line's error. A
   *  component, so a poll updates it in place rather than building it again. */
  const RejectedBlock = () => (
    <Show
      when={rejectedPage()}
      fallback={
        <ErrorRow what={`the gates rejected ${REJECTED_WINDOW_TEXT}`} message={rejectedError() ?? ""} retry={load} />
      }
    >
      {(page) => (
        <>
          <div class="gi-sum" classList={{ "gi-arrived": summaryArrived() }}>
            <Icon icon="circle-x" size={15} />
            <span class="gi-sum-text">
              <Segments segs={rejectedSummarySegments(page())} />
            </span>
            <button
              class="gi-toggle"
              aria-expanded={openRejected()}
              onClick={() => setOpenRejected(!openRejected())}
            >
              {openRejected() ? "Hide" : "Show"} <Icon icon="chevron-down" size={14} />
            </button>
          </div>
          <Show when={openRejected()}>
            <For each={shownRejectedIds()}>
              {(id) => (
                <Show when={rejectedById().get(id)}>
                  {(row) => <RejectedRow row={row()} arrived={arrivedRejected().has(id)} />}
                </Show>
              )}
            </For>
            <Show when={!openAllRejected() && page().gates.length > REJECTED_SHOWN}>
              <MoreButton
                n={page().gates.length - REJECTED_SHOWN}
                noun="rejected"
                onClick={() => setOpenAllRejected(true)}
              />
            </Show>
            <Show when={openAllRejected() && page().total > page().gates.length}>
              <div class="gi-older">
                {plural(page().total - page().gates.length, "older rejection is", "older rejections are")} on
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
                  <i class="gi-skel-verb" />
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
              <Show when={hasRejectedLine()} fallback={<AllClear />}>
                <div class="inbox">
                  <AllClear class="gi-ac" />
                  <RejectedBlock />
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
              <Show when={hasRejectedLine()}>
                <RejectedBlock />
              </Show>
            </div>
          </Show>
        )}
      </Show>
    </Show>
  );
}
