// The Storage of a plugin installation's page: one PersistentVolumeClaim an
// operator created in the plugin namespace; the runtime mounts it read-write
// into the plugin's Pod. Scarab does not create, back up or read it. Setting a
// claim or path other than the current one asks for a step-up each time, and
// so does setting one other than the last after a removal. Adding the first
// storage, setting the last one again and removing it do not.
import { createEffect, createSignal, on, Show } from "solid-js";
import { deletePluginStorage, putPluginStorage, type PluginInstallation } from "../api/client";
import { DEFAULT_STORAGE_MOUNT_PATH, STORAGE_NOTE, toStorageBody, type StorageForm } from "../plugins";
import BusyButton, { useAction } from "./BusyButton";
import { ConfirmAction } from "./ConfirmDestructive";
import { DetailRow, DetailRows, RowAction } from "./DetailRows";
import { Field, Input } from "./Field";

export default function PluginStorage(props: {
  org: string;
  plugin: PluginInstallation;
  /** After a change, with its result already shown here: reads the
   *  installation again. */
  onChanged: () => void;
}) {
  const current = () => props.plugin.storage ?? null;
  // With none set, the storage removed last: setting it again needs no
  // passkey, so the form starts from it.
  const last = () => (current() ? null : (props.plugin.last_storage ?? null));
  const [form, setForm] = createSignal<StorageForm>({
    claim: (current() ?? last())?.claim ?? "",
    mount_path: (current() ?? last())?.mount_path ?? "",
  });
  // The installation is read again after every change on the page, and an
  // upgrade or another admin may have moved its storage: the form follows
  // the stored storage when it changes. A removal leaves the form as it
  // was, so the last storage can be set again.
  createEffect(
    on(
      () => (current() ? `${current()!.claim}\n${current()!.mount_path}` : null),
      () => {
        const s = current();
        if (s) setForm({ claim: s.claim, mount_path: s.mount_path });
      },
      { defer: true },
    ),
  );
  const [editing, setEditing] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);
  const built = () => toStorageBody(form());
  const set = (k: keyof StorageForm, v: string) => setForm((f) => ({ ...f, [k]: v }));
  const owner = () => `${props.plugin.org}/${props.plugin.name}`;

  // The last change's result, under the row: it sits far below the page's own
  // notice, so that one is not used.
  const [note, setNote] = createSignal<string | null>(null);
  const saving = useAction(async () => {
    const body = built().body;
    if (!body) return;
    setError(null);
    setNote(null);
    try {
      const updated = await putPluginStorage(props.org, props.plugin.name, body);
      const s = updated.storage;
      const msg = s ? `${props.plugin.name} mounts ${s.claim} at ${s.mount_path}.` : `${props.plugin.name} has no storage.`;
      setNote(msg);
      setEditing(false);
      props.onChanged();
    } catch (e) {
      setError(e instanceof Error ? e.message : `Could not set ${props.plugin.name}'s storage.`);
      // A refusal (409) may come from storage another admin or an upgrade
      // changed since the page read it: read it again, so the form shows it.
      props.onChanged();
    }
  });

  // Removing asks first; a refusal shows in that dialog.
  const [removing, setRemoving] = createSignal(false);
  const remove = async () => {
    const s = current();
    if (!s) return;
    setError(null);
    setNote(null);
    await deletePluginStorage(props.org, props.plugin.name);
    setNote(`${props.plugin.name} no longer mounts ${s.claim}; the claim is left as it is.`);
    props.onChanged();
  };

  return (
    <div class="panel">
      <DetailRows>
        <DetailRow
          label="Storage"
          note={
            last() ? (
              <>
                Removed: <span class="mono">{last()!.claim}</span> at{" "}
                <span class="mono">{last()!.mount_path}</span>. Setting it again needs no passkey.
              </>
            ) : undefined
          }
          action={
            <>
              <RowAction aria-label={editing() ? undefined : "Edit storage"} onClick={() => setEditing((e) => !e)}>
                {editing() ? "Close" : "Edit"}
              </RowAction>
              <Show when={current()}>
                <RowAction aria-label="Remove storage" onClick={() => setRemoving(true)}>
                  Remove
                </RowAction>
              </Show>
            </>
          }
        >
          <Show when={current()} fallback="None">
            {(s) => (
              <>
                Claim <span class="mono">{s().claim}</span> at <span class="mono">{s().mount_path}</span>
              </>
            )}
          </Show>
        </DetailRow>
        <Show when={note()}>
          <p class="notice-ok drow-msg" role="status">
            {note()}
          </p>
        </Show>
        <Show when={editing()}>
          <div class="dedit">
            <div class="dedit-b">
            <Field
              label="Claim"
              help={
                <>
                  A PersistentVolumeClaim in the plugin namespace. An operator creates it with the
                  annotation{" "}
                  <span class="mono">
                    {current()?.owner_annotation ?? "scarab.io/plugin-installation"}={owner()}
                  </span>
                  ; until it has that annotation the plugin does not start.
                </>
              }
              error={built().error && form().claim.trim() !== "" ? built().error : null}
            >
              <Input mono placeholder="argocd-state" value={form().claim} onValue={(v) => set("claim", v)} />
            </Field>
            <Field label="Mount path">
              <Input
                mono
                placeholder={DEFAULT_STORAGE_MOUNT_PATH}
                value={form().mount_path}
                onValue={(v) => set("mount_path", v)}
              />
            </Field>
              <p class="f-help">
                {STORAGE_NOTE} Moving it to another claim or path asks you to confirm with your passkey each
                time, and so does setting other storage after you remove it.
              </p>
              <Show when={error()}>
                <p class="error">{error()}</p>
              </Show>
              <div class="modal-actions">
                <BusyButton
                  class="btn btn-primary btn-sm"
                  busy={saving.busy()}
                  busyLabel="Saving…"
                  disabled={!built().body}
                  onClick={() => void saving.run()}
                >
                  Save
                </BusyButton>
              </div>
            </div>
          </div>
        </Show>
      </DetailRows>
      <Show when={removing() && current()}>
        {(s) => (
          <ConfirmAction
            eyebrow={`${props.org} · plugins`}
            title={`Stop mounting ${s().claim} in ${props.plugin.name}?`}
            purpose="The plugin restarts without it."
            confirmLabel="Stop mounting"
            busyLabel="Stopping mount…"
            onConfirm={remove}
            onClose={() => setRemoving(false)}
          >
            <p>The claim and its data stay in the cluster; Scarab does not delete them.</p>
          </ConfirmAction>
        )}
      </Show>
    </div>
  );
}
