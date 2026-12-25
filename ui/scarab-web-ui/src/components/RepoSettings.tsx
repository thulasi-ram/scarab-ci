// A repository's Settings tab: the menu organization settings has
// (SettingsMenu), with one section in view, picked by the address
// (repo-settings-nav.ts). Each section reads only what it shows.
//
// Everyone who can open the repository sees every entry: a section they may
// not read says who can, in place of its list.
//
// General is what the server knows about where the repository lives, with
// Disable for those who may unbind it. Disable is the org page's: the same
// confirmation and unbind call (DisableRepository), offered under the rule the
// unbind endpoint applies: the caller administers the org and the connection
// is not managed by configuration. The repository's project (`GET /v1/repos`, which the page
// already loads) names its connection; the panel finds that connection in
// the org's connection list for its health and whether configuration manages
// it. No forge is asked. Once it is disabled the repository has no page, so
// the tab goes to the org page.
//
// A Forgejo repository has its own webhook on the forge, so the panel also
// offers Register webhook: the retry for when enabling could not register it.
// GitHub delivers every repository's events to the App, so there is none.
//
// Each fact is a row with its action beside it. Move to another connection,
// for an org admin when the org has another
// connection to the same forge: the server reads the repository through
// that connection and records the move on the Repairs page, and the review
// dialog opens here to apply it with a passkey. A repository an operator
// moved without reading the forge says so until the hourly repository check
// proves the new connection reaches it.
//
// Access is one table: the repository's own role bindings, each with where it
// came from (granted in Scarab, or seeded from the forge's collaborators by a
// re-sync) and Revoke, then, under a "Through their org role" group row and
// greyed, the people whose org role reaches the repository. Org roles are
// managed under Settings › Members; this panel grants (Grant access, top
// right, in a dialog), revokes and re-syncs at this repository's scope only.
//
// The bindings list and grant/revoke are org-admin actions on the server, so
// the panel shows them to org admins only; anyone else sees a line saying so.
//
// Secrets is the repository's key list, Cloud identities the identities its
// Runs use. Policies holds the repository's own Library policies and Plugin
// policies (PolicyLists, the one place a project's lists are edited).
import { For, Match, Show, Switch, createMemo, createResource, createSignal } from "solid-js";
import { A, useLocation, useNavigate } from "@solidjs/router";
import {
  checkMove,
  grantRole,
  importFromForge,
  listBindings,
  listConnections,
  registerRepoWebhook,
  revokeRole,
  type Binding,
  type Connection,
  type Project,
} from "../api/client";
import { moveCandidates } from "../repairs";
import { RepairReview } from "./Repairs";
import { me } from "../session";
import { administers, orgHref } from "../settings-nav";
import { grantableRoles, repoAccessRows, resyncDiff, roleName, type ResyncChange, type RoleSource } from "../identities";
import {
  OLD_REPO_LIBRARY_POLICIES_ANCHOR,
  REPO_SETTINGS_SECTIONS,
  repoPlaceQuery,
  type RepoSettingsSection,
} from "../repo-settings-nav";
import { connectionHref, forgeName } from "../connections";
import { absTime, relTime } from "../fmt";
import { UNREACHABLE_NOTE, orgPageHref } from "../org-page";
import BusyButton, { useAction } from "./BusyButton";
import Icon from "./Icon";
import ConfirmDestructive from "./ConfirmDestructive";
import { DetailRow, DetailRows, RowAction } from "./DetailRows";
import DisableRepository, { type DisableTarget } from "./DisableRepository";
import Modal, { ModalMessage, ModalSection } from "./Modal";
import { Field, Select } from "./Field";
import PrincipalSearch from "./PrincipalSearch";
import { PersonCell } from "./Members";
import CloudIdentities from "./CloudIdentities";
import PolicyLists from "./PolicyLists";
import SecretKeyList from "./SecretKeyList";
import SettingsMenu from "./SettingsMenu";
import { LIBRARY_KINDS, LIBRARY_POLICIES_ANCHOR, PLUGIN_KINDS, PLUGIN_POLICIES_ANCHOR } from "../policies";
import Pill from "./Pill";

