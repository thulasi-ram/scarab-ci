// One org Policy: `/orgs/<org>/settings/policies/<id>`, or `…/new` for a new
// one. Three tabs: Edit, History (`?tab=history`) and Decisions
// (`?tab=decisions`); a new Policy has the editor only.
//
// Edit holds the whole Policy: name, checkpoint, what it applies to, mode
// (audit for a new Policy), and its CEL rules. Every rule denies; its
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
// change to an enforced one asks for a passkey. Delete asks for the name to
// be typed.
// A Policy the Helm chart owns opens with its fields off, and with no Save
// and no Delete.
// A library or plugin list is edited in a form of its own; it opens here
// only with a draft from Import that turns it into CEL rules or another
// kind of list, shown in the YAML view.
//
// History lists every saved version, newest first, with who saved it, why,
// whether a passkey confirmed it, and a line diff against the version
// before. Decisions lists the newest recorded decisions this Policy's match
// selected, with its own outcome in each, linking to the Run.
//
// Both render inside the settings frame, with Policies marked in the
// sidebar. The server enforces Administer on the org for every write.
import { createEffect, createMemo, createResource, createSignal, For, Index, onCleanup, Show, type JSX } from "solid-js";
import { A, useLocation, useNavigate, useParams, useSearchParams } from "@solidjs/router";
import {
  checkPolicy,
  createPolicy,
  deletePolicy,
  getOrgPolicy,
  listOrgPolicyDecisions,
  listOrgPolicyVersions,
  listPolicyCheckpoints,
  replayPolicy,
  updatePolicy,
  type PolicyCheckResult,
  type PolicyCheckpointInfo,
  type PolicyDraft,
  type PolicyRecord,
  type PolicyReplayResult,
  type PolicyVersionRecord,
} from "../api/client";
import {
  applyCompletion,
  completionsAt,
  diagnosticText,
  fieldError,
  hasErrors,
  newPolicyForm,
  placeDiagnostics,
  policyBodyOf,
  policyEditHref,
  policyFormOf,
  policyYaml,
  replayRunHref,
  replaySummary,
  VERDICT_LABEL,
  type CheckpointSchema,
  type Completion,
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
import {
  policyDecisionRows,
  RUN_OUTCOME_LABEL,
  typedSettingHome,
  type DecisionRecordLike,
  type PolicyBody,
} from "../policies";
import { diffStat, lineDiff, type DiffLine } from "../line-diff";
import { decodeParam, orgHref } from "../settings-nav";
import { SettingsCrumbs, SettingsFrame } from "./Settings";
import { absTime, relTime } from "../fmt";
import { actorName } from "../security";
import FormSection from "../components/FormSection";
import BusyButton, { useAction } from "../components/BusyButton";
import ConfirmDestructive from "../components/ConfirmDestructive";
import Icon from "../components/Icon";
import { Checkbox, Field, Input, Select, Textarea } from "../components/Field";
import Pill from "../components/Pill";
import { ManagedPanel } from "../components/ManagedByChart";

/** The most rules a Policy holds (the server's cap). */
const MAX_RULES = 32;
/** How long the page waits after the last keystroke before checking. */
const CHECK_DELAY_MS = 400;

const CHECKPOINT_WHEN: Record<string, string> = {
  "run.create": "when a Run is created, before any Step exists",
  "step.admit": "at every launch of a Step attempt",
  "gate.resolve": "when someone approves a manual gate",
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
  const [search, setSearch] = useSearchParams();
  const tab = (): Tab =>
    props.id && (search.tab === "history" || search.tab === "decisions") ? search.tab : "edit";
  const [stored, { refetch }] = createResource(
    () => props.id,
    (id) => getOrgPolicy(props.org, id),
  );
  const title = () => (props.id ? (stored()?.name ?? props.id) : "New policy");
  // A list opens here only with a draft from Import, which changes it into
  // CEL rules or another kind of list; its own form is elsewhere.
  const location = useLocation<{ draft?: PolicyBody }>();
  const listWithoutDraft = () =>
    !!(stored()?.policy as unknown as PolicyBody | undefined)?.setting && !location.state?.draft;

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
                </>
              )}
            </Show>
          </>
        }
      />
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
                  when={typedSettingHome(props.org, stored()!.policy as unknown as PolicyBody)}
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
            <History org={props.org} id={props.id!} />
          </Show>
          <Show when={tab() === "decisions" && props.id}>
            <Decisions org={props.org} id={props.id!} />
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
  // What the last save did, shown beside the Save button.
  const [saved, setSaved] = createSignal<string | null>(null);
  const [deleting, setDeleting] = createSignal(false);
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
  // Section numbers: the YAML view puts the whole Policy in one section.
  const n = (formN: number) => (view() === "yaml" ? formN - 3 : formN);

  const managed = () => props.stored?.managed_by_chart;

  return (
    <div class="env-edit pol-edit">
      <Show when={notice()}>
        <p class="notice-ok">{notice()}</p>
      </Show>
      <Show when={managed()}>
        {(m) => (
          <ManagedPanel what="policy" managed={m()} />
        )}
      </Show>
      <div class="panel">
        <div class="panel-h">
          <span>Policy</span>
          <span class="oenv-actions">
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
          </span>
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
              <FormSection
                n={1}
                title="YAML"
                note="The whole policy as a kind: policy file. Saving from here keeps its comments."
              >
                <Field label="Policy YAML">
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
              </FormSection>
            </Show>

            <Show when={view() === "form"}>
              <FormSection n={1} title="Policy">
                <Field
                  label="Name"
                  required
                  error={fieldError(placed().fields.name)}
                  help="Letters, digits, -, _ or . Decisions and refusals show it."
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
              </FormSection>

              <FormSection n={2} title="Applies to" note="Empty lists match everything. * matches any run of characters.">
                <Field label="Projects" error={fieldError(placed().fields.projects)} help="Comma-separated. Empty: every project.">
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
                <Show when={(checkpoint()?.trigger_kinds ?? []).length > 0}>
                  <div class="f">
                    <div class="f-l">
                      <span class="f-lbl">Trigger kinds</span>
                    </div>
                    <div class="pol-kinds">
                      <For each={checkpoint()!.trigger_kinds}>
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
              </FormSection>

              <FormSection n={3} title="Mode">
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

              <FormSection
                n={4}
                title="Rules"
                note="A rule denies when its condition holds. Its message is shown with the refusal and on the Run page."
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
                      <div class="f">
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
                      <Field label="Message" required error={fieldError(placed().rules.get(i)?.message)}>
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
            n={n(5)}
            title="Try it"
            note="Runs this draft over the newest recorded decisions at its checkpoint, without enforcing or recording anything, and lists the ones whose outcome would change."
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

          <Show when={!managed()}>
            <FormSection n={n(6)} title="Save">
              <Field label="Reason" help="Recorded with this version in the history.">
                <Input value={reason()} onValue={setReason} />
              </Field>
            </FormSection>
          </Show>
        </div>
        <Show when={!managed()}>
          <div class="modal-foot">
            <Show when={saved()}>
              <p class="notice-ok" role="status">{saved()}</p>
            </Show>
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
                Its YAML has comments, which saving from the form drops. To keep them, make the change
                in the YAML view.
              </p>
            </Show>
            <Show when={props.stored && enforced()}>
              <p class="subtle">
                <Icon icon="shield-check" size={12} /> This policy is enforced: saving a change asks for a passkey.
              </p>
            </Show>
            <div class="modal-actions">
              <BusyButton
                class="btn btn-primary"
                busy={saving()}
                busyLabel={props.stored ? "Saving…" : "Adding policy…"}
                disabled={!saving() && !canSave()}
                onClick={() => void saveAction.run()}
              >
                {props.stored ? "Save" : "Add policy"}
              </BusyButton>
              <A href={orgHref(props.org, "policies")} class="btn btn-ghost">
                Cancel
              </A>
            </div>
          </div>
        </Show>
      </div>

      <Show when={!managed() && props.stored}>
        {(p) => (
          <div class="panel env-danger">
            <div class="panel-h">
              <span>Delete</span>
            </div>
            <div class="secrets-body">
              <p>
                It stops being consulted; its history stays.
                {enforced() ? " Deleting an enforced policy asks for a passkey." : ""}
              </p>
              <div>
                <button class="btn btn-danger btn-sm" onClick={() => setDeleting(true)}>
                  Delete policy
                </button>
              </div>
              <Show when={deleting()}>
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
              </Show>
            </div>
          </div>
        )}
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

/**
 * A rule's condition: a monospace textarea with field-name completion from
 * the checkpoint's input schema. Tab or Enter takes the highlighted name,
 * the arrows move it, Escape closes the list; a click takes one too.
 */
function CelInput(props: {
  id: string;
  value: string;
  onValue: (v: string) => void;
  schema: CheckpointSchema | undefined;
  invalid: boolean;
}) {
  let ta: HTMLTextAreaElement | undefined;
  const [cursor, setCursor] = createSignal<number | null>(null);
  const [active, setActive] = createSignal(0);
  const [closed, setClosed] = createSignal(false);
  const found = createMemo(() => {
    const c = cursor();
    if (!props.schema || c === null || closed()) return { from: 0, items: [] as Completion[] };
    return completionsAt(props.schema, props.value, c);
  });
  const items = () => found().items.slice(0, 8);
  const track = () => {
    setCursor(ta?.selectionStart ?? null);
    setActive(0);
  };
  const pick = (c: Completion) => {
    const at = cursor();
    if (at === null) return;
    const [text, next] = applyCompletion(props.value, found().from, at, c.label);
    props.onValue(text);
    queueMicrotask(() => {
      ta?.focus();
      ta?.setSelectionRange(next, next);
      setCursor(next);
    });
  };
  const onKey: JSX.EventHandler<HTMLTextAreaElement, KeyboardEvent> = (e) => {
    const list = items();
    if (list.length === 0) return;
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      setActive((a) => (a + (e.key === "ArrowDown" ? 1 : list.length - 1)) % list.length);
    } else if (e.key === "Tab" || e.key === "Enter") {
      e.preventDefault();
      pick(list[active()]!);
    } else if (e.key === "Escape") {
      setClosed(true);
    }
  };
  return (
    <div class="cel-input">
      <div class={`f-ctl f-area${props.invalid ? " is-err" : ""}`}>
        <textarea
          ref={ta}
          id={props.id}
          class="f-inp mono"
          rows={3}
          spellcheck={false}
          value={props.value}
          placeholder="steps.exists(s, s.deploy)"
          aria-invalid={props.invalid || undefined}
          aria-autocomplete="list"
          onInput={(e) => {
            setClosed(false);
            props.onValue(e.currentTarget.value);
            track();
          }}
          onKeyDown={onKey}
          onKeyUp={(e) => {
            if (e.key.startsWith("Arrow") && items().length > 0 && (e.key === "ArrowDown" || e.key === "ArrowUp")) return;
            if (e.key !== "Escape") track();
          }}
          onClick={track}
          onBlur={() => setCursor(null)}
        />
      </div>
      <Show when={items().length > 0}>
        <ul class="cel-complete" role="listbox" aria-label="Field names">
          <For each={items()}>
            {(c, i) => (
              <li
                role="option"
                aria-selected={i() === active()}
                classList={{ on: i() === active() }}
                // Taken on mousedown, before the textarea's blur clears the list.
                onMouseDown={(e) => {
                  e.preventDefault();
                  pick(c);
                }}
              >
                <span class="mono">{c.label}</span>
                <span class="subtle mono">{c.detail}</span>
                <Show when={c.optional}>
                  <span class="cel-opt" title="It may be absent: test it with has() first">
                    optional
                  </span>
                </Show>
                <Show when={c.doc}>
                  <span class="cel-doc">{c.doc}</span>
                </Show>
              </li>
            )}
          </For>
        </ul>
      </Show>
    </div>
  );
}

