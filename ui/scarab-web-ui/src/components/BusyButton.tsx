// The button for an action the viewer waits for: a request, or other work
// that does not answer at once. The rule is written down in styles.css under
// "Buttons"; this is the one place that draws it.
//
// While `busy`, the button shows a spinner and `busyLabel` (the "-ing" form
// of its label: "Enabling…", "Saving…") in place of its label, carries
// `aria-busy` and `aria-disabled`, and drops clicks, so a second click sends
// nothing. It is not natively disabled while busy: that would take keyboard
// focus off it, in a dialog or a menu too. The page's one polite live
// region reads the busy label out when it starts. Both faces sit in one grid cell, so the button
// is as wide at rest as while busy and the row around it does not move.
//
// `useAction` and `useBusy` hold the state (src/busy.ts): one action, or one
// per key for the rows of a list. Their `run` never throws: a failure is kept
// as `failure(key)` until the key runs again, for the caller to show beside
// the button.
import { createEffect, createSignal, on, splitProps, type JSX } from "solid-js";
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
  const [own, rest] = splitProps(props, ["busy", "busyLabel", "children", "disabled", "class", "onClick"]);
  const off = () => own.disabled || own.busy;
  const click: JSX.EventHandler<HTMLButtonElement, MouseEvent> = (e) => {
    // Busy: the click does nothing, and does not submit a form either.
    if (own.busy) {
      e.preventDefault();
      return;
    }
    const h = own.onClick;
    if (typeof h === "function") h(e);
    else if (Array.isArray(h)) (h[0] as (d: unknown, e: MouseEvent) => void)(h[1], e);
  };
  createEffect(on(() => own.busy, (busy) => busy && announce(own.busyLabel), { defer: true }));
  return (
    <button
      {...rest}
      class={`${own.class ?? "btn"} btn-act`}
      disabled={own.disabled}
      aria-disabled={off() ? "true" : undefined}
      aria-busy={own.busy ? "true" : undefined}
      onClick={click}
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

let region: HTMLElement | undefined;
/** Reads `text` out through one polite live region kept at the end of
 *  <body>, so no button adds an element beside itself. */
function announce(text: string) {
  if (!text) return;
  if (!region) {
    region = document.createElement("div");
    region.className = "sr-only";
    region.setAttribute("aria-live", "polite");
    region.setAttribute("data-busy-announcer", "");
    document.body.append(region);
  }
  const r = region;
  // Emptied first, so the same label said twice is read twice.
  r.textContent = "";
  setTimeout(() => (r.textContent = text), 50);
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

/** For work that ends by sending the browser to another page: settles only
 *  if the browser shows this page again from its back-forward cache, so the
 *  button stays busy while the page leaves and is usable again on Back. */
export function untilShownAgain(): Promise<void> {
  return new Promise((resolve) => {
    const back = (e: PageTransitionEvent) => {
      if (!e.persisted) return;
      window.removeEventListener("pageshow", back);
      resolve();
    };
    window.addEventListener("pageshow", back);
  });
}