/** The org's connections as an admin of the org reads them, and the
 *  repository's own among them. */
type ConnectionRead = { connection: Connection | null; all: Connection[]; error: string | null };

export default function RepoSettings(props: {
  org: string;
  repo: string;
  /** The section in view. */
  section: RepoSettingsSection;
  /** The Environment picked in Secrets; `""` is all of them. */
  secretEnv: string;
  onSecretEnv: (environment: string) => void;
  /** The repository's project from `GET /v1/repos`; null when it has none. */
  project: Project | null;
  /** The Project changed here (moved to another connection): read it again. */
  onProjectChanged: () => void;
}) {
  const location = useLocation();
  const hrefOf = (section: RepoSettingsSection) =>
    `${location.pathname}${repoPlaceQuery(location.search, { tab: "settings", section })}`;
  const items = createMemo(() => REPO_SETTINGS_SECTIONS.map((s) => ({ href: hrefOf(s.id), label: s.label })));

  const canAdmin = () => administers(me(), props.org);
  // General shows the connection, Access names its forge. A memo, so going
  // from one to the other does not read it again.
  const showsConnection = createMemo(() => props.section === "general" || props.section === "access");
  // Connections are listed to org admins only. A failed list is said, not
  // read as "no connection": that would hide Disable and Register webhook.
  const [loaded, { refetch: refetchConnections }] = createResource(
    () =>
      showsConnection() && canAdmin() && props.project ? { org: props.org, id: props.project.connection_id } : false,
    async (k): Promise<ConnectionRead> => {
      try {
        const list = await listConnections(k.org);
        return { connection: list.find((c) => c.id === k.id) ?? null, all: list, error: null };
      } catch (e) {
        const why = e instanceof Error ? e.message : "the server did not answer";
        return { connection: null, all: [], error: why };
      }
    },
  );

  return (
    <SettingsMenu
      label="Repository settings"
      heading="Repository settings"
      items={items()}
      active={hrefOf(props.section)}
    >
      <Switch>
        <Match when={props.section === "general"}>
          <RepoGeneral
            org={props.org}
            repo={props.repo}
            project={props.project}
            read={loaded() ?? null}
            onMoved={() => {
              props.onProjectChanged();
              void refetchConnections();
            }}
          />
        </Match>
        <Match when={props.section === "access"}>
          <Show
            when={canAdmin()}
            fallback={
              <div class="panel">
                <div class="panel-h"><span>Access</span></div>
                <div class="settings-body">
                  <p class="empty">Only an admin of {props.org} can see and change who has access to {props.repo}.</p>
                </div>
              </div>
            }
          >
            <RepoAccess org={props.org} repo={props.repo} forge={forgeName(loaded()?.connection?.kind)} />
          </Show>
        </Match>
        <Match when={props.section === "secrets"}>
          <SecretKeyList
            org={props.org}
            repo={props.repo}
            environment={props.secretEnv}
            onEnvironment={props.onSecretEnv}
          />
        </Match>
        <Match when={props.section === "cloud-identities"}>
          <CloudIdentities org={props.org} project={props.repo} />
        </Match>
        <Match when={props.section === "policies"}>
          <PolicyLists
            org={props.org}
            project={props.repo}
            kinds={LIBRARY_KINDS}
            anchor={LIBRARY_POLICIES_ANCHOR}
            oldAnchor={OLD_REPO_LIBRARY_POLICIES_ANCHOR}
            title="Library policies"
          />
          <PolicyLists
            org={props.org}
            project={props.repo}
            kinds={PLUGIN_KINDS}
            anchor={PLUGIN_POLICIES_ANCHOR}
            title="Plugin policies"
          />
        </Match>
      </Switch>
    </SettingsMenu>
  );
}

