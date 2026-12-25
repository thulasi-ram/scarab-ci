// "Tighten Production for web": this project's own rules in one Environment
// (`PUT /v1/orgs/{org}/environments/{env}/projects/{repo}/overlay`), opened
// from the Environment's row on the repository's Environments tab. Every field
// can only make this project's deploys stricter than the org's rules, so the
// dialog says what a deploy needs under those and what it will need after
// saving, in the sentence the row itself shows.
import { createEffect, createMemo, createResource, createSignal, Show } from "solid-js";
import { listEnvironments, putEnvironmentOverlay, type ProjectEnvironment } from "../api/client";
import {
  listedOverlayTag,
  rulesToForm,
  splitList,
  toProtectionBody,
  withOverlay,
  type ProtectionBody,
  type RulesForm,
} from "../environment-overlays";
import { cannotBeMet, knownApprovers, resolveEntries } from "../approvers";
import { shownName, unmatchableRefsWarning } from "../org-environments";
import { deploySentence, type Seg } from "../repo-environments";
import { ApproverEntries, useApproverGroups, whoCanApprove } from "./ApproverRule";
import BusyButton, { useAction } from "./BusyButton";
import DurationInput from "./DurationInput";
import { Segments } from "./EnvironmentRules";
import { Checkbox, Field, Input } from "./Field";
import Icon from "./Icon";
import Modal, { ModalMessage, ModalSection } from "./Modal";

const NO_RULES: ProtectionBody = { approvers: [], allowed_refs: [], wait_timer_s: 0, require_reason: false };

export default function TightenDialog(props: {
  org: string;
  repo: string;
  /** The row it was opened from. Its rules are read again. */
  env: ProjectEnvironment;
  onClose: () => void;
  onSaved: () => void;
}) {
  const [envs] = createResource(
    () => ({ org: props.org, repo: props.repo }),
    ({ org, repo }) => listEnvironments(org, repo),
  );
  /** The Environment as it is stored now, once read. */
  const stored = () => (envs.state === "ready" ? envs().find((e) => e.name === props.env.name) : undefined);

  const [form, setForm] = createSignal<RulesForm>(rulesToForm(null));
  const set = (patch: Partial<RulesForm>) => setForm((f) => ({ ...f, ...patch }));
  // Editing starts from the stored rules, never blank.
  createEffect(() => {
    const env = stored();
    if (env) setForm(rulesToForm(env.overlay));
  });

  const built = () => toProtectionBody(form());
  // Save waits for the stored rules: before they are in, the form is blank,
  // and saving that would replace them.
  const ready = () => stored() !== undefined && built().body !== undefined;

  const saving = useAction(async (env: ProjectEnvironment, body: ProtectionBody) => {
    // The tag of the overlay the form was filled from (none: it had none),
    // so a save never replaces one another admin made or changed since.
    await putEnvironmentOverlay(props.org, env.name, props.repo, body, listedOverlayTag(env));
    props.onSaved();
    props.onClose();
  });
  const save = () => {
    const env = stored();
    const body = built().body;
    if (env && body) void saving.run(env, body);
  };

  const groups = useApproverGroups(() => props.org);
  const known = () => knownApprovers(stored()?.effective.approvers ?? [], stored()?.approver_details);
  const entries = createMemo(() => resolveEntries(splitList(form().approvers), known(), groups.named()));

  /** What a deploy needs with `overlay` as this project's rules. */
  const needs = (env: ProjectEnvironment, overlay: ProtectionBody): Seg[] => {
    const merged = withOverlay(env, overlay);
    // The sentence names an approver from the details, one for one.
    const approver_details = resolveEntries(merged.effective.approvers, known(), groups.named()).map((e) => ({
      id: e.ref,
      kind: e.kind,
      name: e.name,
      size: e.size,
    }));
    return deploySentence({ ...merged, approver_details });
  };
  const afterSaving = () => {
    const env = stored();
    const body = built().body;
    return env && body ? { value: <Segments of={needs(env, body)} /> } : undefined;
  };

  return (
    <Modal
      eyebrow={`${props.org}/${props.repo} · environments`}
      title={`Tighten ${shownName(props.env)} for ${props.repo}`}
      purpose={`For ${props.repo} alone, on top of the org's rules. They can only be made stricter.`}
      busy={saving.busy()}
      onClose={props.onClose}
      after={afterSaving()}
      footer={
        <>
          <Show when={saving.failure()}>{(why) => <ModalMessage>{why()}</ModalMessage>}</Show>
          <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={saving.busy()}>
            Cancel
          </button>
          <BusyButton
            class="btn btn-primary"
            type="button"
            busy={saving.busy()}
            busyLabel="Saving rules…"
            disabled={!ready()}
            onClick={save}
          >
            Save rules
          </BusyButton>
        </>
      }
    >
      <Show
        when={stored()}
        fallback={
          <p class="dlg-text">
            <Show when={!envs.loading} fallback="loading…">
              {envs.error
                ? `Could not load the rules of ${shownName(props.env)}. Close this and open it again.`
                : `${props.repo} may no longer deploy into ${shownName(props.env)}.`}
            </Show>
          </p>
        }
      >
        {(env) => (
          <>
            <ModalSection title="Org rules">
              <p class="dlg-fact">
                <Segments of={needs(env(), NO_RULES)} />
              </p>
            </ModalSection>
            <ModalSection title="Approvers">
              <ApproverEntries
                org={props.org}
                entries={entries()}
                groups={groups}
                none="None of its own"
                onRefs={(refs) => set({ approvers: refs.join(", ") })}
              />
              <p class="f-help">
                {entries().length > 0
                  ? whoCanApprove(entries())
                  : "Each one must approve, on top of the org's approvers. One person counts for a group."}
              </p>
              <Show when={cannotBeMet(null, entries())}>
                {(why) => (
                  <p class="tok-warn env-warn" role="status">
                    <Icon icon="alert-triangle" size={14} /> {why()}
                  </p>
                )}
              </Show>
            </ModalSection>
            <ModalSection title="Branches and tags">
              <Field
                label="Allowed refs"
                help={
                  <>
                    Full refs, comma-separated: <span class="mono">refs/heads/main</span>, not{" "}
                    <span class="mono">main</span>. A ref must match these and the org's.
                  </>
                }
              >
                <Input
                  mono
                  value={form().allowedRefs}
                  onValue={(v) => set({ allowedRefs: v })}
                  placeholder="any"
                />
              </Field>
              <Show when={unmatchableRefsWarning(form().allowedRefs)}>
                {(w) => (
                  <p class="tok-warn env-warn" role="status">
                    <Icon icon="alert-triangle" size={14} /> {w()}
                  </p>
                )}
              </Show>
            </ModalSection>
            <ModalSection title="Wait and reason">
              <Field
                label="Wait"
                help="The longer of this and the org's applies, when there are approvers."
                error={built().error ?? null}
              >
                <DurationInput
                  unitLabel="Unit of the wait"
                  value={form().waitTimerS}
                  onValue={(v) => set({ waitTimerS: v })}
                />
              </Field>
              <Checkbox
                checked={form().requireReason}
                onChecked={(v) => set({ requireReason: v })}
                label="Require a reason for manual and API runs"
              />
            </ModalSection>
          </>
        )}
      </Show>
    </Modal>
  );
}
