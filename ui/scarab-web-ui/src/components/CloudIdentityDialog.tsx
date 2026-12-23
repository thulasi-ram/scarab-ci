// The New cloud identity dialog, and the same dialog editing one. A new
// identity takes its level from the page (the Org, or the repository's
// Project) and the Environment picked here. An edit changes only what the
// identity serves (the token's audience, or the plugin and its settings) and
// the library it is limited to.
// Scope, name and form are fixed, because the cloud's trust rule pins the id.
// A certificate identity's settings are sent only once the picked plugin's
// settings have loaded, so an edit never replaces them with none.
import { createResource, createSignal, For, Show } from "solid-js";
import { A } from "@solidjs/router";
import {
  createCloudIdentity,
  listCloudIdentityPlugins,
  listLibraries,
  updateCloudIdentity,
  type CloudIdentity,
  type CloudIdentityForm,
  type CloudIdentityService,
} from "../api/client";
import {
  createScope,
  filledSettings,
  heldSettings,
  identityScopeLabel,
  limitChoices,
  limitKey,
  nameError,
  pickablePlugins,
  pickedPlugin,
  pluginStateLabel,
  settingError,
} from "../cloud-identities";
import { scopeLabel } from "../secret-keys";
import { orgHref } from "../settings-nav";
import BusyButton, { useAction } from "./BusyButton";
import Icon from "./Icon";
import Modal, { ModalMessage, ModalSection } from "./Modal";
import { Field, Input, Select } from "./Field";

/** What a Step loses by asking for an identity on an install whose placement
 *  config sets a ServiceAccount. It does not name the ServiceAccount: a
 *  person here may not have access to the Runs that show it. */
export function ServiceAccountNote() {
  return (
    <>
      This install gives every Step a Kubernetes ServiceAccount. A Step with a cloud identity runs
      without it: no cloud role, API rights or image pull secrets from it. Give the identity's role all
      that the Step needs.
    </>
  );
}

