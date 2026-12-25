// One org Policy: `/orgs/<org>/settings/policies/<id>`, or `…/new` for a new
// one. Three tabs: Edit, History (`?tab=history`) and Decisions
// (`?tab=decisions`); a new Policy has the editor only.
//
// Edit holds the whole Policy: name, checkpoint, what it applies to, mode
// (audit for a new Policy), and its CEL rules. A match that is empty selects
// everything, and folds to a line that says so. Every rule denies; its
// condition is a CEL expression over the checkpoint's input, and its message
// is fixed text. While you type, the server checks the draft and the page
// shows each finding where it belongs, a rule's at its line and column.
// Field names complete from the checkpoint's input schema. The YAML view
// edits the same Policy as a `kind: policy` file: it starts from the text
// the Policy was saved from, and a save from it keeps the text, comments
// included; a save from the form keeps none. Save is off while the draft is
// the saved version. "Try it" runs the draft over the newest recorded
// decisions at its checkpoint and lists the ones whose outcome would
// change, each linking to its Run. Saving a new Policy, or a change to one
// in audit mode, needs no step-up, except a new enforced plugin list; a
// change to an enforced one asks for a passkey. Save, with the reason and what
// stands in its way, stays in view at the bottom of the window. Delete is in
// the menu beside the title and asks for the name to be typed.
// A Policy the Helm chart owns opens with its fields off, and with no Save
// and no Delete; the line under the title says where it is changed.
// A library or plugin list is edited in a form of its own; it opens here
// only with a draft from Import that turns it into CEL rules or another
// kind of list, shown in the YAML view.
//
// History is components/PolicyHistory.tsx, Decisions is
// components/PolicyDecisions.tsx.
//
// The page renders inside the settings frame, with Policies marked in the
// sidebar. The server enforces Administer on the org for every write.
import { createEffect, createMemo, createResource, createSignal, For, Index, onCleanup, Show } from "solid-js";
import { A, useLocation, useNavigate, useParams, useSearchParams } from "@solidjs/router";
import {
  checkPolicy,
  createPolicy,
  deletePolicy,
  getOrgPolicy,
  listPolicyCheckpoints,
  replayPolicy,
  updatePolicy,
  type PolicyCheckResult,
  type PolicyCheckpointInfo,
  type PolicyDraft,
  type PolicyRecord,
  type PolicyReplayResult,
} from "../api/client";
import {
  diagnosticText,
  fieldError,
  hasErrors,
  newPolicyForm,
  placeDiagnostics,
  policyBodyOf,
  policyEditHref,
  policyFormOf,
  type CheckpointSchema,
  type Diagnostic,
  type PolicyForm,
} from "../policy-editor";
import {
  diagnosticWithPath,
  draftYaml,
  formUnchanged,
  hasYamlComments,
  isNothingChanged,
  NOTHING_TO_SAVE,
  yamlUnchanged,
  type YamlSource,
} from "../policy-yaml";
import { typedSettingHome, type PolicyBody } from "../policies";
import { decodeParam, orgHref } from "../settings-nav";
import { SettingsCrumbs, SettingsFrame } from "./Settings";
import { absTime, relTime } from "../fmt";
import BusyButton, { useAction } from "../components/BusyButton";
import CelInput from "../components/CelInput";
import ConfirmDestructive from "../components/ConfirmDestructive";
import { RowAction } from "../components/DetailRows";
import FormSection from "../components/FormSection";
import Icon from "../components/Icon";
import { Checkbox, Field, Input, Select, Textarea } from "../components/Field";
import Pill from "../components/Pill";
import PolicyDecisions, { ReplayResult } from "../components/PolicyDecisions";
import PolicyHistory from "../components/PolicyHistory";
import RowMenu from "../components/RowMenu";

/** The most rules a Policy holds (the server's cap). */
const MAX_RULES = 32;
/** How long the page waits after the last keystroke before checking. */
const CHECK_DELAY_MS = 400;

const CHECKPOINT_WHEN: Record<string, string> = {
  "run.create": "When a Run is created, before any Step exists",
  "step.admit": "At every launch of a Step attempt",
  "gate.resolve": "When someone approves a manual gate",
};