/** Where the repository lives: its forge and connection, Register webhook,
 *  Move to another connection and Disable. */
function RepoGeneral(props: {
  org: string;
  repo: string;
  project: Project | null;
  /** Null until read, and for anyone but an org admin. */
  read: ConnectionRead | null;
  /** The repository moved to another connection. */
  onMoved: () => void;
}) {
  const connection = () => props.read?.connection ?? null;
  const connectionError = () => props.read?.error ?? null;
  // What Disable unbinds, when the caller may: the connection is listed only
  // to org admins, and one managed by configuration is read-only here.
  const binding = (): DisableTarget | null => {
    const c = connection();
    const p = props.project;
    if (!c || !p || c.managed_by_config) return null;
    return { connection_id: c.id, owner: p.owner, name: p.name, project: p.project };
  };
  /** Why it cannot be disabled here; none while that is not known. */
  const whyNotDisable = () => {
    if (!administers(me(), props.org)) return "Org admins only";
    return connection()?.managed_by_config ? "Connection managed by configuration" : undefined;
  };
  const [disabling, setDisabling] = createSignal(false);
  const navigate = useNavigate();
  // Where the Project may move: the org's other connections to its forge.
  const candidates = () => {
    const c = connection();
    return c ? moveCandidates(props.read?.all ?? [], c) : [];
  };
  const [moving, setMoving] = createSignal(false);
  const [reviewing, setReviewing] = createSignal<string | null>(null);

  const [hookNote, setHookNote] = createSignal<string | null>(null);
  const hook = useAction(async (b: DisableTarget) => {
    setHookNote(null);
    await registerRepoWebhook(b.connection_id, b.owner, b.name);
    setHookNote("Webhook registered.");
  });

  return (
    <>
      <div class="panel">
        <div class="panel-h"><span>Repository</span></div>
        <Show
          when={props.project?.repo_url}
          fallback={
            <div class="settings-body">
              <p class="empty">{props.org}/{props.repo} is not bound to a forge connection.</p>
            </div>
          }
        >
          {(url) => (
            <DetailRows>
              <DetailRow label="Forge">
                <a class="mono" href={url()} target="_blank" rel="noopener noreferrer">
                  {url()}
                </a>
              </DetailRow>
              <Show when={connectionError()}>
                {(why) => (
                  <DetailRow label="Connection">
                    <span class="error">Could not load it: {why()}</span>
                  </DetailRow>
                )}
              </Show>
              <Show when={connection()}>
                {(c) => (
                  <>
                    <DetailRow
                      label="Connection"
                      note={<ConnectionWarnings project={props.project} />}
                      action={
                        candidates().length > 0 ? (
                          <RowAction onClick={() => setMoving(true)}>Move to another connection</RowAction>
                        ) : undefined
                      }
                    >
                      {forgeName(c().kind)}{" "}
                      <A class="mono" href={connectionHref(props.org, c().id)}>
                        {c().id}
                      </A>
                    </DetailRow>
                    <DetailRow label="Credential">
                      <span class={c().credential_present ? "" : "error"}>
                        {c().credential_present ? "Present" : "Missing"}
                      </span>
                    </DetailRow>
                    <DetailRow
                      label="Last webhook delivery"
                      note={
                        hook.failure() ? <span class="error">{hook.failure()}</span> : (hookNote() ?? undefined)
                      }
                      action={
                        <Show when={c().kind !== "github" && binding()}>
                          {(b) => (
                            <BusyButton
                              class="row-act"
                              type="button"
                              busy={hook.busy()}
                              busyLabel="Registering webhook…"
                              title="Register (or register again) this repository's webhook on the forge"
                              onClick={() => void hook.run(b())}
                            >
                              Register webhook
                            </BusyButton>
                          )}
                        </Show>
                      }
                    >
                      <Show when={c().last_delivery_at} fallback="None yet">
                        {(at) => (
                          <span title={`${absTime(at())}. Recorded per forge kind, across all ${forgeName(c().kind)} connections.`}>
                            {relTime(at())}
                          </span>
                        )}
                      </Show>
                    </DetailRow>
                  </>
                )}
              </Show>
              <Show when={binding() || whyNotDisable()}>
                <DetailRow
                  label="Status"
                  note={binding() ? "Disabled, it starts no runs and keeps its settings" : undefined}
                  locked={!binding()}
                  why={whyNotDisable()}
                  action={
                    binding() ? (
                      <RowAction onClick={() => !hook.busy() && setDisabling(true)}>Disable repository</RowAction>
                    ) : undefined
                  }
                >
                  Enabled
                </DetailRow>
              </Show>
            </DetailRows>
          )}
        </Show>
      </div>
      <Show when={moving() && props.project}>
        {(p) => (
          <MoveRepository
            org={props.org}
            project={p()}
            candidates={candidates()}
            onClose={() => setMoving(false)}
            onChecked={(id) => {
              setMoving(false);
              setReviewing(id);
            }}
          />
        )}
      </Show>
      <Show when={reviewing()}>
        {(id) => (
          <RepairReview
            org={props.org}
            id={id()}
            onClose={() => setReviewing(null)}
            onChanged={props.onMoved}
          />
        )}
      </Show>
      <Show when={disabling() ? binding() : null}>
        {(r) => (
          <DisableRepository
            org={props.org}
            repo={r()}
            onDisabled={() => navigate(orgPageHref(props.org))}
            onClose={() => setDisabling(false)}
          />
        )}
      </Show>
    </>
  );
}

