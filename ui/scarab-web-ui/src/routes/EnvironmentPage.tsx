// One org Environment's manage page,
// `/orgs/<org>/settings/environments/<name>/manage` (git-bug c11abc5).
//
// One page holds the Environment and every change to it: its display name and
// description, who approves its deploys, the baseline's other rules, the
// approval gate and eligibility in one form over three panels (one Save,
// sending only the parts that changed), the projects with an overlay or a
// privilege grant here, each project's grant (edited and saved per project in
// a dialog, so the page has one Save), the cloud identities defined for it,
// Duplicate and Delete. Withdrawing a grant and deleting the Environment each
// ask for the exact name to be typed. The addresses the read-only page and the
// edit screen had (`…/<name>` and `…/<name>/edit`) redirect here.
//
// The name cannot be changed: it is the key every pipeline's `environment:`
// uses. The display name can: headings
// show it, with the name beside it in mono. To move to another name, Duplicate
// copies the Environment, its rules, eligibility, overlays, grants and
// secrets under the new name, and lists what it did not copy.
//
// An Environment the Helm chart owns is shown the same way with every field
// off and nothing to save, grant or delete: its first panel says where to
// change it and lists the approvers that were not found. Duplicate stays.
//
// Someone who maintains the Environment without administering the org changes
// its approvers and the other rules here. The rest is off or left out for
// them, and they add a person by handle, not from a search.
//
// It renders inside the settings frame, with Environments marked in the
// sidebar. The frame shows it only to an admin of the org and to the
// Environment's maintainers; the server decides on every request.
import { createEffect, createMemo, createResource, createSignal, For, on, Show, type JSX } from "solid-js";
import { Navigate, useLocation, useNavigate, useParams, A } from "@solidjs/router";
import {
  deleteOrgEnvironment,
  deletePrivilegeGrant,
  duplicateOrgEnvironment,
  getOrgEnvironment,
  listEnvironmentProjects,
  listOrgEnvironments,
  putPrivilegeGrant,
  sendEnvironmentWrite,
  type DuplicateEnvironmentResult,
  type EnvironmentDeleteBlockers,
  type OrgEnvironment,
  type Tagged,
} from "../api/client";
import {
  isPermissive,
  rulesSummary,
  toGrantBody,
  unprotectedButOpen,
  type ImageGrantRow,
  type RulesForm,
} from "../environment-overlays";
import {
  blockerLines,
  cascadeDeleteLabel,
  copiedSummary,
  displayNameError,
  formHasApprovers,
  idleTimerWarning,
  unmatchableRefsWarning,
  requiredApprovalsError,
  type ApprovalGateForm,
  duplicateChecklist,
  environmentHref,
  environmentLabel,
  environmentsHref,
  nameBeside,
  planSave,
  runSave,
  shownName,
  toDuplicateBody,
  toEditForm,
} from "../org-environments";
import { cannotBeMet, knownApprovers, resolveEntries } from "../approvers";
import { me } from "../session";
import { administers, decodeParam, environmentAccess, orgHref, type EnvironmentAccess } from "../settings-nav";
import { SettingsCrumbs, SettingsFrame } from "./Settings";
import { absTime, relTime } from "../fmt";
import { actorName } from "../security";
import { ApproverEntries, ApproverRoster, useApproverGroups } from "../components/ApproverRule";
import FormSection from "../components/FormSection";
import BusyButton, { useAction, useBusy } from "../components/BusyButton";
import Icon from "../components/Icon";
import ConfirmDestructive from "../components/ConfirmDestructive";
import Modal, { ModalMessage } from "../components/Modal";
import { Checkbox, Field, Input, Select } from "../components/Field";
import { listedGrantTag, sameProjectName, splitList } from "../environment-overlays";
import Pill from "../components/Pill";
import { ManagedPanel, WaitingApprovers } from "../components/ManagedByChart";
import CloudIdentities from "../components/CloudIdentities";
import EnvironmentMaintainers from "../components/EnvironmentMaintainers";

/**
 * The settings frame around one Environment's page, with the org and name
 * from the route, decoded. The page is built again for each org and name:
 * what it loads and edits belongs to the ones it was built with.
 */
function EnvironmentFrame(props: { children: (org: string, name: string) => JSX.Element }) {
  const params = useParams<{ org: string; env: string }>();
  const org = () => decodeParam(params.org);
  const name = () => decodeParam(params.env);
  const key = createMemo(() => JSON.stringify([org(), name()]));
  return (
    <SettingsFrame kind="org" org={org()} section="environments" env={name()}>
      {/* The child keeps its parameter: Show calls a child function only
          when it takes one. */}
      <Show when={key()} keyed>
        {(_key) => props.children(org(), name())}
      </Show>
    </SettingsFrame>
  );
}

/** `…/environments/:env` and `…/:env/edit`, the addresses of the former
 *  read-only page and edit screen: the manage page, query and hash kept. */
export function EnvironmentRedirect() {
  const params = useParams<{ org: string; env: string }>();
  const location = useLocation();
  return (
    <Navigate
      href={`${environmentHref(decodeParam(params.org), decodeParam(params.env))}${location.search}${location.hash}`}
    />
  );
}

/** The Environment by name (`GET …/environments/{env}`). `undefined` while
 *  loading; `null` when there is none of that name. */
