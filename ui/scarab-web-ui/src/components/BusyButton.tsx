// The button for an action the viewer waits for: a request, or other work
// that does not answer at once. The rule is written down in styles.css under
// "Buttons"; this is the one place that draws it.
//
// While `busy`, the button shows a spinner and `busyLabel` (the "-ing" form
// of its label: "Enabling…", "Saving…") in place of its label, and is
// disabled with `aria-busy` and `aria-disabled`, so a second click sends
// nothing. Both faces sit in one grid cell, so the button is as wide at rest
// as while busy and the row around it does not move.
//
// `useAction` and `useBusy` hold the state (src/busy.ts): one action, or one
// per key for the rows of a list. Their `run` never throws: a failure is kept
// as `failure(key)` until the key runs again, for the caller to show beside
// the button.
import { createSignal, splitProps, type JSX } from "solid-js";
import { IDLE, busyRunner, type BusyState, type Outcome } from "../busy";

type ButtonAttrs = JSX.ButtonHTMLAttributes<HTMLButtonElement>;

export default function BusyButton(
  props: Omit<ButtonAttrs, "children"> & {
    busy: boolean;
    /** The label while busy, in its "-ing" form: "Enabling…". */
    busyLabel: string;
    children: JSX.Element;
  },
) {
  const [own, rest] = splitProps(props, ["busy", "busyLabel", "children", "disabled", "class"]);
  const off = () => own.disabled || own.busy;
  return (
    <button
      {...rest}
      class={`${own.class ?? "btn"} btn-act`}
      disabled={off()}
      aria-disabled={off() ? "true" : undefined}
      aria-busy={own.busy ? "true" : undefined}
    >
      <span class="btn-act-stack">
        <span class="btn-act-face" classList={{ "btn-act-off": own.busy }} aria-hidden={own.busy ? "true" : undefined}>
          {own.children}
        </span>
        <span class="btn-act-face" classList={{ "btn-act-off": !own.busy }} aria-hidden={own.busy ? undefined : "true"}>
          <span class="btn-spin" aria-hidden="true" />
          {own.busyLabel}
        </span>
      </span>
    </button>
  );
}

/** Keyed actions: one run at a time per key, any number of keys at once. */
export function useBusy() {
  const [state, setState] = createSignal<BusyState>(IDLE);
  const run = busyRunner(setState);
  return {
    /** Runs `work` under `key`, unless that key is running already. */
    run: (key: string, work: () => Promise<unknown>): Promise<Outcome> => run(key, work),
    busy: (key: string) => state().running.has(key),
    /** Whether any key is running. */
    any: () => state().running.size > 0,
    /** The key's failure from its last run, until it runs again. */
    failure: (key: string): string | null => state().failures.get(key) ?? null,
  };
}

/** One action: `run` starts it unless it is running already. */
export function useAction<A extends unknown[]>(work: (...args: A) => Promise<unknown>) {
  const keyed = useBusy();
  return {
    run: (...args: A): Promise<Outcome> => keyed.run("", () => work(...args)),
    busy: () => keyed.busy(""),
    failure: () => keyed.failure(""),
  };
}