/** Why the connection may not reach the repository: the forge says it no longer
 *  covers it, or an operator moved it here without reading the forge. */
function ConnectionWarnings(props: { project: Project | null }) {
  return (
    <>
      <Show when={props.project?.unreachable_since != null}>
        <span class="repo-unreachable-note">
          <Icon icon="alert-triangle" size={12} /> {UNREACHABLE_NOTE}
        </span>
      </Show>
      <Show when={props.project?.reach_unproven_from}>
        {(from) => (
          <span class="repo-unreachable-note">
            <Icon icon="alert-triangle" size={12} />
            <span>
              An operator moved it here from <span class="mono">{from()}</span> without reading the forge.
              The hourly repository check has not proved yet that this connection reaches it.
            </span>
          </span>
        )}
      </Show>
    </>
  );
}

/** Pick the connection to move to; the server checks the move on the forge
 *  and records it, and the caller opens its review. */
function MoveRepository(props: {
  org: string;
  project: Project;
  candidates: Connection[];
  onClose: () => void;
  onChecked: (diagnosis: string) => void;
}) {
  const [to, setTo] = createSignal(props.candidates[0]?.id ?? "");
  const check = useAction(async () => {
    const d = await checkMove(props.org, props.project.owner, props.project.name, to());
    props.onChecked(d.diagnosis.id);
  });
  return (
    <Modal
      title="Move to another connection"
      purpose={`${props.project.owner}/${props.project.name} is bound through ${props.project.connection_id}. The server reads it through the connection you pick: it must answer the same repository id, owned by the same account. Nothing moves until you apply the Repair.`}
      busy={check.busy()}
      onClose={props.onClose}
      footer={
        <>
          <Show when={check.failure()}>
            <ModalMessage>{check.failure()}</ModalMessage>
          </Show>
          <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={check.busy()}>
            Cancel
          </button>
          <BusyButton
            class="btn btn-primary"
            type="button"
            busy={check.busy()}
            busyLabel="Reading the forge…"
            disabled={!to()}
            onClick={() => void check.run()}
          >
            Check the move
          </BusyButton>
        </>
      }
    >
      <Field label="Connection" help="The org's other connections to the same forge and account.">
        <Select mono value={to()} onValue={setTo}>
          <For each={props.candidates}>
            {(c) => (
              <option value={c.id}>
                {c.id}
                {c.account_login ? ` (${c.account_login})` : ""}
              </option>
            )}
          </For>
        </Select>
      </Field>
    </Modal>
  );
}

