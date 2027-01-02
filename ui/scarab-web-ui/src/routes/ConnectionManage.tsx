// One forge connection's page, `/orgs/<org>/settings/connections/<id>`,
// inside the settings frame with Connections marked in the sidebar.
//
// It holds what the list row summarises and everything done to the
// connection: one panel of facts (its addresses, whether its credential
// resolves, whether its GitHub App reaches its installation, asked of GitHub
// on each visit, its last webhook delivery, and the app configuration check),
// Re-sync and Manage repositories (the org page narrowed to it) beside the
// title, the GitHub App it mints with, and Remove, which asks for the id to be
// typed. A connection managed by configuration is read-only here: the
// `connections:` block is authoritative, and an edit made here would be
// reverted on the next boot. What the block sets is greyed.
//
// The server has no `GET /v1/connections/{id}`, so the page reads the org's
// list and finds the connection in it by id. A connection that serves no org
// is not in any org's list and has no page; it is listed on Connections for a
// global admin.
import { createMemo, createResource, createSignal, For, Show } from "solid-js";
import { A, useNavigate, useParams } from "@solidjs/router";
import {
  connectionInstallation,
  deleteConnection,
  listConnections,
  listGithubApps,
  resyncConnection,
  setConnectionGithubApp,
  type Connection,
} from "../api/client";
import { Field, Select } from "../components/Field";
import {
  connectionHost,
  enabledReposLabel,
  forgeName,
  installationLine,
  lastDeliveryNote,
  manageUrl,
  resyncNote,
} from "../connections";
import { absTime, relTime } from "../fmt";
import { orgPageHref } from "../org-page";
import { decodeParam, orgHref } from "../settings-nav";
import { SettingsCrumbs, SettingsFrame } from "./Settings";
import AppPreflight from "../components/AppPreflight";
import BusyButton, { useAction } from "../components/BusyButton";
import DangerPanel from "../components/DangerPanel";
import { DetailRow, DetailRows, RowAction } from "../components/DetailRows";
import Icon from "../components/Icon";
import RemoveConnection from "../components/RemoveConnection";

/** `/orgs/:org/settings/connections/:id`. */
export default function ConnectionManage() {
  const params = useParams<{ org: string; id: string }>();
  const org = () => decodeParam(params.org);
  const id = () => decodeParam(params.id);
  const key = createMemo(() => JSON.stringify([org(), id()]));
  return (
    <SettingsFrame kind="org" org={org()} section="connections">
      {/* Keyed: another connection in the URL is a new page. */}
      <Show when={key()} keyed>
        {(_key) => <Manage org={org()} id={id()} />}
      </Show>
    </SettingsFrame>
  );
}

