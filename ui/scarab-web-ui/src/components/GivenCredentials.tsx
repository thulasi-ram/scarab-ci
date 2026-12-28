// The Step pane's lines: the credentials the Step's latest attempt was given,
// by name. A cloud identity's id can be copied, to find what the Step did in
// the cloud's own log.
import { For, Show } from "solid-js";
import type { StepStatus } from "../api/runs";
import { givenLines } from "../step-credentials";
import CopyButton from "./CopyButton";
import Icon from "./Icon";

export default function GivenCredentials(props: { step: StepStatus }) {
  return (
    <Show when={props.step.credentials}>
      {(c) => (
        <For each={givenLines(c())}>
          {(line) => (
            <p class="subtle rd-widened">
              <Icon icon="key-round" size={12} /> Given {line.text}
              <Show when={line.id}>
                {(id) => (
                  <>
                    {" "}
                    · id <span class="mono">{id()}</span> <CopyButton text={id()} aria-label="Copy the identity's id" />
                  </>
                )}
              </Show>
            </p>
          )}
        </For>
      )}
    </Show>
  );
}
