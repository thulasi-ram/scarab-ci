// Upgrade, on a plugin installation's page. It reads a new manifest (by
// default the recorded source's file at a new commit), shows what it adds,
// removes, changes and keeps against the installed one, and applies it with a
// new image. The installation keeps its name, id, storage and state; a config
// value, connection (with its credential) or link base URL the new manifest
// does not declare is deleted, and the dialog lists each one this upgrade
// deletes. The server decides whether it needs a passkey: a new image digest
// is new code and always does, as an install does, and so does a manifest that
// asks for more; only a narrower manifest on the installed image needs none.
import { createSignal, For, Show, type Resource } from "solid-js";
import {
  fetchPluginUpgrade,
  upgradePlugin,
  type FetchedPluginUpgrade,
  type PluginConnection,
  type PluginInstallation,
  type PluginLink,
  type ReadablePluginInstallation,
} from "../api/client";
import {
  imageChangesTheAnswer,
  imageError,
  imageRepository,
  imageRepositoryError,
  linkIsSet,
  manifestImageFact,
  shortDigest,
  toUpgradeBody,
  toUpgradeFetchBody,
  upgradeDiffCounts,
  upgradeDiffView,
  upgradeDrops,
  upgradeKeepsLine,
  upgradeStepUpLine,
  type DiffGroupView,
  type UpgradeFetchForm,
} from "../plugins";
import BusyButton, { useAction } from "./BusyButton";
import { Field, Input } from "./Field";
import Icon from "./Icon";
import Modal, { ModalMessage, ModalSection } from "./Modal";
import { OpenWaitList } from "./PluginConnections";
import { PluginChosenValues } from "./StepCredentials";

/** Upgrade an installation: read the new manifest, review what it adds,
 *  removes and keeps against the installed one, and apply it with a new
 *  image. The server says whether it needs a passkey, and decides it again
 *  when the upgrade is sent. */
