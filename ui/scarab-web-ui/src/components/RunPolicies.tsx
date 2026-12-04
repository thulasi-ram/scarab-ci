// The Run page's Policies row, a line in the header's notices card: every
// recorded decision of the Run that a Policy's `match` selected, oldest first.
// Closed, it is one line ("Policies  4 decisions · 1 denied", then Show); open,
// each decision names the checkpoint (and the Step and attempt for a launch),
// each Policy's outcome with its message, and opens the input the rules saw.
// It opens by itself when a decision denied. A Run no Policy applied to shows
// no row.
//
// While the Run is live, the list is read again every 10 seconds: each Step
// launch records a decision.
import { createEffect, createResource, createSignal, For, onCleanup, Show, type Accessor } from "solid-js";
import { listRunPolicyDecisions } from "../api/client";
import {
  RUN_OUTCOME_LABEL,
  runDecisionViews,
  runPolicySummary,
  type DecisionRecordLike,
  type RunDecisionView,
} from "../policies";
import { absTime, relTime } from "../fmt";
import Icon from "./Icon";
import Pill from "./Pill";

/** The Run's policy decisions, read again every 10 seconds while it is live.
 *  The notices card reads them to know whether it has a Policies row. */
export function useRunPolicyDecisions(runId: Accessor<string>, live: Accessor<boolean>): Accessor<RunDecisionView[]> {
  const [tick, setTick] = createSignal(0);
  createEffect(() => {
    if (!live()) return;
    const t = setInterval(() => setTick((n) => n + 1), 10_000);
    onCleanup(() => clearInterval(t));
  });
  // A Run whose decisions cannot be read shows no row: the rest of the page
  // does not depend on them.
  const [decisions] = createResource(
    () => [runId(), tick()] as const,
    ([id]) => listRunPolicyDecisions(id).catch(() => []),
  );
  return () =>
    runDecisionViews(
      (decisions.latest ?? []).map((d) => ({ ...d, decision: d.decision as unknown as DecisionRecordLike["decision"] })),
    );
}

export default function RunPolicies(props: { views: RunDecisionView[] }) {
  const [open, setOpen] = createSignal(false);
  return (
    <Show when={props.views.length > 0}>
      <details
        class="rh-pol"
        open={props.views.some((v) => v.verdict === "denied")}
        onToggle={(e) => setOpen(e.currentTarget.open)}
      >
        <summary class="rh-pol-row">
          <span class="rh-pol-lbl">Policies</span>
          <span class="rh-pol-sum">{runPolicySummary(props.views)}</span>
          <span class="rh-pol-show">
            {open() ? "Hide" : "Show"}
            <Icon icon="chevron-down" size={14} />
          </span>
        </summary>
        <ul class="tok-list run-pol-list" aria-label="Policy decisions">
          <For each={props.views}>{(v) => <DecisionRow view={v} />}</For>
        </ul>
      </details>
    </Show>
  );
}

function DecisionRow(props: { view: RunDecisionView }) {
  const v = () => props.view;
  return (
    <li class="tok">
      <div class="tok-head">
        <Pill tone={v().verdict === "denied" ? "danger" : "copper"}>{v().verdict}</Pill>
        <span class="mono">{v().checkpoint}</span>
        <Show when={v().step}>
          {(step) => (
            <span class="mono subtle">
              {step()}
              <Show when={v().attempt}>{(n) => <> · try {n()}</>}</Show>
            </span>
          )}
        </Show>
        <span class="subtle" title={absTime(v().at)}>
          {relTime(v().at)}
        </span>
      </div>
      <ul class="run-pol-results">
        <For each={v().results}>
          {(r) => (
            <li>
              <span class={`run-pol-outcome run-pol-${r.outcome}`}>{RUN_OUTCOME_LABEL[r.outcome]}</span>
              <span class="mono">{r.name}</span>
              <Show when={r.level === "project"}>
                <span class="subtle">project setting</span>
              </Show>
              <Show when={r.messages.length > 0}>
                <span class="run-pol-msg">{r.messages.join(" · ")}</span>
              </Show>
            </li>
          )}
        </For>
      </ul>
      <Show
        when={v().input !== null}
        fallback={
          <p class="subtle">
            <small>No input was recorded: the Run was over an input size cap.</small>
          </p>
        }
      >
        <details class="run-pol-input">
          <summary>Input the rules saw</summary>
          <pre class="mono">{JSON.stringify(v().input, null, 2)}</pre>
        </details>
      </Show>
    </li>
  );
}
