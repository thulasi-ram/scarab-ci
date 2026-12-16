// Settings › Members: who holds which role in the org. An org role applies to
// every repository of the org.
//
// One table row per person: their name (a link to their page) with the
// handle people type and "not signed in yet" for a user a forge
// re-sync created, their org role, and how many repositories they hold a role
// in. Someone with
// repository roles only is listed too: they are a member of the org in
// practice. So is someone with no role whom the forge listed as a member of
// the org's account when they last signed in; their row says when the forge
// last confirmed that, and has Grant role. Grant
// role, top right, grants an org role to anyone in a dialog. Changing
// or revoking one is on the person's page (`…/settings/members/<id>/
// manage`, routes/MemberManage.tsx), which also lists their repository roles.
import { For, Show, createResource, createSignal } from "solid-js";
import { A } from "@solidjs/router";
import { grantRole, listMembers } from "../api/client";
import { absTime, relTime } from "../fmt";
import { memberHref, orgMemberRows, ORG_ROLES, repoCountLabel, type MemberRow } from "../identities";
import Icon from "./Icon";
import Chips from "./Chips";
import BusyButton, { useAction } from "./BusyButton";
import Modal, { ModalMessage } from "./Modal";
import { Field, Select } from "./Field";
import PrincipalSearch from "./PrincipalSearch";
import Pill from "./Pill";