function ReplayResult(props: { org: string; result: PolicyReplayResult }) {
  return (
    <div class="pol-replay">
      <p class="subtle">{replaySummary(props.result)}</p>
      <Show when={props.result.changed.length > 0}>
        <ul class="tok-list" aria-label="Decisions that would change">
          <For each={props.result.changed}>
            {(c) => (
              <li class="tok">
                <div class="tok-head">
                  <span class="mono">{VERDICT_LABEL[c.before] ?? c.before}</span>
                  <Icon icon="chevron-right" size={12} />
                  <Pill tone={c.after === "deny" ? "danger" : "copper"}>
                    {VERDICT_LABEL[c.after] ?? c.after}
                  </Pill>
                  <Show when={c.project}>
                    <span class="mono">{c.project}</span>
                  </Show>
                  <Show when={c.step_id}>
                    <span class="mono subtle">
                      {c.step_id}
                      <Show when={c.attempt}> · try {c.attempt}</Show>
                    </span>
                  </Show>
                  <Show
                    when={replayRunHref(props.org, c)}
                    fallback={<span class="subtle">refused Run</span>}
                  >
                    {(href) => <A href={href()}>run</A>}
                  </Show>
                  <span class="subtle" title={absTime(c.at)}>
                    {relTime(c.at)}
                  </span>
                </div>
                <Show when={c.messages.length > 0}>
                  <div class="tok-facts">{c.messages.join(" · ")}</div>
                </Show>
              </li>
            )}
          </For>
        </ul>
      </Show>
    </div>
  );
}