function RepoAccess(props: { org: string; repo: string; forge: string }) {
  const [bindings, { refetch }] = createResource(
    () => props.org,
    (org) => listBindings(org),
  );
  // A resource read in its error state throws, so an error lists nobody.
  const rows = () => repoAccessRows(bindings.error ? [] : (bindings() ?? []), props.repo);
  // The viewer's own roles that reach this repository.
  const mine = () =>
    grantableRoles([
      ...(me()?.roles ?? []),
      ...(bindings.error ? [] : (bindings() ?? []))
        .filter((b) => b.id === me()?.id && (!b.project || b.project === props.repo))
        .map((b) => b.role),
    ]);
  const [notice, setNotice] = createSignal<string | null>(null);
  const [granting, setGranting] = createSignal(false);
  /** The person being revoked: their id (what the request names) and their
   *  handle (what the dialog asks to type). */
  const [revoking, setRevoking] = createSignal<{ id: string; handle: string } | null>(null);
  const [resyncing, setResyncing] = createSignal(false);
  // `null` is a deployment with no role store (authorization off).
  const available = () => !bindings.loading && !bindings.error && bindings() !== null;
  const source = (s: RoleSource) =>
    s === "forge" ? `from ${props.forge} collaborators` : s === "scarab" ? "granted in Scarab" : "";

  // A refusal shows in the confirm dialog.
  const revoke = async (id: string) => {
    await revokeRole(props.org, id, props.repo);
    setNotice(null);
    await refetch();
  };

  return (
    <div class="panel access-panel">
      <div class="panel-h">
        <span>Access</span>
        <Show when={available()}>
          <span class="oenv-actions">
            <button class="btn btn-ghost btn-sm" onClick={() => setResyncing(true)}>
              <Icon icon="rotate-cw" size={13} /> Re-sync collaborators
            </button>
            <button class="btn btn-primary btn-sm" onClick={() => setGranting(true)}>
              <Icon icon="plus" size={14} /> Grant access
            </button>
          </span>
        </Show>
      </div>
      <div class="secrets-body">
        <Show when={bindings.error}>
          <p class="error">Could not load who has access.</p>
        </Show>
        <Show when={notice()}>
          <p class="notice-ok">{notice()}</p>
        </Show>
        <Show when={!bindings.loading || bindings()} fallback={<p class="empty">loading…</p>}>
          <Show
            when={bindings.error || bindings() !== null}
            fallback={
              <p class="empty">
                This deployment has no role store: authorization is off (dev), so there is
                nobody to grant anything to.
              </p>
            }
          >
            <Show when={rows().direct.length === 0 && !bindings.error}>
              <p class="empty">
                Nobody holds a role on {props.repo} itself. Grant someone access, or re-sync
                the repository's collaborators from {props.forge}.
              </p>
            </Show>
            <Show when={rows().direct.length + rows().viaOrg.length > 0}>
              <div class="table-scroll">
                <table class="table lib-table person-table access-table fold" aria-label={`Access to ${props.repo}`}>
                  <thead>
                    <tr>
                      <th>Person</th>
                      <th>Role</th>
                      <th>Source</th>
                      <th>
                        <span class="sr-only">Actions</span>
                      </th>
                    </tr>
                  </thead>
                  <tbody>
                    <For each={rows().direct}>
                      {(r) => (
                        <tr>
                          <td class="keep">
                            <PersonCell display={r.display} handle={r.handle} pending={r.pending} />
                          </td>
                          <td>
                            <Pill tone="copper">{roleName(r.role)}</Pill>
                            <Show when={r.orgRole}>
                              {(o) => <span class="access-note">also org role {roleName(o())}; the higher applies</span>}
                            </Show>
                          </td>
                          <td>{source(r.source)}</td>
                          <td class="acts keep">
                            <button
                              class="btn btn-danger btn-sm"
                              disabled={!mine().includes(r.role)}
                              title={
                                mine().includes(r.role) ? undefined : `Only an ${roleName(r.role)} can revoke this role`
                              }
                              onClick={() => setRevoking({ id: r.id, handle: r.handle })}
                            >
                              Revoke
                            </button>
                          </td>
                        </tr>
                      )}
                    </For>
                    <Show when={rows().viaOrg.length > 0}>
                      <tr class="access-group">
                        <th colSpan={4} scope="colgroup">
                          Through their org role, set under{" "}
                          <A href={orgHref(props.org, "members")}>Members</A>
                        </th>
                      </tr>
                      <For each={rows().viaOrg}>
                        {(r) => (
                          <tr class="access-via-org">
                            <td class="keep">
                              <PersonCell display={r.display} handle={r.handle} pending={r.pending} />
                            </td>
                            <td>
                              via org role <Pill tone="copper">{roleName(r.orgRole)}</Pill>
                            </td>
                            <td>all of {props.org}</td>
                            <td />
                          </tr>
                        )}
                      </For>
                    </Show>
                  </tbody>
                </table>
              </div>
            </Show>
          </Show>
        </Show>
      </div>

      <Show when={granting()}>
        <GrantAccessDialog
          org={props.org}
          repo={props.repo}
          roles={mine()}
          onClose={() => setGranting(false)}
          onGranted={(subject, role) => {
            setGranting(false);
            setNotice(`${subject} is ${roleName(role)} on ${props.repo}.`);
            void refetch();
          }}
        />
      </Show>
      <Show when={revoking()}>
        {(s) => (
          <ConfirmDestructive
            title={`Revoke ${s().handle}'s role on ${props.repo}?`}
            purpose="A revoke made here is kept: a later forge re-sync does not give the role back. An org role they hold still applies."
            name={s().handle}
            confirmLabel="Revoke role"
            busyLabel="Revoking role…"
            onConfirm={() => revoke(s().id)}
            onClose={() => setRevoking(null)}
          />
        )}
      </Show>
      <Show when={resyncing()}>
        <ResyncDialog
          org={props.org}
          repo={props.repo}
          forge={props.forge}
          onDone={() => refetch()}
          onClose={() => setResyncing(false)}
        />
      </Show>
    </div>
  );
}

