// The rules of one Environment, a row each: Approvers, Branches and tags, Wait
// and reason, Approval gate, Projects. A row says its rule in a few words and
// opens in place to be edited; one Save sends every edit, so a maintainer is
// asked for their passkey once.
//
// A row keeps its edit when it is closed, and shows it. The bar at the bottom
// of the window names the rows with an edit not saved yet. Save sends only the
// parts that changed (baseline, eligibility); Discard reads the Environment
// again and builds the rows from what is stored.
//
// `access` says what the viewer may change. A row they may not is greyed and
// says who may. A Helm-managed Environment has every row greyed, and still
// offers Fix approvers: that settles whom the chart's names stand for.
import { For, Match, Show, Switch, createEffect, createMemo, createSignal, on, type JSX } from "solid-js";
import { A } from "@solidjs/router";
import { getOrgEnvironment, sendEnvironmentWrite, type OrgEnvironment, type Tagged } from "../api/client";
import { cannotBeMet, knownApprovers, notSignedInText, resolveEntries } from "../approvers";
import { splitList, type RulesForm } from "../environment-overlays";
import { RULE_KEYS, RULE_LABELS, changedRules, ruleText, type RuleKey } from "../environment-rules";
import {
  DEFAULT_MAX_APPROVAL_AGE_S,
  formHasApprovers,
  idleTimerWarning,
  planSave,
  requiredApprovalsError,
  runSave,
  soleApproverWarning,
  toEditForm,
  unmatchableRefsWarning,
  type ApprovalGateForm,
} from "../org-environments";
import type { Seg } from "../repo-environments";
import { absTime, relTime } from "../fmt";
import { actorName } from "../security";
import { orgHref, type EnvironmentAccess } from "../settings-nav";
import { ApproverEntries, useApproverGroups, whoCanApprove } from "./ApproverRule";
import BusyButton, { useAction } from "./BusyButton";
import { DetailRow, DetailRows, RowAction } from "./DetailRows";
import DurationInput from "./DurationInput";
import { Checkbox, Field, Input, Select, Textarea } from "./Field";
import Icon from "./Icon";
import { WaitingApprovers } from "./ManagedByChart";

/** Text whose refs and names are in the mono face. */
export function Segments(props: { of: readonly Seg[] }) {
  return <For each={props.of}>{(s) => (s.mono ? <span class="mono">{s.text}</span> : s.text)}</For>;
}

function Warning(props: { children: JSX.Element }) {
  return (
    <p class="tok-warn rule-warn" role="status">
      <Icon icon="alert-triangle" size={14} /> <span>{props.children}</span>
    </p>
  );
}