function useEnvironment(org: string, name: string) {
  const [env, { refetch, mutate }] = createResource(() => getOrgEnvironment(org, name));
  return [env, refetch, mutate] as const;
}

/** The trail at the top of the settings main column. It shows the display
 *  name once the Environment has loaded, and the name pipelines use beside
 *  the org below it. */
function Head(props: { org: string; name: string; env?: OrgEnvironment | null }) {
  const record = () => ({ name: props.name, display_name: props.env?.display_name });
  return (
    <SettingsCrumbs
      trail={[
        { label: "Environments", href: environmentsHref(props.org) },
        { label: shownName(record()), mono: nameBeside(record()) === null },
      ]}
      sub={
        <>
          <span class="mono">{props.org}</span>
          <Show when={nameBeside(record())}>
            {(name) => (
              <>
                {" · "}
                <span class="mono" title="The name pipelines use">
                  {name()}
                </span>
              </>
            )}
          </Show>{" "}
          · manage an environment
        </>
      }
    />
  );
}

/** Load errors, loading and not-found, around `children`. Signing in and
 *  administering the org are the frame's to check. */
function Guard(props: {
  org: string;
  name: string;
  env: Tagged<OrgEnvironment> | null | undefined;
  loading: boolean;
  error: unknown;
  children: (env: Tagged<OrgEnvironment>) => JSX.Element;
}) {
  return (
    <Show when={!props.error} fallback={<p class="error">Could not load this environment.</p>}>
      <Show when={!props.loading || props.env} fallback={<p class="empty">loading…</p>}>
        {/* Keyed: another Environment (or a reload) renders afresh, so
            the edit form starts from what is stored. */}
        <Show
          when={props.env}
          keyed
          fallback={
            <p class="empty">
              There is no environment named <b class="mono">{props.name}</b> in {props.org}.{" "}
              <A href={environmentsHref(props.org)}>All environments</A>
            </p>
          }
        >
          {(env) => props.children(env)}
        </Show>
      </Show>
    </Show>
  );
}

// ── Manage ───────────────────────────────────────────────────────────────────

/** `/orgs/:org/settings/environments/:env/manage` — the Environment and every
 *  change to it. */
export function EnvironmentManage() {
  return <EnvironmentFrame>{(org, name) => <Manage org={org} name={name} />}</EnvironmentFrame>;
}

function Manage(props: { org: string; name: string }) {
  const [env, refetch, mutate] = useEnvironment(props.org, props.name);
  const [notice, setNotice] = createSignal<string | null>(null);
  const [duplicating, setDuplicating] = createSignal(false);
  const [grantsEpoch, setGrantsEpoch] = createSignal(0);
  const admin = () => administers(me(), props.org);
  return (
    <>
      <Head org={props.org} name={props.name} env={env()} />
      <Show when={notice()}>
        <p class="notice-ok">{notice()}</p>
      </Show>
      <Guard org={props.org} name={props.name} env={env()} loading={env.loading} error={env.error}>
        {(e) => (
          <div class="env-edit">
            <Show
              when={admin()}
              fallback={
                <p class="subtle">
                  You maintain this environment: you change who approves and the other rules. An org admin
                  changes the rest. An approver also needs Write on the project a run belongs to, so naming
                  yourself is not enough where you only read.
                </p>
              }
            >
              <div class="run-toolbar">
                <button class="btn btn-ghost btn-sm" onClick={() => setDuplicating(true)}>
                  <Icon icon="copy" size={14} /> Duplicate
                </button>
              </div>
            </Show>
            <Show when={duplicating()}>
              <DuplicateDialog org={props.org} env={e} onClose={() => setDuplicating(false)} />
            </Show>
            <Show when={e.managed_by_chart}>
              {(m) => (
                <ManagedPanel what="environment" managed={m()}>
                  <WaitingApprovers
                    org={props.org}
                    env={e.name}
                    waiting={m().waiting ?? []}
                    onSettled={() => void refetch()}
                  />
                </ManagedPanel>
              )}
            </Show>
            <Show when={unprotectedButOpen(e)}>
              <p class="tok-warn env-warn" role="status">
                <Icon icon="alert-triangle" size={14} /> Projects may deploy here and no baseline rule
                protects it: only each project's own overlay does.
                {e.managed_by_chart ? "" : " Set a baseline below."}
              </p>
            </Show>
            <EditForm
              org={props.org}
              env={e}
              access={environmentAccess(me(), props.org, e.name, !!e.managed_by_chart)}
              onEdited={() => setNotice(null)}
              // Read again, so the form and its tag are what is stored now:
              // a part of a Save, or another admin, may have changed it since
              // the page read it. The new record renders the page afresh.
              onDiscard={async () => {
                mutate(await getOrgEnvironment(props.org, props.name));
              }}
              onSaved={() => {
                setNotice(`${shownName(e)} is saved.`);
                void refetch();
              }}
            />
            <Show when={admin()}>
              <GrantsSection
                org={props.org}
                env={e.name}
                readOnly={!!e.managed_by_chart}
                epoch={grantsEpoch()}
                onChanged={() => setGrantsEpoch((n) => n + 1)}
              />
            </Show>
            <IdentitiesSection org={props.org} env={e.name} />
            <Show when={admin() && !e.managed_by_chart}>
              <EnvironmentMaintainers org={props.org} env={e.name} />
              <DeleteSection org={props.org} name={e.name} />
            </Show>
          </div>
        )}
      </Guard>
    </>
  );
}