function History(props: { org: string; id: string }) {
  const [versions] = createResource(() => listOrgPolicyVersions(props.org, props.id));
  // Newest first, each with the version before it.
  const rows = () => {
    const vs = versions() ?? [];
    return vs
      .map((v, i) => ({ v, prev: i > 0 ? vs[i - 1] : undefined }))
      .reverse();
  };
  // A version saved from YAML diffs as its text, so a comment change shows.
  const yamlOf = (v: PolicyVersionRecord) => v.yaml ?? policyYaml(v.policy as unknown as PolicyBody);
  return (
    <div class="panel">
      <div class="panel-h">
        <span>History</span>
        <Show when={(versions() ?? []).length > 0}>
          <span class="tok-count">{versions()!.length}</span>
        </Show>
      </div>
      <div class="secrets-body">
        <Show when={!versions.error} fallback={<p class="error">Could not load the history.</p>}>
          <Show when={versions()} fallback={<p class="empty">loading…</p>}>
            <ul class="tok-list" aria-label="Versions">
              <For each={rows()}>
                {({ v, prev }, i) => {
                  // `null` when the two texts are too long to compare line
                  // by line: the version is shown whole.
                  const diff = createMemo(() => lineDiff(prev ? yamlOf(prev) : "", v.deleted ? "" : yamlOf(v)));
                  const shown = (): DiffLine[] =>
                    diff() ??
                    (v.deleted ? "" : yamlOf(v)).split("\n").map((text) => ({ kind: "same" as const, text }));
                  return (
                    <li class="tok">
                      <div class="tok-head">
                        <span class="tok-name mono">version {v.version}</span>
                        <Show when={v.deleted}>
                          <Pill tone="danger">deleted</Pill>
                        </Show>
                        <Show when={v.step_up_ref}>
                          <Pill tone="copper" title={`step-up ${v.step_up_ref}`}>
                            confirmed with a passkey
                          </Pill>
                        </Show>
                        <span class="mono subtle">{actorName(v.author)}</span>
                        <span class="subtle" title={absTime(v.at)}>
                          {relTime(v.at)}
                        </span>
                      </div>
                      <Show when={v.reason}>
                        <div class="tok-facts">{v.reason}</div>
                      </Show>
                      <details class="pol-diff" open={i() === 0}>
                        <summary>
                          {prev ? `Changes from version ${prev.version}` : "The first version"}
                          <Show
                            when={diff()}
                            fallback={" · too long to compare line by line, shown whole"}
                          >
                            {(d) => (
                              <>
                                {" · "}+{diffStat(d()).added} −{diffStat(d()).removed}
                              </>
                            )}
                          </Show>
                        </summary>
                        <pre class="mono">
                          <For each={shown()}>
                            {(l) => (
                              <span class={`pol-diff-${l.kind}`}>
                                {l.kind === "add" ? "+ " : l.kind === "del" ? "- " : "  "}
                                {l.text}
                                {"\n"}
                              </span>
                            )}
                          </For>
                        </pre>
                      </details>
                    </li>
                  );
                }}
              </For>
            </ul>
          </Show>
        </Show>
      </div>
    </div>
  );
}

