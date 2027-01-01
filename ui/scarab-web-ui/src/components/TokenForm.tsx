// The parts every form that creates a token shares: how long it lives, the
// operations it is limited to, and its value, which is shown once.
import { createResource, createSignal, For } from "solid-js";
import { aboutServer } from "../api/client";
import { DEFAULT_TOKEN_DAYS, lifetimeError, lifetimePresets, MAX_TOKEN_DAYS, type OperationChoice } from "../api-tokens";
import { Checkbox, Field, Input } from "./Field";
import Icon from "./Icon";

/** How many days the new token lives, and the most this server allows. */
export function createLifetime() {
  const [about] = createResource(() => aboutServer().catch(() => null));
  const [picked, setDays] = createSignal<number | null>(null);
  const most = () => about()?.max_token_days ?? MAX_TOKEN_DAYS;
  const days = () => picked() ?? Math.min(DEFAULT_TOKEN_DAYS, most());
  return { days, setDays, most, error: () => lifetimeError(days(), most()) };
}

/** How many days the token lives. */
export function LifetimeField(props: { lifetime: ReturnType<typeof createLifetime> }) {
  const { days, setDays, most, error } = props.lifetime;
  return (
    <Field
      label="Expires in"
      required
      help={`1 to ${most()} days.`}
      error={error()}
    >
      <div class="tok-life">
        <Input
          mono
          class="tok-days"
          inputmode="numeric"
          suffix="days"
          value={String(days())}
          onValue={(v) => setDays(Number(v))}
        />
        <For each={lifetimePresets(most())}>
          {(d) => (
            <button
              class="btn btn-ghost btn-sm"
              type="button"
              classList={{ "tok-preset-on": days() === d }}
              onClick={() => setDays(d)}
            >
              {d}d
            </button>
          )}
        </For>
      </div>
    </Field>
  );
}

/** One checkbox for each operation the token can be limited to. */
export function OperationPicks(props: {
  choices: readonly OperationChoice[];
  picked: readonly string[];
  onPicked: (operations: string[]) => void;
}) {
  const toggle = (op: string, on: boolean) => {
    const others = props.picked.filter((o) => o !== op);
    props.onPicked(on ? [...others, op] : others);
  };
  return (
    <div class="tok-ops">
      <For each={props.choices}>
        {(c) => (
          <Checkbox
            checked={props.picked.includes(c.op)}
            onChecked={(on) => toggle(c.op, on)}
            label={
              <>
                <span class="mono">{c.op}</span>: {c.what}
              </>
            }
          />
        )}
      </For>
    </div>
  );
}

/** A new token's value, the one time it is on screen. */
export function TokenSecret(props: { value: string }) {
  return (
    <>
      <p class="tok-warn">
        <Icon icon="alert-triangle" size={14} />
        <span>Copy this now. Scarab keeps only its SHA-256 and cannot show it again.</span>
      </p>
      <code class="tok-secret mono">{props.value}</code>
    </>
  );
}

/** The buttons under a new token's value: the only ways out of the dialog. */
export function TokenSecretActions(props: { value: string; onClose: () => void }) {
  const [copied, setCopied] = createSignal(false);
  const copy = () => {
    navigator.clipboard?.writeText(props.value).then(
      () => setCopied(true),
      () => {},
    );
  };
  return (
    <>
      <button class="btn btn-ghost" type="button" onClick={props.onClose}>
        {copied() ? "Done" : "I've copied it"}
      </button>
      <button class="btn btn-primary" type="button" onClick={copy}>
        {copied() ? "Copied" : "Copy token"}
      </button>
    </>
  );
}
