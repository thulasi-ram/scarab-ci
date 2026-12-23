// Find a user to grant a role to or to make an approver.
//
// Grants and approver entries must name a user who exists — a typed string
// nobody holds would be claimed by whoever produced it first at sign-in — so
// the input is a search over the users Scarab knows, not a free-text
// box. It shows who someone IS (name, linked accounts, whether they have
// signed in yet) and hands back their handle, which the server resolves to
// the Principal a grant stores.
//
// Given `suggested` people (who signed in and opened the org and hold no role
// in it), it lists them before anything is typed, tagged "no role". While
// typing, the server's matches come first (a suggested one tagged), then the
// suggested people that match only here. Every row shows the linked accounts.
//
// Given `byHandle`, no one is searched for: what is typed is offered as a
// handle, which the server checks when it is saved. For someone who may name
// a person and may not list the org's people.
//
// Given `groups` (an approver list can name one), the groups whose name
// matches come before the people.
import { For, Show, createSignal, onCleanup } from "solid-js";
import { searchPrincipals, type PrincipalMatch } from "../api/client";
import { pickerHits, type SuggestedPerson } from "../identities";
import { Input } from "./Field";
import Icon from "./Icon";
import Pill from "./Pill";

export default function PrincipalSearch(props: {
  org: string;
  /** Called with the picked person's handle. */
  onPick: (handle: string) => void;
  placeholder?: string;
  /** People to offer first, newest first. */
  suggested?: SuggestedPerson[];
  /** Groups to offer while typing, matched by name. `note` says what each
   *  is. */
  groups?: { id: string; name: string; note: string }[];
  /** Offer what is typed as a person's handle; search for no one. */
  byHandle?: boolean;
  /** Called with the picked group's id. */
  onPickGroup?: (id: string) => void;
  /** Called when something is typed. */
  onTyping?: () => void;
  /** What is being asked for besides the people, in words: "No match" waits
   *  until it is answered. */
  asking?: string | null;
}) {
  const [q, setQ] = createSignal("");
  const [hits, setHits] = createSignal<PrincipalMatch[]>([]);
  const [error, setError] = createSignal<string | null>(null);
  const [searching, setSearching] = createSignal(false);
  let timer: ReturnType<typeof setTimeout> | undefined;
  let seq = 0;
  onCleanup(() => clearTimeout(timer));

  const onInput = (value: string) => {
    setQ(value);
    if (props.byHandle) return;
    props.onTyping?.();
    clearTimeout(timer);
    // Debounced, and only the latest answer lands: a slow early response must
    // not overwrite the list for what was typed after it.
    const mine = ++seq;
    setSearching(true);
    timer = setTimeout(async () => {
      try {
        const found = await searchPrincipals(props.org, value);
        if (mine === seq) {
          setHits(found);
          setError(null);
        }
      } catch (e) {
        if (mine === seq) setError(e instanceof Error ? e.message : "search failed");
      } finally {
        if (mine === seq) setSearching(false);
      }
    }, 180);
  };

  const listed = () => pickerHits(q(), props.suggested ?? [], q().trim() ? hits() : []);
  const groupHits = () => {
    const typed = q().trim().toLowerCase();
    return typed ? (props.groups ?? []).filter((g) => g.name.toLowerCase().includes(typed)) : [];
  };
  const typedHandle = () => (props.byHandle && q().trim()) || null;
  const any = () => typedHandle() !== null || listed().length + groupHits().length > 0;

  const clear = () => {
    setQ("");
    setHits([]);
  };
  const pick = (handle: string) => {
    props.onPick(handle);
    clear();
  };

  return (
    <div class="ps">
      <Input
        value={q()}
        onValue={onInput}
        placeholder={props.placeholder ?? "find a user — name, login or email"}
        aria-label={props.groups ? "Find a person or a group" : "Find a user"}
      />
      <Show when={error()}>
        <p class="error">{error()}</p>
      </Show>
      <Show when={!q().trim() && listed().length > 0}>
        <p class="fieldnote">Signed in and opened {props.org}, no role yet:</p>
      </Show>
      <Show when={q().trim() && props.asking}>
        <p class="fieldnote" role="status">
          <span class="btn-spin" aria-hidden="true" /> {props.asking}
        </p>
      </Show>
      <Show when={q().trim() && !any() && !error() && !searching() && !props.asking}>
        <p class="fieldnote">
          No match. A user exists once they have signed in, or once their forge account has
          been imported from a repository.
        </p>
      </Show>
      <Show when={any()}>
        <ul class="ps-list">
          <For each={groupHits()}>
            {(g) => (
              <li>
                <button
                  type="button"
                  class="ps-hit"
                  onClick={() => {
                    props.onPickGroup?.(g.id);
                    clear();
                  }}
                >
                  <Icon icon="users" size={13} />
                  <span class="ps-name">{g.name}</span>
                  <span class="subtle">{g.note}</span>
                </button>
              </li>
            )}
          </For>
          <Show when={typedHandle()}>
            {(handle) => (
              <li>
                <button type="button" class="ps-hit" onClick={() => pick(handle())}>
                  <Icon icon="user" size={13} />
                  <span class="ps-id mono">{handle()}</span>
                  <span class="subtle">a person's full handle</span>
                </button>
              </li>
            )}
          </Show>
          <For each={listed()}>
            {(h) => (
              <li>
                <button type="button" class="ps-hit" onClick={() => pick(h.handle)}>
                  <span class="ps-name">{h.display_name || h.handle}</span>
                  <span class="ps-id mono">{h.handle}</span>
                  <For each={h.identities}>
                    {(i) => (
                      <Pill tone="plain" look="dotted">
                        {i.provider}:{i.handle}
                      </Pill>
                    )}
                  </For>
                  <Show when={!h.claimed}>
                    <Pill tone="muted" look="dotted">not signed in yet</Pill>
                  </Show>
                  <Show when={h.suggested}>
                    <Pill tone="muted" look="dotted">no role</Pill>
                  </Show>
                </button>
              </li>
            )}
          </For>
        </ul>
      </Show>
    </div>
  );
}
