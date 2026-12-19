// A condition on one line, the values it read that fit there, and its
// verdict. A value too long for the line (a matrix need's whole list) goes
// below, indented, in a box that scrolls (`.gate-cond-long`). The gate bar
// and the step pane both use it.
import { For, Show, type JSX } from "solid-js";
import type { ConditionRead } from "../gates";

export default function ConditionReads(props: {
  /** What comes first on the line: the condition. */
  lead: JSX.Element;
  reads: ConditionRead[];
  /** Words before the values on the line, such as "read ". */
  readsLabel?: string;
  verdict?: string | null;
  /** The class of the line. */
  class?: string;
}) {
  const short = () => props.reads.filter((r) => !r.long);
  const long = () => props.reads.filter((r) => r.long);
  return (
    <>
      <span class={props.class}>
        {props.lead}
        <Show when={short().length > 0}>
          <span class="mono">
            {" · "}
            {props.readsLabel ?? ""}
            {short()
              .map((r) => `${r.path} = ${r.text}`)
              .join(", ")}
          </span>
        </Show>
        <Show when={props.verdict}>{(v) => ` · ${v()}`}</Show>
      </span>
      <Show when={long().length > 0}>
        <div class="gate-cond-long">
          <For each={long()}>
            {(r) => (
              <div>
                <span class="mono">{r.path} =</span>
                <pre class="mono" tabindex="0">
                  {r.text}
                </pre>
              </div>
            )}
          </For>
        </div>
      </Show>
    </>
  );
}
