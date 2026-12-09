// Forge connections: the Settings section that answers "is my forge still
// wired up, and what does it cover?"
//
// A connection is the thing that makes a repo a Project: `ForgeConnection`
// resolves a forge coordinate to a governed Project, and a Project *is* that
// binding. So this list is the whole footprint of Scarab's reach.
//
// The section lists one row per connection: its forge and host, linking to
// the connection's own page (`…/settings/connections/<id>`,
// routes/ConnectionManage.tsx), its state tags, how many repositories it has
// enabled and its last delivery. Everything done to one connection (re-sync,
// the app's configuration check, removing it) is on that page.
//
// The connection itself differs by forge:
//
// - **GitHub** connections register themselves: installing the App creates
//   the connection. Scarab cannot install, uninstall or change which repos it
//   covers, so the connection's page links to GitHub for that.
// - **Forgejo** emits no installation event, so an admin adds the connection
//   here (base URL + token). This is the one place a Forgejo connection is
//   added: Add forge connection, top right of an org's Connections, or, for
//   an org that does not exist yet, the New organization page
//   (`NewOrgConnection`), which shows the same form with a field for the
//   org's name.
//
// Add forge connection and the New organization page both ask which forge
// first. For GitHub they show the steps to install the App, with a link to the
// App's install page that the server asks GitHub for
// (`GET /v1/forges/github/app`); for Forgejo, the form. On New organization,
// Check for the organization asks `/v1/me` again and opens the org the
// installation created.
//
// Repositories are opt-in for both, and they are enabled and disabled in one
// place: the org page (`/orgs/<org>`), which pages and filters them. A
// connection's page links to the org page narrowed to it (Manage
// repositories); nothing here lists them, since a connection can reach
// thousands.
//
// The token is write-only: it is typed once, posted once, and never rendered.
// The page reports whether the *handle* resolves, which is the question an
// operator has ("is my forge still wired up?").
//
// Each connection serves one org (git-bug 19b0a45): the forge account that owns
// the repositories it binds. This section lists the connections of the org in
// the URL, and only those. A connection that serves no org yet is listed to a
// global admin on the New organization page (`WaitingConnections`), where it
// is assigned to an org or makes a new one.
import { createResource, createSignal, For, Show, type JSX } from "solid-js";
import { A, useNavigate } from "@solidjs/router";
import {
  assignConnectionOrg,
  connectionPreflight,
  createConnection,
  deleteConnection,
  githubAppInfo,
  listConnections,
  type CapabilityRequirement,
  type Connection,
  type GithubApp,
} from "../api/client";
import {
  connectionChips,
  connectionHost,
  connectionHref,
  enabledReposLabel,
  forgeName,
  newOrgNameProblem,
  orgNameProblem,
  waitingFacts,
  waitingIntro,
} from "../connections";
import { absTime, relTime } from "../fmt";
import { orgPageHref } from "../org-page";
import { me, refetchMe } from "../session";
import { FIRST_ORG_SECTION, orgHref } from "../settings-nav";
import { refetchWaiting, waitingConnections } from "../waiting-connections";
import BusyButton, { useAction } from "./BusyButton";
import Chips from "./Chips";
import FormSection from "./FormSection";
import Modal, { ModalMessage, ModalSection } from "./Modal";
import ConfirmDestructive from "./ConfirmDestructive";
import { Field, Input, Select } from "./Field";
import GithubApps from "./GithubApps";
import Icon from "./Icon";

/** Where a connection's own management lives, when the forge has such a page. */
export function manageUrl(c: Connection): string | null {
  // GitHub App installations are managed per-account on github.com; the exact
  // installation id isn't in our model, so link to the account's app settings
  // where the install is listed.
  return c.kind === "github" ? `${c.web_url}/settings/installations` : null;
}

