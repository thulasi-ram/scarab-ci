// Library policies and Plugin policies: typed settings, each one Policy at
// the org or at one project, each an allow or block list. This panel is the
// one place each list is edited: the Libraries section holds the Library
// policies, the Plugins section the Plugin policies, and a repository's
// Settings › Policies that project's own. The Policies section links here.
//
// A list is a rule without CEL: "libraries allowed here" denies a Run with a
// Step or gate from a library matching none of its sources. A new list starts
// in audit mode, so it records what it would deny before it denies anything;
// a plugin list starts enforced, since only an enforced org list lets a
// plugin's gates run.
// Adding a list needs no step-up, except an enforced plugin list, which lets
// the gates it names run; changing or deleting an enforced list asks for a
// passkey (the client's step-up middleware handles that). Save is off while
// the form is the saved list; a list saved from YAML keeps no YAML when the
// form saves it, which the dialog says when that YAML may hold comments.
//
// A repository's page also shows the sources the org trusts, read-only, after
// its library policies. The org's Libraries section has that list already.
import { createEffect, createResource, createSignal, For, Show } from "solid-js";
import { useLocation } from "@solidjs/router";
import {
  createPolicy,
  deletePolicy,
  listLibraries,
  listPolicies,
  updatePolicy,
  type PolicyRecord,
  type PolicyScope,
} from "../api/client";
import {
  appliesToProjects,
  newSettingForm,
  settingBody,
  settingFormErrors,
  settingFormOf,
  settingKindOf,
  settingLabel,
  SETTING_HELP,
  splitEntries,
  type PolicyBody,
  type SettingForm,
  type SettingKind,
} from "../policies";
import { hasYamlComments, isNothingChanged, NOTHING_TO_SAVE, sameBody } from "../policy-yaml";
import BusyButton, { useAction } from "./BusyButton";
import ConfirmDestructive from "./ConfirmDestructive";
import { DetailItem, DetailRow, DetailRows, RowAction } from "./DetailRows";
import Icon from "./Icon";
import Modal, { ModalMessage, ModalSection } from "./Modal";
import { Field, Input, Select, Textarea } from "./Field";
import { ManagedPill } from "./ManagedByChart";
import Pill from "./Pill";
import TrustedSources from "./TrustedSources";

type ListRecord = PolicyRecord & { body: PolicyBody; kind: SettingKind };

