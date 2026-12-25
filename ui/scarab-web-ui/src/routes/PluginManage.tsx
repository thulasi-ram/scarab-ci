// One plugin installation's page, `/orgs/<org>/settings/plugins/<id>/manage`,
// inside the settings frame with Plugins marked in the sidebar. Upgrade
// (components/PluginUpgrade.tsx) and Kill or Enable are beside the title; the
// rest is in three tabs, named in the address (`?tab=`) so each can be linked:
//
// - Overview: what the installation is and what it was approved with (image
//   digest, manifest, capabilities, config, gates), whether it runs, its
//   address when it registers endpoints, its storage claim, and Uninstall,
//   which asks for the name to be typed.
// - Connections: each manifest connection slot bound to the ONE destination
//   the CredentialBroker sends the plugin's reads to, and the credential it
//   adds; and the base URL each link slot opens under. The credential is
//   write-only (the page only says "set" or "not set") and is typed again on
//   every save, so a destination never inherits a credential entered for
//   another. Plain http is allowed but always flagged.
// - Journal: the requests the plugin sent to the broker.
//
// Kill revokes at the token-to-installation mapping, so it bites on the next
// request rather than when a token expires. Uninstall retires the name
// forever.
//
// An installation the server cannot read (a newer Scarab stored it) has no
// tabs: the page shows what the server does know, why it cannot read it, Kill
// and Uninstall. Everything else needs its manifest.
import { createMemo, createResource, createSignal, For, Match, Show, Switch, type JSX } from "solid-js";
import { A, useLocation, useNavigate, useParams } from "@solidjs/router";
import {
  enablePlugin,
  getPluginInstallation,
  isReadable,
  killPlugin,
  listPluginAddresses,
  listPluginConnections,
  listPluginLinks,
  listPluginOpenWaits,
  uninstallPlugin,
  type PluginInstallation,
  type ReadablePluginInstallation,
} from "../api/client";
import { pluginChips, runtimeBadge, shortDigest, sourceLabel } from "../plugins";
import { absTime, relTime } from "../fmt";
import { PLUGIN_POLICIES_ANCHOR } from "../policies";
import { PLUGIN_TABS, pluginTab, pluginTabHref } from "../plugin-connections";
import { decodeParam, orgHref } from "../settings-nav";
import { SettingsCrumbs, SettingsFrame } from "./Settings";
import BusyButton, { useAction } from "../components/BusyButton";
import Chips from "../components/Chips";
import ConfirmDestructive, { ConfirmAction } from "../components/ConfirmDestructive";
import DangerPanel from "../components/DangerPanel";
import { DetailRow, DetailRows } from "../components/DetailRows";
import Icon from "../components/Icon";
import Pill from "../components/Pill";
import { PluginAddressSection } from "../components/PluginAddresses";
import PluginConnections, { OpenWaitList, settled } from "../components/PluginConnections";
import PluginJournal from "../components/PluginJournal";
import PluginLinks from "../components/PluginLinks";
import PluginStorage from "../components/PluginStorage";
import PluginUpgrade from "../components/PluginUpgrade";
import { Section } from "../components/Section";
import { StepCredentialLines } from "../components/StepCredentials";

/** `/orgs/:org/settings/plugins/:id/manage`. */
export default function PluginManage() {
  const params = useParams<{ org: string; id: string }>();
  const org = () => decodeParam(params.org);
  const id = () => decodeParam(params.id);
  const key = createMemo(() => JSON.stringify([org(), id()]));
  return (
    <SettingsFrame kind="org" org={org()} section="plugins">
      {/* Keyed: another installation in the URL is a new page. */}
      <Show when={key()} keyed>
        {(_key) => <Manage org={org()} id={id()} />}
      </Show>
    </SettingsFrame>
  );
}