export default function EnvironmentRules(props: {
  org: string;
  env: Tagged<OrgEnvironment>;
  access: EnvironmentAccess;
  onSaved: () => void;
  onDiscard: () => Promise<void>;
  /** Whether the approvers the chart names and nobody is found for are open.
   *  Kept by the page: settling one reads the Environment again, which builds
   *  the rows afresh. */
  fixing: boolean;
  onFixing: (open: boolean) => void;
  /** One of them was found or confirmed. */
  onApproversFixed: () => void;
  /** Whether any row has an edit not saved yet. */
  onPending: (pending: boolean) => void;
}) {
  const stored = toEditForm(props.env);
  const [baseline, setBaseline] = createSignal<RulesForm>(stored.baseline);
  const [gate, setGate] = createSignal<ApprovalGateForm>(stored.gate);
  const [allProjects, setAllProjects] = createSignal(stored.allProjects);
  const [patterns, setPatterns] = createSignal(stored.patterns);
  const [open, setOpen] = createSignal<ReadonlySet<RuleKey>>(new Set());
  const [problem, setProblem] = createSignal<string | null>(null);
  // The tag of the record the form was read from, moved on by each part a
  // Save stores: a retry after a part failed is sent with the latest one.
  const [tag, setTag] = createSignal(props.env.etag);
  const form = () => ({ baseline: baseline(), gate: gate(), allProjects: allProjects(), patterns: patterns() });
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

  const plan = createMemo(() => planSave(props.env, form()));
  const changed = createMemo(() => changedRules(stored, form()));
  createEffect(on(() => changed().length > 0, (p) => props.onPending(p), { defer: true }));

  const save = useAction(async () => {
    const writes = plan().writes;
    if (!writes) return;
    setProblem(null);
    const refusal = await runSave(writes, {
      // A Save from a form read before another admin's change is refused,
      // not applied over it.
      etag: tag(),
      saved: setTag,
      // Asked first, so a Save on an Environment another admin deleted since
      // this page loaded says so.
      stillThere: async () => (await getOrgEnvironment(props.org, props.env.name)) !== null,
      send: (w, etag) => sendEnvironmentWrite(props.org, props.env.name, w, etag),
    });
    if (refusal !== null) setProblem(refusal);
    else props.onSaved();
  });
  const discard = useAction(() => props.onDiscard());
  const error = () => plan().error ?? problem() ?? save.failure() ?? discard.failure();

  const chart = () => props.env.managed_by_chart;
  const waiting = () => chart()?.waiting ?? [];
  const locked = (key: RuleKey) => props.access === "none" || (props.access === "rules" && key === "projects");
  const toggle = (key: RuleKey, on: boolean) =>
    setOpen((was) => {
      const next = new Set(was);
      if (on) next.add(key);
      else next.delete(key);
      return next;
    });

  /** The warnings of a row, shown whether it is open or not. */
  const warnings = (key: RuleKey): string[] => {
    if (key === "approvers") return [soleApproverWarning(gate().selfApproval, entries())].flatMap((w) => w ?? []);
    if (key === "refs") return [unmatchableRefsWarning(baseline().allowedRefs)].flatMap((w) => w ?? []);
    if (key === "wait" && !hasApprovers()) return [idleTimerWarning(props.env.protection)].flatMap((w) => w ?? []);
    return [];
  };

  const approversFields = () => (
    <>
      <div class="f">
        <div class="f-l">
          <span class="f-lbl">People, groups and teams</span>
        </div>
        <div class="appr-edit">
          <ApproverEntries
            org={props.org}
            entries={entries()}
            groups={groups}
            none="None"
            byHandle={props.access === "rules"}
            onRefs={(list) => setRule({ approvers: list.join(", ") })}
          />
        </div>
      </div>
      <Field
        id="env-required-approvals"
        label="Required approvals"
        error={requiredProblem()}
        help={hasApprovers() ? "Blank: every entry, one person for a group. A project's own approvers come on top." : "Needs an approver."}
      >
        <Input
          mono
          inputmode="numeric"
          class="f-num"
          placeholder="all"
          disabled={!hasApprovers()}
          value={gate().requiredApprovals}
          onValue={(v) => setGateField({ requiredApprovals: v })}
        />
      </Field>
      <Checkbox
        checked={gate().selfApproval === "allow"}
        onChecked={(v) => setGateField({ selfApproval: v ? "allow" : "refuse" })}
        label="Whoever started a run may approve it"
        help={gate().selfApproval === "refuse" ? "Nor may whoever reran it." : undefined}
      />
      <Show when={gate().selfApproval === "refuse"}>
        <Checkbox
          checked={gate().unknownStarter === "two_approvals"}
          onChecked={(v) => setGateField({ unknownStarter: v ? "two_approvals" : "usual_approvals" })}
          label="Two people must approve when Scarab does not know who started a run"
          help={
            gate().unknownStarter === "two_approvals"
              ? "Such as a push from a forge account nobody has linked. Any one approver may have made it."
              : "Whoever started such a run may then be the one who approves it."
          }
        />
      </Show>
      <Show when={entries().length > 0}>
        <p class="f-help">{whoCanApprove(entries())} An approver also needs Write on the run's repository.</p>
      </Show>
      <For each={entries().flatMap((e) => notSignedInText(e) ?? [])}>{(text) => <p class="f-help">{text}</p>}</For>
      <Show when={requiredProblem() === null && cannotBeMet(requiredCount(), entries())}>
        {(why) => (
          <Warning>
            {why()} <A href={orgHref(props.org, "groups")}>Groups</A>
          </Warning>
        )}
      </Show>
    </>
  );

  const refsFields = () => (
    <Field
      id="env-refs"
      label="Allowed branches and tags"
      help={
        <>
          One full ref per line, such as <span class="mono">refs/heads/main</span> or{" "}
          <span class="mono">refs/tags/*</span>. Empty allows any.
        </>
      }
    >
      <Textarea
        mono
        rows={Math.min(8, Math.max(2, baseline().allowedRefs.split("\n").length))}
        placeholder="any"
        value={baseline().allowedRefs}
        onValue={(v) => setRule({ allowedRefs: v })}
      />
    </Field>
  );

  const waitFields = () => (
    <>
      <Field
        id="env-wait"
        label="Wait"
        help={
          hasApprovers()
            ? "Starts when the run reaches the gate. An approval given early counts when it ends."
            : "Needs an approver: the approval gate is what waits."
        }
      >
        <DurationInput
          unitLabel="Unit of the wait"
          disabled={!hasApprovers()}
          value={hasApprovers() ? baseline().waitTimerS : "0"}
          onValue={(v) => setRule({ waitTimerS: v })}
        />
      </Field>
      <Checkbox
        checked={baseline().requireReason}
        onChecked={(v) => setRule({ requireReason: v })}
        label="Require a reason for manual and API runs"
      />
    </>
  );

  const gateFields = () => (
    <>
      <Field
        id="env-missing-gate"
        label="Pipeline without a gate"
        help={
          gate().missingGateMode === "add"
            ? "Scarab adds one gate, before the first steps that use this environment."
            : "The run is refused, naming the steps and the YAML to add."
        }
      >
        <Select
          value={gate().missingGateMode}
          onValue={(v) => setGateField({ missingGateMode: v === "refuse" ? "refuse" : "add" })}
        >
          <option value="add">Add a gate</option>
          <option value="refuse">Refuse the run</option>
        </Select>
      </Field>
      <Show when={gate().missingGateMode === "add"}>
        <Field
          id="env-added-expiry"
          label="Added gate expires after"
          help="Blank: never. A gate the pipeline wrote keeps its own expiry."
        >
          <DurationInput
            unit="days"
            unitLabel="Unit of the expiry"
            placeholder="never"
            value={gate().addedGateExpiryS}
            onValue={(v) => setGateField({ addedGateExpiryS: v })}
          />
        </Field>
      </Show>
      <Field
        id="env-max-age"
        label="Approval valid for"
        help="Counted from the gate's release. A step that starts later is refused. Blank: 1 day."
      >
        <DurationInput
          unit="days"
          unitLabel="Unit of the approval's validity"
          placeholder={String(DEFAULT_MAX_APPROVAL_AGE_S / 86400)}
          value={gate().maxApprovalAgeS}
          onValue={(v) => setGateField({ maxApprovalAgeS: v })}
        />
      </Field>
      <Field
        id="env-replace-waiting"
        label="Newer run"
        help={
          gate().replaceWaitingRuns === "allow" ? (
            <>
              Cancels older runs of its concurrency group that have not started deploying, when both pipelines set{" "}
              <span class="mono">policy: replace-waiting</span>.
            </>
          ) : (
            "No run here is cancelled by a newer one."
          )
        }
      >
        <Select
          value={gate().replaceWaitingRuns}
          onValue={(v) => setGateField({ replaceWaitingRuns: v === "refuse" ? "refuse" : "allow" })}
        >
          <option value="allow">Replaces waiting runs</option>
          <option value="refuse">Waits its turn</option>
        </Select>
      </Field>
    </>
  );

  const projectsFields = () => (
    <>
      <Checkbox checked={allProjects()} onChecked={setAllProjects} label={`All projects in ${props.org}`} />
      <Show when={!allProjects()}>
        <Field
          id="env-projects"
          label="Allowed projects"
          help={
            <>
              One project per line; <span class="mono">*</span> matches anything. Empty allows none.
            </>
          }
        >
          <Textarea
            mono
            rows={Math.min(12, Math.max(3, patterns().split("\n").length))}
            placeholder={"payments\nteam-a-*"}
            value={patterns()}
            onValue={setPatterns}
          />
        </Field>
      </Show>
      <p class="f-help">Applies to the next run, the next approval and the next step that needs a secret here.</p>
    </>
  );

  const fields: Record<RuleKey, () => JSX.Element> = {
    approvers: approversFields,
    refs: refsFields,
    wait: waitFields,
    gate: gateFields,
    projects: projectsFields,
  };

  const row = (key: RuleKey) => {
    const text = () => ruleText(key, form(), entries(), props.org);
    const fixes = () => key === "approvers" && waiting().length > 0;
    const isOpen = () => (fixes() ? props.fixing : open().has(key) && !locked(key));
    const show = (on: boolean) => (fixes() ? props.onFixing(on) : toggle(key, on));
    const line = () => (
      <DetailRow
        label={RULE_LABELS[key]}
        note={text().note}
        locked={locked(key)}
        why={props.access === "rules" ? "Org admins only" : undefined}
        action={
          fixes() && !isOpen() ? (
            <RowAction onClick={() => show(true)}>Fix approvers</RowAction>
          ) : locked(key) ? undefined : (
            <RowAction aria-label={`Edit ${RULE_LABELS[key]}`} onClick={() => show(true)}>
              Edit
            </RowAction>
          )
        }
      >
        <Segments of={text().value} />
        <For each={warnings(key)}>{(w) => <Warning>{w}</Warning>}</For>
      </DetailRow>
    );
    const editor = (title: string, body: () => JSX.Element) => (
      <section class="dedit" aria-label={title}>
        <div class="dedit-h">
          <span>{title}</span>
          <RowAction aria-label={`Close ${title}`} onClick={() => show(false)}>
            Close
          </RowAction>
        </div>
        <div class="dedit-b">{body()}</div>
      </section>
    );
    return (
      <Switch fallback={line()}>
        <Match when={isOpen() && fixes()}>
          {line()}
          {editor("Approvers not found", () => (
            <WaitingApprovers
              org={props.org}
              env={props.env.name}
              waiting={waiting()}
              onSettled={props.onApproversFixed}
            />
          ))}
        </Match>
        <Match when={isOpen()}>
          {editor(RULE_LABELS[key], () => (
            <>
              {fields[key]()}
              <For each={warnings(key)}>{(w) => <Warning>{w}</Warning>}</For>
            </>
          ))}
        </Match>
      </Switch>
    );
  };

  return (
    <>
      <div class="panel">
        <div class="panel-h">
          <span>Rules</span>
          <Show
            when={chart()}
            fallback={
              <span class="subtle" title={absTime(props.env.updated_at)}>
                Changed by {actorName(props.env.updated_by)} · {relTime(props.env.updated_at)}
              </span>
            }
          >
            {(m) => (
              <span class="subtle" title={absTime(m().changed_at)}>
                Set by Helm · {relTime(m().changed_at)}
              </span>
            )}
          </Show>
        </div>
        <DetailRows>
          <For each={RULE_KEYS}>{row}</For>
        </DetailRows>
      </div>
      <Show when={changed().length > 0}>
        <div class="save-bar" role="region" aria-label="Unsaved changes">
          <div>
            Unsaved: {changed().map((k) => RULE_LABELS[k]).join(", ")}
            <Show when={error()}>{(why) => <p class="error">{why()}</p>}</Show>
          </div>
          <div class="save-bar-a">
            <BusyButton
              class="btn btn-ghost"
              busy={discard.busy()}
              busyLabel="Reading…"
              disabled={save.busy()}
              onClick={() => void discard.run()}
            >
              Discard
            </BusyButton>
            <BusyButton
              class="btn btn-primary"
              busy={save.busy()}
              busyLabel="Saving…"
              disabled={!plan().writes?.length || discard.busy()}
              onClick={() => void save.run()}
            >
              Save
            </BusyButton>
          </div>
        </div>
      </Show>
    </>
  );
}
