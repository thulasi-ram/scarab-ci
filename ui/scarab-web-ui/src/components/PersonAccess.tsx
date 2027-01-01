// A person's access to the whole server, on their page under Members, for an
// owner of the server: Remove access ends it in every org and keeps them from
// signing in, and Restore lets them sign in again with no role. The dialog
// reads what would end when it opens. A removal first ends the access and then
// takes the person off lists; what is left of that is named here, with Finish.
import { createResource, createSignal, For, Show } from "solid-js";
import { personAccess, removePerson, restorePerson, type AccessRemoved, type PersonAccess } from "../api/client";
import { relTime } from "../fmt";
import { endsAtOnce, needsSomebodyElse, placeLabel, unfinished } from "../person-access";
import BusyButton, { useAction } from "./BusyButton";
import { ConfirmAction } from "./ConfirmDestructive";
import { DetailRow } from "./DetailRows";

export default function PersonAccessRow(props: { id: string; display: string; onChanged: () => unknown }) {
  const [access, { refetch }] = createResource(() => personAccess(props.id));
  const [asking, setAsking] = createSignal<"remove" | "restore" | null>(null);
  const [notice, setNotice] = createSignal<string | null>(null);
  const held = () => (access.error ? undefined : access());
  const removedAt = () => held()?.removed_at;
  const left = () => (removedAt() ? unfinished(held()?.named_in ?? []) : []);

  const changed = async (said: string) => {
    setNotice(said);
    await refetch();
    await props.onChanged();
  };
  const remove = async () => {
    const done: AccessRemoved = await removePerson(props.id);
    const open = unfinished(done.named_in).length;
    await changed(
      open === 0
        ? `${props.display} has no access any more.`
        : `${props.display} has no access any more. Some lists still name them: see below.`,
    );
  };
  const finishing = useAction(remove);

  return (
    <>
      <DetailRow
        label="Access to this Scarab"
        note={removedAt() ? "They cannot sign in, in any org." : "In every org on this server, not only this one."}
        action={
          <Show when={held()}>
            {(a) => (
              <Show
                when={a().removed_at}
                fallback={
                  <button
                    class="btn btn-danger btn-sm"
                    type="button"
                    disabled={!!a().cannot_remove}
                    onClick={() => setAsking("remove")}
                  >
                    Remove access
                  </button>
                }
              >
                <button class="btn btn-ghost btn-sm" type="button" onClick={() => setAsking("restore")}>
                  Restore
                </button>
              </Show>
            )}
          </Show>
        }
      >
        <Show when={!access.error} fallback={<p class="error">Could not read what they have access to.</p>}>
          <Show when={held()} fallback="loading…">
            {(a) => (
              <>
                <Show when={a().removed_at} fallback="Has access">
                  {(at) => <>Removed {relTime(at())}</>}
                </Show>
                <Show when={a().cannot_remove}>
                  <p class="kv-note">{a().cannot_remove}</p>
                </Show>
              </>
            )}
          </Show>
        </Show>
        <Show when={notice()}>
          <p class="notice-ok" role="status">
            {notice()}
          </p>
        </Show>
        <Show when={left().length > 0}>
          <p class="kv-note">
            Not finished: still named as {left().map(placeLabel).join("; ")}. It gives them nothing.
          </p>
          <BusyButton
            class="btn btn-ghost btn-sm"
            type="button"
            busy={finishing.busy()}
            busyLabel="Finishing…"
            onClick={() => void finishing.run()}
          >
            Finish
          </BusyButton>
          <Show when={finishing.failure()}>
            <p class="error">{finishing.failure()}</p>
          </Show>
        </Show>
      </DetailRow>

      <Show when={asking() === "remove" && held()}>
        {(a) => (
          <ConfirmAction
            title={`Remove ${props.display}'s access everywhere?`}
            purpose="They lose access to every org on this server, and cannot sign in until an owner restores them."
            confirmLabel="Remove access"
            busyLabel="Removing access…"
            danger
            onConfirm={remove}
            onClose={() => setAsking(null)}
          >
            <WhatEnds access={a()} />
          </ConfirmAction>
        )}
      </Show>
      <Show when={asking() === "restore"}>
        <ConfirmAction
          title={`Restore ${props.display}'s access?`}
          purpose="They can sign in again. They come back with no role, no API token and no passkey."
          confirmLabel="Restore"
          busyLabel="Restoring…"
          onConfirm={async () => {
            await restorePerson(props.id);
            await changed(`${props.display} can sign in again. Give them a role to let them in.`);
          }}
          onClose={() => setAsking(null)}
        />
      </Show>
    </>
  );
}

function WhatEnds(props: { access: PersonAccess }) {
  const ends = () => endsAtOnce(props.access);
  const after = () => needsSomebodyElse(props.access);
  return (
    <>
      <Show when={ends().length > 0} fallback={<p>They hold no role, token or session now.</p>}>
        <p>This ends at once:</p>
        <ul>
          <For each={ends()}>{(line) => <li>{line}</li>}</For>
        </ul>
      </Show>
      <p>
        They are also taken off approver lists and groups, and maintain no environment any more. Service
        accounts and Runs that started go on.
      </p>
      <Show when={after().length > 0}>
        <p>Left for somebody else:</p>
        <ul>
          <For each={after()}>{(line) => <li>{line}</li>}</For>
        </ul>
      </Show>
      <p>
        Block them at the login provider too. An account they never linked here would sign in as a new person.
      </p>
    </>
  );
}