export default function PolicyLists(props: {
  org: string;
  /** A project's own lists; absent for the org's. */
  project?: string;
  kinds: readonly SettingKind[];
  /** The panel's id, which the Policies section links to. */
  anchor: string;
  /** An id the panel had before; a link with it still scrolls here. */
  oldAnchor?: string;
  title: string;
}) {
  const scope = (): PolicyScope => ({ org: props.org, project: props.project });
  const [epoch, setEpoch] = createSignal(0);
  const [policies] = createResource(
    () => ({ scope: scope(), epoch: epoch() }),
    (k) => listPolicies(k.scope),
  );
  const [editing, setEditing] = createSignal<ListRecord | SettingKind | null>(null);
  const [deleting, setDeleting] = createSignal<ListRecord | null>(null);
  const [notice, setNotice] = createSignal<string | null>(null);

  /** The lists last read: `null` when the server has no policies, `undefined`
   *  until they load or when they do not. */
  const loaded = () => (policies.error ? undefined : policies.latest);
  const rows = (): ListRecord[] =>
    (loaded() ?? [])
      .filter((p) => !p.deleted)
      .map((p) => {
        const body = p.policy as unknown as PolicyBody;
        return { ...p, body, kind: settingKindOf(body)! };
      })
      .filter((p) => p.kind !== undefined && props.kinds.includes(p.kind))
      .sort((a, b) => a.name.localeCompare(b.name));
  const level = () => (props.project === undefined ? "org" : "project");
  const plugins = () => props.kinds.includes("plugins_allowed");
  const emptyText = () =>
    props.project !== undefined
      ? `No ${plugins() ? "plugin" : "library"} policies for ${props.project}: the org's apply.`
      : plugins()
        ? "No plugin policies: no plugin's gates may run until one names its installation."
        : "No library policies: every installed library may be used.";
  // A link from the Policies section names this panel by its anchor; the
  // panel is below the section's own, which loads first, so scroll once the
  // lists are in.
  const location = useLocation();
  let panel: HTMLDivElement | undefined;
  createEffect(() => {
    const hash = location.hash.slice(1);
    if (policies.state === "ready" && hash !== "" && (hash === props.anchor || hash === props.oldAnchor)) {
      queueMicrotask(() => panel?.scrollIntoView({ block: "start" }));
    }
  });
  const done = (msg: string) => {
    setNotice(msg);
    setEpoch((n) => n + 1);
  };

  /** What a list covers, under its entries: its kind, and for an org list
   *  the projects it applies to. */
  const covers = (p: ListRecord) =>
    [
      settingLabel(p.kind),
      ...(level() === "org" ? [appliesToProjects(p.body)] : []),
      ...(p.kind === "plugins_allowed" && p.body.mode === "audit" ? ["allows nothing while in audit"] : []),
    ].join(" · ");

  return (
    <>
      <div class="panel" id={props.anchor} ref={panel}>
        <div class="panel-h">
          <span>{props.title}</span>
          <Show when={loaded()}>
            <span class="pol-add">
              <For each={props.kinds}>
                {(kind) => (
                  <button class="btn btn-ghost btn-sm" type="button" onClick={() => setEditing(kind)}>
                    <Icon icon="plus" size={14} /> {settingLabel(kind)}
                  </button>
                )}
              </For>
            </span>
          </Show>
        </div>
        <Show when={notice()}>
          <p class="notice-ok panel-note">{notice()}</p>
        </Show>
        <Show when={!policies.error} fallback={<p class="error panel-note">Could not load the policies.</p>}>
          <Show when={loaded() !== undefined} fallback={<p class="empty panel-note">loading…</p>}>
            <Show
              when={loaded() !== null}
              fallback={<p class="empty panel-note">Policies are not configured on this server.</p>}
            >
              <Show when={rows().length > 0} fallback={<p class="empty panel-note">{emptyText()}</p>}>
                <DetailRows list={props.title}>
                  <For each={rows()}>
                    {(p) => (
                      <DetailItem>
                        <DetailRow
                          label={<span class="mono">{p.name}</span>}
                          note={covers(p)}
                          locked={!!p.managed_by_chart}
                          action={
                            <Show
                              when={p.managed_by_chart}
                              fallback={
                                <>
                                  <RowAction onClick={() => setEditing(p)}>Edit</RowAction>
                                  <RowAction onClick={() => setDeleting(p)}>Delete</RowAction>
                                </>
                              }
                            >
                              {(m) => <ManagedPill managed={m()} />}
                            </Show>
                          }
                        >
                          <span class="mono">{splitEntries(settingFormOf(p.body).entries).join(", ") || "none"}</span>{" "}
                          <Show when={p.body.mode === "audit"}>
                            <Pill tone="copper" title="Its denies are recorded, not enforced">
                              audit
                            </Pill>
                          </Show>
                        </DetailRow>
                      </DetailItem>
                    )}
                  </For>
                </DetailRows>
              </Show>
            </Show>
          </Show>
        </Show>
      </div>
      <Show when={props.project !== undefined && !plugins() && loaded()}>
        <OrgTrustedSources org={props.org} />
      </Show>

      {/* Keyed: the dialog holds the value it opened with. Saving closes it
          (editing goes to null) and then posts the notice; a non-keyed
          accessor read during that close throws, and the notice and the
          refetch never happen. */}
      <Show when={editing()} keyed>
        {(e) => (
          <ListDialog
            scope={scope()}
            level={level()}
            record={typeof e === "string" ? undefined : e}
            initial={typeof e === "string" ? newSettingForm(e) : settingFormOf(e.body)}
            onClose={() => setEditing(null)}
            onSaved={(msg) => {
              setEditing(null);
              done(msg);
            }}
          />
        )}
      </Show>
      <Show when={deleting()} keyed>
        {(p) => (
          <ConfirmDestructive
            eyebrow={props.project === undefined ? `${props.org} · policies` : `${props.org}/${props.project} · policies`}
            title={`Delete ${p.name}?`}
            purpose={
              p.body.mode === "audit"
                ? "It is in audit mode, so nothing it enforces stops."
                : "Runs it denies are admitted again. Deleting an enforced list asks for a passkey."
            }
            name={p.name}
            confirmLabel="Delete list"
            busyLabel="Deleting list…"
            onConfirm={async () => {
              await deletePolicy(scope(), p.id, p.version);
              done(`${p.name} is deleted; its history stays.`);
            }}
            onClose={() => setDeleting(null)}
          />
        )}
      </Show>
    </>
  );
}

/** The org's trusted sources, read-only. Nothing when the server does not
 *  manage libraries. */
function OrgTrustedSources(props: { org: string }) {
  const [libs] = createResource(
    () => props.org,
    (org) => listLibraries(org),
  );
  return (
    <Show when={libs.error ? undefined : libs()}>
      {(d) => <TrustedSources org={props.org} trusted={d().trusted_sources} installed={d().installations} />}
    </Show>
  );
}

