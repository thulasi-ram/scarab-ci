// The targets part of the cloud identity dialog: one block per target, with
// its name and what it has (a token identity's audience, a certificate one's
// plugin settings). An identity with no targets shows none of this.
import { For, Index, Show, type JSX } from "solid-js";
import {
  MAX_TARGETS,
  settingError,
  targetNameError,
  type SettingRule,
  type TargetDraft,
} from "../cloud-identities";
import Icon from "./Icon";
import { Field, Input } from "./Field";

/** The audience of a token identity, or of one of its targets. */
export function AudienceField(props: { autofocus?: boolean; value: string; onValue: (v: string) => void }) {
  return (
    <Field label="Audience" required help="The token's aud claim: what the cloud's trust rule expects.">
      <Input
        mono
        autofocus={props.autofocus}
        placeholder="//iam.googleapis.com/projects/…/providers/scarab"
        value={props.value}
        onValue={props.onValue}
      />
    </Field>
  );
}

/** The settings a plugin declares, one line each. */
export function SettingFields(props: {
  rules: readonly SettingRule[];
  values: Record<string, string>;
  onValue: (name: string, value: string) => void;
}) {
  const value = (r: SettingRule) => props.values[r.name] ?? "";
  return (
    <For each={props.rules}>
      {(r) => (
        <Field
          class="ci-setting"
          plainLabel
          label={<span class="mono">{r.name}</span>}
          required={!r.optional}
          error={value(r) === "" ? null : settingError(r, value(r).trim())}
        >
          <Input mono placeholder={r.pattern} value={value(r)} onValue={(v) => props.onValue(r.name, v)} />
        </Field>
      )}
    </For>
  );
}

/** One block per target, and the button that adds one. `fields` draws what a
 *  target has under its name. */
export function TargetList(props: {
  targets: readonly TargetDraft[];
  onTargets: (targets: TargetDraft[]) => void;
  fields: (target: () => TargetDraft, change: (part: Partial<TargetDraft>) => void) => JSX.Element;
}) {
  const change = (at: number, part: Partial<TargetDraft>) =>
    props.onTargets(props.targets.map((t, i) => (i === at ? { ...t, ...part } : t)));
  return (
    <>
      {/* By position: a block keeps its inputs, and the focus, while its
          target is typed. */}
      <Index each={props.targets}>
        {(target, i) => (
          <div class="ci-target" role="group" aria-label={target().name.trim() || `Target ${i + 1}`}>
            <div class="ci-target-h">
              <Field label="Target" required error={targetNameError(props.targets, i)}>
                <Input mono placeholder="web" value={target().name} onValue={(name) => change(i, { name })} />
              </Field>
              <button
                class="btn btn-ghost btn-sm"
                type="button"
                aria-label={`Remove ${target().name.trim() || `target ${i + 1}`}`}
                onClick={() => props.onTargets(props.targets.filter((_, at) => at !== i))}
              >
                Remove
              </button>
            </div>
            {props.fields(target, (part) => change(i, part))}
          </div>
        )}
      </Index>
      <div>
        <button
          class="btn btn-ghost btn-sm"
          type="button"
          disabled={props.targets.length >= MAX_TARGETS}
          onClick={() => props.onTargets([...props.targets, { name: "", audience: "", settings: {} }])}
        >
          <Icon icon="plus" size={14} /> Add target
        </button>
        <Show when={props.targets.length >= MAX_TARGETS}>
          <span class="f-help"> An identity has at most {MAX_TARGETS} targets.</span>
        </Show>
      </div>
    </>
  );
}