function Manage(props: { org: string; id: string }) {
  const nav = useNavigate();
  const back = () => orgHref(props.org, "plugins");
  const [installation, { refetch }] = createResource(() => getPluginInstallation(props.org, props.id));
  const plugin = () => (installation.error ? undefined : (installation() ?? undefined));
  const [notice, setNotice] = createSignal<string | null>(null);
  const [error, setError] = createSignal<string | null>(null);
  /** After a change: the page notice says `msg` (none when the change
   *  shows its result beside its own button), and the installation is read
   *  again; what it returns settles once it has been. */
  const done = (msg: string | null): Promise<unknown> => {
    setError(null);
    setNotice(msg);
    return Promise.resolve(refetch());
  };

  return (
    <Show
      when={plugin()}
      fallback={
        <>
          <PluginCrumbs org={props.org} name={installation.loading ? "…" : props.id} />
          <Show when={!installation.error} fallback={<p class="error">Could not load the plugin installation.</p>}>
            <Show when={!installation.loading} fallback={<p class="empty">loading…</p>}>
              <p class="empty">
                There is no plugin installation <b class="mono">{props.id}</b> in {props.org}.{" "}
                <A href={back()}>All plugins</A>
              </p>
            </Show>
          </Show>
        </>
      }
    >
      {(p) => {
        const result = (
          <>
            <Show when={notice()}>
              <p class="notice-ok">{notice()}</p>
            </Show>
            <Show when={error()}>
              <p class="error">{error()}</p>
            </Show>
          </>
        );
        return (
          <Show
            when={readable(p())}
            fallback={
              <Unreadable
                org={props.org}
                plugin={p()}
                result={result}
                onDone={done}
                onUninstalled={() => nav(back())}
              />
            }
          >
            {(r) => (
              <Installation
                org={props.org}
                plugin={r()}
                result={result}
                onDone={done}
                onError={(m) => {
                  setNotice(null);
                  setError(m);
                }}
                onUninstalled={() => nav(back())}
              />
            )}
          </Show>
        );
      }}
    </Show>
  );
}

/** The page's heading, with its main actions at the right. */
function PluginCrumbs(props: { org: string; name: string; actions?: JSX.Element }) {
  return (
    <SettingsCrumbs
      trail={[
        { label: "Plugins", href: orgHref(props.org, "plugins") },
        { label: props.name, mono: true },
      ]}
      sub={
        <>
          <span class="mono">{props.org}</span> · a plugin installation
        </>
      }
      actions={props.actions}
    />
  );
}

const readable = (p: PluginInstallation) => (isReadable(p) ? p : null);

/** An installation the server cannot read: why, what it is, Kill and
 *  Uninstall. */
function Unreadable(props: {
  org: string;
  plugin: PluginInstallation;
  /** What the last change answered, under the heading. */
  result: JSX.Element;
  onDone: (msg: string | null) => Promise<unknown>;
  onUninstalled: () => void;
}) {
  const p = () => props.plugin;
  const killed = () => p().state === "killed";
  return (
    <>
      <PluginCrumbs
        org={props.org}
        name={p().name}
        actions={
          <Show when={!killed()}>
            <KillButton
              org={props.org}
              name={p().name}
              purpose="Nothing is uninstalled: Enable brings it back once a server can read it."
              onKilled={() => props.onDone(`${p().name} is killed.`)}
            />
          </Show>
        }
      />
      {props.result}
      <div class="panel">
        <DetailRows>
          <DetailRow
            label="State"
            note="Nothing acts for this plugin on this server: Steps get no credential from it and its gates keep waiting. What is running of it is left as it is. Upgrade Scarab, or uninstall the plugin."
          >
            <Chips chips={pluginChips(p())} />
          </DetailRow>
          <DetailRow label="Why" note={<span class="mono">{p().unreadable?.detail}</span>}>
            <span class="plg-warn">{p().unreadable?.reason}</span>
          </DetailRow>
          <Show when={p().unreadable?.minimum_scarab_version}>
            {(version) => (
              <DetailRow label="Minimum Scarab">
                <span class="mono">{version()}</span>
              </DetailRow>
            )}
          </Show>
          <ApprovedRows plugin={p()} />
        </DetailRows>
      </div>
      <Uninstall
        org={props.org}
        name={p().name}
        deletes="Its connections and their credentials are deleted. "
        onUninstalled={props.onUninstalled}
      />
    </>
  );
}

/** What an admin approved, and who killed it if anyone did: the rows a page
 *  has whether or not the server can read the manifest. */