export default function PluginUpgrade(props: {
  org: string;
  plugin: ReadablePluginInstallation;
  /** The installation's connections and link slots, as the page read them:
   *  what is bound or set there is what an upgrade can delete. */
  connections: Resource<PluginConnection[] | undefined>;
  links: Resource<PluginLink[] | undefined>;
  onClose: () => void;
  onUpgraded: (p: PluginInstallation) => void;
}) {
  const p = () => props.plugin;
  const [form, setForm] = createSignal<UpgradeFetchForm>({ ref: "", connection: "", image: "" });
  const [fetched, setFetched] = createSignal<FetchedPluginUpgrade | null>(null);
  const [error, setError] = createSignal<string | null>(null);
  // The image the server judged the upgrade with: the one sent with the
  // read, or the installed one.
  const [judgedImage, setJudgedImage] = createSignal("");
  // Another source or connection drops the review: what is applied is what
  // was compared. So does another image, since a new digest changes whether
  // a passkey is needed; a half-typed one does not yet.
  const set = (k: keyof UpgradeFetchForm, v: string) => {
    if (k !== "image" || imageChangesTheAnswer(v, judgedImage())) setFetched(null);
    setForm((f) => ({ ...f, [k]: v }));
  };
  const fetchBody = () => toUpgradeFetchBody(form(), p().source);
  const built = () => toUpgradeBody(form().image, fetched());
  const groups = () => {
    const f = fetched();
    return f ? upgradeDiffView(f.diff) : [];
  };
  // What this upgrade deletes, once the new manifest is read: the values,
  // credentials and base URLs set now that it no longer declares.
  const keeps = () => {
    const f = fetched();
    if (!f) return upgradeKeepsLine(null);
    // A list not read (loading, or an error) is unknown, not empty: the
    // banner then names each dropped slot "if set". A list with no slots
    // to read (no source) is empty.
    const known = <T,>(r: Resource<T[] | undefined>): T[] | null =>
      r.state === "ready" ? (r() ?? []) : r.state === "unresolved" ? [] : null;
    const bound = known(props.connections)?.filter((c) => c.base_url).map((c) => c.slot) ?? null;
    const set = known(props.links)?.filter(linkIsSet).map((l) => l.slot) ?? null;
    return upgradeKeepsLine(upgradeDrops(f, { config: p().config, boundConnections: bound, setLinks: set }));
  };
  const imageProblem = () =>
    imageError(form().image.trim()) ??
    imageRepositoryError(form().image, fetched()?.manifest.image ?? p().manifest.image);

  // Reading and upgrading act on the same form: while one runs, the other
  // waits.
  const reading = useAction(async () => {
    const body = fetchBody().body;
    if (!body) return;
    setError(null);
    try {
      setFetched(await fetchPluginUpgrade(props.org, p().name, body));
      setJudgedImage(body.image ?? p().image);
    } catch (e) {
      setError(e instanceof Error ? e.message : "Could not read the new manifest.");
    }
  });

  const upgrading = useAction(async () => {
    const body = built().body;
    if (!body) return;
    setError(null);
    try {
      props.onUpgraded(await upgradePlugin(props.org, p().name, body));
    } catch (e) {
      // A 409 (the installation or the source changed since the review) is
      // the whole answer.
      setError(e instanceof Error ? e.message : `Could not upgrade ${p().name}.`);
    }
  });
  const busy = () => reading.busy() || upgrading.busy();

  return (
    <Modal
      size="wide"
      eyebrow={`${props.org} · ${p().name}`}
      title={`Upgrade ${p().name}`}
      purpose="Read the new manifest, review what changes, and run it with a new image."
      busy={busy()}
      onClose={props.onClose}
      after={keeps()}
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
            busy={upgrading.busy()}
            busyLabel="Upgrading…"
            disabled={!built().body || reading.busy()}
            onClick={() => void upgrading.run()}
          >
            <Icon icon="arrow-up" size={14} /> Upgrade
          </BusyButton>
        </>
      }
    >
      <ModalSection title="New version">
        <Field
          label={p().source ? "Commit or source" : "Source"}
          required
          error={fetchBody().error && form().ref.trim() !== "" ? fetchBody().error : null}
          help={
            <Show
              when={p().source}
              fallback={
                <>
                  This installation's source was not recorded. Enter the manifest's whole source:{" "}
                  <span class="mono">&lt;host&gt;/&lt;owner&gt;/&lt;repo&gt;//&lt;path&gt;@&lt;commit&gt;</span>.
                </>
              }
            >
              {(src) => (
                <>
                  A full commit id reads <span class="mono">{src().replace(/@[0-9a-f]+$/, "")}</span> at
                  that commit. A whole source reads another file.
                </>
              )}
            </Show>
          }
        >
          <Input mono placeholder={p().source ? "<40-character commit>" : "github.com/acme/plugin//manifest.json@<commit>"} value={form().ref} onValue={(v) => set("ref", v)} />
        </Field>
        <Field
          label="Image"
          required
          error={imageProblem()}
          help={
            <>
              Pinned by digest. Now <span class="mono">{imageRepository(p().image)}</span> at{" "}
              <span class="mono">{shortDigest(p().image)}</span>.
            </>
          }
        >
          <Input
            mono
            placeholder={`${imageRepository(p().image)}@sha256:…`}
            value={form().image}
            onValue={(v) => set("image", v)}
          />
        </Field>
        <div class="modal-actions">
          <BusyButton
            class="btn btn-ghost btn-sm"
            type="button"
            busy={reading.busy()}
            busyLabel="Reading…"
            disabled={!fetchBody().body || upgrading.busy()}
            onClick={() => void reading.run()}
          >
            <Icon icon="search" size={14} /> Read and compare
          </BusyButton>
        </div>
      </ModalSection>

      <Show when={fetched()}>
        {(f) => (
          <ModalSection title="What changes">
            <dl class="kv">
              <dt>Source</dt>
              <dd class="m">{f().source}</dd>
              <dt>Manifest SHA-256</dt>
              <dd class="m">{f().manifest_sha256}</dd>
              <dt>Named image</dt>
              <dd classList={{ m: !manifestImageFact(f().manifest).warn, "plg-warn": manifestImageFact(f().manifest).warn }}>
                {f().manifest.image ?? manifestImageFact(f().manifest).text}
              </dd>
            </dl>
            <UpgradeDiff groups={groups()} />
            <Show when={f().deleted_connections.length > 0}>
              <div class="pc-dangerbox" data-testid="upgrade-deleted-connections">
                <p>The upgrade deletes these connections, with their credentials and the links set for them:</p>
                <ul class="plg-diff-list">
                  <For each={f().deleted_connections}>{(c) => <li>{c.replace("/", " / ")}</li>}</For>
                </ul>
              </div>
              <Show when={f().open_waits_on_deleted_connections.length > 0}>
                <p class="dlg-text">
                  {f().open_waits_on_deleted_connections.length === 1
                    ? "1 open wait chose one of them. It keeps waiting"
                    : `${f().open_waits_on_deleted_connections.length} open waits chose them. They keep waiting`}
                  , and the plugin's calls on those connections are refused once the upgrade is saved.
                </p>
                <OpenWaitList org={props.org} waits={f().open_waits_on_deleted_connections} showChoices />
              </Show>
            </Show>
            <Show when={f().addresses_without_endpoint.length > 0}>
              <div class="pc-dangerbox" data-testid="upgrade-addresses-without-endpoint">
                <p>These addresses answer nothing after the upgrade: the new manifest has no such endpoint.</p>
                <ul class="plg-diff-list">
                  <For each={f().addresses_without_endpoint}>{(url) => <li class="mono">{url}</li>}</For>
                </ul>
              </div>
            </Show>
            <PluginChosenValues lines={f().manifest.step_credential_plugin_chosen} />
            <div classList={{ "f-help": true, "plg-warn": f().needs_step_up }} data-testid="upgrade-step-up">
              <p>
                <Icon icon={f().needs_step_up ? "alert-triangle" : "shield-check"} size={12} />{" "}
                {upgradeStepUpLine(f())}
              </p>
              <Show when={f().step_up_reasons.length > 0}>
                <ul class="plg-diff-list">
                  <For each={f().step_up_reasons}>{(r) => <li>{r}</li>}</For>
                </ul>
              </Show>
            </div>
          </ModalSection>
        )}
      </Show>
    </Modal>
  );
}

