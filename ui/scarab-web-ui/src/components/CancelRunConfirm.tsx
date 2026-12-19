// The confirm dialog for Cancel run: the first click opens it, and the
// cancel request is sent only from its confirm button, the same two-step
// pattern Rerun and Retry use (RerunConfirm). A Modal: Escape or a click on
// the scrim closes it without cancelling (not while the request runs). It
// opens with focus on "Keep running", the choice that changes nothing, and
// gives focus back to the button that opened it when it closes.
import { Show } from "solid-js";
import BusyButton from "./BusyButton";
import Modal, { ModalMessage } from "./Modal";

export default function CancelRunConfirm(props: {
  /** While the request it sent runs: its button shows it, and Escape or a
   * click on the scrim does not close it. */
  busy: boolean;
  /** The server's refusal of the last confirm. */
  error?: string | null;
  onConfirm: () => void;
  onCancel: () => void;
}) {
  return (
    <Modal
      size="narrow"
      title="Cancel this run?"
      purpose="Running steps are stopped and their Pods torn down. Steps that have not started will not run."
      busy={props.busy}
      onClose={() => props.onCancel()}
      footer={
        <>
          <Show when={props.error}>{(msg) => <ModalMessage>{msg()}</ModalMessage>}</Show>
          <button type="button" class="btn btn-ghost" autofocus disabled={props.busy} onClick={() => props.onCancel()}>
            Keep running
          </button>
          <BusyButton
            type="button"
            class="btn btn-danger"
            busy={props.busy}
            busyLabel="Cancelling run…"
            onClick={() => props.onConfirm()}
          >
            Cancel run
          </BusyButton>
        </>
      }
    >
      {null}
    </Modal>
  );
}
