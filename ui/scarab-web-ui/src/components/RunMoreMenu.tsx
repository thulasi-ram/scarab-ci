// The run header's ⋯ menu: New run with these inputs (the run form for this
// run's pipeline, filled in with this run's inputs) and Keep workspace
// snapshots (pin or unpin this run's snapshots past the retention window). The
// run ID is copied from its fact in the header. Keyboard reachable:
// Enter or Space opens it on its first enabled item, the arrow keys move
// between enabled items, Escape closes and returns focus to the button.
import { createSignal, onCleanup, onMount, Show } from "solid-js";
import type { RetentionInfo } from "../api/client";
import { pinLabel, pinTitle } from "../snapshot-retention";
import Icon from "./Icon";

export default function RunMoreMenu(props: {
  /** Opens the run form filled in with this run's inputs. */
  onNewRun: () => void;
  /** The retention promise; null hides the pin item. */
  retention: RetentionInfo | null;
  /** While the pin request runs: the item shows a spinner and the menu
   * stays open until it ends. */
  pinning: boolean;
  /** The server's refusal of the last pin request, shown in the item. */
  pinError: string | null;
  /** Sends the pin request; true when it went through. */
  onTogglePin: () => Promise<boolean>;
}) {
  const [open, setOpen] = createSignal(false);
  let button: HTMLButtonElement | undefined;
  let menu: HTMLDivElement | undefined;

  const items = () =>
    Array.from(menu?.querySelectorAll<HTMLButtonElement>("[role=menuitem]") ?? []).filter((b) => !b.disabled);
  const openMenu = () => {
    setOpen(true);
    queueMicrotask(() => items()[0]?.focus());
  };
  const close = (refocus = true) => {
    if (props.pinning) return;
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
                disabled={props.pinning}
                aria-disabled={props.pinning ? "true" : undefined}
                aria-busy={props.pinning ? "true" : undefined}
                title={pinTitle(r())}
                onClick={async () => {
                  if (await props.onTogglePin()) close();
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
        </div>
      </Show>
    </span>
  );
}