function Manage(props: { org: string; id: string }) {
  const nav = useNavigate();
  const back = () => orgHref(props.org, "connections");
  const [conns, { refetch }] = createResource(() => listConnections(props.org));
  const conn = () => (conns.error ? undefined : conns()?.find((c) => c.id === props.id));

  const [notice, setNotice] = createSignal<string | null>(null);
  const [error, setError] = createSignal<string | null>(null);
  const done = (msg: string) => {
    setError(null);
    setNotice(msg);
    void refetch();
  };
  const failed = (msg: string) => {
    setNotice(null);
    setError(msg);
  };
  // Its result shows under the title the button sits beside.
  const resync = useAction(async (id: string) => {
    try {
      done(resyncNote(await resyncConnection(id)));
    } catch (e) {
      failed(e instanceof Error ? e.message : "Re-sync failed.");
    }
  });

  return (
    <>
      <SettingsCrumbs
        trail={[{ label: "Connections", href: back() }, { label: props.id, mono: true }]}
        sub={
          <>
            <span class="mono">{props.org}</span> · a forge connection
            <Show when={conn()?.managed_by_config}>
              <br />
              Managed by configuration, in <span class="mono">scarab.connections</span> (Helm) or{" "}
              <span class="mono">SCARAB_CONNECTIONS</span>. Change or remove it there.
            </Show>
          </>
        }
        actions={
          <Show when={conn()}>
            {(c) => (
              <>
                <Show when={c().supports_resync && !c().managed_by_config}>
                  <BusyButton
                    class="btn btn-ghost btn-sm"
                    busy={resync.busy()}
                    busyLabel="Re-syncing…"
                    title="Ask the forge which repositories this connection reaches and list the ones not enabled"
                    onClick={() => void resync.run(c().id)}
                  >
                    <Icon icon="rotate-cw" size={13} /> Re-sync
                  </BusyButton>
                </Show>
                <A class="btn btn-primary btn-sm" href={orgPageHref(props.org, c().id)}>
                  Manage repositories
                </A>
              </>
            )}
          </Show>
        }
      />
      <Show when={notice()}>
        <p class="notice-ok">{notice()}</p>
      </Show>
      <Show when={error()}>
        <p class="error">{error()}</p>
      </Show>
      <Show when={!conns.error} fallback={<p class="error">Could not load the org's connections.</p>}>
        <Show when={!conns.loading || conn()} fallback={<p class="empty">loading…</p>}>
          <Show
            when={conn()}
            fallback={
              <p class="empty">
                <b class="mono">{props.id}</b> is not a connection of {props.org}.{" "}
                <A href={back()}>All connections</A>
              </p>
            }
          >
            {(c) => <Details org={props.org} conn={c()} onNotice={done} onError={failed} onRemoved={() => nav(back())} />}
          </Show>
        </Show>
      </Show>
    </>
  );
}

function Details(props: {
  org: string;
  conn: Connection;
  onNotice: (msg: string) => void;
  onError: (msg: string) => void;
  onRemoved: () => void;
}) {
  const c = () => props.conn;
  const [removing, setRemoving] = createSignal(false);
  /** The server's configuration sets it, so its own fields are read-only. */
  const managed = () => c().managed_by_config;

  return (
    <>
      <div class="panel">
        <DetailRows>
          <DetailRow
            label="Forge"
            locked={managed()}
            action={
              <Show when={manageUrl(c())}>
                {(href) => (
                  <a class="row-act" href={href()} target="_blank" rel="noreferrer">
                    Manage on {forgeName(c().kind)} →
                  </a>
                )}
              </Show>
            }
          >
            {forgeName(c().kind)} · <span class="mono">{connectionHost(c())}</span>
          </DetailRow>
          <DetailRow label="API address" locked={managed()}>
            <span class="mono">{c().base_url}</span>
          </DetailRow>
          <DetailRow label="Credential" locked={managed()} note="Stored encrypted, never shown">
            <span class="mono">{c().credential_ref}</span>{" "}
            <span classList={{ "conn-ok": c().credential_present, "conn-bad": !c().credential_present }}>
              <Icon icon={c().credential_present ? "shield-check" : "alert-triangle"} size={12} />{" "}
              {c().credential_present ? "resolves" : "is missing: Scarab cannot reach the forge"}
            </span>
          </DetailRow>
          <Show when={c().kind === "github" && c().installation_id != null && c().credential_present}>
            <DetailRow label="Installation">
              <InstallationStatus id={c().id} />
            </DetailRow>
          </Show>
          <Show when={c().supports_preflight}>
            <DetailRow label="App configuration">
              <AppPreflight conn={c()} />
            </DetailRow>
          </Show>
          <DetailRow label="Repositories">{enabledReposLabel(c().enabled_repos)}</DetailRow>
          <DetailRow label="Last delivery" note={lastDeliveryNote(c())}>
            <span title={c().last_delivery_at != null ? absTime(c().last_delivery_at!) : undefined}>
              {c().last_delivery_at != null ? relTime(c().last_delivery_at!) : "None"}
            </span>
          </DetailRow>
        </DetailRows>
      </div>

      <Show when={c().kind === "github" && !managed()}>
        <MintingApp org={props.org} conn={c()} onNotice={props.onNotice} onError={props.onError} />
      </Show>

      <Show when={!managed()}>
        <DangerPanel label="Remove" action="Remove connection" onAction={() => setRemoving(true)}>
          Disables the repositories it serves. Their environment overlays, privilege grants, secrets and
          roles an admin gave are kept, and apply again if a repository of the same name is enabled later.
          The org's last connection takes the roles the forge gave with it.
        </DangerPanel>
      </Show>

      <Show when={removing()}>
        <RemoveConnection
          conn={c()}
          onConfirm={async () => {
            await deleteConnection(c().id, c().enabled_repos > 0);
            props.onRemoved();
          }}
          onClose={() => setRemoving(false)}
        />
      </Show>
    </>
  );
}

/** Whether the GitHub App the connection mints with reaches its
 *  installation, asked of GitHub when the page opens. A key that resolves
 *  does not prove it: an installation of another App fails every token
 *  request. */
function InstallationStatus(props: { id: string }) {
  const [check] = createResource(() => props.id, connectionInstallation);
  return (
    <Show
      when={!check.error && check()}
      fallback={
        <span class="subtle">
          {check.error
            ? `Could not check: ${check.error instanceof Error ? check.error.message : "the request failed"}.`
            : "Asking GitHub…"}
        </span>
      }
    >
      {(r) => (
        <span
          classList={{
            "conn-ok": r().status === "reachable",
            "conn-bad": r().status === "not_found",
            subtle: r().status !== "reachable" && r().status !== "not_found",
          }}
        >
          <Icon
            icon={r().status === "reachable" ? "shield-check" : r().status === "not_found" ? "alert-triangle" : "circle-dot"}
            size={12}
          />{" "}
          {installationLine(r())}
        </span>
      )}
    </Show>
  );
}

/** Which GitHub App a GitHub connection mints with: the server's, or one
 *  the org registered. Moving it asks GitHub first whether the installation
 *  is that App's. */
function MintingApp(props: {
  org: string;
  conn: Connection;
  onNotice: (msg: string) => void;
  onError: (msg: string) => void;
}) {
  const [apps] = createResource(() => listGithubApps(props.org));
  const current = () => props.conn.github_app_id ?? null;
  const [target, setTarget] = createSignal(current() == null ? "server" : String(current()));
  const [editing, setEditing] = createSignal(false);
  const move = useAction(async () => {
    const appId = target() === "server" ? null : Number(target());
    try {
      await setConnectionGithubApp(props.conn.id, appId);
      setEditing(false);
      props.onNotice(
        appId == null ? "The connection now mints with the server's App." : `The connection now mints with GitHub App ${appId}.`,
      );
    } catch (e) {
      props.onError(e instanceof Error ? e.message : "Could not move the connection.");
    }
  });
  const changed = () => target() !== (current() == null ? "server" : String(current()));
  const close = () => {
    setTarget(current() == null ? "server" : String(current()));
    setEditing(false);
  };
  return (
    <Show when={(apps()?.apps.length ?? 0) > 0 || current() != null}>
      <div class="panel">
        <DetailRows>
          <DetailRow
            label="GitHub App"
            note="Its tokens clone this connection's repositories and set their statuses"
            action={<RowAction onClick={() => (editing() ? close() : setEditing(true))}>{editing() ? "Close" : "Change"}</RowAction>}
          >
            {current() == null ? "The server's App" : `GitHub App ${current()}, registered by ${props.org}`}
          </DetailRow>
          <Show when={editing()}>
            <div class="dedit dedit-b">
              <Field label="App" help="Installed on the same account. Used from the next call.">
                <Select value={target()} onValue={setTarget} aria-label="GitHub App">
                  <Show when={apps()?.server_app}>
                    <option value="server">The server's App</option>
                  </Show>
                  <For each={apps()?.apps ?? []}>
                    {(a) => <option value={String(a.app_id)}>{`${a.name || a.slug} (${a.app_id})`}</option>}
                  </For>
                </Select>
              </Field>
              <div>
                <BusyButton
                  class="btn btn-primary btn-sm"
                  busy={move.busy()}
                  busyLabel="Moving…"
                  disabled={!changed()}
                  onClick={() => void move.run()}
                >
                  Move to this App
                </BusyButton>
              </div>
            </div>
          </Show>
        </DetailRows>
      </div>
    </Show>
  );
}
