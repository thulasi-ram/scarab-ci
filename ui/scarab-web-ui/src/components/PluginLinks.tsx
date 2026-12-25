// The Links of a plugin installation's page: the base URL each link slot the
// manifest declares opens under. The plugin's page on the Run page asks to
// open a slot and a path; the Run page opens the path under the bound URL, in
// a new tab, and shows no link for a slot that is not set. The plugin itself
// never calls it.
//
// A slot can name a connection whose base URL fills the form; it is bound only
// when an admin saves it. A cleared slot keeps its last base URL, and its form
// starts from it. Setting a base URL other than the one a slot has, or had
// last, asks for a passkey every time, and so does setting a slot never set;
// saving the same URL again, or clearing one, does not. A save that someone
// else's change beat (409) reads the list again.
import { createEffect, createSignal, For, on, Show, type Resource } from "solid-js";
import {
  deletePluginLink,
  LinkChangedError,
  putPluginLink,
  type PluginConnection,
  type PluginLink,
} from "../api/client";
import { connectionBaseUrlError, linkClearedNotice, linkFieldRefill, linkSavedNotice, toLinkBody } from "../plugins";
import BusyButton, { useAction } from "./BusyButton";
import ConfirmDestructive from "./ConfirmDestructive";
import { DetailItem, DetailRow, DetailRows, RowAction } from "./DetailRows";
import { Field, Input } from "./Field";
import { Section } from "./Section";

export default function PluginLinks(props: {
  org: string;
  installation: string;
  /** The installation's link slots, read by the page. */
  links: Resource<PluginLink[] | undefined>;
  /** Read the link slots again. */
  onReload: () => void;
  /** The installation's connections, as the Connections section has them
   *  now (empty while they load or when they could not be read). */
  connections: () => readonly PluginConnection[];
}) {
  const links = props.links;
  // The named connection's base URL, to fill a slot's form from.
  const prefillOf = (l: PluginLink) => {
    const from = l.prefill_from_connection;
    const url = from ? props.connections().find((c) => c.slot === from)?.base_url : null;
    // A host template is no address a link could open.
    return from && url && !url.includes("{") ? { connection: from, url } : null;
  };
  const [error, setError] = createSignal<string | null>(null);
  const [notice, setNotice] = createSignal<string | null>(null);
  const changed = (msg: string) => {
    setError(null);
    setNotice(msg);
    props.onReload();
  };
  // Someone else's change beat a save: say so and show the links as they
  // are now.
  const stale = (msg: string) => {
    setNotice(null);
    setError(msg);
    props.onReload();
  };

  return (
    <Section title="Links">
      <Show when={error()}>
        <p class="error panel-note">{error()}</p>
      </Show>
      <Show when={notice()}>
        <p class="notice-ok panel-note">{notice()}</p>
      </Show>
      <Show when={!links.loading} fallback={<p class="empty panel-note">loading…</p>}>
        <Show when={!links.error} fallback={<p class="error panel-note">Could not load the links.</p>}>
          <DetailRows list="Links">
            <For each={links() ?? []}>
              {(l) => (
                <DetailItem>
                  <Show
                    when={!l.per_connection_of}
                    fallback={
                      <DetailRow label={<span class="mono">{l.slot}</span>} note={l.description}>
                        Set per connection, in the Link column of{" "}
                        <span class="mono">{l.per_connection_of}</span> above
                      </DetailRow>
                    }
                  >
                    <LinkRow
                      org={props.org}
                      installation={props.installation}
                      link={l}
                      prefill={prefillOf(l)}
                      onChanged={changed}
                      onStale={stale}
                      onError={(msg) => {
                        setNotice(null);
                        setError(msg);
                      }}
                    />
                  </Show>
                </DetailItem>
              )}
            </For>
          </DetailRows>
        </Show>
      </Show>
    </Section>
  );
}

