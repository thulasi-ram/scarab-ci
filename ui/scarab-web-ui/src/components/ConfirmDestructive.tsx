// The confirmation for an action that removes or revokes something. You type
// the thing's name to enable the button, so a stray click or Enter cannot
// remove it. It replaces the browser's confirm() and prompt(): those cannot
// be styled, and embedded viewers block them.
//
// `onConfirm` does the work. If it throws, the dialog stays open and shows
// the error as the server gave it; if it returns, the dialog closes.
import { createSignal, Show, type JSX } from "solid-js";
import { confirmsName } from "../org-environments";
import BusyButton, { useAction } from "./BusyButton";
import { Field, Input } from "./Field";
import Modal, { ModalMessage } from "./Modal";
import Icon from "./Icon";

export default function ConfirmDestructive(props: {
  /** A question: "Remove scarab's overlay on production?" */
  title: JSX.Element;
  /** One line: what happens as a result. */
  purpose?: JSX.Element;
  eyebrow?: JSX.Element;
  /** Anything more the reader needs before confirming. */
  children?: JSX.Element;
  /** What must be typed to confirm. */
  name: string;
  /** The button's label: "Remove overlay". */
  confirmLabel: string;
  /** The label while it runs: "Removing overlay…". */
  busyLabel: string;
  /** What the reader must see first is still loading. */
  waiting?: boolean;
  onConfirm: () => Promise<void> | void;
  onClose: () => void;
}) {
  const [typed, setTyped] = createSignal("");
  const matches = () => !props.waiting && confirmsName(typed(), props.name);
  const confirm = useAction(async () => {
    await props.onConfirm();
    props.onClose();
  });
  const busy = confirm.busy;
  const error = confirm.failure;

  const go = () => {
    if (matches()) void confirm.run();
  };

  return (
    <Modal
      size="narrow"
      title={props.title}
      purpose={props.purpose}
      eyebrow={props.eyebrow}
      busy={busy()}
      onClose={props.onClose}
      footer={
        <>
          <Show when={error()}>
            <ModalMessage>{error()}</ModalMessage>
          </Show>
          <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={busy()}>
            Cancel
          </button>
          <BusyButton
            class="btn btn-destroy"
            type="button"
            busy={busy()}
            busyLabel={props.busyLabel}
            disabled={!matches()}
            onClick={go}
          >
            <Icon icon="trash-2" size={14} />
            {props.confirmLabel}
          </BusyButton>
        </>
      }
    >
      <Show when={props.children}>
        <div class="dlg-text">{props.children}</div>
      </Show>
      <Field
        plainLabel
        label={
          <>
            Type <b class="mono">{props.name}</b> to confirm
          </>
        }
      >
        <Input
          mono
          autofocus
          value={typed()}
          onValue={setTyped}
          onKeyDown={(e) => {
            if (e.key === "Enter") go();
          }}
        />
      </Field>
    </Modal>
  );
}

/** The confirmation for an action that can be undone (kill a plugin that
 *  Enable brings back, stop mounting a claim whose data stays): a question
 *  and a button, no name to type. Errors show as in ConfirmDestructive. */
export function ConfirmAction(props: {
  title: JSX.Element;
  purpose?: JSX.Element;
  eyebrow?: JSX.Element;
  children?: JSX.Element;
  confirmLabel: string;
  /** The label while it runs: "Killing…". */
  busyLabel: string;
  /** A danger-toned button, for an action that stops something running. */
  danger?: boolean;
  onConfirm: () => Promise<void> | void;
  onClose: () => void;
}) {
  const confirm = useAction(async () => {
    await props.onConfirm();
    props.onClose();
  });
  const busy = confirm.busy;
  const error = confirm.failure;

  return (
    <Modal
      size="narrow"
      title={props.title}
      purpose={props.purpose}
      eyebrow={props.eyebrow}
      busy={busy()}
      onClose={props.onClose}
      footer={
        <>
          <Show when={error()}>
            <ModalMessage>{error()}</ModalMessage>
          </Show>
          <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={busy()}>
            Cancel
          </button>
          <BusyButton
            class={`btn ${props.danger ? "btn-danger" : "btn-primary"}`}
            type="button"
            busy={busy()}
            busyLabel={props.busyLabel}
            onClick={() => void confirm.run()}
          >
            {props.confirmLabel}
          </BusyButton>
        </>
      }
    >
      <Show when={props.children}>
        <div class="dlg-text">{props.children}</div>
      </Show>
    </Modal>
  );
}