function ApprovedRows(props: { plugin: PluginInstallation; imageNote?: JSX.Element }) {
  const p = () => props.plugin;
  return (
    <>
      <DetailRow label="Plugin">
        <span class="mono">{p().plugin}</span>
      </DetailRow>
      <DetailRow label="Image" note={props.imageNote}>
        <span class="mono">{p().image}</span>
      </DetailRow>
      <DetailRow
        label="Manifest"
        note={
          <>
            SHA-256 <span class="mono">{p().manifest_sha256}</span>
            <Show when={p().source_connection}>{(c) => <> · read through {c()}</>}</Show>
          </>
        }
      >
        <span classList={{ mono: !!p().source, subtle: !p().source }} title="Where the approved manifest was read">
          {sourceLabel(p())}
        </span>
      </DetailRow>
      <DetailRow label="Approved">
        <span title={absTime(p().approved_at)}>
          by <span class="mono">{p().approved_by}</span> · {relTime(p().approved_at)}
        </span>
      </DetailRow>
      <Show when={p().state === "killed" && p().killed_at}>
        {(at) => (
          <DetailRow label="Killed">
            <span class="plg-killed" title={absTime(at())}>
              by {p().killed_by ?? "?"} · {relTime(at())}
            </span>
          </DetailRow>
        )}
      </Show>
    </>
  );
}

/** The kill switch and its confirm. `purpose` says how it comes back. */
function KillButton(props: { org: string; name: string; purpose: string; onKilled: () => void }) {
  const [killing, setKilling] = createSignal(false);
  return (
    <>
      <button class="btn btn-danger btn-sm" onClick={() => setKilling(true)}>
        <Icon icon="ban" size={14} /> Kill
      </button>
      <Show when={killing()}>
        <ConfirmAction
          eyebrow={`${props.org} · plugins`}
          title={`Kill ${props.name}?`}
          purpose={props.purpose}
          confirmLabel="Kill plugin"
          busyLabel="Killing plugin…"
          danger
          onConfirm={async () => {
            await killPlugin(props.org, props.name);
            props.onKilled();
          }}
          onClose={() => setKilling(false)}
        >
          <p>
            This revokes it at once: from the next request on, its broker calls are refused, even
            with a token that has not expired.
          </p>
        </ConfirmAction>
      </Show>
    </>
  );
}

/** Uninstall and its confirm, which asks for the name.
 *  `deletes` says which connections go with it; empty when none do. */
function Uninstall(props: { org: string; name: string; deletes: string; onUninstalled: () => void }) {
  const [uninstalling, setUninstalling] = createSignal(false);
  return (
    <>
      <DangerPanel label="Uninstall" action="Uninstall plugin" onAction={() => setUninstalling(true)}>
        {props.deletes}The name <span class="mono">{props.name}</span> is retired: it can never be installed again
        in this org.
      </DangerPanel>
      <Show when={uninstalling()}>
        <ConfirmDestructive
          eyebrow={`${props.org} · plugins`}
          title={`Uninstall ${props.name}?`}
          purpose="Its Pod stops."
          name={props.name}
          confirmLabel="Uninstall plugin"
          busyLabel="Uninstalling plugin…"
          onConfirm={async () => {
            await uninstallPlugin(props.org, props.name);
            props.onUninstalled();
          }}
          onClose={() => setUninstalling(false)}
        >
          <UninstallWaits org={props.org} name={props.name} />
          <p>
            {props.deletes}The name {props.name} is retired: it can never be installed again in this org.
          </p>
        </ConfirmDestructive>
      </Show>
    </>
  );
}

