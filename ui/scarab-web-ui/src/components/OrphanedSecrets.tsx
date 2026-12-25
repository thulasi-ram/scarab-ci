// Org settings › Secrets: the values left under Environment names that no
// longer exist. Runs never read them; each can be deleted here. Shown only
// when there are some.
import { createResource, createSignal, For, Show } from "solid-js";
import { deleteSecret, listOrphanedSecrets } from "../api/client";
import { orphanedRows, type OrphanedRow } from "../orphaned-secrets";
import BusyButton, { useBusy } from "./BusyButton";
import { DetailRow, DetailRows, RowAction } from "./DetailRows";
import Modal, { ModalMessage } from "./Modal";

export default function OrphanedSecrets(props: { org: string }) {
  // A failed read (no secret store, not an admin) shows nothing: the list
  // above is the page's subject.
  const [data, { refetch }] = createResource(
    () => props.org,
    async (org) => {
      try {
        return orphanedRows(org, await listOrphanedSecrets(org));
      } catch {
        return [];
      }
    },
  );
  const [confirming, setConfirming] = createSignal<OrphanedRow | null>(null);
  const rows = () => data.latest ?? [];
  return (
    <Show when={rows().length > 0}>
      <div class="panel">
        <div class="panel-h">
          <span>Left under removed Environments</span>
          <span class="subtle">Read by no Run, until an Environment has the name again</span>
        </div>
        <DetailRows>
          <For each={rows()}>
            {(row) => (
              <DetailRow
                label={<span class="mono">{row.key}</span>}
                action={
                  <RowAction aria-label={`Delete ${row.key}, ${row.where}`} onClick={() => setConfirming(row)}>
                    Delete
                  </RowAction>
                }
              >
                {row.where}
              </DetailRow>
            )}
          </For>
        </DetailRows>
      </div>
      <Show when={confirming()}>
        {(row) => (
          <DeleteOrphaned
            row={row()}
            onClose={() => setConfirming(null)}
            onDeleted={() => void refetch()}
          />
        )}
      </Show>
    </Show>
  );
}

function DeleteOrphaned(props: { row: OrphanedRow; onClose: () => void; onDeleted: () => void }) {
  const busy = useBusy();
  const [error, setError] = createSignal<string | null>(null);
  const remove = () =>
    busy.run("delete", async () => {
      setError(null);
      try {
        await deleteSecret(props.row.scope, props.row.key);
        props.onDeleted();
        props.onClose();
      } catch (e) {
        setError(e instanceof Error ? e.message : "Could not delete the secret.");
      }
    });
  return (
    <Modal
      size="narrow"
      title={
        <>
          Delete <span class="mono">{props.row.key}</span>
        </>
      }
      purpose={`${props.row.where} is deleted.`}
      busy={busy.any()}
      onClose={props.onClose}
      footer={
        <>
          <Show when={error()}>
            <ModalMessage>{error()}</ModalMessage>
          </Show>
          <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={busy.any()}>
            Cancel
          </button>
          <BusyButton
            class="btn btn-danger"
            type="button"
            busy={busy.busy("delete")}
            busyLabel="Deleting…"
            onClick={() => void remove()}
          >
            Delete
          </BusyButton>
        </>
      }
    >
      <p class="dlg-text">Values are never displayed, so a deleted value cannot be read back.</p>
    </Modal>
  );
}
