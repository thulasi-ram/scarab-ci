// The New cloud identity dialog, and the same dialog editing one. A new
// identity takes its level from the page (the Org, or the repository's
// Project) and the Environment picked here, or the page's own. The
// Environment is always shown: when none can be picked, the form says why.
// Nothing is created until the Environments are read. An edit changes only
// what the identity serves (the token's audience, or the plugin and its
// settings, or those for each of its targets) and the library it is limited
// to. Environment, name, form and whether it is usable before approval are
// fixed, because the cloud's trust rule pins the id.
// A certificate identity's settings are sent only once the picked plugin's
// settings have loaded, so an edit never replaces them with none.
import { createResource, createSignal, For, Match, Show, Switch } from "solid-js";
import { A } from "@solidjs/router";
import {
  createCloudIdentity,
  listCloudIdentityPlugins,
  listEnvironments,
  listLibraries,
  listOrgEnvironments,
  updateCloudIdentity,
  type CloudIdentity,
  type CloudIdentityForm,
  type CloudIdentityService,
} from "../api/client";
import {
  ANY_ENVIRONMENT,
  beforeApprovalMark,
  beforeApprovalRuns,
  CLOUD_IDENTITIES_DOCS,
  chosenEnvironment,
  createScope,
  everyBranchWarning,
  filledSettings,
  heldSettings,
  heldTargets,
  identityEnvironment,
  limitChoices,
  limitKey,
  nameError,
  pickablePlugins,
  pickedPlugin,
  pluginStateLabel,
  settingError,
  targetChangeNotes,
  targetNames,
  targetsReady,
  type EnvironmentChoice,
  type TargetDraft,
} from "../cloud-identities";
import { orgHref } from "../settings-nav";
import BusyButton, { useAction } from "./BusyButton";
import Icon from "./Icon";
import Modal, { ModalMessage, ModalSection } from "./Modal";
import { AudienceField, SettingFields, TargetList } from "./CloudIdentityTargets";
import { Checkbox, Field, Input, Select } from "./Field";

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

/** The Environment of a new identity: a choice, or the one it will have. */
function EnvironmentField(props: {
  project?: string;
  choice: EnvironmentChoice;
  picked: string;
  onPick: (environment: string) => void;
}) {
  const fixed = () => (props.choice.state === "fixed" ? props.choice.name : null);
  const names = () => (props.choice.state === "ready" ? props.choice.names : []);
  return (
    <Show
      when={fixed() === null}
      fallback={
        <Field label="Environment" help="Runs in this Environment can use it. Fixed once created.">
          <Input readOnly value={fixed()!} onValue={() => {}} />
        </Field>
      }
    >
      <Field
        label="Environment"
        help={
          props.choice.state === "org-admin"
            ? "Only an org admin can define one for an Environment."
            : `Runs in this Environment can use it. ${ANY_ENVIRONMENT}: every Run${props.project ? ` of ${props.project}` : ""}, unless a narrower identity has the same name. Fixed once created.`
        }
      >
        <Select value={props.picked} onValue={props.onPick} disabled={props.choice.state !== "ready"}>
          <option value="">{ANY_ENVIRONMENT}</option>
          <For each={names()}>{(e) => <option value={e}>{e}</option>}</For>
        </Select>
      </Field>
    </Show>
  );
}

/** Why no Environment can be picked: the read failed, or there is none. */
function EnvironmentNote(props: { org: string; project?: string; choice: EnvironmentChoice }) {
  const failed = () => (props.choice.state === "failed" ? props.choice : null);
  return (
    <Switch>
      <Match when={props.choice.state === "loading"}>
        <p class="f-help">loading environments…</p>
      </Match>
      <Match when={props.choice.state === "failed"}>
        {/* It stays while they are read again. */}
        <p class="error" role="alert">
          Could not load the Environments ({failed()?.why}). Create stays off until they load.{" "}
          <BusyButton
            class="btn btn-ghost btn-sm"
            busy={failed()?.retrying ?? false}
            busyLabel="Retrying…"
            onClick={() => failed()?.retry()}
          >
            Retry
          </BusyButton>
        </p>
      </Match>
      <Match when={props.choice.state === "ready" && props.choice.names.length === 0}>
        <p class="f-help" role="status">
          {props.project ? `${props.org}/${props.project} may deploy into no Environment.` : "This org has no Environments."}{" "}
          An org admin defines them under <A href={orgHref(props.org, "environments")}>Environments</A>.
        </p>
      </Match>
    </Switch>
  );
}