function ListDialog(props: {
  scope: PolicyScope;
  level: "org" | "project";
  record?: ListRecord;
  initial: SettingForm;
  onClose: () => void;
  onSaved: (msg: string) => void;
}) {
  const [form, setForm] = createSignal<SettingForm>(props.initial);
  const [error, setError] = createSignal<string | null>(null);
  // The server found nothing to save in a form the dialog took for a change.
  const [refusedUnchanged, setRefusedUnchanged] = createSignal(false);
  const [tried, setTried] = createSignal(false);
  const set = <K extends keyof SettingForm>(k: K, v: SettingForm[K]) => {
    setForm({ ...form(), [k]: v });
    setRefusedUnchanged(false);
  };
  const errors = () => (tried() ? settingFormErrors(form()) : {});
  const plugins = () => form().kind === "plugins_allowed";
  // Both sides read through the form, so a key the form leaves out (a
  // project list's `match`) is no change.
  const unchanged = () =>
    !!props.record &&
    sameBody(settingBody(form(), props.level), settingBody(settingFormOf(props.record.body), props.level));

  const saving = useAction(async () => {
    setError(null);
    try {
      const body = settingBody(form(), props.level);
      if (props.record) {
        await updatePolicy(props.scope, props.record.id, { policy: body }, props.record.version);
        props.onSaved(`${body.name} is saved.`);
      } else {
        await createPolicy(props.scope, { policy: body });
        props.onSaved(`${body.name} is added${body.mode === "audit" ? " in audit mode" : ""}.`);
      }
    } catch (e) {
      const message = e instanceof Error ? e.message : "The server refused it.";
      if (isNothingChanged(message)) setRefusedUnchanged(true);
      else setError(message);
    }
  });
  const busy = saving.busy;
  const save = () => {
    setTried(true);
    if (Object.keys(settingFormErrors(form())).length === 0) void saving.run();
  };

  return (
    <Modal
      eyebrow={props.scope.project === undefined ? `${props.scope.org} · policies` : `${props.scope.org}/${props.scope.project} · policies`}
      title={props.record ? `Edit ${props.record.name}` : settingLabel(form().kind)}
      purpose={SETTING_HELP[form().kind]}
      busy={busy()}
      onClose={props.onClose}
      after={
        props.record && props.record.body.mode !== "audit"
          ? { label: "Step-up", value: "Changing an enforced list asks for a passkey." }
          : plugins() && form().mode === "enforce"
            ? { label: "Step-up", value: "Saving an enforced plugin list asks for a passkey." }
            : undefined
      }
      footer={
        <>
          <Show when={error()}>
            <ModalMessage>{error()}</ModalMessage>
          </Show>
          <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={busy()}>
            Cancel
          </button>
          <BusyButton
            class="btn btn-primary"
            type="button"
            busy={busy()}
            busyLabel={props.record ? "Saving…" : "Adding list…"}
            disabled={unchanged() || refusedUnchanged()}
            onClick={save}
          >
            {props.record ? "Save" : "Add list"}
          </BusyButton>
        </>
      }
    >
      <ModalSection title="List">
        <Field label="Name" required error={errors().name} help="Letters, digits, -, _ or .">
          <Input mono value={form().name} onValue={(v) => set("name", v)} disabled={!!props.record} />
        </Field>
        <Field
          label={plugins() ? "Installations" : "Sources"}
          required
          error={errors().entries}
          help={
            plugins()
              ? "One plugin installation name per line, exactly as installed."
              : "One per line: an exact library source, or a prefix ending in *, such as github.com/acme/*."
          }
        >
          <Textarea mono rows={5} value={form().entries} onValue={(v) => set("entries", v)} />
        </Field>
      </ModalSection>
      <Show when={props.level === "org"}>
        <ModalSection title="Applies to">
          <Field label="Projects" help="Comma-separated; * matches any run of characters. Empty: every project.">
            <Input mono value={form().projects} onValue={(v) => set("projects", v)} />
          </Field>
          <Field label="Except projects" help="Projects the list does not apply to, even when they match above.">
            <Input mono value={form().exceptProjects} onValue={(v) => set("exceptProjects", v)} />
          </Field>
        </ModalSection>
      </Show>
      <ModalSection title="Mode">
        <Field
          label="Mode"
          help="Audit records what the list would deny and denies nothing. Enforce denies."
        >
          <Select value={form().mode} onValue={(v) => set("mode", v as SettingForm["mode"])}>
            <option value="audit">audit</option>
            <option value="enforce">enforce</option>
          </Select>
        </Field>
      </ModalSection>
      <Show when={unchanged() || refusedUnchanged()}>
        <p class="subtle">{NOTHING_TO_SAVE}</p>
      </Show>
      <Show when={hasYamlComments(props.record?.yaml)}>
        <p class="subtle">
          This list was saved from YAML with comments. Saving from this form keeps no YAML, so the
          comments are dropped.
        </p>
      </Show>
    </Modal>
  );
}