export default function Connections(props: { org: string }) {
  const [epoch, setEpoch] = createSignal(0);
  const [conns] = createResource(
    () => ({ org: props.org, epoch: epoch() }),
    (k) => listConnections(k.org),
  );
  const [adding, setAdding] = createSignal(false);
  const reload = () => setEpoch((e) => e + 1);
  const rows = () => (conns.error ? [] : (conns() ?? []));

  return (
    <>
      <div class="panel">
        <div class="panel-h">
          <span>
            Forge connections · {props.org} <span class="tok-count">{rows().length}</span>
          </span>
          <button class="btn btn-primary btn-sm" onClick={() => setAdding(true)}>
            <Icon icon="plus" size={14} /> Add forge connection
          </button>
        </div>
        <div class="secrets-body">
          <Show when={conns.error}>
            <p class="error">Could not load connections.</p>
          </Show>
          <Show when={!conns.loading} fallback={<p class="empty">loading…</p>}>
            <Show
              when={rows().length > 0}
              fallback={
                <Show when={!conns.error}>
                  <p class="empty">
                    No forge connected to <b class="mono">{props.org}</b> yet.
                  </p>
                </Show>
              }
            >
              <div class="table-scroll">
                <table class="table lib-table conn-table" aria-label="Forge connections">
                  <thead>
                    <tr>
                      <th>Connection</th>
                      <th>State</th>
                      <th>Repositories</th>
                      <th>Last delivery</th>
                      <th />
                    </tr>
                  </thead>
                  <tbody>
                    <For each={rows()}>
                      {(c) => (
                        <tr>
                          <td>
                            <A class="oenv-link" href={connectionHref(props.org, c.id)}>
                              {forgeName(c.kind)} <span class="mono">{connectionHost(c)}</span>
                            </A>
                            <span class="conn-id mono">{c.id}</span>
                          </td>
                          <td class="keep">
                            <Chips chips={connectionChips(c)} />
                          </td>
                          <td>{enabledReposLabel(c.enabled_repos)}</td>
                          <td title={c.last_delivery_at != null ? absTime(c.last_delivery_at) : undefined}>
                            {c.last_delivery_at != null ? relTime(c.last_delivery_at) : "none yet"}
                          </td>
                          <td class="acts keep">
                            <A class="btn btn-ghost btn-sm" href={connectionHref(props.org, c.id)}>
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
            <p class="subtle">
              <small>
                GitHub connections register themselves when the Scarab App is installed on the{" "}
                <span class="mono">{props.org}</span> account. For Forgejo or Codeberg, add the
                connection with Add forge connection. A connection binds only repositories owned by{" "}
                <span class="mono">{props.org}</span>, and only the ones you enable from its page.
              </small>
            </p>
          </Show>
        </div>
        <Show when={adding()}>
          <AddForgeConnection
            org={props.org}
            onDone={() => {
              reload();
              setAdding(false);
            }}
            onCancel={() => setAdding(false)}
          />
        </Show>
      </div>
      <GithubApps org={props.org} onChange={reload} />
    </>
  );
}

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
    first: 2,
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
        <p class="subtle">
          An organization in Scarab is a forge account: the user or organization that owns the
          repositories. It is created by its first connection.
        </p>
        <div class="conn-form">
          <FormSection n={1} title="Forge">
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
            <FormSection n={2} title="Install the App">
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

/** Where the docs describe setting up the GitHub App and adding connections. */
const CONNECTIONS_DOCS =
  "https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#forge-connections";

/**
 * The Add forge connection dialog, opened from an org's Connections: which
 * forge, then what that forge needs.
 *
 * - **GitHub**: a GitHub connection is created by installing the App on the
 *   account, so this shows the steps and links to the App's install page. The
 *   server asks GitHub for that page; a server with no App says so instead.
 * - **Forgejo / Codeberg**: the instance URL and token form.
 */
function AddForgeConnection(props: { org: string; onDone: () => void; onCancel: () => void }) {
  const [forge, setForge] = createSignal<Forge | null>(null);
  // Asked once, when GitHub is first picked: it is a live call to GitHub.
  const [app] = createResource(
    () => (forge() === "github" ? true : undefined),
    () => githubAppInfo(),
  );
  const fj = forgejoForm({ org: props.org, first: 2, Sec: ModalSection, onSaved: props.onDone });
  const busy = () => forge() === "forgejo" && fj.saving();

  return (
    <Modal
      eyebrow={`${props.org} · connections`}
      title="Add forge connection"
      purpose="Connect the forge that hosts this organization's repositories. They become projects once you enable them on the organization page."
      busy={busy()}
      onClose={() => props.onCancel()}
      footer={
        <>
          <Show when={forge() === "forgejo" && fj.error()}>
            <ModalMessage>{fj.error()}</ModalMessage>
          </Show>
          <a class="btn btn-ghost" href={CONNECTIONS_DOCS} target="_blank" rel="noreferrer">
            Docs
          </a>
          <button class="btn btn-ghost" type="button" onClick={() => props.onCancel()} disabled={busy()}>
            Cancel
          </button>
          <Show when={forge() === "forgejo"}>{fj.add}</Show>
          <Show when={forge() === "github"}>
            <button class="btn btn-primary" type="button" onClick={() => props.onDone()}>
              Done
            </button>
          </Show>
        </>
      }
    >
      <ModalSection n={1} title="Forge">
        <ForgePicker value={forge()} onPick={setForge} disabled={busy()} />
      </ModalSection>
      <Show when={forge() === "forgejo"}>{fj.sections}</Show>
      <Show when={forge() === "github"}>
        <ModalSection n={2} title="Install the App">
          <GithubInstallSteps org={props.org} app={app()} loading={app.loading} failed={!!app.error} />
        </ModalSection>
      </Show>
    </Modal>
  );
}

type Forge = "github" | "forgejo";

/** Which forge a new connection is on. */
function ForgePicker(props: { value: Forge | null; onPick: (f: Forge) => void; disabled?: boolean }) {
  const choices: { id: Forge; name: string; how: string }[] = [
    { id: "github", name: "GitHub", how: "Install the Scarab App on the account" },
    { id: "forgejo", name: "Forgejo or Codeberg", how: "Instance URL and an access token" },
  ];
  return (
    <div class="sec-pick" role="radiogroup" aria-label="Forge">
      <For each={choices}>
        {(c) => (
          <label classList={{ on: props.value === c.id }}>
            <input
              type="radio"
              name="add-conn-forge"
              value={c.id}
              checked={props.value === c.id}
              disabled={props.disabled}
              onChange={() => props.onPick(c.id)}
            />
            <span class="conn-forge">
              <span class="tok-name">{c.name}</span>
              <span class="subtle">{c.how}</span>
            </span>
          </label>
        )}
      </For>
    </div>
  );
}

/** The steps that add a GitHub connection: install the App on the account,
 *  then come back and enable repositories. With `org`, the account is that
 *  org's; without it (New organization), the installation creates the org. */
function GithubInstallSteps(props: {
  org?: string;
  app: GithubApp | undefined;
  loading: boolean;
  failed: boolean;
}) {
  const noApp = () => props.app != null && !props.app.app_mode;
  const noLink = () => props.failed || (props.app?.app_mode === true && !props.app.install_url);
  return (
    <Show
      when={!noApp()}
      fallback={
        <p class="dlg-text">
          This server has no GitHub App, so GitHub connections cannot be added. An operator creates
          the App and gives the server its id (<span class="mono">SCARAB_GITHUB_APP_ID</span>) and
          private key. The docs list the settings the App needs.
        </p>
      }
    >
      <ol class="conn-steps">
        <li>
          <span>Open the Scarab App's install page on GitHub.</span>
          <Show when={props.loading}>
            <span class="subtle">
              <small>asking GitHub for the App's page…</small>
            </span>
          </Show>
          <Show when={props.app?.install_url}>
            {(url) => (
              <a class="btn btn-primary btn-sm conn-install" href={url()} target="_blank" rel="noreferrer">
                Install on GitHub →
              </a>
            )}
          </Show>
          <Show when={noLink()}>
            <span class="subtle">
              <small>
                Could not get the App's page
                {props.app?.unavailable_reason ? `: ${props.app.unavailable_reason}` : ""}. Open it
                from the App's settings on GitHub: Settings › Developer settings › GitHub Apps ›
                Install App.
              </small>
            </span>
          </Show>
        </li>
        <Show
          when={props.org}
          fallback={
            <>
              <li>
                Pick the account that owns the repositories. The installation creates the
                organization in Scarab, with the account's name.
              </li>
              <li>Choose all repositories or only the ones Scarab may build, then Install.</li>
              <li>
                Come back here and press Check for the organization. It opens the new
                organization's Connections.
              </li>
              <li>
                Enable the repositories Scarab should build on the organization page. Installing
                the App enables none of them.
              </li>
            </>
          }
        >
          {(org) => (
            <>
              <li>
                Pick the account <b class="mono">{org()}</b>. The connection serves only
                repositories that account owns.
              </li>
              <li>Choose all repositories or only the ones Scarab may build, then Install.</li>
              <li>
                Come back here and press Done. The installation registers the connection, and it
                is listed on this page.
              </li>
              <li>
                Enable the repositories Scarab should build on the{" "}
                <A href={orgPageHref(org())}>organization page</A>. Installing the App enables none
                of them.
              </li>
            </>
          )}
        </Show>
      </ol>
    </Show>
  );
}

/**
 * The Forgejo/Codeberg connection form: the org it serves, an instance URL and
 * an access token. Returns its sections, its Add button and its state, so the
 * Add forge connection dialog and the New organization page each lay them out
 * their own way.
 *
 * Forgejo-only by construction — a GitHub form would be a lie (the server
 * refuses it, because installing the App is the registration). The token field is
 * `type="password"` and write-only end to end: it is posted once and the server
 * stores it under a handle it generates itself, so there is no code path, here or
 * on the server, that can render it back.
 *
 * With `org`, the org is fixed (the org page it was opened from) and not asked;
 * without it, the caller names a new org (the New organization page). `first`
 * is the number of the first section.
 */
function forgejoForm(props: {
  org?: string;
  first: number;
  Sec: (p: { n: number; title: string; children: JSX.Element }) => JSX.Element;
  onSaved: (org: string) => void | Promise<void>;
}) {
  const [newOrg, setNewOrg] = createSignal("");
  const [baseUrl, setBaseUrl] = createSignal("");
  const [token, setToken] = createSignal("");

  const org = () => props.org ?? newOrg().trim();
  const orgProblem = () => (props.org ? null : orgNameProblem(newOrg()));
  const ready = () =>
    orgProblem() == null && baseUrl().trim().length > 0 && token().trim().length > 0;

  const adding = useAction(async () => {
    await createConnection({
      kind: "forgejo",
      org: org(),
      base_url: baseUrl().trim(),
      credential: token().trim(),
    });
    await props.onSaved(org());
  });
  const saving = adding.busy;
  const error = adding.failure;

  const Sec = props.Sec;
  // The org section is asked only for a new org; the rest number on from it.
  const n = (i: number) => props.first + i - (props.org ? 1 : 0);
  const sections = (
    <>
      <Show when={!props.org}>
        <Sec n={n(0)} title="Organization">
          <Field
            id="conn-org"
            label="Forge account that owns the repositories"
            required
            error={newOrg().trim() !== "" ? orgProblem() : null}
          >
            <Input mono placeholder="acme" value={newOrg()} onValue={setNewOrg} />
          </Field>
        </Sec>
      </Show>
      <Sec n={n(1)} title="Forgejo instance">
        <Field id="conn-url" label="Instance URL" required>
          <Input mono placeholder="https://codeberg.org" value={baseUrl()} onValue={setBaseUrl} />
        </Field>
      </Sec>
      <Sec n={n(2)} title="Access token">
        <Field
          id="conn-token"
          label="Token"
          required
          help="It needs repository read and webhook administration on the repositories you intend to build. It is stored encrypted and never displayed again."
        >
          <Input type="password" placeholder="token (write-only)" value={token()} onValue={setToken} />
        </Field>
      </Sec>
    </>
  );
  const add = (
    <BusyButton
      class="btn btn-primary"
      type="button"
      busy={saving()}
      busyLabel="Adding connection…"
      disabled={!ready()}
      onClick={() => void adding.run()}
    >
      <Icon icon="plus" size={14} /> Add connection
    </BusyButton>
  );
  return { sections, add, saving, error };
}

/**
 * The confirm for removing a connection: what goes with it, and its id typed
 * exactly. Removing it disables every repository it serves; their settings
 * stay, as Disable repository keeps them.
 */
export function RemoveConnection(props: {
  conn: Connection;
  onConfirm: () => Promise<void>;
  onClose: () => void;
}) {
  const n = () => props.conn.enabled_repos;
  return (
    <ConfirmDestructive
      title={`Remove the ${props.conn.kind} connection?`}
      purpose={<span class="mono">{props.conn.base_url}</span>}
      name={props.conn.id}
      confirmLabel="Remove connection"
      busyLabel="Removing connection…"
      onConfirm={props.onConfirm}
      onClose={props.onClose}
    >
      <p>
        <Show when={n() > 0} fallback="It serves no projects.">
          This also disables its {n()} {n() === 1 ? "repository" : "repositories"}: pushes to
          {n() === 1 ? "it" : "them"} stop starting runs. Their environment overlays, privilege
          grants, secrets and role bindings are kept, not deleted, and apply again if a
          repository of the same name is enabled later. Remove them first if they should not
          apply then. The webhooks on the forge are left in place.
        </Show>
      </p>
    </ConfirmDestructive>
  );
}

/** A connection's credential health and its last delivery. The most common
 *  silent breakage is a database restored without its secrets, which no one
 *  sees until a run fails. No delivery recorded is unknown, not broken: a new
 *  connection has not been used yet. */
function HealthFacts(props: { conn: Connection }) {
  const c = () => props.conn;
  return (
    <>
      <span classList={{ "conn-ok": c().credential_present, "conn-bad": !c().credential_present }}>
        <Icon icon={c().credential_present ? "shield-check" : "alert-triangle"} size={12} />{" "}
        credential <code class="mono">{c().credential_ref}</code>{" "}
        {c().credential_present ? "resolves" : "is missing: Scarab cannot reach the forge"}
      </span>
      <span class="subtle">
        last delivery{" "}
        {c().last_delivery_at != null ? relTime(c().last_delivery_at!) : "none recorded yet"}
      </span>
    </>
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
        <div class="panel-h"><span>Waiting for an organization</span></div>
        <div class="secrets-body">
          <p class="subtle">{waitingIntro(list().length)}</p>
          <p class="subtle">
            <small>
              Assign each one to the organization that owns its repositories, or create a new
              organization from it. Until then it adds no repositories.
            </small>
          </p>
          <ul class="conn-list">
            <For each={list()}>{(c) => <WaitingRow conn={c} />}</For>
          </ul>
        </div>
      </div>
    </Show>
  );
}

/** One waiting connection: its facts, Assign to an organization, Create a new
 *  organization from it, and Remove. */
function WaitingRow(props: { conn: Connection }) {
  const nav = useNavigate();
  const c = () => props.conn;
  const [mode, setMode] = createSignal<"assign" | "create" | null>(null);
  const [removing, setRemoving] = createSignal(false);
  // A global admin is sent every org in `admin_orgs`.
  const orgs = () => [...(me()?.admin_orgs ?? [])].sort();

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

  return (
    <li class="conn">
      <div class="conn-head">
        <span class="conn-kind mono">{c().kind}</span>
        <code class="mono conn-base">{c().id}</code>
        <Show when={c().managed_by_config}>
          <span
            class="conn-tag"
            title="Provisioned from the server's connections: configuration (Helm scarab.connections / SCARAB_CONNECTIONS) and authoritative there. Set its org there."
          >
            managed by configuration
          </span>
        </Show>
        <span class="topbar-spacer" />
        <Show when={manageUrl(c())}>
          {(href) => (
            <a class="btn btn-ghost btn-sm" href={href()} target="_blank" rel="noreferrer">
              Manage on {forgeName(c().kind)} →
            </a>
          )}
        </Show>
        <Show when={!c().managed_by_config}>
          <button
            class="btn btn-ghost btn-sm"
            disabled={orgs().length === 0}
            title={orgs().length === 0 ? "There is no organization to assign it to yet" : undefined}
            onClick={() => setMode("assign")}
          >
            Assign to an organization
          </button>
          <button class="btn btn-ghost btn-sm" onClick={() => setMode("create")}>
            Create a new organization from it
          </button>
          <button class="btn btn-danger btn-sm" disabled={removing()} onClick={() => setRemoving(true)}>
            Remove
          </button>
        </Show>
      </div>

      <div class="conn-facts">
        <For each={waitingFacts(c())}>
          {(f) => (
            <span class="subtle">
              {f.label} <code class="mono">{f.value}</code>
            </span>
          )}
        </For>
        <HealthFacts conn={c()} />
      </div>

      <Show when={mode() === "assign"}>
        <AssignConnection conn={c()} orgs={orgs()} onAssigned={done} onCancel={() => setMode(null)} />
      </Show>
      <Show when={mode() === "create"}>
        <CreateOrgFromConnection conn={c()} orgs={orgs()} onCreated={done} onCancel={() => setMode(null)} />
      </Show>
      <Show when={removing()}>
        <RemoveConnection conn={c()} onConfirm={remove} onClose={() => setRemoving(false)} />
      </Show>
    </li>
  );
}

/**
 * Assign a waiting connection to an existing org, the account that owns the
 * repositories enabled through it. The choice starts on the org named like
 * the account's login when there is one, otherwise the first org. The server refuses an org that does not own every enabled repository, one
 * served by another forge, or one no connection serves, and says why; the
 * reason is shown as it comes.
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
    <div class="typed-confirm">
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
    <div class="typed-confirm">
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

/**
 * App preflight (git-bug 90644c6) — the credential health line, one level
 * deeper: not "does the credential resolve" but "is the app it belongs to
 * *allowed* to do what Scarab will ask of it".
 *
 * It sits here, next to the credential line, because both failures it catches
 * are otherwise **invisible**. An App subscribed to no events still delivers
 * `installation`/`installation_repositories`, so the connection registers
 * itself, its repositories can be enabled, and nothing ever builds. An App without
 * `statuses:write` runs pipelines happily and silently never posts a check. In
 * both cases the operator's only signal today is an absence.
 *
 * One live forge round-trip per GitHub connection, fired on render: the whole
 * point is that a misconfigured App shows as unhealthy *without* being asked, so
 * a button behind which the truth hides would defeat it. The row renders
 * immediately and this line fills in.
 *
 * Three states, never two — `unknown` (an adapter that cannot introspect, a
 * credential that does not resolve, a forge that errored) must not render as
 * "you are fine". When we could not look, the requirement list is shown instead,
 * so the answer is still actionable.
 */
export function AppPreflight(props: { conn: Connection }) {
  const [report] = createResource(() => props.conn.id, connectionPreflight);
  const required = () => report()?.missing.filter((g) => g.severity === "required") ?? [];
  const recommended = () => report()?.missing.filter((g) => g.severity === "recommended") ?? [];

  return (
    <div class="conn-preflight">
      <Show when={report.loading}>
        <span class="subtle">
          <small>checking the app's permissions and event subscription…</small>
        </span>
      </Show>
      <Show when={report.error}>
        <span class="subtle">
          <small>could not check the app's configuration.</small>
        </span>
      </Show>
      <Show when={report()}>
        {(r) => (
          <>
            <Show when={r().status === "ok"}>
              <span class="conn-ok">
                <Icon icon="shield-check" size={12} /> app configuration matches what Scarab needs
              </span>
            </Show>
            <Show when={r().status === "unknown"}>
              <span class="subtle">
                <Icon icon="circle-dot" size={12} /> app configuration not checked —{" "}
                {r().unavailable_reason ?? "the forge could not be asked"}
              </span>
            </Show>
            <Show when={r().status === "degraded"}>
              <span class="conn-bad">
                <Icon icon="alert-triangle" size={12} />{" "}
                {required().length > 0
                  ? `app is missing ${required().length} setting${required().length === 1 ? "" : "s"} Scarab needs`
                  : "app configuration is incomplete"}
              </span>
            </Show>
            {/* The gap list is the actionable half: what to change, and what is
                silently broken until it is. Recommended gaps are listed on a
                degraded connection too — an operator fixing one setting on
                GitHub should fix them all in the same visit — but never on
                their own, or the line cries wolf. */}
            <Show when={r().status === "degraded"}>
              <ul class="preflight-gaps">
                <For each={[...required(), ...recommended()]}>
                  {(gap) => <PreflightGap gap={gap} />}
                </For>
              </ul>
            </Show>
            {/* Nothing could be checked: say what Scarab needs, so the answer is
                still worth having. */}
            <Show when={r().status === "unknown" && r().required.length > 0}>
              <ul class="preflight-gaps">
                <For each={r().required.filter((g) => g.severity === "required")}>
                  {(gap) => <PreflightGap gap={gap} muted />}
                </For>
              </ul>
            </Show>
          </>
        )}
      </Show>
    </div>
  );
}

/** One capability: what to turn on, and what stays broken until it is. */
function PreflightGap(props: { gap: CapabilityRequirement; muted?: boolean }) {
  const label = () =>
    props.gap.kind === "event"
      ? `${props.gap.name} event`
      : `${props.gap.name}: ${props.gap.level ?? "read"}`;
  return (
    <li classList={{ "preflight-gap": true, "preflight-gap-muted": props.muted }}>
      <span classList={{ "preflight-sev": true, req: props.gap.severity === "required" }}>
        {props.gap.severity}
      </span>
      <code class="mono">{label()}</code>
      <span class="subtle">{props.gap.why}</span>
    </li>
  );
}
