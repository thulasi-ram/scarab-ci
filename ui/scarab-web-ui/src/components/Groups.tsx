// Settings › Groups: the org's member groups, named sets of people an
// environment's approvers can name. A group gives nobody a role.
//
// This section is the list and the way to create one. Each row links to the
// group's page (`…/settings/groups/<id>/manage`, routes/GroupManage.tsx),
// which holds every change to it. Under it are the forge teams an environment
// can name, read only: the forge decides who is in them.
import { createResource, createSignal, For, Show } from "solid-js";
import { A, useNavigate } from "@solidjs/router";
import { createGroup, listForgeGroups, listGroups, type MemberGroup } from "../api/client";
import { counted, peopleCount, teamMembers } from "../approvers";
import { absTime, relTime } from "../fmt";
import { groupHref } from "../settings-nav";
import { environmentHref } from "../org-environments";
import BusyButton, { useAction } from "./BusyButton";
import { Field, Input } from "./Field";
import Icon from "./Icon";
import Modal, { ModalMessage } from "./Modal";
import Pill from "./Pill";

export default function Groups(props: { org: string }) {
  const [groups] = createResource(() => props.org, listGroups);
  const [creating, setCreating] = createSignal(false);
  // `null`: this server keeps no groups.
  const kept = () => !groups.loading && !groups.error && groups() !== null;
  const rows = () => (groups.error ? [] : (groups() ?? []));

  return (
    <>
      <div class="panel">
        <div class="panel-h">
          <span>
            Groups · {props.org} <span class="tok-count">{groups.loading ? "" : rows().length}</span>
          </span>
          <Show when={kept()}>
            <button class="btn btn-primary btn-sm" onClick={() => setCreating(true)}>
              <Icon icon="plus" size={14} /> New group
            </button>
          </Show>
        </div>
        <div class="secrets-body">
          <p class="subtle">
            A group names people an environment's approvers can list together. It gives nobody a role:
            to approve, a person also needs Write on the repository.
          </p>
          <Show when={groups.error}>
            <p class="error">Could not load the groups.</p>
          </Show>
          <Show when={!groups.loading} fallback={<p class="empty">loading…</p>}>
            <Show
              when={rows().length > 0}
              fallback={
                <Show when={!groups.error}>
                  <p class="empty">
                    {kept() ? `No groups in ${props.org} yet.` : "This server does not keep groups."}
                  </p>
                </Show>
              }
            >
              <div class="table-scroll">
                <table class="table lib-table person-table" aria-label="Groups">
                  <thead>
                    <tr>
                      <th>Group</th>
                      <th>People</th>
                      <th>Approver for</th>
                      <th />
                    </tr>
                  </thead>
                  <tbody>
                    <For each={rows()}>
                      {(g) => (
                        <tr>
                          <td class="keep">
                            <A class="person-name" href={groupHref(props.org, g.id)}>
                              {g.name}
                            </A>
                          </td>
                          <td>
                            <Show
                              when={counted(g).length > 0}
                              fallback={
                                <Pill tone={g.used_by.length > 0 ? "warn" : "muted"} look="dashed">
                                  nobody
                                </Pill>
                              }
                            >
                              {peopleCount(counted(g).length)}
                            </Show>
                          </td>
                          <td>
                            <Show when={g.used_by.length > 0} fallback={<span class="subtle">nothing yet</span>}>
                              <UsedBy org={props.org} uses={g.used_by} />
                            </Show>
                          </td>
                          <td class="acts keep">
                            <A class="btn btn-ghost btn-sm" href={groupHref(props.org, g.id)}>
                              Manage
                            </A>
                          </td>
                        </tr>
                      )}
                    </For>
                  </tbody>
                </table>
              </div>
            </Show>
          </Show>
        </div>
        <Show when={creating()}>
          <NewGroup org={props.org} onClose={() => setCreating(false)} />
        </Show>
      </div>
      <ForgeTeams org={props.org} />
    </>
  );
}

/** The forge teams approvers may name, with who was in each when it was last
 *  read. Hidden on a server that has none to name. */
