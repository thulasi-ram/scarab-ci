// One member group's page, `/orgs/<org>/settings/groups/<id>/manage`, inside
// the settings frame with Groups marked in the sidebar. The URL carries the
// group's id: it can be renamed.
//
// It shows where the group is an approver and its people (add, remove). More,
// beside the title, has Rename and Delete, which stays off while an
// environment names the group. Adding people asks for a passkey; the server
// names each person and the group in the confirmation.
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
import BusyButton, { useAction } from "../components/BusyButton";
import ConfirmDestructive, { ConfirmAction } from "../components/ConfirmDestructive";
import { DetailRow, DetailRows } from "../components/DetailRows";
import { Field, Input } from "../components/Field";
import { UsedBy } from "../components/Groups";
import Icon from "../components/Icon";
import { PersonCell } from "../components/Members";
import Modal, { ModalMessage } from "../components/Modal";
import Pill from "../components/Pill";
import PrincipalSearch from "../components/PrincipalSearch";
import RowMenu from "../components/RowMenu";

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
  const nav = useNavigate();
  const back = () => orgHref(props.org, "groups");
  const [groups, { refetch }] = createResource(() => listGroups(props.org));
  const group = () => (groups.error ? undefined : groups()?.find((g) => g.id === props.id));
  const [dialog, setDialog] = createSignal<"rename" | "delete" | null>(null);
  const uses = () => [...new Set(group()?.used_by.map((u) => u.environment) ?? [])].join(", ");
  return (
    <>
      <SettingsCrumbs
        trail={[{ label: "Groups", href: back() }, { label: group()?.name ?? "group" }]}
        sub={
          <>
            <span class="mono">{props.org}</span>
            <Show when={group()}>
              {(g) => (
                <span title={absTime(g().created_at)}>
                  {" "}
                  · created {relTime(g().created_at)} by {g().created_by}
                </span>
              )}
            </Show>
          </>
        }
        actions={
          group() ? (
            <RowMenu
              text="More"
              label={`Actions for ${group()!.name}`}
              items={[
                {
                  label: "Rename",
                  icon: "pencil",
                  note: "Environments keep naming the group",
                  run: () => setDialog("rename"),
                },
                {
                  label: "Delete group",
                  icon: "trash-2",
                  danger: true,
                  note: "No environment names it",
                  off: uses() ? `Approver for ${uses()}. Take it off those lists first.` : undefined,
                  run: () => setDialog("delete"),
                },
              ]}
            />
          ) : undefined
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
            {(g) => (
              <>
                <Group org={props.org} group={g()} onChanged={() => refetch()} />
                <Show when={dialog() === "rename"}>
                  <RenameGroup
                    org={props.org}
                    group={g()}
                    onRenamed={() => refetch()}
                    onClose={() => setDialog(null)}
                  />
                </Show>
                <Show when={dialog() === "delete"}>
                  <ConfirmDestructive
                    eyebrow={`${props.org} · groups`}
                    title={`Delete ${g().name}?`}
                    purpose="The people in it keep their roles."
                    name={g().name}
                    confirmLabel="Delete group"
                    busyLabel="Deleting group…"
                    onConfirm={async () => {
                      await deleteGroup(props.org, props.id);
                      nav(back());
                    }}
                    onClose={() => setDialog(null)}
                  />
                </Show>
              </>
            )}
          </Show>
        </Show>
      </Show>
    </>
  );
}

function RenameGroup(props: { org: string; group: MemberGroup; onRenamed: () => unknown; onClose: () => void }) {
  // The name when the dialog opened: the title does not change under a save.
  const was = props.group.name;
  const [name, setName] = createSignal(was);
  const rename = useAction(async () => {
    await renameGroup(props.org, props.group.id, name().trim());
    await props.onRenamed();
    props.onClose();
  });
  const ready = () => !!name().trim() && name().trim() !== was;
  return (
    <Modal
      size="narrow"
      eyebrow={`${props.org} · groups`}
      title={`Rename ${was}`}
      busy={rename.busy()}
      onClose={props.onClose}
      footer={
        <>
          <Show when={rename.failure()}>
            <ModalMessage>{rename.failure()}</ModalMessage>
          </Show>
          <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={rename.busy()}>
            Cancel
          </button>
          <BusyButton
            class="btn btn-primary"
            type="button"
            busy={rename.busy()}
            busyLabel="Renaming…"
            disabled={!ready()}
            onClick={() => void rename.run()}
          >
            Rename
          </BusyButton>
        </>
      }
    >
      <Field label="Name" required help="Environments keep naming the group after a rename.">
        <Input
          autofocus
          value={name()}
          onValue={setName}
          onKeyDown={(e) => {
            if (e.key === "Enter" && ready()) void rename.run();
          }}
        />
      </Field>
    </Modal>
  );
}

type Member = MemberGroup["members"][number];

function Group(props: { org: string; group: MemberGroup; onChanged: () => unknown }) {
  const g = () => props.group;
  const used = () => g().used_by.length > 0;
  const [picked, setPicked] = createSignal<string[]>([]);
  const [removing, setRemoving] = createSignal<Member | null>(null);

  const add = useAction(async () => {
    await addGroupMembers(props.org, g().id, picked());
    setPicked([]);
    await props.onChanged();
  });
  const counting = () => counted(g()).length;

  return (
    <>
      <div class="panel">
        <DetailRows>
          <DetailRow label="Approver for">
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
          </DetailRow>
        </DetailRows>
      </div>

      <div class="panel">
        <div class="panel-h">
          <span>
            People <span class="tok-count">{g().members.length}</span>
          </span>
        </div>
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
              <table class="table lib-table person-table fold" aria-label="People">
                <thead>
                  <tr>
                    <th>Person</th>
                    <th>Added</th>
                    <th class="acts" />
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
                        <td data-th="Added" title={absTime(m.added_at)}>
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
          <PrincipalSearch
            org={props.org}
            placeholder="Add a person"
            onPick={(h) => setPicked((p) => (p.includes(h) ? p : [...p, h]))}
          />
          <Show when={picked().length > 0}>
            <p class="dlg-ctx">
              <span class="k">To add</span> {picked().join(", ")}
            </p>
            <div class="secrets-actions">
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
            </div>
          </Show>
          <p class="f-help">
            Adding people asks for your passkey. A group gives nobody a role: to approve, a person also
            needs Write on the repository.
          </p>
        </div>
      </div>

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
    </>
  );
}
