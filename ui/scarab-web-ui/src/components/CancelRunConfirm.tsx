// The confirm popover for Cancel run: the first click opens it, and the
// cancel request is sent only from its confirm button, the same two-step
// pattern Rerun and Retry use (RerunConfirm). It shares that popover's look
// and its dismissal rules: Escape, a click outside, a scroll or a resize
// closes it without cancelling. It opens with focus on "Keep running", the
// choice that changes nothing, and gives focus back to the button that opened
// it when it closes.
import { Show, createEffect, onCleanup, onMount } from "solid-js";
import { Portal } from "solid-js/web";
import BusyButton from "./BusyButton";
import { ModalMessage } from "./Modal";

export default function CancelRunConfirm(props: {
  /** Viewport-fixed anchor (the trigger button's rect bottom edge). */
  anchor: { top: number; left: number };
  /** While the request it sent runs: its button shows it, and Escape or a
   * click outside does not close it. */
  busy: boolean;
  /** The server's refusal of the last confirm. */
  error?: string | null;
  onConfirm: () => void;
  onCancel: () => void;
}) {
  let popEl: HTMLDivElement | undefined;
  let keepBtn: HTMLButtonElement | undefined;
  // The element that had focus when the popover opened: the Cancel run button.
  const opener = typeof document !== "undefined" ? (document.activeElement as HTMLElement | null) : null;
  onMount(() => keepBtn?.focus({ preventScroll: true }));
  onCleanup(() => {
    // Only when focus is still inside the popover (or nowhere): a click
    // elsewhere already moved it where the user wanted.
    const at = document.activeElement;
    if (opener && opener.isConnected && (!at || at === document.body || popEl?.contains(at))) {
      opener.focus({ preventScroll: true });
    }
  });

  createEffect(() => {
    const onKey = (e: KeyboardEvent) => e.key === "Escape" && !props.busy && props.onCancel();
    const onDown = (e: PointerEvent) => {
      if (popEl?.contains(e.target as Node) || props.busy) return;
      props.onCancel();
    };
    const onShift = () => props.onCancel();
    document.addEventListener("keydown", onKey);
    document.addEventListener("pointerdown", onDown, true);
    window.addEventListener("scroll", onShift, true);
    window.addEventListener("resize", onShift);
    onCleanup(() => {
      document.removeEventListener("keydown", onKey);
      document.removeEventListener("pointerdown", onDown, true);
      window.removeEventListener("scroll", onShift, true);
      window.removeEventListener("resize", onShift);
    });
  });

  // Keep the popover on-screen: clamp against the right edge.
  const left = () => Math.max(8, Math.min(props.anchor.left, window.innerWidth - 380));

  return (
    <Portal>
      <div
        ref={popEl}
        class="rc-pop"
        role="dialog"
        aria-label="confirm cancel run"
        style={{ top: `${props.anchor.top}px`, left: `${left()}px` }}
      >
        <p class="rc-headline">Cancel this run?</p>
        <p class="rc-sentence">
          Running steps are stopped and their Pods torn down. Steps that have not started will not
          run.
        </p>
        <Show when={props.error}>
          {(msg) => <ModalMessage>{msg()}</ModalMessage>}
        </Show>
        <div class="rc-actions">
          <button
            type="button"
            class="btn btn-ghost btn-sm"
            ref={keepBtn}
            disabled={props.busy}
            onClick={() => props.onCancel()}
          >
            Keep running
          </button>
          <BusyButton
            type="button"
            class="btn btn-danger btn-sm"
            busy={props.busy}
            busyLabel="Cancelling run…"
            onClick={() => props.onConfirm()}
          >
            Cancel run
          </BusyButton>
        </div>
      </div>
    </Portal>
  );
}
