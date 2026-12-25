// The New organization page: the connections that serve no org yet, each
// assigned to one or made into a new one, and the form for a new org's first
// forge connection.
import { createResource, createSignal, For, Show } from "solid-js";
import { useNavigate } from "@solidjs/router";
import { assignConnectionOrg, deleteConnection, githubAppInfo, type Connection } from "../api/client";
import { forgeName, manageUrl, newOrgNameProblem, waitingFacts, waitingIntro } from "../connections";
import { relTime } from "../fmt";
import { me, refetchMe } from "../session";
import { FIRST_ORG_SECTION, orgHref } from "../settings-nav";
import { refetchWaiting, waitingConnections } from "../waiting-connections";
import BusyButton, { useAction } from "./BusyButton";
import { DetailItem, DetailRow, DetailRows, RowAction } from "./DetailRows";
import { Field, Input, Select } from "./Field";
import { CONNECTIONS_DOCS, ForgePicker, forgejoForm, GithubInstallSteps, type Forge } from "./ForgeConnectionForm";
import FormSection from "./FormSection";
import RemoveConnection from "./RemoveConnection";
import RowMenu, { type RowMenuItem } from "./RowMenu";

/**
 * The New organization page's body: a new org's first connection, for a
 * global admin. An org comes into being with its first connection, so this
 * is the connection form without a fixed org: the admin names it. On success
 * it lands on the new org's Connections, where any further connection is
 * added.
 */
export function NewOrgConnection() {
  const nav = useNavigate();
  const [forge, setForge] = createSignal<Forge | null>(null);
  const [app] = createResource(
    () => (forge() === "github" ? true : undefined),
    () => githubAppInfo(),
  );
  // The orgs the caller had when the page opened: an installation that
  // created an org shows up as one more, once `/v1/me` is asked again.
  const before = new Set(me()?.admin_orgs ?? []);
  const [notYet, setNotYet] = createSignal(false);
  const check = useAction(async () => {
    setNotYet(false);
    await refetchMe();
    void refetchWaiting();
    const added = (me()?.admin_orgs ?? []).filter((o) => !before.has(o));
    if (added.length === 1) nav(orgHref(added[0]!, FIRST_ORG_SECTION));
    else setNotYet(true);
  });
  const fj = forgejoForm({
    Sec: FormSection,
    onSaved: async (org) => {
      // The new org is in `admin_orgs` only once `/v1/me` is asked again.
      // Then its home section, which is its Connections.
      await refetchMe();
      nav(orgHref(org, FIRST_ORG_SECTION));
    },
  });

  return (
    <div class="panel">
      <div class="panel-h"><span>First forge connection</span></div>
      <div class="secrets-body">
        <div class="conn-form">
          <FormSection title="Forge">
            <ForgePicker value={forge()} onPick={setForge} disabled={fj.saving()} />
          </FormSection>
          <Show when={forge() === "forgejo"}>
            {fj.sections}
            <Show when={fj.error()}>
              <p class="error">{fj.error()}</p>
            </Show>
            <div class="modal-actions">{fj.add}</div>
          </Show>
          <Show when={forge() === "github"}>
            <FormSection title="Install the App">
              <GithubInstallSteps app={app()} loading={app.loading} failed={!!app.error} />
            </FormSection>
            <Show when={notYet()}>
              <p class="subtle">
                No new organization yet. GitHub sends the installation within a few seconds. If the
                connection is listed under Waiting for an organization, assign it there.
              </p>
            </Show>
            <Show when={check.failure()}>
              {(msg) => (
                <p class="error" role="alert">
                  {msg()}
                </p>
              )}
            </Show>
            <div class="modal-actions">
              <a class="btn btn-ghost" href={CONNECTIONS_DOCS} target="_blank" rel="noreferrer">
                Docs
              </a>
              <BusyButton
                class="btn btn-primary"
                type="button"
                busy={check.busy()}
                busyLabel="Checking for the organization…"
                onClick={() => void check.run()}
              >
                Check for the organization
              </BusyButton>
            </div>
          </Show>
        </div>
      </div>
    </div>
  );
}

