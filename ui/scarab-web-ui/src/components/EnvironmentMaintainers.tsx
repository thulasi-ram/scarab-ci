// Who may change one environment's protection rules without being an admin of
// the org: its maintainers. Shown to the org's admins on the environment's
// manage page. Adding one asks for a passkey, which `send` handles.
import { createResource, createSignal, For, Show } from "solid-js";
import { A } from "@solidjs/router";
import {
  addEnvironmentMaintainer,
  listEnvironmentMaintainers,
  removeEnvironmentMaintainer,
} from "../api/client";
import { absTime, relTime } from "../fmt";
import { orgHref } from "../settings-nav";
import BusyButton, { useAction, useBusy } from "./BusyButton";
import Icon from "./Icon";
import Modal, { ModalMessage } from "./Modal";
import PrincipalSearch from "./PrincipalSearch";

export default function EnvironmentMaintainers(props: { org: string; env: string }) {
  const [maintainers, { refetch }] = createResource(
    () => ({ org: props.org, env: props.env }),
    (k) => listEnvironmentMaintainers(k.org, k.env),
  );
  const [adding, setAdding] = createSignal(false);
  const [failure, setFailure] = createSignal<string | null>(null);
  const removing = useBusy();
  const remove = (id: string) =>
    void removing.run(id, async () => {
      setFailure(null);
      try {
        await removeEnvironmentMaintainer(props.org, props.env, id);
        await refetch();
      } catch (e) {
        setFailure(e instanceof Error ? e.message : "Could not remove them.");
      }
    });
  // `latest`: the list stays while it is read again.
  const rows = () => (maintainers.error ? [] : (maintainers.latest ?? []));
  return (
    <div class="panel">
      <div class="panel-h">
        <span>Maintainers</span>
        <button class="btn btn-ghost btn-sm" onClick={() => setAdding(true)}>
          <Icon icon="plus" size={14} /> Add a maintainer
        </button>
      </div>
      <div class="secrets-body">
        <p class="f-help">
          People who change who approves here and the other rules, and nothing else, without being an admin of{" "}
          {props.org}. Each change asks for their passkey.
        </p>
        <Show when={failure()}>
          <p class="error">{failure()}</p>
        </Show>
        <Show when={!maintainers.error} fallback={<p class="error">Could not load the maintainers.</p>}>
          <Show when={maintainers.latest !== undefined} fallback={<p class="empty">loading…</p>}>
            <Show when={rows().length > 0} fallback={<p class="empty">Nobody. Admins of {props.org} change the rules.</p>}>
              <ul class="tok-list" aria-label="Maintainers">
                <For each={rows()}>
                  {(m) => (
                    <li class="tok">
                      <div class="tok-head">
                        <Icon icon="user" size={15} class="tok-icon" />
                        <span class="tok-name">{m.person.display_name || m.person.handle}</span>
                        <span class="oenv-name mono">{m.person.handle}</span>
                        <span class="oenv-actions">
                          <BusyButton
                            class="btn btn-ghost btn-sm"
                            busy={removing.busy(m.person.id)}
                            busyLabel="Removing…"
                            onClick={() => remove(m.person.id)}
                          >
                            Remove
                          </BusyButton>
                        </span>
                      </div>
                      <div class="tok-facts">
                        <span title={absTime(m.granted_at)}>
                          added by {m.granted_by} · {relTime(m.granted_at)}
                        </span>
                      </div>
                    </li>
                  )}
                </For>
              </ul>
            </Show>
          </Show>
        </Show>
      </div>
      <Show when={adding()}>
        <AddDialog
          org={props.org}
          env={props.env}
          onClose={() => setAdding(false)}
          onAdded={async () => {
            await refetch();
            setAdding(false);
          }}
        />
      </Show>
    </div>
  );
}

function AddDialog(props: { org: string; env: string; onClose: () => void; onAdded: () => Promise<void> }) {
  const [person, setPerson] = createSignal<string | null>(null);
  const add = useAction(async () => {
    await addEnvironmentMaintainer(props.org, props.env, person()!);
    await props.onAdded();
  });
  return (
    <Modal
      eyebrow={`${props.org} · ${props.env}`}
      title="Add a maintainer"
      purpose={`They change who approves in ${props.env} and its other rules.`}
      busy={add.busy()}
      onClose={props.onClose}
      footer={
        <>
          <Show when={add.failure()}>{(why) => <ModalMessage>{why()}</ModalMessage>}</Show>
          <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={add.busy()}>
            Cancel
          </button>
          <BusyButton
            class="btn btn-primary"
            type="button"
            busy={add.busy()}
            busyLabel="Adding…"
            disabled={person() === null}
            onClick={() => void add.run()}
          >
            Add maintainer
          </BusyButton>
        </>
      }
    >
      <p>
        They can name themselves an approver, and remove every other one. With Write on a project that may use{" "}
        {props.env}, they can then deploy there alone, and a step they write can read its secrets.
      </p>
      <p class="f-help">
        The person needs a role on {props.org} itself; Reader is enough. Give one on the{" "}
        <A href={orgHref(props.org, "members")}>Members</A> page.
      </p>
      <Show
        when={person()}
        fallback={<PrincipalSearch org={props.org} placeholder="Find a person" onPick={setPerson} />}
      >
        {(who) => (
          <p>
            <span class="mono">{who()}</span>{" "}
            <button class="btn btn-ghost btn-sm" type="button" disabled={add.busy()} onClick={() => setPerson(null)}>
              Change
            </button>
          </p>
        )}
      </Show>
    </Modal>
  );
}
