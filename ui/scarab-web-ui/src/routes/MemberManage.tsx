// One member's page, `/orgs/<org>/settings/members/<id>/manage`, inside
// the settings frame with Members marked in the sidebar. The URL carries the
// Principal's id, never the handle: a handle can be an email address.
//
// It shows who the person is and whether anyone has signed in as them yet,
// their org role in a dropdown with Change role (a grant replaces the role)
// and Revoke, which asks for the handle to be typed, and their repository
// roles, read-only: each links to that repository's Settings › Access, where
// it is changed next to the forge re-sync that seeds them. Someone with no
// role gets the same page, with Grant role. The roles offered go up to the
// viewer's own; a role above it is shown and cannot be changed here. A global
// administrator can also sign the person out everywhere (for oneself that is
// on Account › Security), give or take a role on all orgs, and remove the
// person from the whole server or restore them; an org admin sees the role on
// all orgs and cannot change it.
import { createMemo, createResource, createSignal, For, Show } from "solid-js";
import { A, useNavigate, useParams } from "@solidjs/router";
import { endSessionsOf, getMember, giveAllOrgsRole, grantRole, revokeRole, takeAllOrgsRole } from "../api/client";
import { ALL_ORGS_ROLES, grantableRoles, memberRepoRoles, memberRows, repoAccessHref, roleName, type MemberRow } from "../identities";
import { sessionsEnded } from "../security";
import { me } from "../session";
import { decodeParam, orgHref } from "../settings-nav";
import { SettingsCrumbs, SettingsFrame } from "./Settings";
import BusyButton, { useAction } from "../components/BusyButton";
import ConfirmDestructive, { ConfirmAction } from "../components/ConfirmDestructive";
import { DetailRow, DetailRows } from "../components/DetailRows";
import { Select } from "../components/Field";
import PersonAccessRow from "../components/PersonAccess";
import Pill from "../components/Pill";
import { Section } from "../components/Section";

/** `/orgs/:org/settings/members/:id/manage`. */
export default function MemberManage() {
  const params = useParams<{ org: string; id: string }>();
  const org = () => decodeParam(params.org);
  const id = () => decodeParam(params.id);
  const key = createMemo(() => JSON.stringify([org(), id()]));
  return (
    <SettingsFrame kind="org" org={org()} section="members">
      {/* Keyed: another person in the URL is a new page. */}
      <Show when={key()} keyed>
        {(_key) => <Manage org={org()} id={id()} />}
      </Show>
    </SettingsFrame>
  );
}

function Manage(props: { org: string; id: string }) {
  const back = () => orgHref(props.org, "members");
  const [member, { refetch }] = createResource(() => getMember(props.org, props.id));
  const bindings = () => (member.error ? [] : (member()?.bindings ?? []));
  const row = (): MemberRow | undefined => {
    const m = member();
    if (!m) return undefined;
    const held = memberRows(bindings())[0] ?? {
      id: m.id,
      handle: m.handle,
      display: m.display_name || m.handle,
      pending: m.claimed === false,
      orgRole: null,
      repos: [],
    };
    return { ...held, allOrgsRole: m.all_orgs_role };
  };
  // The viewer's own roles in the org, which cap the ones they may give.
  const [own, { refetch: refetchOwn }] = createResource(
    () => me()?.id,
    (id) => getMember(props.org, id),
  );
  const ownKnown = () => own.state === "ready" || own.state === "refreshing";
  const grantable = () =>
    grantableRoles([
      ...(me()?.roles ?? []),
      ...(own()?.bindings ?? []).filter((b) => !b.project).map((b) => b.role),
      own()?.all_orgs_role,
    ]);

  return (
    <>
      <SettingsCrumbs
        trail={[
          { label: "Members", href: back() },
          { label: row()?.display ?? "member", mono: !!row() && row()!.display === row()!.handle },
        ]}
        sub={
          <>
            <span class="mono">{props.org}</span>
            <Show when={row()}>
              {(r) => (
                <>
                  {" "}
                  · <span class="mono">{r().handle}</span>
                </>
              )}
            </Show>
          </>
        }
      />
      <Show
        when={!member.error && !own.error}
        fallback={
          <p class="error">
            {member.error ? "Could not load this member." : "Could not load your own roles in this org."}
          </p>
        }
      >
        <Show when={(!member.loading || member()) && ownKnown()} fallback={<p class="empty">loading…</p>}>
          <Show
            when={row()}
            fallback={
              <p class="empty">
                No such person in {props.org}. <A href={back()}>All members</A>
              </p>
            }
          >
            {(r) => (
              <Member
                org={props.org}
                row={r()}
                repos={memberRepoRoles(bindings(), props.id)}
                grantable={grantable()}
                onChanged={() => Promise.all([refetch(), refetchOwn()])}
              />
            )}
          </Show>
        </Show>
      </Show>
    </>
  );
}