export default function CloudIdentityDialog(props: {
  org: string;
  /** The repository's Project; none is the Org level. */
  project?: string;
  /** The Environments a new identity can be defined in. */
  environments: readonly string[];
  /** The page has Environments, but only an org admin defines an identity
   *  in one: say so where the Scope field would be. */
  environmentsWithheld?: boolean;
  /** The install's placement config gives every Step a ServiceAccount, which
   *  a Step that asks for an identity runs without. */
  losesServiceAccount?: boolean;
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

  // Read at the identity's scope, or for a new one at the page's level: a
  // repository's admin may read them for its Project.
  const [installs, { refetch: readInstalls }] = createResource(
    () => (form() === "certificate" ? props.org : null),
    (org) =>
      listCloudIdentityPlugins(
        org,
        props.identity
          ? createScope(props.identity.project ?? undefined, props.identity.environment ?? "")
          : createScope(props.project, ""),
      ),
  );
  const loaded = () => (installs.state === "ready" ? installs() : undefined);
  const picked = () => pickedPlugin(loaded(), plugin());
  /** There is a plugin to pick, or one is held. */
  const hasPlugins = () => (loaded()?.length ?? 0) > 0 || plugin() !== "";
  const rules = () => {
    const p = picked();
    return p.known ? p.plugin.settings : [];
  };
  /** Why the picked plugin cannot be used, or cannot serve now. */
  const pickedNote = () => {
    const p = picked();
    return p.known ? p.warning : p.why;
  };
  // Who may have it: any Step, or one installed library's. What the identity
  // holds now stays picked while the libraries load, and when they cannot be
  // read.
  const [libraries] = createResource(
    () => props.org,
    async (org) => {
      try {
        return { list: (await listLibraries(org))?.installations ?? [] };
      } catch (e) {
        return { list: [], failure: e instanceof Error ? e.message : "the request failed" };
      }
    },
  );
  const [limited, setLimited] = createSignal(limitKey(props.identity?.only_library));
  const choices = () => limitChoices(libraries()?.list ?? [], props.identity?.only_library);
  const limit = () => choices().find((c) => c.key === limited())?.limit ?? null;

  const errorOf = (key: string) => {
    const rule = rules().find((r) => r.name === key);
    return rule ? settingError(rule, (settings()[key] ?? "").trim()) : null;
  };

  const service = (): CloudIdentityService | null => {
    if (form() === "token") {
      return audience().trim() ? { form: "token", audience: audience().trim() } : null;
    }
    if (!picked().known || rules().some((r) => errorOf(r.name) !== null)) return null;
    return { form: "certificate", plugin: plugin(), settings: filledSettings(rules(), settings()) };
  };
  const ready = () =>
    service() !== null &&
    (limited() === "" || limit() !== null) &&
    (editing() || (name().trim() !== "" && nameError(name().trim()) === null));

  const save = useAction(async () => {
    const s = service();
    if (!s) return;
    if (props.identity) {
      await updateCloudIdentity(props.org, props.identity.id, s, limit());
    } else {
      await createCloudIdentity(props.org, createScope(props.project, environment()), name().trim(), s, limit());
    }
    props.onSaved();
    props.onClose();
  });
  const busy = save.busy;
  const where = () => (props.project ? `${props.org}/${props.project}` : props.org);
  const defaultLabel = () => scopeLabel("", props.project === undefined);

  return (
    <Modal
      size="wide"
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
      <Show when={props.losesServiceAccount}>
        <p class="ci-note pc-warnbox" role="status">
          <Icon icon="alert-triangle" size={13} />
          <span>
            <ServiceAccountNote />
          </span>
        </p>
      </Show>
      <ModalSection n={1} title="Identity">
        <Show
          when={props.identity}
          fallback={
            <div class="ci-pair">
              <Field
                label="Name"
                required
                help="A Step lists it under identities. Fixed once created."
                error={nameError(name().trim())}
              >
                <Input mono autofocus placeholder="deploy-aws" value={name()} onValue={setName} />
              </Field>
              <Show when={props.environments.length > 0}>
                <Field
                  label="Scope"
                  help="A Step gets it from the most specific scope that defines it. Fixed once created."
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
            </div>
          }
        >
          {(held) => (
            <>
              <div class="ci-pair">
                <Field label="Name">
                  <Input mono readOnly value={held().name} onValue={() => {}} />
                </Field>
                <Field label="Scope">
                  <Input readOnly value={identityScopeLabel(held())} onValue={() => {}} />
                </Field>
              </div>
              <p class="f-help">
                Scope, name and form are fixed. To move it, create a new one; it gets a new id and the
                cloud's trust rule must change.
              </p>
            </>
          )}
        </Show>
      </ModalSection>

      <ModalSection n={2} title="Form">
        <div classList={{ "ci-pair": form() === "certificate" }}>
          <Field
            label="Form"
            help={
              form() === "token"
                ? "Scarab writes a signed token to a file in the Step, for clouds that take a token (GCP, Vault)."
                : "Scarab signs a certificate and a plugin exchanges it for credentials (AWS)."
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
          <Show when={form() === "certificate" && hasPlugins()}>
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
                <Show when={plugin() && !(loaded() ?? []).some((p) => p.name === plugin())}>
                  <option value={plugin()}>
                    {plugin()}
                    {loaded() ? " (not available)" : ""}
                  </option>
                </Show>
                <For each={pickablePlugins(loaded() ?? [], props.identity?.plugin ?? "")}>
                  {(p) => (
                    <option value={p.name}>
                      {p.name} ({p.plugin}){p.state === "serving" ? "" : ` · ${pluginStateLabel(p.state)}`}
                    </option>
                  )}
                </For>
              </Select>
            </Field>
          </Show>
        </div>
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
        <ModalSection n={3} title="Settings">
          {/* The error stays while they are read again. */}
          <Show when={!installs.loading || installs.error} fallback={<p class="f-help">loading plugins…</p>}>
            <Show when={installs.error}>
              <p class="error" role="alert">
                Could not load the plugins ({String(installs.error?.message ?? installs.error)}), so their
                settings are unknown. {editing() ? "Save" : "Create"} stays off until they load.{" "}
                <BusyButton
                  class="btn btn-ghost btn-sm"
                  busy={installs.loading}
                  busyLabel="Retrying…"
                  onClick={() => void readInstalls()}
                >
                  Retry
                </BusyButton>
              </p>
            </Show>
            <Show
              when={hasPlugins()}
              fallback={
                <Show when={!installs.error}>
                  <p class="f-help" role="status">
                    No installed plugin serves certificate identities. An org admin installs one under{" "}
                    <A href={orgHref(props.org, "plugins")}>Plugins</A>.
                  </p>
                </Show>
              }
            >
              <Show when={pickedNote()}>
                {(note) => (
                  <p class="plg-warn" role="status">
                    <Icon icon="alert-triangle" size={12} /> {note()}
                  </p>
                )}
              </Show>
              <For each={rules()}>
                {(r) => (
                  <Field
                    class="ci-setting"
                    plainLabel
                    label={<span class="mono">{r.name}</span>}
                    required={!r.optional}
                    error={(settings()[r.name] ?? "") === "" ? null : errorOf(r.name)}
                  >
                    <Input
                      mono
                      placeholder={r.pattern}
                      value={settings()[r.name] ?? ""}
                      onValue={(v) => setSettings((s) => ({ ...s, [r.name]: v }))}
                    />
                  </Field>
                )}
              </For>
              <Show when={plugin() === ""}>
                <p class="f-help">Pick a plugin to see what it needs.</p>
              </Show>
              <Show when={picked().known && rules().length === 0}>
                <p class="f-help">This plugin declares no settings.</p>
              </Show>
            </Show>
          </Show>
        </ModalSection>
      </Show>

      <ModalSection n={4} title="Given to">
        <Field
          label="Steps"
          help="A library's steps are known by its file and its repository's id. A step that runs scripts or builds a Dockerfile from the repository runs its author's code with the identity."
        >
          <Select value={limited()} onValue={setLimited}>
            <option value="">Any step that asks for it</option>
            <For each={choices()}>
              {(c) => (
                <option value={c.key} disabled={c.limit === null}>
                  Only steps of {c.label}
                </option>
              )}
            </For>
          </Select>
        </Field>
        <Show when={libraries()?.failure}>
          {(why) => <p class="f-help">Could not load the org's libraries ({why()}).</p>}
        </Show>
      </ModalSection>
    </Modal>
  );
}