/** How many of the newest decisions the Decisions tab reads (the server's
 *  page size and cap). */
const DECISIONS = 200;

function Decisions(props: { org: string; id: string }) {
  const [page] = createResource(() => listOrgPolicyDecisions(props.org, DECISIONS, props.id));
  // The schema leaves a decision opaque; this reads it as `policies.ts` names it.
  const view = () =>
    policyDecisionRows(
      (page.error ? [] : (page()?.decisions ?? [])).map((d) => ({
        ...d,
        decision: d.decision as unknown as DecisionRecordLike["decision"],
      })),
      props.id,
    );
  return (
    <div class="panel">
      <div class="panel-h">
        <span>Decisions</span>
        <Show when={view().rows.length > 0}>
          <span class="tok-count">{view().rows.length}</span>
        </Show>
      </div>
      <div class="secrets-body">
        <Show when={!page.error} fallback={<p class="error">Could not load the decision log.</p>}>
          <Show when={!page.loading || page()} fallback={<p class="empty">loading…</p>}>
            <Show
              when={view().rows.length > 0}
              fallback={<p class="empty">No recorded decision this policy matched.</p>}
            >
              <ul class="tok-list" aria-label="Decisions">
                <For each={view().rows}>
                  {(d) => (
                    <li class="tok">
                      <div class="tok-head">
                        <Pill tone={d.outcome === "denied" ? "danger" : "copper"}>
                          {RUN_OUTCOME_LABEL[d.outcome]}
                        </Pill>
                        <span class="mono">{d.checkpoint}</span>
                        <Show when={d.project}>
                          <span class="mono">{d.project}</span>
                        </Show>
                        <Show when={d.step}>
                          <span class="mono subtle">
                            {d.step}
                            <Show when={d.attempt}> · try {d.attempt}</Show>
                          </span>
                        </Show>
                        <Show
                          when={replayRunHref(props.org, { project: d.project, run_id: d.runId })}
                          fallback={<span class="subtle">refused Run</span>}
                        >
                          {(href) => <A href={href()}>run</A>}
                        </Show>
                        <span class="subtle" title={absTime(d.at)}>
                          {relTime(d.at)}
                        </span>
                      </div>
                      <Show when={d.messages.length > 0}>
                        <div class="tok-facts">{d.messages.join(" · ")}</div>
                      </Show>
                    </li>
                  )}
                </For>
              </ul>
            </Show>
            <p class="subtle">
              <small>
                The newest {DECISIONS} decisions with a result for this policy, with its own outcome
                in each.
                <Show when={view().notMatched > 0}>
                  {" "}
                  {view().notMatched} {view().notMatched === 1 ? "decision" : "decisions"} its match did
                  not select {view().notMatched === 1 ? "is" : "are"} left out.
                </Show>
              </small>
            </p>
          </Show>
        </Show>
      </div>
    </div>
  );
}
