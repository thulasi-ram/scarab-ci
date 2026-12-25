// The recorded decisions an org Policy took part in. The Decisions tab lists
// the newest ones its match selected, with its own outcome in each; "Try it"
// in the editor lists the ones a draft would change. Each links to its Run.
import { createResource, For, Show } from "solid-js";
import { A } from "@solidjs/router";
import { listOrgPolicyDecisions, type PolicyReplayResult } from "../api/client";
import { absTime, relTime } from "../fmt";
import { policyDecisionRows, RUN_OUTCOME_LABEL, type DecisionRecordLike } from "../policies";
import { replayRunHref, replaySummary, VERDICT_LABEL } from "../policy-editor";
import Icon from "./Icon";
import Pill from "./Pill";

export function ReplayResult(props: { org: string; result: PolicyReplayResult }) {
  return (
    <div class="pol-replay">
      <p class="subtle">{replaySummary(props.result)}</p>
      <Show when={props.result.changed.length > 0}>
        <ul class="tok-list" aria-label="Decisions that would change">
          <For each={props.result.changed}>
            {(c) => (
              <li class="tok">
                <div class="tok-head">
                  <span class="mono">{VERDICT_LABEL[c.before] ?? c.before}</span>
                  <Icon icon="chevron-right" size={12} />
                  <Pill tone={c.after === "deny" ? "danger" : "copper"}>
                    {VERDICT_LABEL[c.after] ?? c.after}
                  </Pill>
                  <Show when={c.project}>
                    <span class="mono">{c.project}</span>
                  </Show>
                  <Show when={c.step_id}>
                    <span class="mono subtle">
                      {c.step_id}
                      <Show when={c.attempt}> · try {c.attempt}</Show>
                    </span>
                  </Show>
                  <Show
                    when={replayRunHref(props.org, c)}
                    fallback={<span class="subtle">refused Run</span>}
                  >
                    {(href) => <A href={href()}>run</A>}
                  </Show>
                  <span class="subtle" title={absTime(c.at)}>
                    {relTime(c.at)}
                  </span>
                </div>
                <Show when={c.messages.length > 0}>
                  <div class="tok-facts">{c.messages.join(" · ")}</div>
                </Show>
              </li>
            )}
          </For>
        </ul>
      </Show>
    </div>
  );
}

/** How many of the newest decisions the Decisions tab reads (the server's
 *  page size and cap). */
const DECISIONS = 200;

export default function PolicyDecisions(props: { org: string; id: string }) {
  const [page] = createResource(() => listOrgPolicyDecisions(props.org, DECISIONS, props.id));
  // The schema leaves a decision opaque; this reads it as `policies.ts` names it.
  const view = () =>
    policyDecisionRows(
      (page.error ? [] : (page()?.decisions ?? [])).map((d) => ({
        ...d,
        decision: d.decision as unknown as DecisionRecordLike["decision"],
      })),
      props.id,
    );
  return (
    <div class="panel">
      <div class="panel-h">
        <span>Decisions</span>
        <Show when={view().rows.length > 0}>
          <span class="tok-count">{view().rows.length}</span>
        </Show>
      </div>
      <div class="secrets-body">
        <Show when={!page.error} fallback={<p class="error">Could not load the decision log.</p>}>
          <Show when={!page.loading || page()} fallback={<p class="empty">loading…</p>}>
            <Show
              when={view().rows.length > 0}
              fallback={<p class="empty">No recorded decision this policy matched.</p>}
            >
              <ul class="tok-list" aria-label="Decisions">
                <For each={view().rows}>
                  {(d) => (
                    <li class="tok">
                      <div class="tok-head">
                        <Pill tone={d.outcome === "denied" ? "danger" : "copper"}>
                          {RUN_OUTCOME_LABEL[d.outcome]}
                        </Pill>
                        <span class="mono">{d.checkpoint}</span>
                        <Show when={d.project}>
                          <span class="mono">{d.project}</span>
                        </Show>
                        <Show when={d.step}>
                          <span class="mono subtle">
                            {d.step}
                            <Show when={d.attempt}> · try {d.attempt}</Show>
                          </span>
                        </Show>
                        <Show
                          when={replayRunHref(props.org, { project: d.project, run_id: d.runId })}
                          fallback={<span class="subtle">refused Run</span>}
                        >
                          {(href) => <A href={href()}>run</A>}
                        </Show>
                        <span class="subtle" title={absTime(d.at)}>
                          {relTime(d.at)}
                        </span>
                      </div>
                      <Show when={d.messages.length > 0}>
                        <div class="tok-facts">{d.messages.join(" · ")}</div>
                      </Show>
                    </li>
                  )}
                </For>
              </ul>
            </Show>
            <p class="subtle">
              <small>
                The newest {DECISIONS} decisions with a result for this policy, with its own outcome
                in each.
                <Show when={view().notMatched > 0}>
                  {" "}
                  {view().notMatched} {view().notMatched === 1 ? "decision" : "decisions"} its match did
                  not select {view().notMatched === 1 ? "is" : "are"} left out.
                </Show>
              </small>
            </p>
          </Show>
        </Show>
      </div>
    </div>
  );
}