/** Grant a role on one repository: find the user, pick the role. A grant to
 *  someone who holds a role here already replaces it. */
function GrantAccessDialog(props: {
  org: string;
  repo: string;
  /** The roles offered: the ones the viewer may grant. */
  roles: string[];
  onClose: () => void;
  onGranted: (subject: string, role: string) => void;
}) {
  const [subject, setSubject] = createSignal("");
  const [role, setRole] = createSignal("member");
  const granting = useAction(async () => {
    await grantRole(props.org, { subject: subject(), role: role(), project: props.repo });
    props.onGranted(subject(), role());
  });
  const busy = granting.busy;
  const error = granting.failure;

  return (
    <Modal
      eyebrow={`${props.org}/${props.repo} · access`}
      title="Grant access"
      purpose={`A role on ${props.repo} only. Org roles are managed under Settings › Members.`}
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
            busyLabel="Granting access…"
            disabled={!subject()}
            onClick={() => void granting.run()}
          >
            Grant access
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
      <Field label="Role" help={`Held on ${props.repo}. A grant to someone with a role here replaces it.`}>
        <Select value={role()} onValue={setRole}>
          <For each={props.roles}>{(r) => <option value={r}>{roleName(r)}</option>}</For>
        </Select>
      </Field>
    </Modal>
  );
}