export default function Members(props: { org: string }) {
  const [members, { refetch }] = createResource(() => listMembers(props.org));
  // `true` = the dialog with no one picked; a row = Grant role from that row.
  const [granting, setGranting] = createSignal<MemberRow | true | null>(null);
  const [notice, setNotice] = createSignal<string | null>(null);

  const rows = () => (members.error ? [] : orgMemberRows(members() ?? []));
  // `null` is a deployment with no role store (authorization off).
  const available = () => !members.loading && !members.error && members() !== null;
  const roleless = (r: MemberRow) => !r.orgRole && r.repos.length === 0;

  return (
    <div class="panel">
      <div class="panel-h">
        <span>
          Members · {props.org} <span class="tok-count">{rows().length}</span>
        </span>
        <Show when={available()}>
          <button class="btn btn-primary btn-sm" onClick={() => setGranting(true)}>
            <Icon icon="plus" size={14} /> Grant role
          </button>
        </Show>
      </div>
      <div class="secrets-body">
        <Show when={members.error}>
          <p class="error">Could not load members.</p>
        </Show>
        <Show when={notice()}>
          <p class="notice-ok">{notice()}</p>
        </Show>

        <Show when={!members.loading || members()} fallback={<p class="empty">loading…</p>}>
          <Show
            when={members.error || members() !== null}
            fallback={
              <p class="empty">
                This deployment has no role store: authorization is off, so there is nobody to
                grant anything to.
              </p>
            }
          >
            <Show
              when={rows().length > 0}
              fallback={
                <Show when={!members.error}>
                  <p class="empty">
                    Nobody yet. This lists people with a role in {props.org}, and members of its
                    GitHub or Forgejo org who have signed in to Scarab.
                  </p>
                </Show>
              }
            >
              <p class="subtle">
                People with a role in {props.org}, and members of its GitHub or Forgejo org who have
                signed in to Scarab.
              </p>
              <div class="table-scroll">
                <table class="table lib-table person-table" aria-label="Members">
                  <thead>
                    <tr>
                      <th>Person</th>
                      <th>Org role</th>
                      <th>Repositories</th>
                      <th />
                    </tr>
                  </thead>
                  <tbody>
                    <For each={rows()}>
                      {(r) => (
                        <tr>
                          <td class="keep">
                            <PersonCell
                              display={r.display}
                              handle={r.handle}
                              pending={r.pending}
                              href={memberHref(props.org, r.id)}
                            />
                          </td>
                          <td>
                            <Show when={r.orgRole} fallback={<span class="subtle">no org role</span>}>
                              {(role) => <Pill tone="copper">{role()}</Pill>}
                            </Show>
                            <Show when={roleless(r) && r.seenAt}>
                              {(at) => (
                                <span
                                  class="person-id subtle"
                                  title={`The forge last said they are a member of ${props.org}'s account on ${absTime(at())}`}
                                >
                                  last checked {relTime(at())}
                                </span>
                              )}
                            </Show>
                          </td>
                          <td>
                            <Show when={r.repos.length > 0} fallback={<span class="subtle">none</span>}>
                              {repoCountLabel(r.repos.length)}
                            </Show>
                          </td>
                          <td class="acts keep">
                            <Show when={roleless(r)}>
                              <button class="btn btn-ghost btn-sm" type="button" onClick={() => setGranting(r)}>
                                Grant role
                              </button>
                            </Show>
                            <A class="btn btn-ghost btn-sm" href={memberHref(props.org, r.id)}>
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
        </Show>
      </div>

      {/* Keyed: the dialog gets the value, not an accessor, so closing it
          (granting back to null) never reads a stale accessor while it is
          torn down — which would throw inside the grant's success path. */}
      <Show when={granting()} keyed>
        {(g) => (
          <GrantRoleDialog
            org={props.org}
            person={g === true ? undefined : (g as MemberRow)}
            onClose={() => setGranting(null)}
            onGranted={(subject, role) => {
              setGranting(null);
              setNotice(`${subject} is ${role} on all of ${props.org}.`);
              void refetch();
            }}
          />
        )}
      </Show>
    </div>
  );
}

/** Grant an org role: find the user (or take `person`, from their row), pick
 *  the role. A grant to someone who holds an org role already replaces it. */
export function GrantRoleDialog(props: {
  org: string;
  person?: { id: string; handle: string };
  onClose: () => void;
  onGranted: (subject: string, role: string) => void;
}) {
  // A person from a row is granted by id, and shown by handle.
  const [subject, setSubject] = createSignal(props.person?.handle ?? "");
  const [role, setRole] = createSignal("member");
  const [error, setError] = createSignal<string | null>(null);

  const granting = useAction(async () => {
    setError(null);
    try {
      const who = props.person && subject() === props.person.handle ? props.person.id : subject();
      await grantRole(props.org, { subject: who, role: role() });
      props.onGranted(subject(), role());
    } catch (e) {
      setError(e instanceof Error ? e.message : "The server refused the grant.");
    }
  });
  const busy = granting.busy;
  const grant = () => {
    if (subject()) void granting.run();
  };

  return (
    <Modal
      eyebrow={`${props.org} · members`}
      title="Grant role"
      purpose={`An org role applies to every repository in ${props.org}.`}
      busy={busy()}
      onClose={props.onClose}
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
            busyLabel="Granting role…"
            disabled={!subject()}
            onClick={grant}
          >
            Grant role
          </BusyButton>
        </>
      }
    >
      <Field
        label="User"
        required
        help="A user exists once they have signed in, or once a re-sync imported their forge account."
      >
        <Show when={subject()} fallback={<PrincipalSearch org={props.org} onPick={setSubject} />}>
          <div class="tok-life">
            <span class="tok-scope mono">{subject()}</span>
            <button class="btn btn-ghost btn-sm" type="button" onClick={() => setSubject("")}>
              Change
            </button>
          </div>
        </Show>
      </Field>
      <Field label="Role" help={`Held on all of ${props.org}. A grant to someone with an org role replaces it.`}>
        <Select value={role()} onValue={setRole}>
          <For each={ORG_ROLES}>{(r) => <option value={r}>{r}</option>}</For>
        </Select>
      </Field>
    </Modal>
  );
}

const NOT_SIGNED_IN = [
  {
    label: "not signed in yet",
    tone: "muted" as const,
    title: "Imported from the forge; becomes theirs when they sign in with that forge account",
  },
];

/** A person in a table cell: their name (a link to `href` when given), the
 *  handle people type, and "not signed in yet" for a user a forge
 *  re-sync created. Members and a repository's Access both use it. */
export function PersonCell(props: { display: string; handle: string; pending: boolean; href?: string }) {
  return (
    <>
      <span class="person-line">
        <Show when={props.href} fallback={<span class="person-name">{props.display}</span>}>
          {(href) => (
            <A class="person-name oenv-link" href={href()}>
              {props.display}
            </A>
          )}
        </Show>
        <Show when={props.pending}>
          <Chips chips={NOT_SIGNED_IN} />
        </Show>
      </span>
      <span class="person-id mono">{props.handle}</span>
    </>
  );
}
