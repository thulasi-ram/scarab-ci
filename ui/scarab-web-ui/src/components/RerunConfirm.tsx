// The rerun/retry confirm dialog (git-bug 4afaa3e): the first click opens
// this; the POST fires only from its confirm button, so the whole cascade is
// named BEFORE anything re-arms (smart never means mysterious).
//
// A Modal, so it closes on Escape and on the scrim (not while its request
// runs), takes focus on open and gives it back to the button that opened it.
// All copy comes from the pure derivations in ../rerun-confirm — the no-DOM
// vitest tier covers those; this component only lays them out. A long step
// list scrolls inside the dialog body; the footer stays in view.
//
// A missing plan (the preview fetch failed) still allows confirm: unknown is
// not "expired", and disclosure must never become prevention. A run whose
// file input has expired cannot be rerun at all (the server says so with
// `file_expired`): the dialog says why and offers a new run instead.
import { For, Show } from "solid-js";
import BusyButton from "./BusyButton";
import Icon from "./Icon";
import Modal, { ModalMessage } from "./Modal";
import {
  confirmFootnote,
  confirmHeadline,
  confirmLabel,
  confirmSentence,
  confirmWarning,
  fileExpiredText,
  gateNote,
  planForKind,
  planGroups,
  useExpandedList,
  type ConfirmKind,
} from "../rerun-confirm";
import { type RerunPlan } from "../snapshot-retention";

export default function RerunConfirm(props: {
  kind: ConfirmKind;
  target: string;
  /** The previewed plan FOR this target (the caller must never hand another
   * step's plan in), or null when the preview failed or is still loading. */
  plan: RerunPlan | null;
  /** True while the preview is still in flight — renders a loading line
   * instead of claiming the preview is unavailable. */
  loading?: boolean;
  /** While the request it sent runs: its button shows it, and Escape or a
   * click on the scrim does not close it. */
  busy: boolean;
  /** The server's refusal of the last confirm. */
  error?: string | null;
  /** Set when the server said the run's file has expired: the run's file
   * inputs. The dialog then offers a new run, not the rerun. */
  fileExpired?: readonly { name: string; filename: string }[] | null;
  onNewRun?: () => void;
  onConfirm: () => void;
  onCancel: () => void;
}) {
  // The plan as this button runs it: a retry leaves out what only a rerun
  // re-arms.
  const shown = () => (props.plan ? planForKind(props.plan, props.kind) : null);

  return (
    <Modal
      title={confirmHeadline(props.kind, props.target)}
      icon={props.kind === "retry" ? "rotate-cw" : props.kind === "ask_anyway" ? "user" : "rotate-ccw"}
      busy={props.busy}
      onClose={() => props.onCancel()}
      footer={
        <>
          <Show when={!props.fileExpired && props.error}>{(msg) => <ModalMessage>{msg()}</ModalMessage>}</Show>
          <button type="button" class="btn btn-ghost" disabled={props.busy} onClick={() => props.onCancel()}>
            Cancel
          </button>
          <Show
            when={props.fileExpired}
            fallback={
              <BusyButton
                type="button"
                class="btn btn-primary"
                busy={props.busy}
                busyLabel={props.kind === "retry" ? "Retrying…" : props.kind === "ask_anyway" ? "Asking…" : "Rerunning…"}
                onClick={() => props.onConfirm()}
              >
                {confirmLabel(shown(), props.kind)}
              </BusyButton>
            }
          >
            <button type="button" class="btn btn-primary" onClick={() => props.onNewRun?.()}>
              <Icon icon="play" size={14} /> New run
            </button>
          </Show>
        </>
      }
    >
      <Show when={props.fileExpired}>
        {(files) => <p class="rc-sentence">{fileExpiredText(files())}</p>}
      </Show>
      <Show
        when={!props.fileExpired && shown()}
        fallback={
          <Show when={!props.fileExpired}>
            <p class="rc-unavailable">{props.loading ? "Resolving the scope…" : "Scope preview unavailable."}</p>
          </Show>
        }
      >
        {(p) => (
          <>
            <Show when={confirmWarning(p())}>
              {(w) => (
                <p class="rc-warning">
                  <Icon icon="alert-triangle" size={13} /> {w()}
                </p>
              )}
            </Show>
            <Show
              when={useExpandedList(p())}
              fallback={<p class="rc-sentence">{confirmSentence(p(), props.kind)}</p>}
            >
              <For each={planGroups(p(), props.kind)}>
                {(g) => (
                  <section class="rc-group">
                    <h3 class="rc-group-title">{g.title}</h3>
                    <ul class="rc-list">
                      <For each={g.rows}>
                        {(row) => (
                          <li class="rc-row">
                            <span class="mono rc-step">{row.step}</span>
                            <span class="rc-note">{row.note}</span>
                          </li>
                        )}
                      </For>
                    </ul>
                  </section>
                )}
              </For>
            </Show>
            <Show when={gateNote(p())}>
              {(g) => (
                <p class="rc-gate">
                  <Icon icon="shield-check" size={13} /> {g()}
                </p>
              )}
            </Show>
            <p class="rc-foot">{confirmFootnote(p(), props.kind)}</p>
          </>
        )}
      </Show>
    </Modal>
  );
}