/** The allowed refs of `environment`, one list for each layer: with a
 *  repository, its own beside the Environment's. `null`: they could not be
 *  read. */
async function allowedRefLayers(org: string, project: string | undefined, environment: string): Promise<string[][] | null> {
  try {
    if (project !== undefined) {
      const found = (await listEnvironments(org, project)).find((e) => e.name === environment);
      return found ? found.effective.allowed_ref_layers : null;
    }
    const found = (await listOrgEnvironments(org))?.find((e) => e.name === environment);
    return found ? [found.protection.allowed_refs] : null;
  } catch {
    return null;
  }
}

/** Whether Steps get the identity before anyone approves. Offered wherever an
 *  Environment is chosen, the Environment's own or a repository's in it. An
 *  edit shows it and cannot change it. */
function BeforeApprovalField(props: {
  org: string;
  project?: string;
  environment: string;
  fixed: boolean;
  checked: boolean;
  onChecked: (on: boolean) => void;
}) {
  const [layers] = createResource(
    () => (props.checked ? { org: props.org, project: props.project, environment: props.environment } : false),
    (k) => allowedRefLayers(k.org, k.project, k.environment),
  );
  const warning = () => {
    const read = props.checked && !layers.loading ? layers() : undefined;
    return read === undefined ? null : everyBranchWarning(props.environment, read, props.fixed);
  };
  return (
    <>
      <Checkbox
        checked={props.checked}
        onChecked={props.onChecked}
        disabled={props.fixed}
        label="Usable before approval"
        help={
          <>
            {beforeApprovalRuns(props.org, props.project, props.environment)} get it before anyone approves, on
            the refs the Environment allows. Meant for a plan: give its role read access only. It covers every
            target, and the Pipeline picks one. Fixed once created.
          </>
        }
      />
      <Show when={warning()}>
        {(why) => (
          <p class="plg-warn" role="status">
            <Icon icon="alert-triangle" size={12} /> {why()}
          </p>
        )}
      </Show>
    </>
  );
}