/**
 * The connections that serve no org yet, on the New organization page, for a
 * global admin: a GitHub App installation whose account has the name of an
 * existing org but whose account id does not prove it is that org's account,
 * an account whose name cannot be an org's, or a connection made before
 * connections served orgs. Each is assigned to an existing org or makes a
 * new one (the same `PUT /v1/connections/{id}/org`: a name no org has yet
 * creates the org). Hidden when there are none.
 */
export function WaitingConnections() {
  const list = () => (waitingConnections.error ? [] : (waitingConnections.latest ?? []));
  return (
    <Show when={list().length > 0}>
      <div class="panel">
        <div class="panel-h">
          <span>Waiting for an organization</span>
          <span class="tok-count">{list().length}</span>
        </div>
        <p class="panel-note">{waitingIntro(list().length)}</p>
        <DetailRows list="Waiting for an organization">
          <For each={list()}>{(c) => <WaitingRow conn={c} />}</For>
        </DetailRows>
      </div>
    </Show>
  );
}

/** One waiting connection: its facts, Assign, and a menu with Create
 *  organization, its page on the forge, and Remove. With no org to assign it
 *  to, Create organization is the row's own action. One that the server's
 *  configuration owns is given its org there. */
function WaitingRow(props: { conn: Connection }) {
  const nav = useNavigate();
  const c = () => props.conn;
  const facts = () => waitingFacts(c());
  const [mode, setMode] = createSignal<"assign" | "create" | null>(null);
  const [removing, setRemoving] = createSignal(false);
  // A global admin is sent every org in `admin_orgs`.
  const orgs = () => [...(me()?.admin_orgs ?? [])].sort();
  const noOrgs = () => orgs().length === 0;

  // Assigned, it serves that org: refresh the waiting list (and `/v1/me`,
  // which lists a new org only once asked again), then open the org's
  // Connections, where it is now listed.
  const done = async (org: string) => {
    await refetchMe();
    void refetchWaiting();
    nav(orgHref(org, FIRST_ORG_SECTION));
  };
  const remove = async () => {
    await deleteConnection(c().id, c().enabled_repos > 0);
    void refetchWaiting();
  };

  const items = (): RowMenuItem[] => {
    const manage = manageUrl(c());
    return [
      ...(c().managed_by_config || noOrgs()
        ? []
        : [{ label: "Create organization", icon: "plus", note: "A new one, from this account", run: () => setMode("create") }]),
      ...(manage
        ? [{ label: `Manage on ${forgeName(c().kind)}`, icon: "external-link", run: () => void window.open(manage, "_blank", "noreferrer") }]
        : []),
      ...(c().managed_by_config
        ? []
        : [{ label: "Remove", icon: "trash-2", danger: true, rule: true, run: () => setRemoving(true) }]),
    ];
  };

  return (
    <DetailItem>
      <DetailRow
        label={<span class="mono">{c().id}</span>}
        locked={c().managed_by_config}
        note={
          <>
            {facts().notes.join(" · ")} · last delivery {c().last_delivery_at != null ? relTime(c().last_delivery_at!) : "none"}
            <Show when={c().managed_by_config}>
              {" "}
              · set its org in <span class="mono">scarab.connections</span> (Helm) or{" "}
              <span class="mono">SCARAB_CONNECTIONS</span>
            </Show>
          </>
        }
        action={
          <>
            <Show when={!c().managed_by_config}>
              <Show when={!noOrgs()} fallback={<RowAction onClick={() => setMode("create")}>Create organization</RowAction>}>
                <RowAction aria-label={`Assign ${c().id}`} onClick={() => setMode("assign")}>
                  Assign
                </RowAction>
              </Show>
            </Show>
            <Show when={items().length > 0}>
              <RowMenu label={`Actions for ${c().id}`} items={items()} />
            </Show>
          </>
        }
      >
        {facts().facts.join(" · ")}
        <Show when={!c().credential_present}>
          {" "}
          <span class="conn-bad">
            Credential <span class="mono">{c().credential_ref}</span> is missing: Scarab cannot reach the forge.
          </span>
        </Show>
      </DetailRow>
      <Show when={mode() === "assign"}>
        <AssignConnection conn={c()} orgs={orgs()} onAssigned={done} onCancel={() => setMode(null)} />
      </Show>
      <Show when={mode() === "create"}>
        <CreateOrgFromConnection conn={c()} orgs={orgs()} onCreated={done} onCancel={() => setMode(null)} />
      </Show>
      <Show when={removing()}>
        <RemoveConnection conn={c()} onConfirm={remove} onClose={() => setRemoving(false)} />
      </Show>
    </DetailItem>
  );
}

