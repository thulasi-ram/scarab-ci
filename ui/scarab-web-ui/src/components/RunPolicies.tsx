// A Run's policy decisions on the Run page: the ones a Policy's `match`
// selected. The page itself speaks only of a denial that still holds
// (RunPolicyBlocks, in the header's notices card): "Blocked by a Policy", the
// Policy, what it stopped and why, and the decision on demand. Every decision,
// oldest first, is in a dialog the ⋯ menu opens (RunPolicyDecisions): each
// names the checkpoint (and the Step and attempt for a launch), each Policy's
// outcome with its message, and opens the input the rules saw.
//
// While the Run is live, the list is read again every 10 seconds: each Step
// launch records a decision.
import { createEffect, createMemo, createResource, createSignal, For, onCleanup, Show, type Accessor } from "solid-js";
import { listRunPolicyDecisions } from "../api/client";
import {
  RUN_OUTCOME_LABEL,
  runDecisionViews,
  runPolicySummary,
  type DecisionRecordLike,
  type PolicyBlock,
  type RunDecisionView,
} from "../policies";
import { absTime, relTime } from "../fmt";
import Icon from "./Icon";
import Modal from "./Modal";
import Pill from "./Pill";

/** The Run's policy decisions, read again every 10 seconds while it is live.
 *  The notices card and the ⋯ menu read them. */
export function useRunPolicyDecisions(runId: Accessor<string>, live: Accessor<boolean>): Accessor<RunDecisionView[]> {
  const [tick, setTick] = createSignal(0);
  createEffect(() => {
    if (!live()) return;
    const t = setInterval(() => setTick((n) => n + 1), 10_000);
    onCleanup(() => clearInterval(t));
  });
  // A Run whose decisions cannot be read shows none: the rest of the page
  // does not depend on them.
  const [decisions] = createResource(
    () => [runId(), tick()] as const,
    ([id]) => listRunPolicyDecisions(id).catch(() => []),
  );
  // A recorded decision does not change: one read before keeps its object, so
  // a poll does not draw its row anew and close the input opened in it.
  return createMemo<RunDecisionView[]>((before) => {
    const known = new Map(before.map((v) => [v.id, v]));
    return runDecisionViews(
      (decisions.latest ?? []).map((d) => ({ ...d, decision: d.decision as unknown as DecisionRecordLike["decision"] })),
    ).map((v) => (known.get(v.id)?.superseded === v.superseded ? known.get(v.id)! : v));
  }, []);
}

/** The denials that still hold, one row each. */
export function RunPolicyBlocks(props: { blocks: PolicyBlock[] }) {
  return <For each={props.blocks}>{(b) => <BlockRow block={b} />}</For>;
}

function BlockRow(props: { block: PolicyBlock }) {
  const b = () => props.block;
  const many = () => b().steps.length > 1;
  return (
    <div class="rh-pol">
      <p class="rh-pol-row">
        <span class="rh-pol-lbl">{b().builtin ? "Blocked by a built-in rule" : "Blocked by a Policy"}</span>
        <span class="mono">{b().policies.join(", ")}</span>
      </p>
      <p class="rh-pol-why">
        <Show when={b().stopped !== "run"}>
          {b().stopped === "gates" ? "Gate" : "Step"}
          {many() ? "s" : ""} <span class="mono">{b().steps.join(", ")}</span> {many() ? "were" : "was"} not{" "}
          {b().stopped === "gates" ? "released" : "started"}
          {b().messages.length > 0 ? ": " : "."}
        </Show>
        {b().messages.join(" · ")}
      </p>
      <details class="rh-pol-more">
        <summary>
          See what {b().builtin ? "the rule" : "the Policy"} checked <Icon icon="chevron-down" size={14} />
        </summary>
        <ul class="tok-list run-pol-list">
          <For each={b().decisions}>{(v) => <DecisionRow view={v} />}</For>
        </ul>
      </details>
    </div>
  );
}

/** Every decision of the Run, in a dialog. */
export function RunPolicyDecisions(props: { views: RunDecisionView[]; onClose: () => void }) {
  return (
    <Modal
      title="Policy decisions"
      purpose={runPolicySummary(props.views)}
      size="wide"
      onClose={props.onClose}
      footer={
        <button type="button" class="btn btn-ghost" onClick={props.onClose}>
          Close
        </button>
      }
    >
      <ul class="tok-list" aria-label="Policy decisions">
        <For each={props.views}>{(v) => <DecisionRow view={v} />}</For>
      </ul>
    </Modal>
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
