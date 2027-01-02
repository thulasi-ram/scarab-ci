import { createResource, For, Show } from "solid-js";
import { orgForgeRoles, type Connection } from "../api/client";
import { lastConnectionNotes } from "../connections";
import ConfirmDestructive from "./ConfirmDestructive";

/**
 * The confirm for removing a connection: what goes with it, and its id typed
 * exactly. Removing it disables every repository it serves; their settings
 * stay, as Disable repository keeps them. The org's last connection takes the
 * roles the forge gave with it, so the dialog says how many people that is
 * before it can be confirmed.
 */
export default function RemoveConnection(props: {
  conn: Connection;
  onConfirm: () => Promise<void>;
  onClose: () => void;
}) {
  const n = () => props.conn.enabled_repos;
  // None for a connection that serves no org.
  const [roles] = createResource(() => props.conn.org, orgForgeRoles);
  const notes = () => {
    const org = props.conn.org;
    const r = roles.error ? undefined : roles();
    return org && r ? lastConnectionNotes(org, props.conn.id, r) : [];
  };
  return (
    <ConfirmDestructive
      title={`Remove the ${props.conn.kind} connection?`}
      purpose={<span class="mono">{props.conn.base_url}</span>}
      name={props.conn.id}
      confirmLabel="Remove connection"
      busyLabel="Removing connection…"
      waiting={roles.loading}
      onConfirm={props.onConfirm}
      onClose={props.onClose}
    >
      <p>
        <Show when={n() > 0} fallback="It serves no projects.">
          This also disables its {n()} {n() === 1 ? "repository" : "repositories"}: pushes to
          {n() === 1 ? "it" : "them"} stop starting runs. Their environment overlays, privilege
          grants, secrets and the roles an admin gave are kept, not deleted, and apply again if a
          repository of the same name is enabled later. Remove them first if they should not
          apply then. The webhooks on the forge are left in place.
        </Show>
      </p>
      <Show when={roles.loading}>
        <p class="subtle">Counting the people who would lose a role…</p>
      </Show>
      <Show when={roles.error}>
        <p class="error">
          Could not count the people with a role from the forge. If this is the org's only connection, they all lose it.
        </p>
      </Show>
      <For each={notes()}>{(note) => <p>{note}</p>}</For>
    </ConfirmDestructive>
  );
}
