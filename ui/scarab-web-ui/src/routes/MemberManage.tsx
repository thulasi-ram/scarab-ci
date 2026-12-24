// One member's page, `/orgs/<org>/settings/members/<id>/manage`, inside
// the settings frame with Members marked in the sidebar. The URL carries the
// Principal's id, never the handle: a handle can be an email address.
//
// It shows who the person is and whether anyone has signed in as them yet,
// their org role with Change role (a grant replaces the role) and Revoke,
// which asks for the handle to be typed, and their repository roles,
// read-only: each is changed on that repository's Settings › Access, next to
// the forge re-sync that seeds them. Someone with no role gets the same page,
// with Grant role. The roles offered go up to the viewer's own; a role above
// it is shown and cannot be changed here.
import { createMemo, createResource, createSignal, For, Show } from "solid-js";
import { A, useNavigate, useParams } from "@solidjs/router";
import { getMember, grantRole, revokeRole } from "../api/client";
import { grantableRoles, memberRepoRoles, memberRows, repoAccessHref, roleName, type MemberRow } from "../identities";
import { me } from "../session";
import { decodeParam, orgHref } from "../settings-nav";
import { SettingsCrumbs, SettingsFrame } from "./Settings";
import { Section } from "./LibraryManage";
import BusyButton, { useAction } from "../components/BusyButton";
import ConfirmDestructive from "../components/ConfirmDestructive";
import { Select } from "../components/Field";
import Pill from "../components/Pill";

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
    return (
      memberRows(bindings())[0] ?? {
        id: m.id,
        handle: m.handle,
        display: m.display_name || m.handle,
        pending: m.claimed === false,
        orgRole: null,
        repos: [],
      }
    );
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
            </Show>{" "}
            · manage a member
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
  // What the last grant or revoke did, shown in the Org role section.
  const [notice, setNotice] = createSignal<string | null>(null);
  const [revoking, setRevoking] = createSignal(false);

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
      <Section title="Member">
        <dl class="kv">
          <dt>Name</dt>
          <dd>{r().display}</dd>
          <dt>Handle</dt>
          <dd class="m">{r().handle}</dd>
          <dt>Sign-in</dt>
          <dd>
            <Show when={r().pending} fallback="Signed in">
              <Pill tone="muted" look="dotted">not signed in yet</Pill>{" "}
              Imported from the forge. These roles become theirs when they sign in with that forge
              account, and nobody else's.
            </Show>
          </dd>
        </dl>
      </Section>

      <Section
        title="Org role"
        foot={
          <Show
            when={!outranked()}
            fallback={<span class="subtle">Only an {roleName(r().orgRole ?? "")} can change or revoke this role.</span>}
          >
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
            <Show when={r().orgRole}>
              <button class="btn btn-danger btn-sm" disabled={busy()} onClick={() => setRevoking(true)}>
                Revoke
              </button>
            </Show>
          </Show>
        }
      >
        <dl class="kv">
          <dt>Role</dt>
          <dd>
            <Show when={r().orgRole} fallback={<span class="subtle">no org role</span>}>
              {(x) => (
                <>
                  <Pill tone="copper">{roleName(x())}</Pill> all of {props.org}
                </>
              )}
            </Show>
          </dd>
        </dl>
        <Show when={notice()}>
          <p class="notice-ok kv-note" role="status">
            {notice()}
          </p>
        </Show>
        <Show when={error()}>
          <p class="error kv-note">{error()}</p>
        </Show>
      </Section>

      <Section title="Repository roles">
        <Show
          when={props.repos.length > 0}
          fallback={<p class="kv-note kv-lead">No roles on single repositories.</p>}
        >
          <dl class="kv" aria-label="Repository roles">
            <For each={props.repos}>
              {(x) => (
                <>
                  <dt>
                    <A class="mono" href={repoAccessHref(props.org, x.repo)}>
                      {x.repo}
                    </A>
                  </dt>
                  <dd>
                    <Pill tone="copper">{roleName(x.role)}</Pill>
                    <Show when={x.source}>
                      {(src) => (
                        <span class="subtle">
                          {" "}
                          {src() === "forge" ? "from the forge's collaborators" : "granted in Scarab"}
                        </span>
                      )}
                    </Show>
                  </dd>
                </>
              )}
            </For>
          </dl>
        </Show>
        <p class="kv-note">
          A role on one repository is changed on that repository's Settings › Access, next to the
          forge re-sync that seeds them. An org role reaches every repository; where both apply, the
          higher one counts.
        </p>
      </Section>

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
            // With no repository role left they are no longer a member: back
            // to the list.
            if (props.repos.length === 0) nav(orgHref(props.org, "members"));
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
