// Disable a repository: the one confirmation and the one unbind call behind
// both Disable buttons: the org page's row and the repository's Settings tab.
//
// Disabling unbinds the repository from its connection: it stops running.
// Nothing else is deleted. Its overlays, privilege grants, secrets and role
// bindings stay, and apply again if the repository (or a new one of the same
// name) is enabled later. The repository on the forge is untouched, and
// nothing the forge sends enables it again. You type `owner/project` to
// confirm.
//
// The caller decides who sees the button, with the rule the unbind endpoint
// applies: Administer on the org, and a connection not managed by
// configuration.
import { unbindRepo } from "../api/client";
import ConfirmDestructive from "./ConfirmDestructive";

/** The repository to disable: the connection it is bound through and its
 *  coordinate on the forge. An org page row (`OrgRepo`) is one. */
export interface DisableTarget {
  connection_id: string;
  owner: string;
  name: string;
  /** Its project's name, when known; the name typed to confirm. */
  project?: string | null;
}

export default function DisableRepository(props: {
  org: string;
  repo: DisableTarget;
  /** After the server has unbound it. The dialog's button stays busy until
   *  what it returns has settled (the caller reading its list again). */
  onDisabled: () => unknown;
  onClose: () => void;
}) {
  const disable = async () => {
    await unbindRepo(props.repo.connection_id, props.repo.owner, props.repo.name);
    await props.onDisabled();
  };
  return (
    <ConfirmDestructive
      eyebrow={`${props.org} · ${props.repo.connection_id}`}
      title={`Disable ${props.repo.owner}/${props.repo.name}?`}
      purpose="It stops running. Its settings stay, and apply again if it is enabled later."
      name={`${props.repo.owner}/${props.repo.project ?? props.repo.name}`}
      confirmLabel="Disable repository"
      busyLabel="Disabling repository…"
      onConfirm={disable}
      onClose={props.onClose}
    >
      <p>
        Pushes to it stop starting runs. Its environment overlays,
        privilege grants, secrets and role bindings are kept, not deleted: enabling it again, or
        enabling a new repository of the same name, brings them back into force. Remove them first
        if they should not apply then. The repository on the forge is untouched, and no
        installation event or re-sync enables it again.
      </p>
    </ConfirmDestructive>
  );
}
