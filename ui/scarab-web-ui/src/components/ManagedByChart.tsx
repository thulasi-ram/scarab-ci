// What a page shows for an Environment or a Policy the Helm chart owns: the
// "managed by configuration" pill, the panel that says where to change it, and
// for an Environment the approvers the chart names whom nobody can approve as
// yet, each with the action that settles it.
import { createSignal, For, Show, type JSX } from "solid-js";
import { A } from "@solidjs/router";
import {
  addForgeGroup,
  confirmApprover,
  listForgeTeams,
  type ManagedByChart,
  type WaitingApprover,
} from "../api/client";
import { waitingApproverText } from "../approvers";
import { absTime, relTime } from "../fmt";
import { orgHref } from "../settings-nav";
import BusyButton, { useAction } from "./BusyButton";
import Icon from "./Icon";
import Pill from "./Pill";

/** The tag beside the name of an item the chart owns. */
export function ManagedPill(props: { managed: ManagedByChart }) {
  return (
    <Pill
      tone="muted"
      title={`Set in the values of the Helm chart, which last changed it ${relTime(props.managed.changed_at)}`}
    >
      managed by configuration
    </Pill>
  );
}

/** Where the item is changed, and since when the chart has it so. */
export function ManagedPanel(props: { what: string; managed: ManagedByChart; children?: JSX.Element }) {
  return (
    <div class="panel">
      <div class="panel-h">
        <span>Managed by configuration</span>
        <span class="subtle" title={absTime(props.managed.changed_at)}>
          changed by the Helm chart · {relTime(props.managed.changed_at)}
        </span>
      </div>
      <div class="secrets-body">
        <p>
          The Helm chart of this server sets this {props.what}, so nobody can change it here. Change
          it in the chart's values, under <span class="mono">scarab.orgSettings</span>, and deploy.
        </p>
        {props.children}
      </div>
    </div>
  );
}

/** The approvers the chart names whom nobody can approve as now. */
export function WaitingApprovers(props: {
  org: string;
  env: string;
  waiting: readonly WaitingApprover[];
  /** An approver was found or confirmed: read the Environment again. */
  onSettled: () => void;
}) {
  return (
    <Show when={props.waiting.length > 0}>
      <p class="tok-warn" role="status">
        <Icon icon="alert-triangle" size={14} /> Nobody can approve through these approvers yet:
      </p>
      <ul class="tok-list" aria-label="Approvers not found">
        <For each={props.waiting}>
          {(w) => <Waiting org={props.org} env={props.env} approver={w} onSettled={props.onSettled} />}
        </For>
      </ul>
    </Show>
  );
}

function Waiting(props: { org: string; env: string; approver: WaitingApprover; onSettled: () => void }) {
  const [missing, setMissing] = createSignal<string | null>(null);
  const confirm = useAction(async (person: string) => {
    await confirmApprover(props.org, props.env, props.approver.name, person);
    props.onSettled();
  });
  // Picking the team is what lets the chart's entry name it.
  const addTeam = useAction(async () => {
    setMissing(null);
    const team = (await listForgeTeams(props.org))?.find((t) => t.name === props.approver.name);
    if (!team) {
      setMissing(`The org's forge has no team ${props.approver.name}.`);
      return;
    }
    await addForgeGroup(props.org, team);
    props.onSettled();
  });
  const failed = () => confirm.failure() ?? addTeam.failure() ?? missing();
  return (
    <li class="tok">
      <div class="tok-head">
        <Icon icon={props.approver.kind === "person" ? "user" : "users"} size={14} />
        <span class="tok-name mono">{props.approver.name}</span>
        <Pill tone="warn" look="dashed">
          {props.approver.why === "left_org" ? "left the org" : "not found"}
        </Pill>
        <span class="oenv-actions">
          <Show when={props.approver.person}>
            {(person) => (
              <BusyButton
                class="btn btn-primary btn-sm"
                busy={confirm.busy()}
                busyLabel="Confirming…"
                onClick={() => void confirm.run(person().id)}
              >
                Confirm this person
              </BusyButton>
            )}
          </Show>
          <Show when={props.approver.kind === "forge_group"}>
            <BusyButton
              class="btn btn-ghost btn-sm"
              busy={addTeam.busy()}
              busyLabel="Asking the forge…"
              onClick={() => void addTeam.run()}
            >
              Add the forge team
            </BusyButton>
          </Show>
          <Show when={props.approver.kind === "group"}>
            <A class="btn btn-ghost btn-sm" href={orgHref(props.org, "groups")}>
              Groups
            </A>
          </Show>
        </span>
      </div>
      <div class="subtle">{waitingApproverText(props.approver)}</div>
      <Show when={failed()}>{(why) => <p class="error">{why()}</p>}</Show>
    </li>
  );
}
