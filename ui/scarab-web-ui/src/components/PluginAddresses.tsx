// The readable addresses of an org's plugin endpoints, in the two places an
// org admin meets them:
//
// - "Address" on an installation's page: the long address each of its
//   endpoints has, the readable one if it has one, Set and Stop using.
// - "Free addresses" on Org settings › Plugins: the addresses no longer in
//   use, and pointing one at a plugin again.
//
// Each change asks for a passkey (the request itself brings up the
// question). Pointing an address elsewhere ends every connection made
// through it, so both dialogs say how many people that is. A change somebody
// else beat is refused by the server; the list is read again either way.
import { createSignal, For, Show } from "solid-js";
import {
  setPluginAddress,
  stopPluginAddress,
  type PluginAddress,
  type PluginAddresses,
  type PluginInstallation,
  isReadable,
} from "../api/client";
import {
  addressOf,
  endpointsShown,
  endpointsWithoutAddress,
  freeAddresses,
  inUse,
  labelError,
  longAddress,
  peopleAuthorizeAgain,
  peopleConnected,
  withoutScheme,
  type EndpointOwner,
  type EndpointTarget,
} from "../plugin-addresses";
import { absTime, relTime } from "../fmt";
import { Section } from "../routes/LibraryManage";
import BusyButton, { useAction } from "./BusyButton";
import { ConfirmAction } from "./ConfirmDestructive";
import CopyButton from "./CopyButton";
import { Field, Input } from "./Field";
import Modal, { ModalMessage } from "./Modal";

/** An address with its Copy button. */
function AddressLine(props: { url: string; what: string }) {
  return (
    <p class="paddr-line">
      <span class="mono">{props.url}</span>
      <CopyButton text={props.url} label="Copy" aria-label={`Copy the ${props.what}`} />
    </p>
  );
}

/** The Address section of an installation's page: nothing for a plugin that
 *  registers no endpoint. */
export function PluginAddressSection(props: {
  org: string;
  plugin: EndpointOwner;
  listed: PluginAddresses;
  /** Read the addresses again. */
  onReload: () => Promise<unknown>;
}) {
  const [setting, setSetting] = createSignal<string | null>(null);
  const [stopping, setStopping] = createSignal<PluginAddress | null>(null);
  const target = (path: string): EndpointTarget => ({ installation_id: props.plugin.id, endpoint_path: path });
  const endpoints = () => endpointsShown(props.plugin, props.listed.addresses);

  return (
    <Show when={endpoints().length > 0}>
      <Section title="Address">
        <div class="plg-body">
          <Show when={endpoints().some((e) => !addressOf(props.listed.addresses, target(e.path)))}>
            <p class="paddr-text">
              People connect to this plugin at a long address that changes if you remove the plugin and
              install it again.
            </p>
          </Show>
          <For each={endpoints()}>
            {(e) => (
              <div class="paddr-endpoint" role="group" aria-label={`Endpoint ${e.path}`}>
                <Show when={endpoints().length > 1}>
                  <p class="paddr-text">
                    Endpoint <b class="mono">{e.path}</b>
                  </p>
                </Show>
                <Show
                  when={addressOf(props.listed.addresses, target(e.path))}
                  fallback={
                    <>
                      <AddressLine
                        url={longAddress(props.listed.url_prefix, props.org, target(e.path))}
                        what="long address"
                      />
                      <button class="btn btn-ghost btn-sm" type="button" onClick={() => setSetting(e.path)}>
                        Set a readable address
                      </button>
                    </>
                  }
                >
                  {(a) => (
                    <>
                      <AddressLine url={a().url} what="readable address" />
                      <p class="paddr-text">
                        <Show
                          when={e.registered}
                          fallback={`This version of the plugin has no endpoint ${e.path}, so the address answers nothing. `}
                        >
                          The long address keeps working.{" "}
                        </Show>
                        {peopleConnected(a().people)}
                      </p>
                      <button class="btn btn-ghost btn-sm" type="button" onClick={() => setStopping(a())}>
                        Stop using this address
                      </button>
                    </>
                  )}
                </Show>
              </div>
            )}
          </For>
        </div>
      </Section>
      <Show when={setting()}>
        {(path) => (
          <SetAddressDialog
            org={props.org}
            name={props.plugin.name}
            target={target(path())}
            listed={props.listed}
            onReload={props.onReload}
            onClose={() => setSetting(null)}
          />
        )}
      </Show>
      <Show when={stopping()}>
        {(a) => (
          <ConfirmAction
            danger
            eyebrow={`${props.org} · plugins`}
            title="Stop using this address?"
            purpose={<span class="mono">{withoutScheme(a().url)}</span>}
            confirmLabel="Stop using it"
            busyLabel="Stopping…"
            onConfirm={async () => {
              try {
                await stopPluginAddress(props.org, a());
              } finally {
                await props.onReload();
              }
            }}
            onClose={() => setStopping(null)}
          >
            <p>
              {peopleConnected(a().people)} Every connection made through it ends. The address answers
              nothing until you point it at a plugin again, and no other org can take it. The long
              address keeps working.
            </p>
          </ConfirmAction>
        )}
      </Show>
    </Show>
  );
}

