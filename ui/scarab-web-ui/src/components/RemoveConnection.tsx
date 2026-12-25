import { Show } from "solid-js";
import type { Connection } from "../api/client";
import ConfirmDestructive from "./ConfirmDestructive";

/**
 * The confirm for removing a connection: what goes with it, and its id typed
 * exactly. Removing it disables every repository it serves; their settings
 * stay, as Disable repository keeps them.
 */
export default function RemoveConnection(props: {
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
