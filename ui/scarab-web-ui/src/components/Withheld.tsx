// What a Run's Steps were given less of than the Pipeline declares: the Run
// page's notices (what fork code is withheld and what to start instead, the
// Steps that run without the operator's ServiceAccount, then the rest) and the Step pane's lines, one per item with its reason.
import { For, Show } from "solid-js";
import type { RunStatus, StepStatus } from "../api/runs";
import {
  namesSteps,
  reasonParts,
  runWithheld,
  stepsText,
  stepWithheld,
  withheldEntryLine,
  withheldLabel,
  withheldNoun,
} from "../withheld";
import Icon from "./Icon";

/** A reason, its backticked names set as code. */
function Reason(props: { text: string }) {
  return (
    <For each={reasonParts(props.text)}>{(p) => (p.code ? <code>{p.text}</code> : p.text)}</For>
  );
}

/** The Run's notices: one for fork code, one for the ServiceAccount a Step
 *  with cloud identities runs without, one for anything else withheld. */
export function RunWithheldNotices(props: { run: RunStatus }) {
  const split = () => runWithheld(props.run);
  return (
    <>
      <Show when={split().fork.length > 0}>
        <p class="rp-notice rd-withheld" role="status">
          <Icon icon="key-round" size={13} />
          <span>
            This run is treated as code from a fork, so its steps get less than they declare. Withheld:{" "}
            <For each={split().fork}>
              {(w, i) => (
                <>
                  {i() > 0 ? "; " : ""}
                  <b>{withheldNoun(w.kind, w.cause)}</b> ({stepsText(w.steps)})
                </>
              )}
            </For>
            . A fork's pull request, or a run started at a commit rather than a branch or tag, is treated this way.
            To give a run what it declares, start it from a branch or tag of this repository.
          </span>
        </p>
      </Show>
      <Show when={split().serviceAccountSteps.length > 0}>
        <p class="rp-notice rd-withheld" role="status">
          <Icon icon="alert-triangle" size={13} />
          <span>
            Steps that ask for cloud identities run without the ServiceAccount the operator's placement
            config sets: <b>{stepsText(split().serviceAccountSteps)}</b>. A step that relied on that
            ServiceAccount's cloud role fails at the call that needs it. Select a step for the details.
          </span>
        </p>
      </Show>
      <Show when={split().other.length > 0}>
        <p class="rp-notice rd-withheld" role="status">
          <Icon icon="alert-triangle" size={13} />
          <span>
            {namesSteps(split().other) ? "Some steps got" : "This run got"} less than the pipeline declares:{" "}
            <For each={split().other}>
              {(w, i) => (
                <>
                  {i() > 0 ? "; " : ""}
                  <b>{withheldEntryLine(w)}</b>
                </>
              )}
            </For>
            .{namesSteps(split().other) ? " Select a step for the reason." : ""}
          </span>
        </p>
      </Show>
    </>
  );
}

/** The Step pane's lines: what this Step was given less of, and why. */
export function StepWithheld(props: { step: StepStatus }) {
  return (
    <For each={stepWithheld(props.step)}>
      {(w) => (
        <p class="subtle rd-widened">
          <Icon icon={w.kind === "secrets" ? "key-round" : "alert-triangle"} size={12} /> {withheldLabel(w.kind)}:{" "}
          <Reason text={w.reason} />.
        </p>
      )}
    </For>
  );
}