/** One link slot: what it opens, its base URL, and the form that sets it. */
function LinkRow(props: {
  org: string;
  installation: string;
  link: PluginLink;
  /** The named connection's base URL, when the slot names one that is bound. */
  prefill: { connection: string; url: string } | null;
  onChanged: (msg: string) => void;
  /** Someone else's change beat a save (409): the list is read again. */
  onStale: (msg: string) => void;
  onError: (msg: string) => void;
}) {
  const l = () => props.link;
  const [editing, setEditing] = createSignal(false);
  // A cleared slot's form starts from its last base URL (saving it again
  // needs no passkey); a slot never set, from the named connection's.
  const start = () => l().binding?.base_url ?? l().last_base_url ?? props.prefill?.url ?? "";
  const [url, setUrl] = createSignal(start());
  // Set once the admin types in the field: a connection read later no
  // longer fills it.
  const [touched, setTouched] = createSignal(false);
  createEffect(
    on(
      () => props.prefill?.url ?? null,
      (prefill) => {
        const v = linkFieldRefill({ bound: !!(l().binding || l().last_base_url), touched: touched(), prefill });
        if (v != null) setUrl(v);
      },
    ),
  );
  const problem = () => connectionBaseUrlError(url());

  const saving = useAction(async () => {
    const body = toLinkBody(url()).body;
    if (!body) return;
    try {
      const set = await putPluginLink(props.org, props.installation, l().slot, body);
      setEditing(false);
      props.onChanged(linkSavedNotice(l().slot, set.binding?.base_url ?? body.base_url));
    } catch (e) {
      if (e instanceof LinkChangedError) props.onStale(e.message);
      else props.onError(e instanceof Error ? e.message : `Could not set the ${l().slot} link.`);
    }
  });

  // Clearing asks first; a refusal shows in that dialog. A slot someone
  // already cleared counts as cleared.
  const [clearing, setClearing] = createSignal(false);
  const clear = async () => {
    const removed = await deletePluginLink(props.org, props.installation, l().slot);
    props.onChanged(linkClearedNotice(l().slot, removed));
  };

  return (
    <>
      <DetailRow
        label={<span class="mono">{l().slot}</span>}
        note={
          <>
            {l().description}
            <Show when={!l().binding && l().last_base_url}>
              {(last) => (
                <>
                  {" "}
                  · last set to <span class="mono">{last()}</span>
                </>
              )}
            </Show>
          </>
        }
        action={
          <>
            <RowAction
              onClick={() => {
                setUrl(start());
                setTouched(false);
                setEditing((e) => !e);
              }}
            >
              {editing() ? "Close" : l().binding ? "Change" : "Set"}
            </RowAction>
            <Show when={l().binding}>
              <RowAction onClick={() => setClearing(true)}>Clear</RowAction>
            </Show>
          </>
        }
      >
        <Show when={l().binding} fallback="Not set: the page shows no link">
          {(b) => (
            <span class="mono" title="The plugin's page opens paths under this URL.">
              {b().base_url}
            </span>
          )}
        </Show>
      </DetailRow>
      <Show when={editing()}>
        <div class="dedit">
          <div class="dedit-b">
            <Field
              label="Base URL"
              error={problem()}
              help={
                <>
                  <Show when={!l().binding && !l().last_base_url && props.prefill}>
                    {(from) => (
                      <>
                        The form starts from the base URL of the <span class="mono">{from().connection}</span>{" "}
                        connection.{" "}
                      </>
                    )}
                  </Show>
                  Everyone who can view a Run of this org can see this address, and the plugin's page can
                  open links under it.{" "}
                  {l().binding
                    ? "Changing it asks you to confirm with your passkey, each time."
                    : l().last_base_url
                      ? "Setting a URL other than the last one asks you to confirm with your passkey, each time."
                      : "Setting it asks you to confirm with your passkey."}
                </>
              }
            >
              <Input
                mono
                placeholder="https://argocd.example.com"
                value={url()}
                onValue={(v) => {
                  setTouched(true);
                  setUrl(v);
                }}
              />
            </Field>
            <div class="modal-actions">
              <BusyButton
                class="btn btn-primary btn-sm"
                busy={saving.busy()}
                busyLabel="Saving…"
                disabled={!toLinkBody(url()).body}
                onClick={() => void saving.run()}
              >
                Save
              </BusyButton>
              <button class="btn btn-ghost btn-sm" disabled={saving.busy()} onClick={() => setEditing(false)}>
                Cancel
              </button>
            </div>
          </div>
        </div>
      </Show>
      <Show when={clearing()}>
        <ConfirmDestructive
          eyebrow={`${props.org} · ${props.installation}`}
          title={`Clear the ${l().slot} link?`}
          purpose="The plugin's page shows no link there. Run pages already open pick up the change within about 10 minutes."
          name={l().slot}
          confirmLabel="Clear link"
          busyLabel="Clearing link…"
          onConfirm={clear}
          onClose={() => setClearing(false)}
        />
      </Show>
    </>
  );
}