/** The cloud identities defined for this Environment, the org's and each
 *  project's, on an Environment the chart owns too: the chart does not own
 *  them. Who sees them is decided here and nowhere else in the UI: an org
 *  admin, as only one may define them; someone who maintains the Environment
 *  reads who can. */
function IdentitiesSection(props: { org: string; env: string }) {
  return (
    <Show
      when={administers(me(), props.org)}
      fallback={
        <div class="panel">
          <div class="panel-h"><span>Cloud identities</span></div>
          <div class="secrets-body">
            <p class="empty">An org admin sees and defines the cloud identities of this environment.</p>
          </div>
        </div>
      }
    >
      <CloudIdentities org={props.org} environment={props.env} />
    </Show>
  );
}

/** The projects with an overlay or a privilege grant here, each with its
 *  grant and withdraw actions. */
function ProjectsPanel(props: {
  org: string;
  env: string;
  epoch: number;
  /** A control at the right of the panel's heading. */
  head?: JSX.Element;
  /** A line above the list: a load failure. */
  note?: JSX.Element;
  actions: (p: { project: string; hasGrant: boolean }) => JSX.Element;
}) {
  const [projects] = createResource(
    () => ({ org: props.org, env: props.env, epoch: props.epoch }),
    (k) => listEnvironmentProjects(k.org, k.env),
  );
  return (
    <div class="panel">
      <div class="panel-h">
        <span>Project overlays and grants</span>
        {props.head}
      </div>
      <div class="secrets-body">
        {props.note}
        <Show when={!projects.loading || projects()} fallback={<p class="empty">loading…</p>}>
          <Show when={!projects.error} fallback={<p class="error">Could not load the projects.</p>}>
            <Show
              when={(projects() ?? []).length > 0}
              fallback={<p class="empty">No project has an overlay or privileges here.</p>}
            >
              <ul class="tok-list" aria-label="Project overlays and grants">
                <For each={projects()}>
                  {(p) => (
                    <li class="tok">
                      <div class="tok-head">
                        <span class="tok-name mono">{p.project}</span>
                        <Show when={!p.eligible}>
                          <Pill tone="copper">not eligible</Pill>
                        </Show>
                        <span class="oenv-actions">
                          {props.actions({ project: p.project, hasGrant: !!p.privilege_grant })}
                        </span>
                      </div>
                      <div class="tok-facts">
                        <span title="The project's own overlay, which can only tighten the baseline">
                          <Icon icon="shield-check" size={12} />
                          {p.overlay ? rulesSummary(p.overlay) : "no overlay"}
                        </span>
                        <Show when={p.privilege_grant}>
                          {(g) => (
                            <span class="mono">
                              <Icon icon="key-round" size={12} />
                              {g().privileged_images.map((i) => i.image_digest.slice(0, 19)).join(", ") ||
                                "no images"}
                              {g().permit_k8s_overlay ? " · raw k8s_overlay" : ""}
                            </span>
                          )}
                        </Show>
                      </div>
                    </li>
                  )}
                </For>
              </ul>
            </Show>
          </Show>
        </Show>
      </div>
    </div>
  );
}

/** The Environment's details as one form: display name, description,
 *  baseline, approval gate and eligibility. Save sends only the parts that
 *  changed; Discard changes reads the Environment again and builds the form
 *  from what is stored. */