export default function PolicyEditorPage() {
  const params = useParams<{ org: string; id: string }>();
  const org = () => decodeParam(params.org);
  const id = () => decodeParam(params.id);
  const key = createMemo(() => JSON.stringify([org(), id()]));
  return (
    <SettingsFrame kind="org" org={org()} section="policies">
      <Show when={key()} keyed>
        {(_key) => <Editor org={org()} id={id() === "new" ? undefined : id()} />}
      </Show>
    </SettingsFrame>
  );
}

type Tab = "edit" | "history" | "decisions";
const TABS: readonly [Tab, string][] = [
  ["edit", "Edit"],
  ["history", "History"],
  ["decisions", "Decisions"],
];

function Editor(props: { org: string; id?: string }) {
  const nav = useNavigate();
  const [search, setSearch] = useSearchParams();
  const tab = (): Tab =>
    props.id && (search.tab === "history" || search.tab === "decisions") ? search.tab : "edit";
  const [stored, { refetch }] = createResource(
    () => props.id,
    (id) => getOrgPolicy(props.org, id),
  );
  const storedBody = () => stored()?.policy as unknown as PolicyBody | undefined;
  const enforced = () => storedBody()?.mode === "enforce";
  const title = () => (props.id ? (stored()?.name ?? props.id) : "New policy");
  // A list opens here only with a draft from Import, which changes it into
  // CEL rules or another kind of list; its own form is elsewhere.
  const location = useLocation<{ draft?: PolicyBody }>();
  const listWithoutDraft = () =>
    !!storedBody()?.setting && !location.state?.draft;
  const [deleting, setDeleting] = createSignal(false);
  // Only the editor offers Delete: not a deleted Policy, one the chart owns,
  // or a list, which its own form deletes.
  const deletable = () => !!stored() && !stored()!.deleted && !stored()!.managed_by_chart && !listWithoutDraft();

  return (
    <>
      <SettingsCrumbs
        trail={[{ label: "Policies", href: orgHref(props.org, "policies") }, { label: title(), mono: !!props.id }]}
        sub={
          <>
            <span class="mono">{props.org}</span>
            <Show when={stored()}>
              {(p) => (
                <>
                  {" · "}version {p().version} ·{" "}
                  <span title={absTime(p().updated_at)}>changed {relTime(p().updated_at)}</span>
                  <Show when={p().managed_by_chart}>
                    {(m) => (
                      <>
                        <br />
                        <span title={absTime(m().changed_at)}>
                          Managed by Helm, under <span class="mono">scarab.orgSettings</span>
                        </span>
                      </>
                    )}
                  </Show>
                </>
              )}
            </Show>
          </>
        }
        actions={
          deletable() ? (
            <RowMenu
              text="More"
              label={`Actions for ${title()}`}
              items={[
                {
                  label: "Delete policy",
                  icon: "trash-2",
                  danger: true,
                  note: enforced() ? "Asks for a passkey; its history stays" : "Its history stays",
                  run: () => setDeleting(true),
                },
              ]}
            />
          ) : undefined
        }
      />
      <Show when={deleting() && stored()}>
        {(p) => (
          <ConfirmDestructive
            eyebrow={`${props.org} · policies`}
            title={`Delete ${p().name}?`}
            purpose={
              enforced()
                ? "Runs and Steps it denies are admitted again."
                : "It is in audit mode, so nothing it enforces stops."
            }
            name={p().name}
            confirmLabel="Delete policy"
            busyLabel="Deleting policy…"
            onConfirm={async () => {
              await deletePolicy({ org: props.org }, p().id, p().version);
              nav(orgHref(props.org, "policies"));
            }}
            onClose={() => setDeleting(false)}
          />
        )}
      </Show>
      <Show when={props.id}>
        <div class="tabs">
          <For each={TABS}>
            {([id, label]) => (
              <button
                class={`tab ${tab() === id ? "on" : ""}`}
                onClick={() => setSearch({ tab: id === "edit" ? "" : id })}
              >
                {label}
              </button>
            )}
          </For>
        </div>
      </Show>
      <Show when={!stored.error} fallback={<p class="error">Could not load the policy: {String(stored.error?.message ?? "")}</p>}>
        <Show
          when={!props.id || stored()}
          fallback={<p class="empty">loading…</p>}
        >
          <Show
            when={!stored()?.deleted}
            fallback={<p class="empty">This policy is deleted. Its history is kept under History.</p>}
          >
            <Show when={tab() === "edit"}>
              <Show
                when={listWithoutDraft()}
                fallback={<EditForm org={props.org} stored={stored() ?? undefined} onSaved={() => void refetch()} />}
              >
                <Show
                  when={typedSettingHome(props.org, storedBody()!)}
                  fallback={<p class="empty">This is a list with a form of its own, which this page cannot edit.</p>}
                >
                  {(home) => (
                    <p class="empty">
                      This is a list with a form of its own, edited under{" "}
                      <A href={home().href}>{home().label}</A>.
                    </p>
                  )}
                </Show>
              </Show>
            </Show>
          </Show>
          <Show when={tab() === "history" && props.id}>
            <PolicyHistory org={props.org} id={props.id!} />
          </Show>
          <Show when={tab() === "decisions" && props.id}>
            <PolicyDecisions org={props.org} id={props.id!} />
          </Show>
        </Show>
      </Show>
    </>
  );
}