/** Give an endpoint a new address, or one the org has already. */
function SetAddressDialog(props: {
  org: string;
  name: string;
  target: EndpointTarget;
  listed: PluginAddresses;
  onReload: () => Promise<unknown>;
  onClose: () => void;
}) {
  const refused = () => props.listed.no_new_address ?? null;
  const known = () => props.listed.addresses;
  // `null` = the new address in the field.
  const [existing, setExisting] = createSignal<string | null>(refused() ? (known()[0]?.label ?? null) : null);
  const [label, setLabel] = createSignal("");
  const chosen = () => known().find((a) => a.label === existing());
  const problem = () => (label() === "" ? null : labelError(label(), known()));
  const ready = () => !!chosen() || (!refused() && label() !== "" && !problem());

  const saving = useAction(async () => {
    const a = chosen();
    try {
      await setPluginAddress(props.org, a ? a.label : label(), { ...props.target, version: a?.version ?? 0 });
    } catch (e) {
      // The address may have changed since it was listed.
      await props.onReload();
      throw e;
    }
    await props.onReload();
    props.onClose();
  });

  return (
    <Modal
      title="Set a readable address"
      eyebrow={`${props.org} · plugins`}
      purpose={
        <>
          For <span class="mono">{props.name}</span>. The long address keeps working.
        </>
      }
      busy={saving.busy()}
      onClose={props.onClose}
      footer={
        <>
          <Show when={saving.failure()}>
            <ModalMessage>{saving.failure()}</ModalMessage>
          </Show>
          <button class="btn btn-ghost" type="button" disabled={saving.busy()} onClick={props.onClose}>
            Cancel
          </button>
          <BusyButton
            class="btn btn-primary"
            type="button"
            busy={saving.busy()}
            busyLabel="Setting…"
            disabled={!ready()}
            onClick={() => void saving.run()}
          >
            Confirm with passkey
          </BusyButton>
        </>
      }
    >
      <div class="paddr-choices" role="radiogroup" aria-label="Address">
        <div class="sec-pick">
          <label classList={{ on: existing() === null }}>
            <input
              type="radio"
              name="plugin-address"
              checked={existing() === null}
              disabled={!!refused()}
              onChange={() => setExisting(null)}
            />
            <span class="conn-forge">
              <span class="tok-name">New address</span>
              <Show when={refused()}>{(why) => <span class="subtle">{why()}</span>}</Show>
            </span>
          </label>
        </div>
        <Show when={existing() === null && !refused()}>
          <Field
            label={<span class="mono">{withoutScheme(props.listed.url_prefix)}</span>}
            help="A short name for what people connect to, such as mcp. The org keeps it for good."
            error={problem()}
          >
            <Input mono autofocus aria-label="Last part of the address" value={label()} onValue={setLabel} />
          </Field>
        </Show>
        <Show when={known().length > 0}>
          <p class="dlg-text">Or an address {props.org} has already:</p>
          <div class="sec-pick">
            <For each={known()}>
              {(a) => (
                <label classList={{ on: existing() === a.label }}>
                  <input
                    type="radio"
                    name="plugin-address"
                    checked={existing() === a.label}
                    onChange={() => setExisting(a.label)}
                  />
                  <span class="conn-forge">
                    <span class="tok-name mono">{a.label}</span>
                    <span class="subtle">
                      {inUse(a)
                        ? `points at ${a.installation_name}, which loses it`
                        : `free, was used by ${a.installation_name}`}
                    </span>
                  </span>
                </label>
              )}
            </For>
          </div>
        </Show>
      </div>
      <Show when={chosen()}>{(a) => <p class="dlg-text">{peopleAuthorizeAgain(a())}</p>}</Show>
    </Modal>
  );
}

/** The org's addresses that answer nothing now; nothing when there are
 *  none. */