export default function CloudIdentityDialog(props: {
  org: string;
  /** The repository's Project; none is the Org level. */
  project?: string;
  /** The Environments a new identity can be defined in. An edit ignores it. */
  environment: EnvironmentChoice;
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
  const [environmentPick, setEnvironmentPick] = createSignal("");
  /** The Environment a new one is created in; null while it is not known. */
  const environment = () => chosenEnvironment(props.environment, environmentPick());
  const [beforeApproval, setBeforeApproval] = createSignal(false);
  const mark = () => beforeApprovalMark(props.identity, environment(), beforeApproval());
  const [form, setForm] = createSignal<CloudIdentityForm>(props.identity?.form ?? "token");
  const [audience, setAudience] = createSignal(props.identity?.audience ?? "");
  const [plugin, setPlugin] = createSignal(props.identity?.plugin ?? "");
  const [settings, setSettings] = createSignal<Record<string, string>>(
    props.identity ? heldSettings(props.identity) : {},
  );
  const hadTargets = props.identity ? targetNames(props.identity) : [];
  const [several, setSeveral] = createSignal(hadTargets.length > 0);
  const [targets, setTargets] = createSignal<TargetDraft[]>(props.identity ? heldTargets(props.identity) : []);
  /** Turned on with none: the first target starts with what the identity has. */
  const onSeveral = (on: boolean) => {
    if (on && targets().length === 0) setTargets([{ name: "", audience: audience(), settings: settings() }]);
    setSeveral(on);
  };
  const changeNotes = () =>
    targetChangeNotes(
      editing(),
      hadTargets,
      several() ? targets().map((t) => t.name.trim()).filter((n) => n !== "") : [],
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

  /** What each target sends, by its name. */
  const perTarget = <T,>(of: (t: TargetDraft) => T): Record<string, T> =>
    Object.fromEntries(targets().map((t) => [t.name.trim(), of(t)]));

  const service = (): CloudIdentityService | null => {
    if (several()) {
      if (form() === "token") {
        if (!targetsReady(targets(), null)) return null;
        return { form: "token", targets: perTarget((t) => ({ audience: t.audience.trim() })) };
      }
      if (!picked().known || !targetsReady(targets(), rules())) return null;
      return {
        form: "certificate",
        plugin: plugin(),
        targets: perTarget((t) => filledSettings(rules(), t.settings)),
      };
    }
    if (form() === "token") {
      return audience().trim() ? { form: "token", audience: audience().trim() } : null;
    }
    if (!picked().known || rules().some((r) => settingError(r, (settings()[r.name] ?? "").trim()) !== null)) return null;
    return { form: "certificate", plugin: plugin(), settings: filledSettings(rules(), settings()) };
  };
  const ready = () =>
    service() !== null &&
    (limited() === "" || limit() !== null) &&
    (editing() || (environment() !== null && name().trim() !== "" && nameError(name().trim()) === null));

  const save = useAction(async () => {
    const s = service();
    const e = environment();
    if (!s || e === null) return;
    if (props.identity) {
      await updateCloudIdentity(props.org, props.identity, s, limit());
    } else {
      const early = mark()?.checked ?? false;
      await createCloudIdentity(props.org, createScope(props.project, e), name().trim(), s, limit(), early);
    }
    props.onSaved();
    props.onClose();
  });
  const busy = save.busy;
  // An edit names the identity's own Project, which the Org's and an
  // Environment's pages list too.
  const where = () => {
    const project = props.identity ? props.identity.project : props.project;
    return project ? `${props.org}/${project}` : props.org;
  };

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
      purpose={
        <>
          A role in an outside cloud that a Step can ask for by name. The cloud trusts it by its id.{" "}
          <a href={CLOUD_IDENTITIES_DOCS} target="_blank" rel="noreferrer">
            How cloud identities work
          </a>
        </>
      }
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
      <ModalSection title="Identity">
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
              <EnvironmentField
                project={props.project}
                choice={props.environment}
                picked={environmentPick()}
                onPick={setEnvironmentPick}
              />
            </div>
          }
        >
          {(held) => (
            <>
              <div class="ci-pair">
                <Field label="Name">
                  <Input mono readOnly value={held().name} onValue={() => {}} />
                </Field>
                <Field label="Environment">
                  <Input readOnly value={identityEnvironment(held())} onValue={() => {}} />
                </Field>
              </div>
              <p class="f-help">
                Fixed. A new identity gets a new id, and the cloud's trust rule must change to trust it.
              </p>
            </>
          )}
        </Show>
        <Show when={!editing()}>
          <EnvironmentNote org={props.org} project={props.project} choice={props.environment} />
        </Show>
        <Show when={mark()}>
          {(shown) => (
            <BeforeApprovalField
              org={props.org}
              project={props.identity ? (props.identity.project ?? undefined) : props.project}
              environment={shown().environment}
              fixed={shown().fixed}
              checked={shown().checked}
              onChecked={setBeforeApproval}
            />
          )}
        </Show>
      </ModalSection>

      <ModalSection title="Form">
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
                  if (v !== props.identity?.plugin) {
                    setSettings({});
                    setTargets((held) => held.map((t) => ({ ...t, settings: {} })));
                  }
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
        <Checkbox
          checked={several()}
          onChecked={onSeveral}
          label="Has targets"
          help="For one identity used in several places, such as two AWS accounts: each target has its own values, and the Pipeline names the one a step gets. They share this identity's id and who may have it."
        />
        <For each={changeNotes()}>
          {(note) => (
            <p class="plg-warn" role="status">
              <Icon icon="alert-triangle" size={12} /> {note}
            </p>
          )}
        </For>
      </ModalSection>

      <Show
        when={form() === "certificate"}
        fallback={
          <ModalSection title={several() ? "Targets" : "Token"}>
            <Show
              when={several()}
              fallback={<AudienceField autofocus={editing()} value={audience()} onValue={setAudience} />}
            >
              <TargetList
                targets={targets()}
                onTargets={setTargets}
                fields={(target, change) => (
                  <AudienceField value={target().audience} onValue={(v) => change({ audience: v })} />
                )}
              />
            </Show>
          </ModalSection>
        }
      >
        <ModalSection title={several() ? "Targets" : "Settings"}>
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
              <Show
                when={several()}
                fallback={
                  <SettingFields
                    rules={rules()}
                    values={settings()}
                    onValue={(name, v) => setSettings((s) => ({ ...s, [name]: v }))}
                  />
                }
              >
                <TargetList
                  targets={targets()}
                  onTargets={setTargets}
                  fields={(target, change) => (
                    <SettingFields
                      rules={rules()}
                      values={target().settings}
                      onValue={(name, v) => change({ settings: { ...target().settings, [name]: v } })}
                    />
                  )}
                />
              </Show>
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

      <ModalSection title="Given to">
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
