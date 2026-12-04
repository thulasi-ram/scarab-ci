// What a button that starts a request knows while the request runs.
//
// The rule (styles.css, "Buttons"): a button whose click starts a request
// shows a spinner and its "-ing" label from the click until the request ends,
// and is disabled meanwhile, so a second click sends nothing. `BusyButton`
// draws it; this module holds the state, without Solid, so it runs under the
// node test tier.
//
// Work is keyed. One key runs at most once at a time: a second start of a
// key that is running is dropped before anything is sent, which also covers
// a second start that does not come from a click (Enter in a field). Other
// keys run beside it, so the rows of a list stay independent.

/** A key's last failure, as the text to show beside its button. */
export function failureText(e: unknown, fallback = "The server refused it."): string {
  return e instanceof Error && e.message ? e.message : fallback;
}

/** How one start ended: it ran and returned, it ran and threw, or it was
 *  dropped because the same key was already running. */
export type Outcome = { kind: "done" } | { kind: "failed"; error: unknown } | { kind: "dropped" };

export interface BusyState {
  /** The keys running now. */
  running: ReadonlySet<string>;
  /** Each key's failure from its last run, until it runs again. */
  failures: ReadonlyMap<string, string>;
}

export const IDLE: BusyState = { running: new Set(), failures: new Map() };

/** Runs keyed work, at most once at a time per key, and reports every
 *  change of state to `publish` (a fresh object each time). */
export function busyRunner(publish: (s: BusyState) => void) {
  let state: BusyState = IDLE;
  const set = (s: BusyState) => {
    state = s;
    publish(s);
  };
  return async function run(key: string, work: () => Promise<unknown>): Promise<Outcome> {
    if (state.running.has(key)) return { kind: "dropped" };
    const failures = new Map(state.failures);
    failures.delete(key);
    set({ running: new Set(state.running).add(key), failures });
    let outcome: Outcome;
    try {
      await work();
      outcome = { kind: "done" };
    } catch (error) {
      outcome = { kind: "failed", error };
    }
    const running = new Set(state.running);
    running.delete(key);
    const after = new Map(state.failures);
    if (outcome.kind === "failed") after.set(key, failureText(outcome.error));
    set({ running, failures: after });
    return outcome;
  };
}