function Member(props: {
  org: string;
  row: MemberRow;
  repos: ReturnType<typeof memberRepoRoles>;
  /** The roles the viewer may grant, change and revoke. */
  grantable: string[];
  /** After a grant or revoke: reads the member again. */
  onChanged: () => unknown;
}) {
  const nav = useNavigate();
  const r = () => props.row;
  const [role, setRole] = createSignal(r().orgRole ?? "member");
  const [error, setError] = createSignal<string | null>(null);
  // What the last grant or revoke did, shown in the Org role row.
  const [notice, setNotice] = createSignal<string | null>(null);
  const [revoking, setRevoking] = createSignal(false);
  const [ending, setEnding] = createSignal(false);
  // How many sessions the last "End sessions" ended.
  const [ended, setEnded] = createSignal<number | null>(null);
  const mayEnd = () => me()?.global_admin === true && me()?.id !== r().id && !r().pending;

  const granting = useAction(async () => {
    setError(null);
    setNotice(null);
    try {
      await grantRole(props.org, { subject: r().id, role: role() });
      setNotice(`${r().display} is ${roleName(role())} on all of ${props.org}.`);
      await props.onChanged();
    } catch (e) {
      setError(e instanceof Error ? e.message : "The server refused the grant.");
    }
  });
  const busy = granting.busy;
  // Their role is above the viewer's own.
  const outranked = () => !!r().orgRole && !props.grantable.includes(r().orgRole!);

  return (
    <>
      <div class="panel">
        <DetailRows>
          <DetailRow
            label="Sign-in"
            note={
              r().pending
                ? "Imported from the forge. Their roles apply once they sign in with that forge account."
                : mayEnd()
                  ? "Ending their sessions signs them out everywhere. Their API tokens and connected apps keep working."
                  : undefined
            }
            action={
              mayEnd() ? (
                <button
                  class="btn btn-danger btn-sm"
                  type="button"
                  onClick={() => {
                    setEnded(null);
                    setEnding(true);
                  }}
                >
                  End sessions
                </button>
              ) : undefined
            }
          >
            <Show when={r().pending} fallback="Has signed in">
              <Pill tone="muted" look="dotted">not signed in yet</Pill>
            </Show>
            <Show when={ended() !== null}>
              <p class="notice-ok" role="status">
                {sessionsEnded(ended()!)}
              </p>
            </Show>
          </DetailRow>
          <DetailRow
            label="Org role"
            note={r().orgRole ? `All of ${props.org}` : "No org role"}
            locked={outranked()}
            why={`Only an ${roleName(r().orgRole ?? "")} can change or revoke this role.`}
            action={
              r().orgRole && !outranked() ? (
                <button class="btn btn-danger btn-sm" disabled={busy()} onClick={() => setRevoking(true)}>
                  Revoke
                </button>
              ) : undefined
            }
          >
            <Show when={!outranked()} fallback={roleName(r().orgRole ?? "")}>
              <div class="mem-role">
                <Select aria-label="Org role" value={role()} onValue={setRole}>
                  <For each={props.grantable}>{(x) => <option value={x}>{roleName(x)}</option>}</For>
                </Select>
                <BusyButton
                  class="btn btn-primary btn-sm"
                  busy={busy()}
                  busyLabel={r().orgRole ? "Changing role…" : "Granting role…"}
                  disabled={role() === r().orgRole}
                  onClick={() => void granting.run()}
                >
                  {r().orgRole ? "Change role" : "Grant role"}
                </BusyButton>
              </div>
            </Show>
            <Show when={notice()}>
              <p class="notice-ok" role="status">
                {notice()}
              </p>
            </Show>
            <Show when={error()}>
              <p class="error">{error()}</p>
            </Show>
          </DetailRow>
          <Show when={r().allOrgsRole || (me()?.global_admin && !r().pending)}>
            <AllOrgsRole row={r()} onChanged={props.onChanged} />
          </Show>
          <Show when={me()?.global_admin}>
            <PersonAccessRow id={r().id} display={r().display} onChanged={props.onChanged} />
          </Show>
        </DetailRows>
      </div>

      <Section
        title="Repository roles"
        aside={<span class="subtle">The higher of an org role and a repository role applies.</span>}
      >
        <Show
          when={props.repos.length > 0}
          fallback={<p class="kv-note kv-lead">No roles on single repositories.</p>}
        >
          <DetailRows>
            <For each={props.repos}>
              {(x) => (
                <DetailRow
                  label={
                    <A class="mono" href={repoAccessHref(props.org, x.repo)} title="Changed on the repository's Settings › Access">
                      {x.repo}
                    </A>
                  }
                  note={
                    x.source ? (x.source === "forge" ? "from the forge's collaborators" : "granted in Scarab") : undefined
                  }
                >
                  {roleName(x.role)}
                </DetailRow>
              )}
            </For>
          </DetailRows>
        </Show>
      </Section>

      <Show when={ending()}>
        <ConfirmAction
          title={`End every session of ${r().display}?`}
          purpose="They are signed out of every browser and command line, and can sign in again."
          confirmLabel="End sessions"
          busyLabel="Ending sessions…"
          danger
          onConfirm={async () => {
            setEnded(await endSessionsOf(r().id));
          }}
          onClose={() => setEnding(false)}
        >
          <p>
            Their API tokens and connected apps keep working until each expires or is revoked. To keep them
            from signing in again, block them at the login provider.
          </p>
        </ConfirmAction>
      </Show>

      <Show when={revoking()}>
        <ConfirmDestructive
          eyebrow={`${props.org} · members`}
          title={`Revoke ${r().handle}'s role on all of ${props.org}?`}
          purpose="Their roles on single repositories stay, and they no longer maintain any environment here. A revoke made here is kept: a later forge re-sync does not give the role back."
          name={r().handle}
          confirmLabel="Revoke role"
          busyLabel="Revoking role…"
          onConfirm={async () => {
            await revokeRole(props.org, r().id);
            // With no other role left they are no longer a member: back to
            // the list.
            if (props.repos.length === 0 && !r().allOrgsRole) nav(orgHref(props.org, "members"));
            else {
              setNotice(`${r().display} no longer holds an org role in ${props.org}.`);
              await props.onChanged();
            }
          }}
          onClose={() => setRevoking(false)}
        />
      </Show>
    </>
  );
}