/**
 * Assign a waiting connection to an existing org, the account that owns the
 * repositories enabled through it. The choice starts on the org named like
 * the account's login when there is one, otherwise the first org. The server
 * refuses an org that does not own every enabled repository, one served by
 * another forge, or one no connection serves, and says why; the reason is
 * shown as it comes.
 */
function AssignConnection(props: {
  conn: Connection;
  orgs: string[];
  onAssigned: (org: string) => Promise<void>;
  onCancel: () => void;
}) {
  const login = props.conn.account_login ?? null;
  const [org, setOrg] = createSignal(
    login != null && props.orgs.includes(login) ? login : (props.orgs[0] ?? ""),
  );
  const assign = useAction(async () => {
    await assignConnectionOrg(props.conn.id, org());
    await props.onAssigned(org());
  });
  const error = assign.failure;
  return (
    <div class="dedit dedit-b">
      <Field
        label="Organization"
        help="Its admins then manage the connection, and it binds only repositories that organization owns."
      >
        <Select mono aria-label="Organization to assign" value={org()} onValue={setOrg}>
          <For each={props.orgs}>{(o) => <option value={o}>{o}</option>}</For>
        </Select>
      </Field>
      <Show when={error()}>
        <p class="error">{error()}</p>
      </Show>
      <div class="modal-actions">
        <BusyButton
          class="btn btn-primary btn-sm"
          busy={assign.busy()}
          busyLabel="Assigning…"
          disabled={org() === ""}
          onClick={() => void assign.run()}
        >
          Assign
        </BusyButton>
        <button class="btn btn-ghost btn-sm" onClick={() => props.onCancel()}>
          Cancel
        </button>
      </div>
    </div>
  );
}

/**
 * Make a new org from a waiting connection: the same assignment, to a name no
 * org has yet, which creates the org. The name starts as the account's login,
 * the forge's name for the account that owns the repositories, and is empty
 * while no installation delivery has recorded one.
 */
function CreateOrgFromConnection(props: {
  conn: Connection;
  orgs: string[];
  onCreated: (org: string) => Promise<void>;
  onCancel: () => void;
}) {
  const [name, setName] = createSignal(props.conn.account_login ?? "");
  const problem = () => newOrgNameProblem(name(), props.orgs);
  const creating = useAction(async () => {
    const org = name().trim();
    await assignConnectionOrg(props.conn.id, org);
    await props.onCreated(org);
  });
  const error = creating.failure;
  const save = () => {
    if (problem() == null) void creating.run();
  };
  return (
    <div class="dedit dedit-b">
      <Field
        label="New organization"
        help="The forge account that owns the repositories, by its name on the forge."
        error={name().trim() !== "" ? problem() : null}
      >
        <Input
          mono
          aria-label="New organization name"
          placeholder="acme"
          value={name()}
          onValue={setName}
          onKeyDown={(e) => {
            if (e.key === "Enter") save();
          }}
          autofocus
        />
      </Field>
      <Show when={error()}>
        <p class="error">{error()}</p>
      </Show>
      <div class="modal-actions">
        <BusyButton
          class="btn btn-primary btn-sm"
          busy={creating.busy()}
          busyLabel="Creating organization…"
          disabled={problem() != null}
          onClick={save}
        >
          Create organization
        </BusyButton>
        <button class="btn btn-ghost btn-sm" onClick={() => props.onCancel()}>
          Cancel
        </button>
      </div>
    </div>
  );
}