function Installation(props: {
  org: string;
  plugin: ReadablePluginInstallation;
  /** What the last change answered, under the heading. */
  result: JSX.Element;
  onDone: (msg: string | null) => Promise<unknown>;
  onError: (msg: string) => void;
  onUninstalled: () => void;
}) {
  const p = () => props.plugin;
  const killed = () => p().state === "killed";
  const runtime = () => runtimeBadge(p().runtime_status);
  const location = useLocation();
  const nav = useNavigate();
  const tab = () => pluginTab(location.search, location.hash);
  const [upgrading, setUpgrading] = createSignal(false);
  const configKeys = () => [...new Set([...p().manifest.config_keys, ...Object.keys(p().config)])];
  // The connections, read once for both the Connections tab and the
  // Links forms that start from a connection's base URL; a bind or unbind
  // reads them again for both.
  const [connectionsEpoch, setConnectionsEpoch] = createSignal(0);
  const [connections] = createResource(
    () =>
      p().manifest.connections.length > 0 ? { org: props.org, name: p().name, epoch: connectionsEpoch() } : false,
    (k) => listPluginConnections(k.org, k.name),
  );
  // The link slots, read for the Connections tab and for what an upgrade
  // would delete; read again after a save or clear, and after an upgrade
  // (the manifest's hash is part of the key).
  const [linksEpoch, setLinksEpoch] = createSignal(0);
  const [links] = createResource(
    () =>
      (p().manifest.links ?? []).length > 0
        ? { org: props.org, name: p().name, manifest: p().manifest_sha256, epoch: linksEpoch() }
        : false,
    (k) => listPluginLinks(k.org, k.name),
  );

  // Read for a plugin without endpoints too: an upgrade that drops one leaves
  // its address in use.
  const [addresses, { refetch: readAddresses }] = createResource(
    () => props.org,
    (o) => listPluginAddresses(o),
  );

  const connectionCount = () =>
    (settled(connections) ?? []).reduce((n, s) => n + s.connections.length, 0);

  const enabling = useAction(async () => {
    try {
      await enablePlugin(props.org, p().name);
      // Busy until the page has read the installation again, so Enable is
      // not offered for a plugin that is already enabled.
      await props.onDone(`${p().name} is enabled again.`);
    } catch (e) {
      props.onError(e instanceof Error ? e.message : `Could not enable ${p().name}.`);
    }
  });

  return (
    <>
      <PluginCrumbs
        org={props.org}
        name={p().name}
        actions={
          <>
            <button class="btn btn-ghost btn-sm" onClick={() => setUpgrading(true)}>
              <Icon icon="arrow-up" size={14} /> Upgrade
            </button>
            <Show
              when={killed()}
              fallback={
                <KillButton
                  org={props.org}
                  name={p().name}
                  purpose="Nothing is uninstalled: Enable brings it back."
                  onKilled={() => props.onDone(`${p().name} is killed.`)}
                />
              }
            >
              <BusyButton
                class="btn btn-primary btn-sm"
                busy={enabling.busy()}
                busyLabel="Enabling…"
                onClick={() => void enabling.run()}
              >
                Enable
              </BusyButton>
            </Show>
          </>
        }
      />
      {props.result}
      <div class="tabs">
        <For each={PLUGIN_TABS}>
          {([id, label]) => (
            <button
              class={`tab ${tab() === id ? "on" : ""}`}
              onClick={() => nav(pluginTabHref(location.pathname, location.search, id), { scroll: false })}
            >
              {label}
            </button>
          )}
        </For>
      </div>
      <Switch>
        <Match when={tab() === "overview"}>
          <div class="panel">
            <DetailRows>
              <DetailRow
                label="State"
                note={
                  p().probe_passed_at ? (
                    <span title={absTime(p().probe_passed_at!)}>
                      Isolation probe passed {relTime(p().probe_passed_at!)}
                    </span>
                  ) : (
                    "Isolation probe not passed yet"
                  )
                }
              >
                <span title={runtime().title}>
                  <Pill tone={runtime().tone} look="solid">
                    {runtime().label}
                  </Pill>
                </span>
                <Show when={p().runtime_message}>
                  <span class="plg-msg"> {p().runtime_message}</span>
                </Show>
              </DetailRow>
              <ApprovedRows
                plugin={p()}
                imageNote={
                  p().manifest.image ? (
                    <>
                      The manifest names <span class="mono">{p().manifest.image}</span>
                    </>
                  ) : (
                    <span class="plg-warn">The manifest does not name its image.</span>
                  )
                }
              />
              <Show when={p().manifest.minimum_scarab_version}>
                {(version) => (
                  <DetailRow label="Minimum Scarab">
                    <span class="mono">{version()}</span>
                  </DetailRow>
                )}
              </Show>
              <DetailRow label="Acts as" note="Its name in the event log, not tied to a person">
                <span class="mono">{p().principal}</span>
              </DetailRow>
              <DetailRow label="Capabilities">
                <Show when={p().manifest.capabilities.length > 0} fallback="None">
                  <span class="mono">{p().manifest.capabilities.join(", ")}</span>
                </Show>
              </DetailRow>
            </DetailRows>
          </div>

          <Show when={!addresses.error} fallback={<p class="error">Could not load the plugin's addresses.</p>}>
            <Show when={addresses()}>
              {(listed) => (
                <PluginAddressSection
                  org={props.org}
                  plugin={p()}
                  listed={listed()}
                  onReload={() => Promise.resolve(readAddresses())}
                />
              )}
            </Show>
          </Show>

          <Show when={configKeys().length > 0}>
            <Section title="Config" aside={<span class="subtle">Set at install; a new value is a new installation</span>}>
              <DetailRows>
                <For each={configKeys()}>
                  {(k) => (
                    <DetailRow label={<span class="mono">{k}</span>}>
                      <Show when={p().config[k] != null} fallback={<span class="subtle">not set</span>}>
                        <span class="mono">{p().config[k]}</span>
                      </Show>
                    </DetailRow>
                  )}
                </For>
              </DetailRows>
            </Section>
          </Show>

          <Show when={p().manifest.gates.length > 0}>
            <Section
              title="Gates"
              aside={
                <span class="subtle">
                  Run only when an enforced{" "}
                  <A href={`${orgHref(props.org, "plugins")}#${PLUGIN_POLICIES_ANCHOR}`}>plugin policy</A> names this
                  installation
                </span>
              }
            >
              <DetailRows>
                <For each={p().manifest.gates}>
                  {(g) => (
                    <DetailRow
                      label={<span class="mono">{g.name}</span>}
                      note={
                        <>
                          inputs <span class="mono">{g.inputs.map((f) => f.name).join(", ") || "none"}</span> · outputs{" "}
                          <span class="mono">{g.outputs.map((f) => f.name).join(", ") || "none"}</span>
                        </>
                      }
                    >
                      {g.description}
                    </DetailRow>
                  )}
                </For>
              </DetailRows>
            </Section>
          </Show>

          <Show when={p().manifest.step_credential.length > 0}>
            <Section title="Step credentials">
              <div class="plg-body">
                <StepCredentialLines
                  lines={p().manifest.step_credential}
                  pluginChosen={p().manifest.step_credential_plugin_chosen}
                />
              </div>
            </Section>
          </Show>

          <PluginStorage org={props.org} plugin={p()} onChanged={() => props.onDone(null)} />

          <Uninstall
            org={props.org}
            name={p().name}
            deletes={
              connectionCount() === 0
                ? ""
                : connectionCount() === 1
                  ? "Its connection and its credential are deleted. "
                  : `Its ${connectionCount()} connections and their credentials are deleted. `
            }
            onUninstalled={props.onUninstalled}
          />
        </Match>
        <Match when={tab() === "connections"}>
          <div class="panel">
            <Show
              when={p().manifest.connections.length > 0}
              fallback={<p class="empty panel-note">This plugin declares no connections.</p>}
            >
              <PluginConnections
                org={props.org}
                installation={p().name}
                connections={connections}
                onReload={() => setConnectionsEpoch((e) => e + 1)}
                links={links}
                onLinksChanged={() => setLinksEpoch((e) => e + 1)}
              />
            </Show>
          </div>
          <Show when={(p().manifest.links ?? []).length > 0}>
            <PluginLinks
              org={props.org}
              installation={p().name}
              links={links}
              onReload={() => setLinksEpoch((e) => e + 1)}
              connections={() => settled(connections) ?? []}
            />
          </Show>
        </Match>
        <Match when={tab() === "journal"}>
          <PluginJournal org={props.org} installation={p().name} connections={() => settled(connections) ?? []} />
        </Match>
      </Switch>

      <Show when={upgrading()}>
        <PluginUpgrade
          org={props.org}
          plugin={p()}
          connections={connections}
          links={links}
          onClose={() => setUpgrading(false)}
          onUpgraded={(u) => {
            setUpgrading(false);
            props.onDone(`${u.name} is upgraded to ${shortDigest(u.image)}.`);
          }}
        />
      </Show>
    </>
  );
}

/** The uninstall confirm's list of open waits on the installation's gates,
 *  each with the connection it chose. Uninstalling does not refuse them. */
function UninstallWaits(props: { org: string; name: string }) {
  const [waits] = createResource(() => ({ org: props.org, name: props.name }), (k) => listPluginOpenWaits(k.org, k.name));
  return (
    <Show when={!waits.loading} fallback={<p class="subtle">Reading the open waits…</p>}>
      <Show when={!waits.error} fallback={<p class="plg-warn">Could not read the open waits on {props.name}'s gates.</p>}>
        <Show when={(waits()?.waits.length ?? 0) > 0}>
          <div class="pc-warnbox">
            <b>
              {waits()!.waits.length}
              {waits()!.truncated ? " or more" : ""} {waits()!.waits.length === 1 ? "wait is" : "waits are"} open on{" "}
              {props.name}'s gates.
            </b>{" "}
            Uninstalling does not stop them: each waits until it expires or someone rejects it.
          </div>
          <OpenWaitList org={props.org} waits={waits()!.waits} showChoices truncated={waits()!.truncated} />
        </Show>
      </Show>
    </Show>
  );
}
