// Forge connections: the Settings section that answers "is my forge still
// wired up, and what does it cover?"
//
// A connection is the thing that makes a repo a Project: `ForgeConnection`
// resolves a forge coordinate to a governed Project, and a Project *is* that
// binding. So this list is the whole footprint of Scarab's reach.
//
// The section lists one row per connection: its forge and host, linking to
// the connection's own page (`…/settings/connections/<id>`,
// routes/ConnectionManage.tsx), how many repositories it has enabled, its id
// and last delivery, and a tag when something is wrong. Everything done to one
// connection (re-sync, the app's configuration check, removing it) is on that
// page.
//
// The connection itself differs by forge:
//
// - **GitHub** connections register themselves: installing the App creates
//   the connection. Scarab cannot install, uninstall or change which repos it
//   covers, so the connection's page links to GitHub for that.
// - **Forgejo** emits no installation event, so an admin adds the connection
//   here (base URL + token). This is the one place a Forgejo connection is
//   added: Add forge connection, beside the title of an org's Connections, or, for
//   an org that does not exist yet, the New organization page
//   (NewOrgConnection.tsx), which shows the same form with a field for the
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
// global admin on the New organization page (NewOrgConnection.tsx), where it
// is assigned to an org or makes a new one.
import { createResource, createSignal, For, Show } from "solid-js";
import { A } from "@solidjs/router";
import { githubAppInfo, listConnections } from "../api/client";
import { connectionChips, connectionHost, connectionHref, connectionNotes, enabledReposLabel, forgeName } from "../connections";
import { absTime, relTime } from "../fmt";
import Chips from "./Chips";
import { DetailItem, DetailRow, DetailRows } from "./DetailRows";
import { CONNECTIONS_DOCS, ForgePicker, forgejoForm, GithubInstallSteps, type Forge } from "./ForgeConnectionForm";
import GithubApps from "./GithubApps";
import Icon from "./Icon";
import Modal, { ModalMessage, ModalSection } from "./Modal";
import PageAction from "./PageAction";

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
      <PageAction>
        <button class="btn btn-primary btn-sm" onClick={() => setAdding(true)}>
          <Icon icon="plus" size={14} /> Add forge connection
        </button>
      </PageAction>
      <div class="panel">
        <Show when={!conns.error} fallback={<p class="error panel-note">Could not load connections.</p>}>
          <Show when={!conns.loading || rows().length > 0} fallback={<p class="empty panel-note">loading…</p>}>
            <Show
              when={rows().length > 0}
              fallback={
                <p class="empty panel-note">
                  No forge connected to <b class="mono">{props.org}</b>. Add one to build its repositories.
                </p>
              }
            >
              <DetailRows list="Forge connections">
                <For each={rows()}>
                  {(c) => (
                    <DetailItem>
                      <DetailRow
                        label={
                          <A class="oenv-link" href={connectionHref(props.org, c.id)}>
                            {forgeName(c.kind)} <span class="mono">{connectionHost(c)}</span>
                          </A>
                        }
                        note={
                          <span title={c.last_delivery_at != null ? `Last delivery ${absTime(c.last_delivery_at)}` : undefined}>
                            <span class="mono">{c.id}</span> · {connectionNotes(c, relTime).join(" · ")}
                          </span>
                        }
                        action={
                          <A class="row-act" href={connectionHref(props.org, c.id)}>
                            Manage
                          </A>
                        }
                      >
                        {enabledReposLabel(c.enabled_repos)} <Chips chips={connectionChips(c)} />
                      </DetailRow>
                    </DetailItem>
                  )}
                </For>
              </DetailRows>
            </Show>
          </Show>
        </Show>
      </div>
      <GithubApps org={props.org} onChange={reload} />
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
    </>
  );
}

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
  const fj = forgejoForm({ org: props.org, Sec: ModalSection, onSaved: props.onDone });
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
      <ModalSection title="Forge">
        <ForgePicker value={forge()} onPick={setForge} disabled={busy()} />
      </ModalSection>
      <Show when={forge() === "forgejo"}>{fj.sections}</Show>
      <Show when={forge() === "github"}>
        <ModalSection title="Install the App">
          <GithubInstallSteps org={props.org} app={app()} loading={app.loading} failed={!!app.error} />
        </ModalSection>
      </Show>
    </Modal>
  );
}
