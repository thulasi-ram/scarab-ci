// A new token for a service account: a name, a lifetime and the operations it
// may use, then its value, shown once. Like the dialog for a person's token,
// it does not close by accident while the value is on screen.
import { createSignal, Show } from "solid-js";
import { mintServiceAccountToken, type MintedToken, type ServiceAccount } from "../api/client";
import { DEFAULT_TOKEN_DAYS, lifetimeError, operationsError } from "../api-tokens";
import { absTime } from "../fmt";
import { SERVICE_ACCOUNT_OPERATION_CHOICES } from "../service-accounts";
import BusyButton, { useAction } from "./BusyButton";
import { Field, Input } from "./Field";
import Modal, { ModalMessage } from "./Modal";
import { LifetimeField, OperationPicks, TokenSecret, TokenSecretActions } from "./TokenForm";

export default function ServiceAccountToken(props: {
  org: string;
  account: ServiceAccount;
  onMinted: () => void;
  onClose: () => void;
}) {
  const [name, setName] = createSignal("");
  const [days, setDays] = createSignal(DEFAULT_TOKEN_DAYS);
  const [ops, setOps] = createSignal<string[]>([]);
  const [minted, setMinted] = createSignal<MintedToken | null>(null);
  const minting = useAction(async () => {
    setMinted(
      await mintServiceAccountToken(props.org, props.account.id, {
        name: name().trim(),
        expires_in_days: days(),
        operations: [...ops()].sort(),
      }),
    );
    props.onMinted();
  });
  const ready = () =>
    name().trim() !== "" && lifetimeError(days()) === null && operationsError(true, ops()) === null;
  return (
    <Modal
      eyebrow={props.account.handle}
      title={minted() ? "Its new token" : "New token"}
      purpose={
        minted()
          ? "Shown once. Copy it before you close this dialog."
          : "The agent or service sends it with each request to Scarab's API."
      }
      busy={minting.busy() || !!minted()}
      onClose={props.onClose}
      footer={
        <Show
          when={minted()}
          fallback={
            <>
              <Show when={minting.failure()}>
                <ModalMessage>{minting.failure()}</ModalMessage>
              </Show>
              <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={minting.busy()}>
                Cancel
              </button>
              <BusyButton
                class="btn btn-primary"
                type="button"
                busy={minting.busy()}
                busyLabel="Creating token…"
                disabled={!ready()}
                onClick={() => void minting.run()}
              >
                Create token
              </BusyButton>
            </>
          }
        >
          {(m) => <TokenSecretActions value={m().token} onClose={props.onClose} />}
        </Show>
      }
    >
      <Show
        when={minted()}
        fallback={
          <>
            <Field label="Name" required help="Tells this token from its others.">
              <Input autofocus placeholder="status page" value={name()} onValue={setName} />
            </Field>
            <LifetimeField days={days()} onDays={setDays} />
            <Field label="Operations" required help="Every other request it makes is refused.">
              <OperationPicks choices={SERVICE_ACCOUNT_OPERATION_CHOICES} picked={ops()} onPicked={setOps} />
            </Field>
          </>
        }
      >
        {(m) => (
          <>
            <TokenSecret value={m().token} />
            <p class="dlg-text">
              Send it as <code class="mono">Authorization: Bearer …</code>. It expires{" "}
              {absTime(m().record.expires_at)}.
            </p>
          </>
        )}
      </Show>
    </Modal>
  );
}