/** The diff of an upgrade, group by group: added in the warning colour,
 *  removed struck through, unchanged collapsed. */
function UpgradeDiff(props: { groups: DiffGroupView[] }) {
  const counts = () => upgradeDiffCounts(props.groups);
  return (
    <div class="plg-diff">
      <p class="subtle">
        {counts().added} added · {counts().removed} removed · {counts().changed} changed ·{" "}
        {counts().unchanged} unchanged
      </p>
      <For each={props.groups}>
        {(g) => (
          <section class="plg-diff-group">
            <h4 class="plg-diff-h">{g.title}</h4>
            <ul class="plg-diff-list">
              <For each={g.added}>
                {(x) => (
                  <li class="plg-diff-add" title="Added">
                    + {x}
                  </li>
                )}
              </For>
              <For each={g.removed}>
                {(x) => (
                  <li class="plg-diff-del" title="Removed">
                    − {x}
                  </li>
                )}
              </For>
              <For each={g.changed}>
                {(c) => (
                  <li class="plg-diff-add" title="Changed">
                    ~ {c.line}
                    <div class="subtle mono">was: {c.was}</div>
                    <div class="subtle mono">now: {c.now}</div>
                  </li>
                )}
              </For>
            </ul>
            <Show when={g.unchanged.length > 0}>
              <details>
                <summary class="subtle">{g.unchanged.length} unchanged</summary>
                <ul class="plg-diff-list plg-diff-same">
                  <For each={g.unchanged}>{(x) => <li>{x}</li>}</For>
                </ul>
              </details>
            </Show>
          </section>
        )}
      </For>
    </div>
  );
}