export function FreePluginAddresses(props: {
  org: string;
  plugins: readonly PluginInstallation[];
  listed: PluginAddresses;
  onReload: () => Promise<unknown>;
}) {
  const free = () => freeAddresses(props.listed.addresses);
  const [pointing, setPointing] = createSignal<PluginAddress | null>(null);
  return (
    <Show when={free().length > 0}>
      <Section title="Free addresses">
        <div class="table-scroll">
          <table class="table lib-table" aria-label="Free addresses">
            <tbody>
              <For each={free()}>
                {(a) => (
                  <tr>
                    <td class="mono">{new URL(a.url).pathname}</td>
                    <td title={absTime(a.ended_at ?? 0)}>
                      was used by <span class="mono">{a.installation_name}</span>, free since{" "}
                      {relTime(a.ended_at ?? 0)}
                    </td>
                    <td class="acts keep">
                      <button
                        class="btn btn-ghost btn-sm"
                        type="button"
                        aria-label={`Point ${a.label} at a plugin`}
                        onClick={() => setPointing(a)}
                      >
                        Point at a plugin
                      </button>
                    </td>
                  </tr>
                )}
              </For>
            </tbody>
          </table>
        </div>
        <p class="kv-note kv-lead">
          A free address stays {props.org}'s. It answers nothing until it points at a plugin again.
        </p>
      </Section>
      <Show when={pointing()}>
        {(a) => (
          <PointAddressDialog
            org={props.org}
            address={a()}
            choices={endpointsWithoutAddress(props.plugins.filter(isReadable), props.listed.addresses)}
            onReload={props.onReload}
            onClose={() => setPointing(null)}
          />
        )}
      </Show>
    </Show>
  );
}

function PointAddressDialog(props: {
  org: string;
  address: PluginAddress;
  choices: (EndpointTarget & { name: string; plugin: string })[];
  onReload: () => Promise<unknown>;
  onClose: () => void;
}) {
  const [picked, setPicked] = createSignal<string | null>(null);
  const keyOf = (t: EndpointTarget) => `${t.installation_id}/${t.endpoint_path}`;
  const chosen = () => props.choices.find((t) => keyOf(t) === picked());
  // A plugin with several endpoints is several choices, told apart by path.
  const several = (id: string) => props.choices.filter((t) => t.installation_id === id).length > 1;

  const pointing = useAction(async () => {
    const t = chosen();
    if (!t) return;
    const { label, version } = props.address;
    try {
      await setPluginAddress(props.org, label, {
        installation_id: t.installation_id,
        endpoint_path: t.endpoint_path,
        version,
      });
    } catch (e) {
      await props.onReload();
      throw e;
    }
    props.onClose();
    await props.onReload();
  });

  return (
    <Modal
      title="Point this address at another plugin"
      eyebrow={`${props.org} · plugins`}
      purpose={<span class="mono">{withoutScheme(props.address.url)}</span>}
      busy={pointing.busy()}
      onClose={props.onClose}
      footer={
        <>
          <Show when={pointing.failure()}>
            <ModalMessage>{pointing.failure()}</ModalMessage>
          </Show>
          <button class="btn btn-ghost" type="button" disabled={pointing.busy()} onClick={props.onClose}>
            Cancel
          </button>
          <BusyButton
            class="btn btn-primary"
            type="button"
            busy={pointing.busy()}
            busyLabel="Pointing…"
            disabled={!chosen()}
            onClick={() => void pointing.run()}
          >
            Confirm with passkey
          </BusyButton>
        </>
      }
    >
      <Show
        when={props.choices.length > 0}
        fallback={
          <p class="dlg-text">
            No installed plugin has an endpoint without a readable address. Install one first.
          </p>
        }
      >
        <p class="dlg-text">
          From <span class="mono">{props.address.installation_name}</span> to:
        </p>
        <div class="sec-pick" role="radiogroup" aria-label="Plugin">
          <For each={props.choices}>
            {(t) => (
              <label classList={{ on: picked() === keyOf(t) }}>
                <input
                  type="radio"
                  name="plugin-address-target"
                  checked={picked() === keyOf(t)}
                  onChange={() => setPicked(keyOf(t))}
                />
                <span class="tok-name mono">{t.name}</span>
                <span class="tok-scope mono">
                  · {t.plugin}
                  {several(t.installation_id) ? `, endpoint ${t.endpoint_path}` : ""}
                </span>
              </label>
            )}
          </For>
        </div>
        <p class="dlg-text">{peopleAuthorizeAgain(props.address)}</p>
      </Show>
    </Modal>
  );
}
