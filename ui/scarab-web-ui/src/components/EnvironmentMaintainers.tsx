// Who may change one environment's protection rules without being an admin of
// the org: its maintainers. Shown to the org's admins on the environment's
// manage page. Adding one asks for a passkey, which `send` handles.
import { createResource, createSignal, For, Match, Show, Switch } from "solid-js";
import { A } from "@solidjs/router";
import {
  addEnvironmentMaintainer,
  listEnvironmentMaintainers,
  removeEnvironmentMaintainer,
} from "../api/client";
import { absTime, relTime } from "../fmt";
import { orgHref } from "../settings-nav";
import BusyButton, { useAction, useBusy } from "./BusyButton";
import { DetailRow, DetailRows } from "./DetailRows";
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
          <Icon icon="plus" size={14} /> Add maintainer
        </button>
      </div>
      <Show when={failure()}>
        <p class="error panel-note">{failure()}</p>
      </Show>
      <Switch
        fallback={
          <DetailRows>
            <For each={rows()}>
              {(m) => (
                <DetailRow
                  label={m.person.display_name || m.person.handle}
                  note={
                    <span title={absTime(m.granted_at)}>
                      Added by {m.granted_by} · {relTime(m.granted_at)}
                    </span>
                  }
                  action={
                    <BusyButton
                      class="row-act"
                      busy={removing.busy(m.person.id)}
                      busyLabel="Removing…"
                      onClick={() => remove(m.person.id)}
                    >
                      Remove
                    </BusyButton>
                  }
                >
                  <span class="mono">{m.person.handle}</span>
                </DetailRow>
              )}
            </For>
          </DetailRows>
        }
      >
        <Match when={maintainers.error}>
          <p class="error panel-note">Could not load the maintainers.</p>
        </Match>
        <Match when={maintainers.latest === undefined}>
          <p class="empty panel-note">loading…</p>
        </Match>
        <Match when={rows().length === 0}>
          <p class="empty panel-note">
            None. A maintainer changes these rules without being an admin of {props.org}.
          </p>
        </Match>
      </Switch>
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
      purpose={`They change the approvers and the other rules of ${props.env}, each time with their passkey.`}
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
