// The run header's ⋯ menu: New run with these inputs (the run form for this
// run's pipeline, filled in with this run's inputs), Keep workspace snapshots
// (pin or unpin this run's snapshots past the retention window), Policy
// decisions (every one of the run's, with a count), Copy run ID, which the CLI and
// support requests need, and Delete files for an org admin. Keyboard reachable:
// Enter or Space opens it on its first enabled item, the arrow keys move
// between enabled items, Escape closes and returns focus to the button.
import { createSignal, onCleanup, onMount, Show } from "solid-js";
import type { RetentionInfo } from "../api/client";
import { copyText } from "../clipboard";
import { pinLabel, pinTitle } from "../snapshot-retention";
import Icon from "./Icon";

export default function RunMoreMenu(props: {
  runId: string;
  /** Opens the run form filled in with this run's inputs. */
  onNewRun: () => void;
  /** The run's policy decisions; 0 hides the item. */
  policyDecisions: number;
  /** Opens the list of them. */
  onPolicyDecisions: () => void;
  /** Opens the dialog that deletes the run's files; null hides the item. */
  onDeleteFiles: (() => void) | null;
  /** The retention promise; null hides the pin item. */
  retention: RetentionInfo | null;
  /** While the pin request runs: the item shows a spinner. Clicking the item
   * keeps the menu open until the request ends; Escape, a click outside and
   * the other items still close it. */
  pinning: boolean;
  /** The server's refusal of the last pin request, shown in the item. */
  pinError: string | null;
  /** Sends the pin request; the refusal's text, or null when it went
   * through. */
  onTogglePin: () => Promise<string | null>;
  /** A refusal that arrives after the menu was closed, so the item cannot
   * show it. */
  onClosedRefusal: (msg: string) => void;
}) {
  const [open, setOpen] = createSignal(false);
  // What the last copy came to, shown in its item for 2 s. The menu stays
  // open, so it is seen.
  const [copy, setCopy] = createSignal<"copied" | "failed" | null>(null);
  let copyTimer: ReturnType<typeof setTimeout> | undefined;
  onCleanup(() => clearTimeout(copyTimer));
  async function copyRunId() {
    setCopy((await copyText(props.runId)) ? "copied" : "failed");
    clearTimeout(copyTimer);
    copyTimer = setTimeout(() => setCopy(null), 2000);
  }
  let button: HTMLButtonElement | undefined;
  let menu: HTMLDivElement | undefined;

  const items = () =>
    Array.from(menu?.querySelectorAll<HTMLButtonElement>("[role=menuitem]") ?? []).filter((b) => !b.disabled);
  const openMenu = () => {
    setOpen(true);
    queueMicrotask(() => items()[0]?.focus());
  };
  const close = (refocus = true) => {
    setOpen(false);
    if (refocus) button?.focus();
  };

  onMount(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape" && open()) close();
    };
    document.addEventListener("keydown", onKey);
    onCleanup(() => {
      document.removeEventListener("keydown", onKey);
    });
  });

  const onMenuKey = (e: KeyboardEvent) => {
    if (e.key !== "ArrowDown" && e.key !== "ArrowUp") return;
    e.preventDefault();
    const rows = items();
    const i = rows.indexOf(document.activeElement as HTMLButtonElement);
    const next = e.key === "ArrowDown" ? (i + 1) % rows.length : (i - 1 + rows.length) % rows.length;
    rows[next]?.focus();
  };

  return (
    <span class="rmenu">
      <button
        type="button"
        class="btn btn-ghost btn-sm rmenu-btn"
        ref={button}
        aria-haspopup="menu"
        aria-expanded={open()}
        aria-label="More run actions"
        title="More run actions"
        onClick={() => (open() ? close(false) : openMenu())}
      >
        ⋯
      </button>
      <Show when={open()}>
        <div class="vdrop-backdrop" aria-hidden="true" onClick={() => close(false)} />
        <div class="rmenu-pop" role="menu" aria-label="More run actions" ref={menu} onKeyDown={onMenuKey}>
          <button
            type="button"
            role="menuitem"
            class="rmenu-item"
            onClick={() => {
              // Focus goes back to ⋯ first, so the dialog returns it there.
              close();
              props.onNewRun();
            }}
          >
            <Icon icon="play" size={14} class="rmenu-ico" />
            <span class="rmenu-lbl">New run with these inputs</span>
            <small>Open the run form filled in with this run's inputs.</small>
          </button>
          <Show when={props.retention}>
            {(r) => (
              // A menu item, laid out on the menu's grid, so it draws the
              // busy rule itself rather than through BusyButton: the spinner
              // takes the icon's place and the label its "-ing" form
              // (`btn-act` gives it the busy look).
              <button
                type="button"
                role="menuitem"
                class="rmenu-item btn-act"
                aria-disabled={props.pinning ? "true" : undefined}
                aria-busy={props.pinning ? "true" : undefined}
                title={pinTitle(r())}
                onClick={async () => {
                  // Busy: the click does nothing. The item is not natively
                  // disabled, so it keeps keyboard focus.
                  if (props.pinning) return;
                  const refused = await props.onTogglePin();
                  if (refused === null) {
                    if (open()) close();
                  } else if (!open()) {
                    props.onClosedRefusal(refused);
                  }
                }}
              >
                <Show
                  when={props.pinning}
                  fallback={<Icon icon={r().pinned ? "pin-off" : "pin"} size={14} class="rmenu-ico" />}
                >
                  <span class="rmenu-ico">
                    <span class="btn-spin" aria-hidden="true" />
                  </span>
                </Show>
                <span class="rmenu-lbl">
                  {props.pinning
                    ? r().pinned
                      ? "Stopping…"
                      : "Keeping workspace snapshots…"
                    : pinLabel(r())}
                </span>
                <Show
                  when={props.pinError}
                  fallback={
                    <small>
                      {r().pinned
                        ? "Snapshots are kept. Return them to the retention window."
                        : "Keep this run's workspaces past the retention window."}
                    </small>
                  }
                >
                  {(msg) => (
                    <small role="alert">
                      <span class="error">{msg()}</span>
                    </small>
                  )}
                </Show>
              </button>
            )}
          </Show>
          <Show when={props.policyDecisions > 0}>
            <button
              type="button"
              role="menuitem"
              class="rmenu-item"
              onClick={() => {
                close();
                props.onPolicyDecisions();
              }}
            >
              <Icon icon="shield-check" size={14} class="rmenu-ico" />
              <span class="rmenu-lbl">Policy decisions ({props.policyDecisions})</span>
              <small>What each Policy decided, and why.</small>
            </button>
          </Show>
          <button type="button" role="menuitem" class="rmenu-item" onClick={() => void copyRunId()}>
            <Icon icon={copy() === "copied" ? "check" : "copy"} size={14} class="rmenu-ico" />
            <span class="rmenu-lbl">
              {copy() === "copied" ? "Run ID copied" : copy() === "failed" ? "Could not copy the run ID" : "Copy run ID"}
            </span>
            <small class="rmenu-id">{props.runId}</small>
          </button>
          <Show when={props.onDeleteFiles}>
            {(del) => (
              <button
                type="button"
                role="menuitem"
                class="rmenu-item is-danger"
                onClick={() => {
                  close();
                  del()();
                }}
              >
                <Icon icon="trash-2" size={14} class="rmenu-ico" />
                <span class="rmenu-lbl">Delete files…</span>
                <small>Logs, artifacts or stored outputs, before their retention ends.</small>
              </button>
            )}
          </Show>
        </div>
      </Show>
      <span class="sr-only" role="status">
        {copy() === "copied" ? "Run ID copied" : copy() === "failed" ? "Could not copy the run ID" : ""}
      </span>
    </span>
  );
}
