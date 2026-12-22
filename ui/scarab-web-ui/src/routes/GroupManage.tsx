// One member group's page, `/orgs/<org>/settings/groups/<id>/manage`, inside
// the settings frame with Groups marked in the sidebar. The URL carries the
// group's id: it can be renamed.
//
// It shows the group's name (with Rename), where the group is an approver,
// its people (add, remove), and Delete, which stays off while an environment
// names the group. Adding people asks for a passkey; the server names each
// person and the group in the confirmation.
import { createMemo, createResource, createSignal, For, Show } from "solid-js";
import { A, useNavigate, useParams } from "@solidjs/router";
import {
  addGroupMembers,
  deleteGroup,
  listGroups,
  removeGroupMember,
  renameGroup,
  type MemberGroup,
} from "../api/client";
import { counted, peopleCount } from "../approvers";
import { absTime, relTime } from "../fmt";
import { memberHref } from "../identities";
import { decodeParam, orgHref } from "../settings-nav";
import { SettingsCrumbs, SettingsFrame } from "./Settings";
import { Section } from "./LibraryManage";
import BusyButton, { useAction } from "../components/BusyButton";
import ConfirmDestructive, { ConfirmAction } from "../components/ConfirmDestructive";
import { Field, Input } from "../components/Field";
import { UsedBy } from "../components/Groups";
import Icon from "../components/Icon";
import { PersonCell } from "../components/Members";
import Pill from "../components/Pill";
import PrincipalSearch from "../components/PrincipalSearch";

/** `/orgs/:org/settings/groups/:id/manage`. */
export default function GroupManage() {
  const params = useParams<{ org: string; id: string }>();
  const org = () => decodeParam(params.org);
  const id = () => decodeParam(params.id);
  const key = createMemo(() => JSON.stringify([org(), id()]));
  return (
    <SettingsFrame kind="org" org={org()} section="groups">
      {/* Keyed: another group in the URL is a new page. */}
      <Show when={key()} keyed>
        {(_key) => <Manage org={org()} id={id()} />}
      </Show>
    </SettingsFrame>
  );
}

function Manage(props: { org: string; id: string }) {
  const back = () => orgHref(props.org, "groups");
  const [groups, { refetch }] = createResource(() => listGroups(props.org));
  const group = () => (groups.error ? undefined : groups()?.find((g) => g.id === props.id));
  return (
    <>
      <SettingsCrumbs
        trail={[{ label: "Groups", href: back() }, { label: group()?.name ?? "group" }]}
        sub={
          <>
            <span class="mono">{props.org}</span> · manage a group
          </>
        }
      />
      <Show when={!groups.error} fallback={<p class="error">Could not load this group.</p>}>
        <Show when={!groups.loading || groups()} fallback={<p class="empty">loading…</p>}>
          <Show
            when={group()}
            fallback={
              <p class="empty">
                No such group in {props.org}. <A href={back()}>All groups</A>
              </p>
            }
          >
            {(g) => <Group org={props.org} group={g()} onChanged={() => refetch()} />}
          </Show>
        </Show>
      </Show>
    </>
  );
}

type Member = MemberGroup["members"][number];

