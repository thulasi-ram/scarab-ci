// Settings › Members: who holds which role in the org. An org role applies to
// every repository of the org.
//
// One table row per person: their name (a link to their page) with the
// handle people type and "not signed in yet" for a user a forge
// re-sync created, their org role, and how many repositories they hold a role
// in. Someone with
// repository roles only is listed too: they are a member of the org in
// practice, and someone who holds a role on all orgs, which the row says. So
// is someone with no role whom the forge listed as a member of
// the org's account when they last signed in; their row says when the forge
// last confirmed that, and has Grant role. Grant
// role, beside the page title, grants an org role to anyone in a dialog.
// Changing or revoking one is on the person's page (`…/settings/members/<id>/
// manage`, routes/MemberManage.tsx), which also lists their repository roles.
//
// Each row also names the person's linked account on the org's forge, or
// "not linked"; "No forge account", above the table, shows only the people
// with none (client side, over the loaded list).
//
// A switch above the table (`?view=signed-in`) shows instead the people who
// signed in and opened this org in the last 90 days and hold no role in it,
// newest first, each with when they last opened it and Grant role. The Grant
// role dialog's picker offers the same people first. An owner of the server
// has a third view, the people whose access was removed (`?view=removed`).
// A warning above the table says when nobody checks any more whether the people
// with a role from the forge are still there: no connection serves the org, or
// its forge does not answer.
// Download access review saves who has access to the org as a CSV file.
import { For, Show, createResource, createSignal } from "solid-js";
import { A, useSearchParams } from "@solidjs/router";
import {
  accessReviewCsv,
  grantRole,
  listMembers,
  listVisitors,
  orgForgeRoles,
  type OrgVisitor,
} from "../api/client";
import { uncheckedRolesNote } from "../connections";
import { absTime, relTime } from "../fmt";
import {
  grantableRoles,
  memberHref,
  orgMemberRows,
  repoCountLabel,
  roleName,
  hasForgeAccounts,
  withoutForgeAccount,
  type MemberRow,
  type SuggestedPerson,
} from "../identities";
import { me } from "../session";
import { orgHref } from "../settings-nav";
import CsvDownload from "./CsvDownload";
import Icon from "./Icon";
import BusyButton, { useAction } from "./BusyButton";
import { RowAction } from "./DetailRows";
import Modal, { ModalMessage } from "./Modal";
import PageAction from "./PageAction";
import { Checkbox, Field, Select } from "./Field";
import PrincipalSearch from "./PrincipalSearch";
import PersonCell from "./PersonCell";
import Pill from "./Pill";
import RemovedPeople from "./RemovedPeople";

type Person = { id: string; handle: string };

/** `org`: one org; `null`: the whole server, for its owners. */
function AccessReview(props: { org: string | null; label: string }) {
  return (
    <CsvDownload
      read={() => accessReviewCsv(props.org)}
      label={props.label}
      title="Who holds which role, token and approval, as a CSV file"
    />
  );
}

