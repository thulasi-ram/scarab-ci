// The New secret dialog both key lists share (SecretKeyList: a repository's
// Settings › Secrets and Org settings › Secrets). Values are write-only: the API never
// returns them, so there is nothing to reveal.
import { createSignal, For, Show } from "solid-js";
import { putSecret, type SecretScope } from "../api/client";
import Icon from "./Icon";
import BusyButton, { useAction } from "./BusyButton";
import Modal, { ModalMessage } from "./Modal";
import { Checkbox, Field, Input, Select } from "./Field";
import SecretInput from "./SecretInput";

// New-secret modal. `putSecret` is an unconditional upsert, so the overwrite
// checkbox is a client-side guard: replacing an existing name requires opting
// in, which keeps an accidental Save from silently clobbering a live secret.
//
// Given `name`, it replaces that secret: the name is filled in and read-only,
// and the same guard asks to overwrite it.
//
// Given `environments`, it also asks for the scope: the default (`""`, the
// Repository default, or the Org default when `scope` names no repo) or one
// Environment.
export function NewSecretDialog(props: {
  scope: SecretScope;
  /** The names already set at a scope (`""` is the scope itself). */
  existing: (environment: string) => string[];
  /** The names only an org admin may set at a scope: the org has its own value
   *  of them for that Environment. */
  orgAdminsOnly?: (environment: string) => string[];
  /** The Environments a value can be set in; none hides the scope field. */
  environments?: string[];
  /** The scope picked when the dialog opens; `""` is the default. */
  environment?: string;
  /** The default scope's name: "Repository default" unless told otherwise. */
  defaultLabel?: string;
  /** Replace this secret: its name, filled in and read-only. */
  name?: string;
  onClose: () => void;
  /** `own`: the repositories with a value of their own in front of an org's. */
  onSaved: (name: string, own: string[]) => void;
}) {
  // The name to replace is read once, on open.
  const [name, setName] = createSignal(props.name ?? "");
  const [value, setValue] = createSignal("");
  // The initial pick is read once, on open.
  const [environment, setEnvironment] = createSignal(props.environment ?? "");
  const [overwrite, setOverwrite] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);

  const target = (): SecretScope =>
    environment() ? { ...props.scope, environment: environment() } : props.scope;
  const exists = () => props.existing(environment()).includes(name().trim());
  const orgs = () => !!props.orgAdminsOnly?.(environment()).includes(name().trim());
  const blocked = () => orgs() || (exists() && !overwrite());
  const where = () =>
    [props.scope.repo ? `${props.scope.org}/${props.scope.repo}` : props.scope.org, target().environment]
      .filter(Boolean)
      .join(" · ");

  const saveSecret = useAction(async (n: string) => {
    setError(null);
    try {
      props.onSaved(n, await putSecret({ ...target(), name: n, value: value() }));
      props.onClose();
    } catch (e) {
      setError(e instanceof Error ? e.message : "Could not save secret.");
    }
  });
  const saving = saveSecret.busy;
  const save = () => {
    const n = name().trim();
    if (n && value() && !blocked()) void saveSecret.run(n);
  };

  return (
    <Modal
      eyebrow={`${where()} · secrets`}
      title={props.name ? "Replace secret" : "New secret"}
      purpose={
        props.name
          ? "The new value replaces the old one, which cannot be read back."
          : "Encrypted at rest, never displayed. You can overwrite it but not read it back."
      }
      busy={saving()}
      onClose={props.onClose}
      footer={
        <>
          <Show when={error()}>
            <ModalMessage>{error()}</ModalMessage>
          </Show>
          <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={saving()}>
            Cancel
          </button>
          <BusyButton
            class="btn btn-primary"
            type="button"
            busy={saving()}
            busyLabel="Saving…"
            disabled={!name().trim() || !value() || blocked()}
            onClick={save}
          >
            <Icon icon="plus" size={14} /> Save
          </BusyButton>
        </>
      }
    >
      <Field label="Name" required>
        <Input
          mono
          autofocus={!props.name}
          readOnly={!!props.name}
          placeholder="NAME"
          value={name()}
          onValue={setName}
        />
      </Field>
      <Field label="Value" required>
        <SecretInput
          autofocus={!!props.name}
          placeholder="value (write-only)"
          value={value()}
          onValue={setValue}
          disabled={saving()}
        />
      </Field>
      <Show when={(props.environments?.length ?? 0) > 0}>
        <Field
          label="Scope"
          help={
            props.scope.repo
              ? "Only a Run that names an Environment gets secrets. There this repository's value for the Environment is read first, then the org's value for it, then the Repository default, then the Org default."
              : "Only a Run that names an Environment gets secrets. There a repository's value for the Environment is read first, then the org's value for it, then the repository's default, then the Org default."
          }
        >
          <Select value={environment()} onValue={setEnvironment}>
            <option value="">{props.defaultLabel ?? "Repository default"}</option>
            <For each={props.environments}>{(e) => <option value={e}>{e}</option>}</For>
          </Select>
        </Field>
      </Show>
      <Show when={orgs()}>
        <p class="error" role="alert">
          {props.scope.org} has its own value of <code class="mono">{name().trim()}</code> for{" "}
          {environment()}. Only an org admin sets this repository's in its place.
        </p>
      </Show>
      <Show when={exists() && !orgs()}>
        <Checkbox
          tone="warn"
          checked={overwrite()}
          onChecked={setOverwrite}
          label={
            <>
              <code class="mono">{name().trim()}</code> is already set{" "}
              {environment() ? `in ${environment()}` : "here"}. Overwrite it
            </>
          }
        />
      </Show>
    </Modal>
  );
}