function EditForm(props: {
  org: string;
  env: Tagged<OrgEnvironment>;
  /** `rules`: the approvers and the other rules alone; the rest is shown. */
  access: EnvironmentAccess;
  onSaved: () => void;
  onDiscard: () => Promise<void>;
  /** Any change to the form: a "saved" notice no longer describes it. */
  onEdited: () => void;
}) {
  const initial = toEditForm(props.env);
  const [displayName, setDisplayName] = createSignal(initial.displayName);
  const [description, setDescription] = createSignal(initial.description);
  const [baseline, setBaseline] = createSignal<RulesForm>(initial.baseline);
  const [gate, setGate] = createSignal<ApprovalGateForm>(initial.gate);
  const [allProjects, setAllProjects] = createSignal(initial.allProjects);
  const [patterns, setPatterns] = createSignal(initial.patterns);
  const [problem, setProblem] = createSignal<string | null>(null);
  // The tag of the record the form was read from, moved on by each part a
  // Save stores: a retry after a part failed is sent with the latest one.
  const [tag, setTag] = createSignal(props.env.etag);
  const setRule = (patch: Partial<RulesForm>) => setBaseline((b) => ({ ...b, ...patch }));
  const setGateField = (patch: Partial<ApprovalGateForm>) => setGate((g) => ({ ...g, ...patch }));
  const hasApprovers = () => formHasApprovers(baseline());
  // Who the list stands for: by the names the Environment came with, and for
  // a group by its members now.
  const groups = useApproverGroups(() => props.org);
  const known = knownApprovers(props.env.protection.approvers, props.env.approver_details);
  const refs = () => splitList(baseline().approvers);
  const entries = createMemo(() => resolveEntries(refs(), known, groups.named()));
  const requiredProblem = () => requiredApprovalsError(gate().requiredApprovals, refs());
  const requiredCount = () => (gate().requiredApprovals.trim() === "" ? null : Number(gate().requiredApprovals));

  const plan = () =>
    planSave(props.env, {
      displayName: displayName(),
      description: description(),
      baseline: baseline(),
      gate: gate(),
      allProjects: allProjects(),
      patterns: patterns(),
    });
  const pending = () => (plan().writes?.length ?? 0) > 0;
  createEffect(
    on([displayName, description, baseline, gate, allProjects, patterns], () => props.onEdited(), { defer: true }),
  );

  const saveAction = useAction(async (writes: NonNullable<ReturnType<typeof plan>["writes"]>) => {
    setProblem(null);
    const refusal = await runSave(writes, {
      // A Save from a form read before another admin's change is refused,
      // not applied over it.
      etag: tag(),
      saved: setTag,
      // Re-read first: the details write would recreate an
      // Environment another admin deleted since this page loaded.
      stillThere: async () => (await getOrgEnvironment(props.org, props.env.name)) !== null,
      send: (w, etag) => sendEnvironmentWrite(props.org, props.env.name, w, etag),
    });
    if (refusal !== null) {
      setProblem(refusal);
      return;
    }
    props.onSaved();
  });
  const saving = saveAction.busy;
  const discardAction = useAction(() => props.onDiscard());
  const discarding = discardAction.busy;
  const error = () => problem() ?? saveAction.failure() ?? discardAction.failure();
  const save = () => {
    const writes = plan().writes;
    if (writes && writes.length > 0) void saveAction.run(writes);
  };

  const readOnly = props.access === "none";
  const rulesOnly = props.access === "rules";
  return (
    <fieldset class="as-is" disabled={readOnly}>
      <div class="panel">
        <div class="panel-h">
          <span>Environment</span>
          <span class="oenv-actions">
            <Show when={isPermissive(props.env.protection)}>
              <Pill tone="copper" title="No org-wide rule protects this place yet, only each project's own overlay">
                permissive baseline
              </Pill>
            </Show>
            <span class="subtle" title={absTime(props.env.updated_at)}>
              changed by <span class="mono">{actorName(props.env.updated_by)}</span> · {relTime(props.env.updated_at)}
            </span>
          </span>
        </div>
        <div class="secrets-body token-form">
          <FormSection n={1} title="Name">
            <Input mono readOnly aria-label="name" value={props.env.name} onValue={() => {}} />
            <p class="f-help">
              The name pipelines put in <span class="mono">environment:</span>. It cannot be
              changed: to use another name, duplicate this environment and change the pipelines.
            </p>
          </FormSection>

          <FormSection n={2} title="Display name">
            <Field
              id="env-display-name"
              label="Display name"
              help="What lists and headings show, with the name beside it. Blank shows the name."
              error={displayNameError(displayName())}
            >
              <Input placeholder={props.env.name} disabled={rulesOnly} value={displayName()} onValue={setDisplayName} />
            </Field>
          </FormSection>

          <FormSection n={3} title="Description">
            <Input
              id="env-description"
              aria-label="description"
              disabled={rulesOnly}
              placeholder={readOnly || rulesOnly ? "" : "what lands here, who runs it"}
              value={description()}
              onValue={setDescription}
            />
          </FormSection>
        </div>
      </div>

      <div class="panel">
        <div class="panel-h">
          <span>Who approves</span>
        </div>
        <div class="appr-split">
          <div class="appr-rule">
            <Field
              id="env-required-approvals"
              label="Required approvals"
              error={requiredProblem()}
              help={
                hasApprovers()
                  ? "Blank: every entry must approve, one person for a group. A project's own approvers are each required as well."
                  : "Add an approver first."
              }
            >
              <div class="appr-need">
                <Input
                  mono
                  inputmode="numeric"
                  class="appr-num"
                  placeholder="all"
                  disabled={!hasApprovers()}
                  value={gate().requiredApprovals}
                  onValue={(v) => setGateField({ requiredApprovals: v })}
                />
                <span class="person-name">of these people must approve</span>
              </div>
            </Field>
            <ApproverEntries
              org={props.org}
              entries={entries()}
              groups={groups}
              none="No approvers yet."
              readOnly={readOnly}
              byHandle={rulesOnly}
              onRefs={(refs) => setRule({ approvers: refs.join(", ") })}
            />
          </div>
          <div class="appr-now">
            <ApproverRoster entries={entries()} />
            <Show when={!readOnly && requiredProblem() === null && cannotBeMet(requiredCount(), entries())}>
              {(why) => (
                <p class="tok-warn env-warn" role="status">
                  <Icon icon="alert-triangle" size={14} />
                  <span>
                    {why()} <A href={orgHref(props.org, "groups")}>Groups</A>
                  </span>
                </p>
              )}
            </Show>
          </div>
        </div>
      </div>

      <div class="panel">
        <div class="panel-h">
          <span>Other rules and projects</span>
        </div>
        <div class="secrets-body token-form">
          <FormSection n={1} title="Baseline" note="Every project's deploys here obey these rules and the approvers above. A project can add to them for itself, never loosen them.">
            <Field
              id="env-refs"
              label="Allowed refs"
              help={
                <>
                  Full refs, comma-separated, e.g. <span class="mono">refs/heads/main</span>,{" "}
                  <span class="mono">refs/tags/*</span>.
                </>
              }
            >
              <Input
                mono
                placeholder="blank allows any ref"
                value={baseline().allowedRefs}
                onValue={(v) => setRule({ allowedRefs: v })}
              />
            </Field>
            <Show when={unmatchableRefsWarning(baseline().allowedRefs)}>
              {(w) => (
                <p class="tok-warn env-warn" role="status">
                  <Icon icon="alert-triangle" size={14} /> {w()}
                </p>
              )}
            </Show>
            <Field
              id="env-wait"
              label="Wait timer"
              help={
                hasApprovers()
                  ? "A minimum wait on the approval gate, counted from when the gate is reached. Approvals given early count when it runs out."
                  : "Needs approvers: the timer waits on the approval gate, which only an environment with approvers has."
              }
            >
              <Input
                mono
                inputmode="numeric"
                suffix="seconds"
                disabled={!hasApprovers()}
                value={hasApprovers() ? baseline().waitTimerS : "0"}
                onValue={(v) => setRule({ waitTimerS: v })}
              />
            </Field>
            <Show when={idleTimerWarning(props.env.protection)}>
              {(w) => (
                <p class="tok-warn env-warn" role="status">
                  <Icon icon="alert-triangle" size={14} /> {w()} Saving the baseline without approvers
                  sets it to 0.
                </p>
              )}
            </Show>
            <Checkbox
              checked={baseline().requireReason}
              onChecked={(v) => setRule({ requireReason: v })}
              label="Require a reason"
              help="Manual and API dispatches must give one."
            />
          </FormSection>

          <FormSection
            n={2}
            title="Approval gate"
            note="A manual gate with a step after it that uses this environment's authority: its secrets, a privilege grant, a k8s_overlay, a write forge token or the deploy mark. Only these gates need the approvers. They apply once the environment has approvers."
          >
            <Field
              id="env-missing-gate"
              label="When a pipeline has no approval gate"
              help={
                gate().missingGateMode === "add"
                  ? "Scarab adds one manual gate to the run, in front of the first steps that use this environment."
                  : "The run is refused, naming the steps and the YAML to add."
              }
            >
              <Select
                value={gate().missingGateMode}
                onValue={(v) => setGateField({ missingGateMode: v === "refuse" ? "refuse" : "add" })}
              >
                <option value="add">Add an approval gate</option>
                <option value="refuse">Refuse the run</option>
              </Select>
            </Field>
            <Field
              id="env-added-expiry"
              label="Added gate expiry"
              help={
                gate().addedGateExpiryS.trim()
                  ? "The gate Scarab adds fails if no one approves it in this time. A gate the pipeline wrote keeps its own expiry."
                  : "Blank: the added gate waits until someone approves or rejects it."
              }
            >
              <Input
                mono
                inputmode="numeric"
                suffix="seconds"
                placeholder="no expiry"
                value={gate().addedGateExpiryS}
                onValue={(v) => setGateField({ addedGateExpiryS: v })}
              />
            </Field>
            <Field
              id="env-max-age"
              label="Maximum approval age"
              help="A step that uses this environment is refused at launch once its approval gate released longer ago than this. Blank: 24 hours (86400)."
            >
              <Input
                mono
                inputmode="numeric"
                suffix="seconds"
                placeholder="86400"
                value={gate().maxApprovalAgeS}
                onValue={(v) => setGateField({ maxApprovalAgeS: v })}
              />
            </Field>
            <Field
              id="env-replace-waiting"
              label="Newer runs in a replace-waiting group"
              help={
                gate().replaceWaitingRuns === "allow"
                  ? "A newer run cancels older runs of its concurrency group that are queued or waiting for approval and have not started deploying, when both pipelines set policy: replace-waiting."
                  : "Runs of this environment are never cancelled by a newer run: the newer run waits its turn."
              }
            >
              <Select
                value={gate().replaceWaitingRuns}
                onValue={(v) => setGateField({ replaceWaitingRuns: v === "refuse" ? "refuse" : "allow" })}
              >
                <option value="allow">Replace runs that have not started deploying</option>
                <option value="refuse">Wait their turn</option>
              </Select>
            </Field>
          </FormSection>

          <FormSection n={3} title={`Projects that may use ${shownName(props.env)}`}>
            <Checkbox
              checked={allProjects()}
              onChecked={setAllProjects}
              disabled={rulesOnly}
              label={`Every project in ${props.org}`}
            />
            <Show when={!allProjects()}>
              <Field
                id="env-projects"
                label="Projects"
                help={
                  <>
                    Project (repository) names, case ignored; <span class="mono">*</span> matches
                    anything. Empty admits no project: a pipeline naming {props.env.name} is
                    refused.
                  </>
                }
              >
                <Input mono disabled={rulesOnly} placeholder="payments, team-a-*" value={patterns()} onValue={setPatterns} />
              </Field>
            </Show>
            <p class="f-help">
              Takes effect for the next run, the next gate approval and the next step that would
              receive this environment's secrets.
            </p>
          </FormSection>
        </div>
        <Show when={!readOnly}>
          <div class="modal-foot">
            <Show when={plan().error}>
              <p class="error">{plan().error}</p>
            </Show>
            <Show when={error()}>
              <p class="error">{error()}</p>
            </Show>
            <div class="modal-actions">
              <BusyButton
                class="btn btn-primary"
                busy={saving()}
                busyLabel="Saving…"
                disabled={!!plan().error || !pending() || discarding()}
                onClick={save}
              >
                Save
              </BusyButton>
              <BusyButton
                class="btn btn-ghost"
                busy={discarding()}
                busyLabel="Reading…"
                disabled={!pending() || saving()}
                onClick={() => void discardAction.run()}
              >
                Discard changes
              </BusyButton>
            </div>
          </div>
        </Show>
      </div>
    </fieldset>
  );
}

/** A button that asks for `name` typed exactly, in a dialog, before `run`. */
function TypedConfirm(props: {
  name: string;
  /** What the opening button says. */
  label: string;
  /** The dialog's question. */
  title: string;
  /** One line: what happens as a result. */
  purpose: string;
  /** What the confirming button says. */
  confirm: string;
  /** What it says while it runs. */
  confirming: string;
  run: () => Promise<void>;
}) {
  const [open, setOpen] = createSignal(false);
  return (
    <>
      <button class="btn btn-danger btn-sm" onClick={() => setOpen(true)}>
        {props.label}
      </button>
      <Show when={open()}>
        <ConfirmDestructive
          title={props.title}
          purpose={props.purpose}
          name={props.name}
          confirmLabel={props.confirm}
          busyLabel={props.confirming}
          onConfirm={props.run}
          onClose={() => setOpen(false)}
        />
      </Show>
    </>
  );
}

/** Per-project privilege grants: image digests and raw k8s_overlay, given to
 *  one project at a time, never to the Environment as a whole. The page lists
 *  them read-only; Grant privileges, or a project's edit grant, opens a dialog
 *  that saves that one project's grant. Withdrawing asks for the project's
 *  name. */
function GrantsSection(props: {
  org: string;
  env: string;
  /** The Helm chart owns the grants with the Environment: none is changed here. */
  readOnly: boolean;
  epoch: number;
  onChanged: () => void;
}) {
  // The dialog's starting point: a new grant (no project yet), or the grant
  // a project holds now, read when its edit grant was clicked.
  const [editing, setEditing] = createSignal<GrantDraft | null>(null);
  const [loadError, setLoadError] = createSignal<string | null>(null);

  /** Open the dialog, clearing an earlier load failure. */
  const open = (draft: GrantDraft) => {
    setLoadError(null);
    setEditing(draft);
  };
  /** Read a project's current grant, then open the dialog on it. A read that
   *  returns after a later one started, or after a dialog opened meanwhile,
   *  is dropped, so it never replaces a dialog someone is typing in. */
  const loading = useBusy();
  let latest = 0;
  const edit = (name: string) => {
    const ticket = ++latest;
    void loading.run(name, async () => {
      setLoadError(null);
      try {
        const listed = (await listEnvironmentProjects(props.org, props.env)).find((p) =>
          sameProjectName(p.project, name),
        );
        if (ticket !== latest || editing()) return;
        const grant = listed?.privilege_grant;
        open({
          project: name,
          tag: listedGrantTag(listed),
          permitOverlay: grant?.permit_k8s_overlay ?? false,
          rows:
            grant && grant.privileged_images.length > 0
              ? grant.privileged_images.map((g) => ({
                  digest: g.image_digest,
                  privileged: g.privileged ?? false,
                  capabilities: (g.capabilities ?? []).join(", "),
                }))
              : [blankGrantRow()],
        });
      } catch (e) {
        if (ticket !== latest || editing()) return;
        setLoadError(e instanceof Error ? e.message : `Could not load ${name}'s grant.`);
      }
    });
  };

  return (
    <>
      <ProjectsPanel
        org={props.org}
        env={props.env}
        epoch={props.epoch}
        head={
          <Show when={!props.readOnly}>
            <button
              class="btn btn-ghost btn-sm"
              onClick={() => {
                // A read still in flight for a row is now stale.
                latest++;
                open({ project: null, tag: null, permitOverlay: false, rows: [blankGrantRow()] });
              }}
            >
              <Icon icon="plus" size={14} /> Grant privileges
            </button>
          </Show>
        }
        note={
          <Show when={loadError()}>
            <p class="error">{loadError()}</p>
          </Show>
        }
        actions={(p) => (
          <Show when={!props.readOnly}>
            <BusyButton
              class="btn btn-ghost btn-sm"
              busy={loading.busy(p.project)}
              busyLabel="loading…"
              onClick={() => edit(p.project)}
            >
              {p.hasGrant ? "edit grant" : "grant"}
            </BusyButton>
            <Show when={p.hasGrant}>
              <TypedConfirm
                name={p.project}
                label="withdraw"
                title={`Withdraw ${p.project}'s privilege grant on ${props.env}?`}
                purpose={`${p.project}'s steps here can no longer use the privileges it gave.`}
                confirm="Withdraw grant"
                confirming="Withdrawing grant…"
                run={async () => {
                  await deletePrivilegeGrant(props.org, props.env, p.project);
                  props.onChanged();
                }}
              />
            </Show>
          </Show>
        )}
      />
      <Show when={editing()} keyed>
        {(draft) => (
          <GrantDialog
            org={props.org}
            env={props.env}
            draft={draft}
            onClose={() => setEditing(null)}
            onSaved={() => {
              setEditing(null);
              props.onChanged();
            }}
          />
        )}
      </Show>
    </>
  );
}

/** What the grant dialog opens with. `project` is null for a new grant, whose
 *  project is typed in the dialog; `tag` is the stored grant's tag, or null
 *  when the project holds none. */
type GrantDraft = {
  project: string | null;
  tag: string | null | undefined;
  permitOverlay: boolean;
  rows: ImageGrantRow[];
};

const blankGrantRow = (): ImageGrantRow => ({ digest: "", privileged: false, capabilities: "" });

/** One project's privilege grant, in a dialog. Saving replaces the project's
 *  whole grant. A grant opened from a project's row replaces only the grant it
 *  was read with (its tag); a new grant creates only, so it never replaces a
 *  grant its author did not see. */
function GrantDialog(props: {
  org: string;
  env: string;
  draft: GrantDraft;
  onClose: () => void;
  onSaved: () => void;
}) {
  const fixed = props.draft.project;
  const [project, setProject] = createSignal(fixed ?? "");
  const [rows, setRows] = createSignal<ImageGrantRow[]>(props.draft.rows);
  const [permitOverlay, setPermitOverlay] = createSignal(props.draft.permitOverlay);
  const [error, setError] = createSignal<string | null>(null);
  const built = () => toGrantBody(rows(), permitOverlay());
  const problem = () => (project().trim() ? (built().error ?? null) : "Name a project.");
  const setRow = (i: number, patch: Partial<ImageGrantRow>) =>
    setRows((rs) => rs.map((r, j) => (j === i ? { ...r, ...patch } : r)));

  const saveAction = useAction(async (body: NonNullable<ReturnType<typeof built>["body"]>) => {
    setError(null);
    try {
      await putPrivilegeGrant(props.org, props.env, project().trim(), body, fixed !== null ? props.draft.tag : null);
      props.onSaved();
    } catch (e) {
      setError(e instanceof Error ? e.message : "Could not save the grant.");
    }
  });
  const saving = saveAction.busy;
  const save = () => {
    const body = built().body;
    if (body && !problem()) void saveAction.run(body);
  };

  return (
    <Modal
      eyebrow={`${props.org} · ${props.env}`}
      title={fixed !== null ? `Privileges for ${fixed}` : "Grant privileges"}
      purpose="Image digests and a raw k8s_overlay this project's steps may use here. Saving replaces the project's whole grant."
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
            busyLabel="Saving grant…"
            disabled={!!problem()}
            onClick={save}
          >
            Save grant
          </BusyButton>
        </>
      }
    >
      <Field id="env-grant-project" label="Project">
        <Input
          mono
          autofocus={fixed === null}
          readOnly={fixed !== null}
          placeholder="project (repository) name"
          value={project()}
          onValue={setProject}
        />
      </Field>
      <div class="f">
        <div class="f-l">
          <span class="f-lbl">Image digests</span>
        </div>
        <div class="oenv-rows">
          <For each={rows()}>
            {(row, i) => (
              <div class="oenv-row env-grant-row">
                <Input
                  mono
                  aria-label="image digest"
                  placeholder="sha256:…"
                  value={row.digest}
                  onValue={(v) => setRow(i(), { digest: v })}
                />
                <Input
                  mono
                  aria-label="capabilities"
                  placeholder="capabilities (NET_ADMIN, …)"
                  value={row.capabilities}
                  onValue={(v) => setRow(i(), { capabilities: v })}
                />
                <span title="May run as a privileged container">
                  <Checkbox
                    checked={row.privileged}
                    onChecked={(v) => setRow(i(), { privileged: v })}
                    label="privileged"
                  />
                </span>
                <button
                  class="btn btn-ghost btn-sm"
                  type="button"
                  title="Remove this image"
                  aria-label="Remove this image"
                  onClick={() => setRows((rs) => rs.filter((_, j) => j !== i()))}
                >
                  <Icon icon="x" size={12} />
                </button>
              </div>
            )}
          </For>
          <div>
            <button class="btn btn-ghost btn-sm" type="button" onClick={() => setRows((rs) => [...rs, blankGrantRow()])}>
              <Icon icon="plus" size={12} /> add image
            </button>
          </div>
        </div>
        <p class="f-help">
          A step may use a granted privilege only with an image pinned to one of these digests (
          <span class="mono">repo@sha256:…</span>).
        </p>
      </div>
      <Checkbox
        checked={permitOverlay()}
        onChecked={setPermitOverlay}
        label="This project's steps here may set a raw k8s_overlay"
      />
      <Show when={problem() && project().trim()}>
        <p class="error">{problem()}</p>
      </Show>
    </Modal>
  );
}

/** Delete the Environment, after its name is typed. A plain delete is refused
 *  while overlays, grants, secrets or cloud identities are held in it; the dialog then
 *  lists them and its button deletes them with the Environment. */
function DeleteSection(props: { org: string; name: string }) {
  const nav = useNavigate();
  const [open, setOpen] = createSignal(false);
  const [blockers, setBlockers] = createSignal<EnvironmentDeleteBlockers | null>(null);
  const close = () => {
    setOpen(false);
    setBlockers(null);
  };
  const purpose = () =>
    `Pipelines naming ${props.name} are refused until an environment of that name exists again.`;
  const run = async () => {
    const known = blockers();
    const refused = await deleteOrgEnvironment(props.org, props.name, known !== null);
    if (refused !== null) {
      setBlockers(refused);
      // Keeps the dialog open: the button now names what it deletes too.
      throw new Error(
        "Overlays, grants, secrets or cloud identities are still held here. Delete them with the environment, or remove them first.",
      );
    }
    nav(environmentsHref(props.org));
  };
  return (
    <div class="panel env-danger">
      <div class="panel-h">
        <span>Delete</span>
      </div>
      <div class="secrets-body">
        <p>{purpose()}</p>
        <div>
          <button class="btn btn-danger btn-sm" onClick={() => setOpen(true)}>
            Delete environment
          </button>
          <Show when={open()}>
            <ConfirmDestructive
              title={`Delete ${props.name}?`}
              purpose={purpose()}
              name={props.name}
              confirmLabel={blockers() ? cascadeDeleteLabel(blockers()!) : "Delete environment"}
              busyLabel="Deleting…"
              onConfirm={run}
              onClose={close}
            >
              {blockers() && (
                <>
                  <p>These go with it, and cannot be brought back:</p>
                  <ul>
                    <For each={blockerLines(blockers()!)}>{(line) => <li>{line}</li>}</For>
                  </ul>
                </>
              )}
            </ConfirmDestructive>
          </Show>
        </div>
      </div>
    </div>
  );
}

// ── Duplicate ────────────────────────────────────────────────────────────────

/** Copy the Environment under a new name, then show what was copied and the
 *  checklist of what was not. Asks for a step-up: it copies secrets and the
 *  projects that may use it. */
function DuplicateDialog(props: { org: string; env: OrgEnvironment; onClose: () => void }) {
  const nav = useNavigate();
  const [taken] = createResource(
    () => props.org,
    (org) => listOrgEnvironments(org).then((es) => (es ?? []).map((e) => e.name)).catch(() => []),
  );
  const [name, setName] = createSignal("");
  const [displayName, setDisplayName] = createSignal("");
  const [result, setResult] = createSignal<DuplicateEnvironmentResult | null>(null);
  const built = () => toDuplicateBody(name(), displayName(), taken() ?? []);
  const defaultShown = () => `${shownName(props.env)} (copy)`;

  const duplicate = useAction(async (body: NonNullable<ReturnType<typeof built>["body"]>) => {
    setResult(await duplicateOrgEnvironment(props.org, props.env.name, body));
  });
  const saving = duplicate.busy;
  const error = duplicate.failure;
  const save = () => {
    const body = built().body;
    if (body) void duplicate.run(body);
  };

  return (
    <Show
      when={result()}
      fallback={
        <Modal
          eyebrow={`${props.org} · environments`}
          title={`Duplicate ${environmentLabel(props.env)}`}
          purpose="A new environment with this one's baseline, eligibility, project overlays, privilege grants and secrets. This one is not changed."
          busy={saving()}
          onClose={props.onClose}
          after={{
            label: "After duplicating",
            value: "Pipelines still deploy into the old name until their environment: is changed.",
          }}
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
                busyLabel="Duplicating…"
                disabled={!!built().error}
                onClick={save}
              >
                Duplicate
              </BusyButton>
            </>
          }
        >
          <Field
            id="dup-env-name"
            label="New name"
            required
            help="Exactly the name pipelines will use; case matters. It cannot be changed later."
            error={name() ? (built().error ?? null) : null}
          >
            <Input mono autofocus placeholder="prod-eu" value={name()} onValue={setName} />
          </Field>
          <Field
            id="dup-env-display-name"
            label="Display name"
            help={`Blank shows "${defaultShown()}".`}
            error={displayNameError(displayName())}
          >
            <Input placeholder={defaultShown()} value={displayName()} onValue={setDisplayName} />
          </Field>
        </Modal>
      }
    >
      {(r) => <DuplicateResult org={props.org} old={props.env.name} result={r()} onClose={props.onClose} open={(n) => nav(environmentHref(props.org, n))} />}
    </Show>
  );
}

/** What a duplicate copied, and the checklist of what it did not. */
function DuplicateResult(props: {
  org: string;
  old: string;
  result: DuplicateEnvironmentResult;
  onClose: () => void;
  open: (name: string) => void;
}) {
  const created = () => props.result.environment;
  return (
    <Modal
      size="wide"
      eyebrow={`${props.org} · environments`}
      title={`Created ${environmentLabel(created())}`}
      purpose={`A copy of ${props.old}. ${props.old} is not changed.`}
      onClose={props.onClose}
      footer={
        <>
          <button class="btn btn-ghost" type="button" onClick={props.onClose}>
            Close
          </button>
          <button class="btn btn-primary" type="button" onClick={() => props.open(created().name)}>
            Open {shownName(created())}
          </button>
        </>
      }
    >
      <div class="dup-result">
        <h3 class="dup-h">Copied</h3>
        <ul class="dup-list">
          <For each={copiedSummary(props.result)}>{(line) => <li>{line}</li>}</For>
        </ul>
        <h3 class="dup-h">Not copied: to do</h3>
        <ol class="dup-list dup-todo">
          <For each={duplicateChecklist(props.old, props.result)}>
            {(item) => (
              <li>
                <b>{item.title}.</b> {item.detail}
                <Show when={item.items.length > 0}>
                  <div class="dup-items mono">{item.items.join(", ")}</div>
                </Show>
              </li>
            )}
          </For>
        </ol>
      </div>
    </Modal>
  );
}