export default function Members(props: { org: string }) {
  const [search, setSearch] = useSearchParams<{ view?: string }>();
  const signedIn = () => search.view === "signed-in";
  const removed = () => search.view === "removed" && me()?.global_admin === true;
  const listed = () => !signedIn() && !removed();
  const [members, { refetch }] = createResource(() => listMembers(props.org));
  const [forgeRoles] = createResource(() => props.org, orgForgeRoles);
  const unchecked = () => {
    const r = forgeRoles.error ? undefined : forgeRoles();
    return r ? uncheckedRolesNote(r, absTime) : null;
  };
  const [visitors, { refetch: refetchVisitors }] = createResource(() => listVisitors(props.org));
  // `true` = the dialog with no one picked; a person = Grant role from their row.
  const [granting, setGranting] = createSignal<Person | true | null>(null);
  const [notice, setNotice] = createSignal<string | null>(null);

  const allRows = () => (members.error ? [] : orgMemberRows(members() ?? []));
  const unlinked = () => withoutForgeAccount(allRows());
  // "No forge account": only the people who have not linked one.
  const [noForge, setNoForge] = createSignal(false);
  // No column and no switch when no login provider is the org's forge.
  const forgeColumn = () => hasForgeAccounts(allRows());
  const rows = () => (noForge() && forgeColumn() ? unlinked() : allRows());
  const visitorRows = () => (visitors.error ? [] : (visitors() ?? []));
  // `null` is a deployment with no role store (authorization off).
  const available = () => !members.loading && !members.error && members() !== null;
  const roleless = (r: MemberRow) => !r.orgRole && !r.allOrgsRole && r.repos.length === 0;
  const suggested = (): SuggestedPerson[] => visitorRows();
  const mine = () => {
    const row = allRows().find((r) => r.id === me()?.id);
    return grantableRoles([...(me()?.roles ?? []), row?.orgRole, row?.allOrgsRole]);
  };
  // Nothing, not 0, until the list has loaded.
  const memberCount = () => (members.loading && !members() ? "" : allRows().length);
  const visitorCount = () =>
    visitors.loading && !visitors.error && !visitors() ? "" : visitorRows().length;

  return (
    <>
      <Show when={available()}>
        <PageAction>
          <AccessReview org={props.org} label="Download access review" />
          <button class="btn btn-primary btn-sm" onClick={() => setGranting(true)}>
            <Icon icon="plus" size={14} /> Grant role
          </button>
        </PageAction>
      </Show>
      <div class="mem-head">
        <div class="mem-switch" role="tablist" aria-label={`People in ${props.org}`}>
          <button
            type="button"
            role="tab"
            class="mem-switch-opt"
            classList={{ on: listed() }}
            aria-selected={listed()}
            onClick={() => setSearch({ view: undefined })}
          >
            Members <span class="tok-count">{memberCount()}</span>
          </button>
          <button
            type="button"
            role="tab"
            class="mem-switch-opt"
            classList={{ on: signedIn() }}
            aria-selected={signedIn()}
            onClick={() => setSearch({ view: "signed-in" })}
          >
            Signed in, no role <span class="tok-count">{visitorCount()}</span>
          </button>
          <Show when={me()?.global_admin}>
            <button
              type="button"
              role="tab"
              class="mem-switch-opt"
              classList={{ on: removed() }}
              aria-selected={removed()}
              onClick={() => setSearch({ view: "removed" })}
            >
              Removed people
            </button>
          </Show>
        </div>
        <Show when={listed() && forgeColumn()}>
          <Checkbox
            checked={noForge()}
            onChecked={setNoForge}
            label={
              <span title="People with no linked account on the org's forge. A re-sync of collaborators gives them no role">
                No forge account <span class="tok-count">{unlinked().length}</span>
              </span>
            }
          />
        </Show>
        <Show when={removed()}>
          <AccessReview org={null} label="Download review of every org" />
        </Show>
      </div>
      <div class="panel">
        <div class="secrets-body">
          <Show when={members.error}>
            <p class="error">Could not load members.</p>
          </Show>
          <Show when={notice()}>
            <p class="notice-ok">{notice()}</p>
          </Show>

          <Show when={signedIn()}>
            <SignedInPeople
              org={props.org}
              loading={visitors.loading && !visitors.error && !visitors()}
              failed={!!visitors.error}
              available={!visitors.error && visitors() !== null}
              rows={visitorRows()}
              onGrant={setGranting}
            />
          </Show>

          <Show when={removed()}>
            <RemovedPeople org={props.org} />
          </Show>

          <Show when={listed()}>
            <Show when={unchecked()}>
              {(note) => (
                <p class="tok-warn" role="status">
                  <Icon icon="alert-triangle" size={14} />
                  <span>
                    {note()} <A href={orgHref(props.org, "connections")}>Connections</A>
                  </span>
                </p>
              )}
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
                  when={allRows().length > 0}
                  fallback={
                    <Show when={!members.error}>
                      <p class="empty">
                        Nobody yet. This lists people with a role in {props.org}, and members of its
                        GitHub or Forgejo org who have signed in to Scarab.
                      </p>
                    </Show>
                  }
                >
                  <Show
                    when={rows().length > 0}
                    fallback={<p class="empty">Everyone listed has linked an account on the org's forge.</p>}
                  >
                    <div class="table-scroll">
                      <table class="table lib-table person-table fold" aria-label="Members">
                        <thead>
                          <tr>
                            <th>Person</th>
                            <th>Org role</th>
                            <th>Repositories</th>
                            <Show when={forgeColumn()}>
                              <th>Forge account</th>
                            </Show>
                            <th class="acts" />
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
                                  <Show
                                    when={r.orgRole}
                                    fallback={
                                      <Show when={!r.allOrgsRole}>
                                        <span class="subtle">no org role</span>
                                      </Show>
                                    }
                                  >
                                    {(role) => <Pill tone="copper">{roleName(role())}</Pill>}
                                  </Show>
                                  <Show when={r.allOrgsRole}>
                                    {(role) => (
                                      <Pill tone="copper" title="Given by an owner of this server, and held in every org">
                                        {roleName(role())} on all orgs
                                      </Pill>
                                    )}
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
                                <td data-th="Repositories:">
                                  <Show when={r.repos.length > 0} fallback={<span class="subtle">none</span>}>
                                    {repoCountLabel(r.repos.length)}
                                  </Show>
                                </td>
                                <Show when={forgeColumn()}>
                                  <td data-th="Forge account:">
                                    <Show
                                      when={r.forgeAccounts?.length}
                                      fallback={<span class="subtle">not linked</span>}
                                    >
                                      <For each={r.forgeAccounts}>
                                        {(a) => (
                                          <span class="person-id mono">
                                            {a.provider}:{a.handle}
                                          </span>
                                        )}
                                      </For>
                                    </Show>
                                  </td>
                                </Show>
                                <td class="acts keep">
                                  <Show when={roleless(r)}>
                                    <RowAction onClick={() => setGranting(r)}>Grant role</RowAction>
                                  </Show>
                                  <A class="row-act" href={memberHref(props.org, r.id)}>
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
            </Show>
          </Show>
        </div>
      </div>

      {/* Keyed: the dialog gets the value, not an accessor, so closing it
          (granting back to null) never reads a stale accessor while it is
          torn down — which would throw inside the grant's success path. */}
      <Show when={granting()} keyed>
        {(g) => (
          <GrantRoleDialog
            org={props.org}
            person={g === true ? undefined : (g as Person)}
            suggested={suggested()}
            roles={mine()}
            onClose={() => setGranting(null)}
            onGranted={(subject, role) => {
              setGranting(null);
              setNotice(`${subject} is ${roleName(role)} on all of ${props.org}.`);
              void refetch();
              void refetchVisitors();
            }}
          />
        )}
      </Show>
    </>
  );
}

/** Grant an org role: find the user (or take `person`, from their row), pick
 *  the role. A grant to someone who holds an org role already replaces it. */
export function GrantRoleDialog(props: {
  org: string;
  person?: { id: string; handle: string };
  /** People the picker offers first: the org's signed-in people with no role. */
  suggested?: SuggestedPerson[];
  /** The roles offered: the ones the viewer may grant. */
  roles: string[];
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
        <Show
          when={subject()}
          fallback={<PrincipalSearch org={props.org} onPick={setSubject} suggested={props.suggested} />}
        >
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
          <For each={props.roles}>{(r) => <option value={r}>{roleName(r)}</option>}</For>
        </Select>
      </Field>
    </Modal>
  );
}

/** The people who signed in and opened the org and hold no role in it:
 *  name, when they last opened it, and Grant role. */
function SignedInPeople(props: {
  org: string;
  loading: boolean;
  failed: boolean;
  /** `false` = no role or identity store (authorization off). */
  available: boolean;
  rows: OrgVisitor[];
  onGrant: (p: Person) => void;
}) {
  return (
    <Show when={!props.loading} fallback={<p class="empty">loading…</p>}>
      <Show when={props.failed}>
        <p class="error">Could not load who signed in.</p>
      </Show>
      <Show
        when={props.failed || props.available}
        fallback={
          <p class="empty">
            This deployment has no role store: authorization is off, so there is nobody to grant
            anything to.
          </p>
        }
      >
        <Show
          when={props.rows.length > 0}
          fallback={
            <Show when={!props.failed}>
              <p class="empty">
                Nobody yet. This lists people who signed in to Scarab and opened {props.org} in the
                last 90 days, and hold no role in it.
              </p>
            </Show>
          }
        >
          <div class="table-scroll">
            <table class="table lib-table person-table fold" aria-label="Signed in, no role">
              <thead>
                <tr>
                  <th>Person</th>
                  <th>Last opened</th>
                  <th class="acts" />
                </tr>
              </thead>
              <tbody>
                <For each={props.rows}>
                  {(r) => (
                    <tr>
                      <td class="keep">
                        <PersonCell
                          display={r.display_name || r.handle}
                          handle={r.handle}
                          pending={false}
                          href={memberHref(props.org, r.id)}
                        />
                        <Show when={r.identities.length > 0}>
                          <span class="person-line">
                            <For each={r.identities}>
                              {(i) => (
                                <Pill tone="plain" look="dotted">
                                  {i.provider}:{i.handle}
                                </Pill>
                              )}
                            </For>
                          </span>
                        </Show>
                      </td>
                      <td data-th="Last opened:">
                        <span class="subtle" title={`${absTime(r.last_seen_at)}, up to 15 minutes early`}>
                          {relTime(r.last_seen_at)}
                        </span>
                      </td>
                      <td class="acts keep">
                        <RowAction onClick={() => props.onGrant({ id: r.id, handle: r.handle })}>Grant role</RowAction>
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
  );
}