// The re-sync is a forge round-trip that writes, with no dry run on the
// server, so the dialog explains what it does, then runs it and shows what
// changed. The change is read from the bindings listed before and after.
function ResyncDialog(props: {
  org: string;
  repo: string;
  forge: string;
  onDone: () => void;
  onClose: () => void;
}) {
  const [error, setError] = createSignal<string | null>(null);
  const [result, setResult] = createSignal<ReturnType<typeof resyncDiff> | null>(null);
  // Set once the import itself succeeded, so a failed read afterwards is not
  // reported as a failed re-sync.
  const [done, setDone] = createSignal(false);

  const resync = useAction(async () => {
    setError(null);
    try {
      const before: Binding[] = (await listBindings(props.org)) ?? [];
      await importFromForge(props.org, props.repo);
      setDone(true);
      props.onDone();
      try {
        const after: Binding[] = (await listBindings(props.org)) ?? [];
        setResult(resyncDiff(before, after, props.repo));
      } catch {
        setError("Re-synced. Could not load what changed; the Access list shows the roles now.");
      }
    } catch (e) {
      setError(e instanceof Error ? e.message : "The re-sync failed.");
    }
  });
  const busy = resync.busy;

  const unchanged = () => {
    const r = result();
    return !!r && r.added.length + r.changed.length + r.removed.length === 0;
  };

  return (
    <Modal
      eyebrow={`${props.org}/${props.repo} · access`}
      title={`Re-sync collaborators from ${props.forge}`}
      purpose={`Reads ${props.repo}'s collaborators from ${props.forge} and updates the roles it gave them on ${props.repo}.`}
      icon="rotate-cw"
      busy={busy()}
      onClose={props.onClose}
      footer={
        <>
          <Show when={error()}>
            <ModalMessage>{error()}</ModalMessage>
          </Show>
          <Show
            when={done()}
            fallback={
              <>
                <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={busy()}>
                  Cancel
                </button>
                <BusyButton
                  class="btn btn-primary"
                  type="button"
                  busy={busy()}
                  busyLabel="Re-syncing…"
                  onClick={() => void resync.run()}
                >
                  <Icon icon="rotate-cw" size={14} /> Re-sync
                </BusyButton>
              </>
            }
          >
            <button class="btn btn-primary" type="button" onClick={props.onClose}>
              Done
            </button>
          </Show>
        </>
      }
    >
      <ModalSection title="What it does">
        <p class="dlg-text">
          Each collaborator gets a role on {props.repo} from their permission on {props.forge}:
        </p>
        <p class="dlg-ctx">
          admin → Admin
          <br />
          write → Writer
          <br />
          read → Reader
        </p>
        <p class="dlg-text">
          The role is pinned to their {props.forge} account, so whoever signs in with that account
          gets it. Someone the forge no longer lists loses the role it gave them. Roles granted
          or revoked in Scarab are never changed.
        </p>
      </ModalSection>
      <Show when={result()}>
        {(r) => (
          <ModalSection title="What changed">
            <Show
              when={!unchanged()}
              fallback={<p class="dlg-text">Nothing changed: the roles already match {props.forge}.</p>}
            >
              <ChangeList label="Added" items={r().added} />
              <ChangeList label="Changed" items={r().changed} />
              <ChangeList label="Removed" items={r().removed} />
            </Show>
          </ModalSection>
        )}
      </Show>
    </Modal>
  );
}

function ChangeList(props: { label: string; items: ResyncChange[] }) {
  return (
    <Show when={props.items.length > 0}>
      <div>
        <p class="dlg-text">
          {props.label}: {props.items.length}
        </p>
        <ul class="resync-list">
          <For each={props.items}>
            {(c) => (
              <li>
                {c.display} <span class="mono subtle">{c.handle}</span>{" "}
                {c.was ? `${roleName(c.was)} → ${roleName(c.role)}` : roleName(c.role)}
              </li>
            )}
          </For>
        </ul>
      </div>
    </Show>
  );
}