function Group(props: { org: string; group: MemberGroup; onChanged: () => unknown }) {
  const nav = useNavigate();
  const g = () => props.group;
  const used = () => g().used_by.length > 0;
  const [name, setName] = createSignal(g().name);
  const [picked, setPicked] = createSignal<string[]>([]);
  const [removing, setRemoving] = createSignal<Member | null>(null);
  const [deleting, setDeleting] = createSignal(false);

  const rename = useAction(async () => {
    await renameGroup(props.org, g().id, name().trim());
    await props.onChanged();
  });
  const add = useAction(async () => {
    await addGroupMembers(props.org, g().id, picked());
    setPicked([]);
    await props.onChanged();
  });
  const counting = () => counted(g()).length;

  return (
    <>
      <Section
        title="Group"
        foot={
          <BusyButton
            class="btn btn-primary btn-sm"
            busy={rename.busy()}
            busyLabel="Renaming…"
            disabled={!name().trim() || name().trim() === g().name}
            onClick={() => void rename.run()}
          >
            Rename
          </BusyButton>
        }
      >
        <div class="secrets-body token-form">
          <Field
            label="Name"
            error={rename.failure()}
            help="Environments keep naming the group after a rename."
          >
            <Input value={name()} onValue={setName} />
          </Field>
        </div>
        <dl class="kv">
          <dt>Approver for</dt>
          <dd>
            <Show
              when={used()}
              fallback={
                <span class="subtle">
                  Nothing yet. Add it to the approvers of an{" "}
                  <A href={orgHref(props.org, "environments")}>environment</A>.
                </span>
              }
            >
              <UsedBy org={props.org} uses={g().used_by} />
            </Show>
          </dd>
          <dt>Created</dt>
          <dd title={absTime(g().created_at)}>
            by <span class="mono">{g().created_by}</span>, {relTime(g().created_at)}
          </dd>
        </dl>
      </Section>

      <Section
        title={`People (${g().members.length})`}
        foot={
          <Show when={picked().length > 0}>
            <BusyButton
              class="btn btn-primary btn-sm"
              busy={add.busy()}
              busyLabel="Adding…"
              onClick={() => void add.run()}
            >
              Add {peopleCount(picked().length)}
            </BusyButton>
            <button class="btn btn-ghost btn-sm" disabled={add.busy()} onClick={() => setPicked([])}>
              Cancel
            </button>
            <Show when={add.failure()}>
              <p class="error">{add.failure()}</p>
            </Show>
          </Show>
        }
      >
        <div class="secrets-body">
          <Show when={used() && counting() === 0}>
            <p class="tok-warn env-warn" role="status">
              <Icon icon="alert-triangle" size={14} />
              <span>
                Nobody can approve through {g().name}, so deploys that need it wait. The gate never
                opens to everyone. Add people here.
              </span>
            </p>
          </Show>
          <Show when={g().members.length > 0} fallback={<p class="empty">No people in this group yet.</p>}>
            <div class="table-scroll">
              <table class="table lib-table person-table" aria-label="People">
                <thead>
                  <tr>
                    <th>Person</th>
                    <th>Added</th>
                    <th />
                  </tr>
                </thead>
                <tbody>
                  <For each={g().members}>
                    {(m) => (
                      <tr>
                        <td class="keep">
                          <PersonCell
                            display={m.person.display_name || m.person.handle}
                            handle={m.person.handle}
                            pending={false}
                            href={memberHref(props.org, m.person.id)}
                          />
                          <Show when={m.left_org}>
                            <Pill
                              tone="warn"
                              look="dashed"
                              title="Their approval does not count through this group. Add them again if they came back."
                            >
                              left the org
                            </Pill>
                          </Show>
                        </td>
                        <td title={absTime(m.added_at)}>
                          {relTime(m.added_at)} by <span class="mono">{m.added_by}</span>
                        </td>
                        <td class="acts keep">
                          <button class="btn btn-danger btn-sm" onClick={() => setRemoving(m)}>
                            Remove
                          </button>
                        </td>
                      </tr>
                    )}
                  </For>
                </tbody>
              </table>
            </div>
          </Show>
          <Show when={picked().length > 0}>
            <p class="dlg-ctx">
              <span class="k">To add</span> {picked().join(", ")}
            </p>
          </Show>
          <PrincipalSearch
            org={props.org}
            placeholder="Add a person"
            onPick={(h) => setPicked((p) => (p.includes(h) ? p : [...p, h]))}
          />
          <p class="f-help">Adding people asks for your passkey. Being in a group gives nobody a role.</p>
        </div>
      </Section>

      <Section
        title="Delete"
        danger
        foot={
          <button class="btn btn-danger btn-sm" disabled={used()} onClick={() => setDeleting(true)}>
            Delete group
          </button>
        }
      >
        <p class="kv-note kv-lead">
          <Show when={used()} fallback="No environment names this group, so nothing else changes.">
            {g().name} is an approver for <UsedBy org={props.org} uses={g().used_by} />. Take it off
            those lists first.
          </Show>
        </p>
      </Section>

      <Show when={removing()} keyed>
        {(m) => (
          <ConfirmAction
            danger
            eyebrow={`${props.org} · ${g().name}`}
            title={`Remove ${m.person.handle} from ${g().name}?`}
            purpose={
              used()
                ? "Approvals they gave through this group stop counting for steps that have not started. The steps are refused, and the gate must be rerun."
                : "You can add them again."
            }
            confirmLabel="Remove"
            busyLabel="Removing…"
            onConfirm={async () => {
              await removeGroupMember(props.org, g().id, m.person.id);
              await props.onChanged();
            }}
            onClose={() => setRemoving(null)}
          />
        )}
      </Show>
      <Show when={deleting()}>
        <ConfirmDestructive
          eyebrow={`${props.org} · groups`}
          title={`Delete ${g().name}?`}
          purpose="The people in it keep their roles."
          name={g().name}
          confirmLabel="Delete group"
          busyLabel="Deleting group…"
          onConfirm={async () => {
            await deleteGroup(props.org, g().id);
            nav(orgHref(props.org, "groups"));
          }}
          onClose={() => setDeleting(false)}
        />
      </Show>
    </>
  );
}
