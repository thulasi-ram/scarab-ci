// The New cloud identity dialog, and the same dialog editing one. A new
// identity takes its level from the page (the Org, or the repository's
// Project) and the Environment picked here. An edit changes only what the
// identity serves: the token's audience, or the plugin and its settings.
// Scope, name and form are fixed, because the cloud's trust rule pins the id.
import { createResource, createSignal, For, Show } from "solid-js";
import { A } from "@solidjs/router";
import {
  createCloudIdentity,
  listPlugins,
  updateCloudIdentity,
  type CloudIdentity,
  type CloudIdentityForm,
  type CloudIdentityService,
} from "../api/client";
import {
  certificatePlugins,
  createScope,
  filledSettings,
  heldSettings,
  identityScopeLabel,
  nameError,
  settingError,
  settingRules,
} from "../cloud-identities";
import { scopeLabel } from "../secret-keys";
import { orgHref } from "../settings-nav";
import BusyButton, { useAction } from "./BusyButton";
import Icon from "./Icon";
import Modal, { ModalMessage, ModalSection } from "./Modal";
import { Field, Input, Select } from "./Field";

export default function CloudIdentityDialog(props: {
  org: string;
  /** The repository's Project; none is the Org level. */
  project?: string;
  /** The Environments a new identity can be defined in. */
  environments: readonly string[];
  /** The page has Environments, but only an org admin defines an identity
   *  in one: say so where the Scope field would be. */
  environmentsWithheld?: boolean;
  /** Edit this identity; none creates one. */
  identity?: CloudIdentity;
  onClose: () => void;
  onSaved: () => void;
}) {
  const editing = () => props.identity !== undefined;
  // Each initial value is read once, on open.
  const [name, setName] = createSignal(props.identity?.name ?? "");
  const [environment, setEnvironment] = createSignal("");
  const [form, setForm] = createSignal<CloudIdentityForm>(props.identity?.form ?? "token");
  const [audience, setAudience] = createSignal(props.identity?.audience ?? "");
  const [plugin, setPlugin] = createSignal(props.identity?.plugin ?? "");
  const [settings, setSettings] = createSignal<Record<string, string>>(
    props.identity ? heldSettings(props.identity) : {},
  );

  const [installs] = createResource(
    () => (form() === "certificate" ? props.org : null),
    async (org) => certificatePlugins((await listPlugins(org)) ?? []),
  );
  const rules = () =>
    settingRules(installs()?.find((p) => p.name === plugin())?.manifest.step_credential ?? []);
  const errorOf = (key: string) => {
    const rule = rules().find((r) => r.name === key);
    return rule ? settingError(rule, (settings()[key] ?? "").trim()) : null;
  };

  const service = (): CloudIdentityService | null => {
    if (form() === "token") {
      return audience().trim() ? { form: "token", audience: audience().trim() } : null;
    }
    if (!plugin() || rules().some((r) => errorOf(r.name) !== null)) return null;
    return { form: "certificate", plugin: plugin(), settings: filledSettings(rules(), settings()) };
  };
  const ready = () =>
    service() !== null && (editing() || (name().trim() !== "" && nameError(name().trim()) === null));

  const save = useAction(async () => {
    const s = service();
    if (!s) return;
    if (props.identity) {
      await updateCloudIdentity(props.org, props.identity.id, s);
    } else {
      await createCloudIdentity(props.org, createScope(props.project, environment()), name().trim(), s);
    }
    props.onSaved();
    props.onClose();
  });
  const busy = save.busy;
  const where = () => (props.project ? `${props.org}/${props.project}` : props.org);
  const defaultLabel = () => scopeLabel("", props.project === undefined);

  return (
    <Modal
      eyebrow={`${where()} · cloud identities`}
      title={
        props.identity ? (
          <>
            Edit <span class="mono">{props.identity.name}</span>
          </>
        ) : (
          "New cloud identity"
        )
      }
      purpose="A role in an outside cloud that a Step can ask for by name. The cloud trusts it by its id."
      busy={busy()}
      onClose={props.onClose}
      footer={
        <>
          <Show when={save.failure()}>
            <ModalMessage>{save.failure()}</ModalMessage>
          </Show>
          <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={busy()}>
            Cancel
          </button>
          <BusyButton
            class="btn btn-primary"
            type="button"
            busy={busy()}
            busyLabel={editing() ? "Saving…" : "Creating…"}
            disabled={!ready()}
            onClick={() => void save.run()}
          >
            <Show when={editing()} fallback={<><Icon icon="plus" size={14} /> Create</>}>
              Save
            </Show>
          </BusyButton>
        </>
      }
    >
      <ModalSection n={1} title="Identity">
        <Show
          when={props.identity}
          fallback={
            <>
              <Field
                label="Name"
                required
                help="What a Step lists under identities:. Fixed once created."
                error={nameError(name().trim())}
              >
                <Input mono autofocus placeholder="deploy-aws" value={name()} onValue={setName} />
              </Field>
              <Show when={props.environments.length > 0}>
                <Field
                  label="Scope"
                  help="A Step gets the identity from the most specific scope that defines its name, as for secrets. Fixed once created."
                >
                  <Select value={environment()} onValue={setEnvironment}>
                    <option value="">{defaultLabel()}</option>
                    <For each={props.environments}>{(e) => <option value={e}>{e}</option>}</For>
                  </Select>
                </Field>
              </Show>
              <Show when={props.environmentsWithheld}>
                <p class="f-help">
                  It is defined for the repository. Only an org admin can define one for an
                  Environment.
                </p>
              </Show>
            </>
          }
        >
          {(held) => (
            <>
              <Field label="Name">
                <Input mono readOnly value={held().name} onValue={() => {}} />
              </Field>
              <Field label="Scope">
                <Input readOnly value={identityScopeLabel(held())} onValue={() => {}} />
              </Field>
              <p class="f-help">
                Scope, name and form are fixed. To move it, create a new one; it gets a new id and the
                cloud's trust rule must change.
              </p>
            </>
          )}
        </Show>
      </ModalSection>

      <ModalSection n={2} title="Form">
        <Field
          label="Form"
          help={
            form() === "token"
              ? "Scarab writes a signed token to a file in the Step, for clouds that take a token (GCP, Vault)."
              : "A plugin exchanges a certificate Scarab signs for the cloud's credentials (AWS Roles Anywhere)."
          }
        >
          <Show
            when={!editing()}
            fallback={<Input mono readOnly value={form()} onValue={() => {}} />}
          >
            <Select mono value={form()} onValue={(v) => setForm(v as CloudIdentityForm)}>
              <option value="token">token</option>
              <option value="certificate">certificate</option>
            </Select>
          </Show>
        </Field>
      </ModalSection>

      <Show
        when={form() === "certificate"}
        fallback={
          <ModalSection n={3} title="Token">
            <Field
              label="Audience"
              required
              help="The token's aud claim: what the cloud's trust rule expects."
            >
              <Input
                mono
                autofocus={editing()}
                placeholder="//iam.googleapis.com/projects/…/providers/scarab"
                value={audience()}
                onValue={setAudience}
              />
            </Field>
          </ModalSection>
        }
      >
        <ModalSection n={3} title="Plugin">
          <Show when={!installs.loading} fallback={<p class="f-help">loading plugins…</p>}>
            <Show when={installs.error}>
              <p class="error">Could not load the org's plugins.</p>
            </Show>
            <Show
              when={(installs()?.length ?? 0) > 0 || plugin()}
              fallback={
                <Show when={!installs.error}>
                  <p class="f-help" role="status">
                    No installed plugin serves certificate identities. Install one under{" "}
                    <A href={orgHref(props.org, "plugins")}>Plugins</A>.
                  </p>
                </Show>
              }
            >
              <Field label="Plugin" required help="The installation that exchanges the certificate.">
                <Select
                  mono
                  value={plugin()}
                  onValue={(v) => {
                    setPlugin(v);
                    if (v !== props.identity?.plugin) setSettings({});
                  }}
                >
                  <option value="">pick a plugin</option>
                  <For each={installs() ?? []}>
                    {(p) => (
                      <option value={p.name}>
                        {p.name} ({p.plugin})
                      </option>
                    )}
                  </For>
                </Select>
              </Field>
              <For each={rules()}>
                {(r) => (
                  <Field
                    plainLabel
                    label={<span class="mono">{r.name}</span>}
                    required={!r.optional}
                    help={
                      <>
                        Matches <code class="mono">{r.pattern}</code>
                      </>
                    }
                    error={(settings()[r.name] ?? "") === "" ? null : errorOf(r.name)}
                  >
                    <Input
                      mono
                      value={settings()[r.name] ?? ""}
                      onValue={(v) => setSettings((s) => ({ ...s, [r.name]: v }))}
                    />
                  </Field>
                )}
              </For>
              <Show when={plugin() && rules().length === 0 && !installs.loading}>
                <p class="f-help">This plugin declares no settings.</p>
              </Show>
            </Show>
          </Show>
        </ModalSection>
      </Show>
    </Modal>
  );
}