function ForgeTeams(props: { org: string }) {
  const [teams] = createResource(() => props.org, listForgeGroups);
  const rows = () => (teams.error ? [] : (teams() ?? []));
  return (
    <Show when={teams.error || rows().length > 0}>
      <div class="panel">
        <div class="panel-h">
          <span>
            Forge teams <span class="tok-count">{teams.error ? "" : rows().length}</span>
          </span>
        </div>
        <div class="secrets-body">
          <p class="subtle">
            Teams on the forge that an environment's approvers can name. Who is in one is decided there. Add a team on
            an environment's page.
          </p>
          <Show when={teams.error}>
            <p class="error">Could not load the forge teams.</p>
          </Show>
          <Show when={rows().length > 0}>
            <div class="table-scroll">
              <table class="table lib-table person-table" aria-label="Forge teams">
                <thead>
                  <tr>
                    <th>Team</th>
                    <th>People</th>
                    <th>Read</th>
                    <th>Approver for</th>
                  </tr>
                </thead>
                <tbody>
                  <For each={rows()}>
                    {(t) => {
                      const { people, notSignedIn } = teamMembers(t);
                      return (
                        <tr>
                          <td class="keep">
                            <span class="person-name">{t.name}</span>
                          </td>
                          <td>
                            {peopleCount(people.length)}
                            <Show when={notSignedIn.length > 0}>
                              <div class="subtle" title={notSignedIn.join(", ")}>
                                {notSignedIn.length} not signed in
                              </div>
                            </Show>
                          </td>
                          <td>
                            <span title={absTime(t.read_at)}>{relTime(t.read_at)}</span>
                            <Show when={t.problem}>
                              <div class="subtle">
                                <Pill tone="warn" look="dashed">
                                  cannot be read
                                </Pill>{" "}
                                {t.problem}
                              </div>
                            </Show>
                          </td>
                          <td>
                            <Show when={t.used_by.length > 0} fallback={<span class="subtle">nothing yet</span>}>
                              <UsedBy org={props.org} uses={t.used_by} />
                            </Show>
                          </td>
                        </tr>
                      );
                    }}
                  </For>
                </tbody>
              </table>
            </div>
          </Show>
        </div>
      </div>
    </Show>
  );
}

/** Where a group is an approver: each environment, and the repository when
 *  its own overlay is what names the group. */
export function UsedBy(props: { org: string; uses: MemberGroup["used_by"] }) {
  return (
    <For each={props.uses}>
      {(u, i) => (
        <>
          {i() > 0 ? ", " : ""}
          <A class="mono" href={environmentHref(props.org, u.environment)}>
            {u.environment}
          </A>
          <Show when={u.project}>
            <span class="subtle"> for {u.project}</span>
          </Show>
        </>
      )}
    </For>
  );
}

function NewGroup(props: { org: string; onClose: () => void }) {
  const nav = useNavigate();
  const [name, setName] = createSignal("");
  const creating = useAction(async () => {
    const made = await createGroup(props.org, name().trim());
    nav(groupHref(props.org, made.id));
  });
  const create = () => {
    if (name().trim()) void creating.run();
  };
  return (
    <Modal
      size="narrow"
      eyebrow={`${props.org} · groups`}
      title="New group"
      purpose="It starts with no members. Add people on its page."
      busy={creating.busy()}
      onClose={props.onClose}
      footer={
        <>
          <Show when={creating.failure()}>
            <ModalMessage>{creating.failure()}</ModalMessage>
          </Show>
          <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={creating.busy()}>
            Cancel
          </button>
          <BusyButton
            class="btn btn-primary"
            type="button"
            busy={creating.busy()}
            busyLabel="Creating group…"
            disabled={!name().trim()}
            onClick={create}
          >
            Create group
          </BusyButton>
        </>
      }
    >
      <Field label="Name" required help="Unique in the org, ignoring case. You can rename the group later.">
        <Input
          autofocus
          placeholder="release-managers"
          value={name()}
          onValue={setName}
          onKeyDown={(e) => {
            if (e.key === "Enter") create();
          }}
        />
      </Field>
    </Modal>
  );
}