function EditForm(props: { org: string; stored?: PolicyRecord; onSaved: () => void }) {
  const nav = useNavigate();
  // A Policy opened from Paste or Import arrives as router state: its body,
  // and the YAML it came from when it came from a file.
  const location = useLocation<{ draft?: PolicyBody; yaml?: string; notice?: string }>();
  const arrived = location.state ?? undefined;
  const storedBody = () => props.stored?.policy as unknown as PolicyBody | undefined;
  const initialBody = arrived?.draft ?? storedBody();
  const [form, setForm] = createSignal<PolicyForm>(initialBody ? policyFormOf(initialBody) : newPolicyForm());
  // The YAML the draft came from and the body it parsed to: the YAML view
  // shows this text while the draft is still that body, comments included.
  const [source, setSource] = createSignal<YamlSource | null>(
    arrived?.draft && arrived.yaml !== undefined
      ? { text: arrived.yaml, body: arrived.draft }
      : props.stored?.yaml && storedBody()
        ? { text: props.stored.yaml, body: storedBody()! }
        : null,
  );
  const [view, setView] = createSignal<"form" | "yaml">(arrived?.yaml !== undefined ? "yaml" : "form");
  const [yamlText, setYamlText] = createSignal(arrived?.yaml ?? draftYaml(form(), source()));
  const [touched, setTouched] = createSignal(!!props.stored || !!arrived?.draft);
  const [reason, setReason] = createSignal("");
  const [error, setError] = createSignal<string | null>(null);
  // The server found nothing to save in a draft the page took for a change.
  const [refusedUnchanged, setRefusedUnchanged] = createSignal(false);
  const [notice, setNotice] = createSignal<string | null>(arrived?.notice ?? null);
  // What the last save did.
  const [saved, setSaved] = createSignal<string | null>(null);
  // What it applies to is folded while it is everything, until it is opened.
  const [matching, setMatching] = createSignal(false);
  const [check, setCheck] = createSignal<PolicyCheckResult | null>(null);
  // The YAML text the last check read; `null` when it read the form.
  const [checkedText, setCheckedText] = createSignal<string | null>(null);
  const [checkError, setCheckError] = createSignal<string | null>(null);
  const [replay, setReplay] = createSignal<PolicyReplayResult | null>(null);
  const [replayError, setReplayError] = createSignal<string | null>(null);
  const [checkpoints] = createResource(() => listPolicyCheckpoints().catch(() => [] as PolicyCheckpointInfo[]));

  const edit = (patch: Partial<PolicyForm>) => {
    setForm((f) => ({ ...f, ...patch }));
    setTouched(true);
    // A result for another draft would mislead.
    setReplay(null);
    setRefusedUnchanged(false);
  };
  const editYaml = (text: string) => {
    setYamlText(text);
    setTouched(true);
    setReplay(null);
    setRefusedUnchanged(false);
  };
  const setRule = (i: number, patch: Partial<PolicyForm["rules"][number]>) =>
    edit({ rules: form().rules.map((r, j) => (j === i ? { ...r, ...patch } : r)) });
  const body = () => policyBodyOf(form());
  const checkpoint = () => (checkpoints() ?? []).find((c) => c.checkpoint === form().checkpoint);
  const schema = () => checkpoint()?.schema as unknown as CheckpointSchema | undefined;
  const diagnostics = (): Diagnostic[] => check()?.diagnostics ?? [];
  const placed = () => placeDiagnostics(diagnostics());
  const readsOf = (i: number) => check()?.rules.find((r) => r.index === i)?.reads ?? [];
  const enforced = () => storedBody()?.mode === "enforce";
  // The body the YAML view's text parsed to, or `null` while it has not.
  const parsedYaml = () => (source()?.text === yamlText() ? source()!.body : null);

  // Check the draft a moment after the last change: the form's body, or in
  // the YAML view its text, whose parsed body becomes the form's draft. An
  // answer for an older draft is dropped.
  let seq = 0;
  createEffect(() => {
    if (!touched()) return;
    const draft: PolicyDraft = view() === "yaml" ? { yaml: yamlText() } : { policy: body() };
    const mine = ++seq;
    const t = setTimeout(() => {
      checkPolicy(props.org, draft)
        .then((r) => {
          if (mine !== seq) return;
          setCheck(r);
          setCheckError(null);
          if ("yaml" in draft) {
            setCheckedText(draft.yaml);
            const parsed = r.policy as unknown as PolicyBody | null | undefined;
            if (parsed) {
              setSource({ text: draft.yaml, body: parsed });
              if (!parsed.setting) setForm(policyFormOf(parsed));
            }
          } else {
            setCheckedText(null);
          }
        })
        .catch((e) => {
          if (mine === seq) setCheckError(e instanceof Error ? e.message : "The check failed.");
        });
    }, CHECK_DELAY_MS);
    onCleanup(() => clearTimeout(t));
  });

  const showYaml = () => {
    const text = draftYaml(form(), source());
    if (source()?.text !== text) setSource({ text, body: body() });
    setYamlText(text);
    setView("yaml");
  };
  // The form can show the YAML once the text has parsed, and only as a
  // Policy with rules: the form has no fields for a typed setting.
  const canShowForm = () => {
    const parsed = parsedYaml();
    return parsed !== null && !parsed.setting;
  };

  // Save is off while the draft is the saved version, an edit undone
  // included. The server refuses such a save too.
  const unchanged = () => {
    const stored = props.stored;
    const b = storedBody();
    if (!stored || !b) return false;
    return view() === "yaml"
      ? yamlUnchanged(yamlText(), parsedYaml(), { policy: b, yaml: stored.yaml })
      : formUnchanged(form(), b);
  };
  // A form save keeps no YAML: the note says so while the YAML being
  // edited, or the YAML the Policy was saved from, may hold a comment.
  const formDropsComments = () =>
    view() === "form" && (hasYamlComments(source()?.text) || hasYamlComments(props.stored?.yaml));

  // A comment typed in the YAML view that the form cannot hold: the form reads
  // as the saved version, and leaving would lose the comment.
  const formHidesEdit = () =>
    view() === "form" && hasYamlComments(source()?.text) && source()?.text !== props.stored?.yaml;
  // A stored policy has the Save bar once there is something to save, so it
  // does not cover the form of one that is only read.
  const showsSave = () =>
    !managed() &&
    (!props.stored || !unchanged() || formHidesEdit() || refusedUnchanged() || saving() || error() !== null);

  const saveAction = useAction(async () => {
    setError(null);
    setNotice(null);
    setSaved(null);
    const fromYaml = view() === "yaml";
    const draft: PolicyDraft = fromYaml ? { yaml: yamlText() } : { policy: body() };
    try {
      if (props.stored) {
        const next = await updatePolicy({ org: props.org }, props.stored.id, draft, props.stored.version, reason());
        setReason("");
        // A form save keeps no YAML: the view renders the saved body from now.
        if (!fromYaml) setSource(null);
        setSaved(`Saved as version ${next.version}.`);
        props.onSaved();
      } else {
        const created = await createPolicy({ org: props.org }, draft, reason());
        const mode = (created.policy as unknown as PolicyBody).mode;
        nav(policyEditHref(props.org, created.id), {
          state: { notice: `${created.name} is added${mode === "audit" ? " in audit mode" : ""}.` },
        });
      }
    } catch (e) {
      const message = e instanceof Error ? e.message : "The server refused it.";
      if (isNothingChanged(message)) setRefusedUnchanged(true);
      else setError(message);
    }
  });
  const saving = saveAction.busy;

  // The draft "Try it" runs: in the YAML view the body its text parsed to,
  // which a list's setting never reaches the form with.
  const tryBody = () => (view() === "yaml" ? parsedYaml() : body());
  const tryAction = useAction(async () => {
    const draft = tryBody();
    if (!draft) return;
    setReplayError(null);
    try {
      setReplay(await replayPolicy(props.org, draft, props.stored?.id));
    } catch (e) {
      setReplayError(e instanceof Error ? e.message : "Could not try the policy.");
      setReplay(null);
    }
  });

  const copyYaml = async () => {
    try {
      await navigator.clipboard.writeText(view() === "yaml" ? yamlText() : draftYaml(form(), source()));
      setNotice("The policy is copied as YAML.");
    } catch {
      setNotice("Could not copy: switch to YAML to select the text.");
    }
  };

  const checked = () => !!check() && (view() === "form" || checkedText() === yamlText());
  const canSave = () =>
    touched() && !saving() && !unchanged() && !refusedUnchanged() && checked() && !hasErrors(diagnostics());
  const managed = () => props.stored?.managed_by_chart;

  const kinds = () => checkpoint()?.trigger_kinds ?? [];
  // Latched open: emptying the last field does not fold the form under the
  // person typing in it.
  createEffect(() => {
    const f = form();
    const e = placed().fields;
    if (
      f.projects || f.exceptProjects || f.environments || f.triggerKinds.length > 0 ||
      fieldError(e.projects) || fieldError(e.exceptProjects) || fieldError(e.environments) || fieldError(e.triggerKinds)
    )
      setMatching(true);
  });

  return (
    <div class="env-edit pol-edit">
      <Show when={notice()}>
        <p class="notice-ok">{notice()}</p>
      </Show>
      <Show when={saved()}>
        <p class="notice-ok" role="status">{saved()}</p>
      </Show>
      <div class="panel">
        <div class="panel-h">
          <span class="rl-segs" role="group" aria-label="Edit as">
            <button
              class={`rl-seg${view() === "form" ? " on" : ""}`}
              type="button"
              aria-pressed={view() === "form"}
              disabled={view() === "yaml" && !canShowForm()}
              title={view() === "yaml" && !canShowForm() ? "The form opens once the YAML reads as a policy" : undefined}
              onClick={() => setView("form")}
            >
              Form
            </button>
            <button
              class={`rl-seg${view() === "yaml" ? " on" : ""}`}
              type="button"
              aria-pressed={view() === "yaml"}
              onClick={() => view() === "form" && showYaml()}
            >
              YAML
            </button>
          </span>
          <button class="btn btn-ghost btn-sm" type="button" onClick={copyYaml}>
            <Icon icon="copy" size={13} /> Copy YAML
          </button>
        </div>
        <div class="secrets-body token-form">
          <Show when={view() === "form" && (placed().general.length > 0 || checkError())}>
            <ul class="pol-diags" aria-label="Problems with the policy">
              <Show when={checkError()}>
                <li class="pol-diag-error">{checkError()}</li>
              </Show>
              <For each={placed().general}>{(d) => <DiagnosticLine d={d} />}</For>
            </ul>
          </Show>

          <fieldset class="as-is" disabled={!!managed()}>
            <Show when={view() === "yaml"}>
              <div class="pol-yaml">
                <Field label="Policy YAML" class="wide" help="The whole policy as a kind: policy file, comments kept.">
                  <Textarea mono rows={18} value={yamlText()} onValue={editYaml} invalid={hasErrors(diagnostics())} />
                </Field>
                <Show when={diagnostics().length > 0 || checkError()}>
                  <ul class="pol-diags" aria-label="Problems with the policy">
                    <Show when={checkError()}>
                      <li class="pol-diag-error">{checkError()}</li>
                    </Show>
                    <For each={diagnostics()}>{(d) => <DiagnosticLine d={d} text={diagnosticWithPath(d)} />}</For>
                  </ul>
                </Show>
              </div>
            </Show>

            <Show when={view() === "form"}>
              <FormSection title="Policy">
                <Field
                  label="Name"
                  required
                  error={fieldError(placed().fields.name)}
                  help="Letters, digits, hyphens, underscores and dots. Shown with its decisions and refusals."
                >
                  <Input mono value={form().name} onValue={(v) => edit({ name: v })} />
                </Field>
                <Field
                  label="Checkpoint"
                  error={fieldError(placed().fields.checkpoint)}
                  help={CHECKPOINT_WHEN[form().checkpoint] ?? ""}
                >
                  <Select mono value={form().checkpoint} onValue={(v) => edit({ checkpoint: v })}>
                    <For each={checkpoints() ?? [{ checkpoint: form().checkpoint } as PolicyCheckpointInfo]}>
                      {(c) => <option value={c.checkpoint}>{c.checkpoint}</option>}
                    </For>
                  </Select>
                </Field>
                <Field
                  label="Mode"
                  help={
                    form().mode === "audit"
                      ? "Audit: each decision records what this policy would deny, and nothing is denied."
                      : "Enforce: a Run or Step this policy matches and a rule holds for is refused."
                  }
                >
                  <Select value={form().mode} onValue={(v) => edit({ mode: v as PolicyForm["mode"] })}>
                    <option value="audit">audit</option>
                    <option value="enforce">enforce</option>
                  </Select>
                </Field>
              </FormSection>

              <FormSection title="Applies to">
                <Show
                  when={matching()}
                  fallback={
                    <p class="pol-every" classList={{ subtle: !!managed() }}>
                      <span>{kinds().length > 0 ? "Every project, environment and trigger" : "Every project and environment"}</span>
                      <Show when={!managed()}>
                        <RowAction aria-label="Edit what it applies to" onClick={() => setMatching(true)}>
                          Edit
                        </RowAction>
                      </Show>
                    </p>
                  }
                >
                  <Field label="Projects" error={fieldError(placed().fields.projects)} help="Comma-separated; * matches any run of characters. Empty: every project.">
                    <Input mono placeholder="every project" value={form().projects} onValue={(v) => edit({ projects: v })} />
                  </Field>
                  <Field
                    label="Except projects"
                    error={fieldError(placed().fields.exceptProjects)}
                    help="Projects it never applies to, even when they match above."
                  >
                    <Input mono value={form().exceptProjects} onValue={(v) => edit({ exceptProjects: v })} />
                  </Field>
                  <Field
                    label="Environments"
                    error={fieldError(placed().fields.environments)}
                    help="Runs whose pipeline names one of these. Empty: every Run, with an Environment or without."
                  >
                    <Input mono placeholder="any" value={form().environments} onValue={(v) => edit({ environments: v })} />
                  </Field>
                  <Show when={kinds().length > 0}>
                    <div class="f">
                      <div class="f-l">
                        <span class="f-lbl">Trigger kinds</span>
                      </div>
                      <div class="pol-kinds">
                        <For each={kinds()}>
                          {(k) => (
                            <Checkbox
                              checked={form().triggerKinds.includes(k)}
                              onChecked={(on) =>
                                edit({
                                  triggerKinds: on
                                    ? [...form().triggerKinds, k]
                                    : form().triggerKinds.filter((x) => x !== k),
                                })
                              }
                              label={<span class="mono">{k}</span>}
                            />
                          )}
                        </For>
                      </div>
                      <Show
                        when={fieldError(placed().fields.triggerKinds)}
                        fallback={<p class="f-help">None checked: every trigger.</p>}
                      >
                        <p class="f-err">{fieldError(placed().fields.triggerKinds)}</p>
                      </Show>
                    </div>
                  </Show>
                </Show>
              </FormSection>

              <FormSection
                title="Rules"
                note="A rule denies when its condition holds. Its message shows with the refusal and on the Run page."
              >
                {/* Index, not For: a keystroke replaces the rule object, and For
                    would rebuild the row and its textarea, which loses focus. */}
                <Index each={form().rules}>
                  {(rule, i) => (
                    <div class="pol-rule">
                      <div class="pol-rule-h">
                        <span>Rule {i + 1}</span>
                        <Pill tone="copper">deny</Pill>
                        <Show when={form().rules.length > 1}>
                          <button
                            class="btn btn-ghost btn-sm oenv-actions"
                            type="button"
                            onClick={() => edit({ rules: form().rules.filter((_, j) => j !== i) })}
                          >
                            Remove
                          </button>
                        </Show>
                      </div>
                      <div class="f wide">
                        <div class="f-l">
                          <label class="f-lbl" for={`pol-when-${i}`}>
                            Condition
                          </label>
                          <span class="f-req" aria-hidden="true">*</span>
                        </div>
                        <CelInput
                          id={`pol-when-${i}`}
                          value={rule().when}
                          onValue={(v) => setRule(i, { when: v })}
                          schema={schema()}
                          invalid={(placed().rules.get(i)?.when ?? []).some((d) => d.severity === "error")}
                        />
                        <Show
                          when={(placed().rules.get(i)?.when ?? []).length > 0}
                          fallback={
                            <p class="f-help">
                              <Show when={readsOf(i).length > 0} fallback="A CEL expression over the checkpoint's input.">
                                Reads <span class="mono">{readsOf(i).join(", ")}</span>.
                              </Show>
                            </p>
                          }
                        >
                          <ul class="pol-diags" aria-label={`Problems with rule ${i + 1}`}>
                            <For each={placed().rules.get(i)!.when}>{(d) => <DiagnosticLine d={d} />}</For>
                          </ul>
                        </Show>
                      </div>
                      <Field label="Message" class="wide" required error={fieldError(placed().rules.get(i)?.message)}>
                        <Input value={rule().message} onValue={(v) => setRule(i, { message: v })} />
                      </Field>
                    </div>
                  )}
                </Index>
                <div>
                  <button
                    class="btn btn-ghost btn-sm"
                    type="button"
                    disabled={form().rules.length >= MAX_RULES}
                    onClick={() => edit({ rules: [...form().rules, { when: "", message: "" }] })}
                  >
                    <Icon icon="plus" size={14} /> Add rule
                  </button>
                </div>
              </FormSection>
            </Show>
          </fieldset>

          <FormSection
            title="Try it"
            note="This draft over the newest recorded decisions at its checkpoint. Nothing is enforced or recorded."
          >
            <div>
              <BusyButton
                class="btn btn-ghost btn-sm"
                type="button"
                busy={tryAction.busy()}
                busyLabel="Trying it on recent decisions…"
                disabled={!checked() || !tryBody() || hasErrors(diagnostics())}
                onClick={() => void tryAction.run()}
              >
                <Icon icon="play" size={13} /> Try it on recent decisions
              </BusyButton>
            </div>
            <Show when={replayError()}>
              <p class="error">{replayError()}</p>
            </Show>
            <Show when={replay()}>{(r) => <ReplayResult org={props.org} result={r()} />}</Show>
          </FormSection>
        </div>
      </div>

      {/* Outside the panel, which clips what it holds: it sticks to the
          bottom of the window. */}
      <Show when={showsSave()}>
        <div class="save-bar pol-save" role="region" aria-label="Save the policy">
          <div class="pol-save-b">
            <Input
              value={reason()}
              onValue={setReason}
              aria-label="Reason"
              placeholder="Reason, kept in its history"
            />
            <Show when={error()}>
              <p class="error">{error()}</p>
            </Show>
            <Show when={touched() && hasErrors(diagnostics())}>
              <p class="subtle">Fix the problems above to save.</p>
            </Show>
            <Show when={unchanged() || refusedUnchanged()}>
              <p class="subtle">{NOTHING_TO_SAVE}</p>
            </Show>
            <Show when={formDropsComments()}>
              <p class="subtle">
                Its YAML has comments, which saving from the form drops. Save from the YAML view to keep them.
              </p>
            </Show>
            <Show when={props.stored && enforced()}>
              <p class="subtle">
                <Icon icon="shield-check" size={12} /> This policy is enforced: saving a change asks for a passkey.
              </p>
            </Show>
          </div>
          <div class="save-bar-a">
            <A href={orgHref(props.org, "policies")} class="btn btn-ghost">
              Cancel
            </A>
            <BusyButton
              class="btn btn-primary"
              busy={saving()}
              busyLabel={props.stored ? "Saving…" : "Adding policy…"}
              disabled={!saving() && !canSave()}
              onClick={() => void saveAction.run()}
            >
              {props.stored ? "Save" : "Add policy"}
            </BusyButton>
          </div>
        </div>
      </Show>
    </div>
  );
}

function DiagnosticLine(props: { d: Diagnostic; text?: string }) {
  return (
    <li class={props.d.severity === "error" ? "pol-diag-error" : "pol-diag-warn"}>
      <Icon icon={props.d.severity === "error" ? "alert-triangle" : "circle-dot"} size={12} />
      <span>{props.text ?? diagnosticText(props.d)}</span>
    </li>
  );
}