/** The role the person holds on all orgs: an owner of the server gives,
 *  changes and takes it here, and an org admin reads it. */
function AllOrgsRole(props: { row: MemberRow; onChanged: () => unknown }) {
  const r = () => props.row;
  const held = () => r().allOrgsRole ?? null;
  const mayChange = () => me()?.global_admin === true;
  const [role, setRole] = createSignal(held() ?? ALL_ORGS_ROLES[0]!);
  const [error, setError] = createSignal<string | null>(null);
  const [notice, setNotice] = createSignal<string | null>(null);
  const [taking, setTaking] = createSignal(false);

  const giving = useAction(async () => {
    setError(null);
    setNotice(null);
    try {
      await giveAllOrgsRole(r().id, role());
      setNotice(`${r().display} is ${roleName(role())} on all orgs.`);
      await props.onChanged();
    } catch (e) {
      setError(e instanceof Error ? e.message : "The server refused the role.");
    }
  });

  return (
    <>
      <DetailRow
        label="Role on all orgs"
        note={held() ? "Every org on this server, and each one added later" : "None"}
        locked={!mayChange()}
        why="Only an owner of this server can change or take this role."
        action={
          held() && mayChange() ? (
            <button class="btn btn-danger btn-sm" disabled={giving.busy()} onClick={() => setTaking(true)}>
              Take away
            </button>
          ) : undefined
        }
      >
        <Show when={mayChange()} fallback={roleName(held() ?? "")}>
          <div class="mem-role">
            <Select aria-label="Role on all orgs" value={role()} onValue={setRole}>
              <For each={ALL_ORGS_ROLES}>{(x) => <option value={x}>{roleName(x)}</option>}</For>
            </Select>
            <BusyButton
              class="btn btn-primary btn-sm"
              busy={giving.busy()}
              busyLabel={held() ? "Changing role…" : "Giving role…"}
              disabled={role() === held()}
              onClick={() => void giving.run()}
            >
              {held() ? "Change role" : "Give role"}
            </BusyButton>
          </div>
        </Show>
        <Show when={notice()}>
          <p class="notice-ok" role="status">
            {notice()}
          </p>
        </Show>
        <Show when={error()}>
          <p class="error">{error()}</p>
        </Show>
      </DetailRow>

      <Show when={taking()}>
        <ConfirmAction
          title={`Take ${r().display}'s role on all orgs?`}
          purpose="The roles they were given in an org or a repository stay. Their API tokens lose what rested on this role."
          confirmLabel="Take role"
          busyLabel="Taking role…"
          danger
          onConfirm={async () => {
            await takeAllOrgsRole(r().id);
            setNotice(`${r().display} no longer holds a role on all orgs.`);
            await props.onChanged();
          }}
          onClose={() => setTaking(false)}
        />
      </Show>
    </>
  );
}
