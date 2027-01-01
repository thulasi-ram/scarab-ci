// A person in a table cell. Members, the removed people and a repository's
// Access use it.
import { Show } from "solid-js";
import { A } from "@solidjs/router";
import Chips from "./Chips";

const NOT_SIGNED_IN = [
  {
    label: "not signed in yet",
    tone: "muted" as const,
    title: "Imported from the forge; becomes theirs when they sign in with that forge account",
  },
];

/** A person in a table cell: their name (a link to `href` when given), the
 *  handle people type, and "not signed in yet" for a user a forge
 *  re-sync created. */
export default function PersonCell(props: { display: string; handle: string; pending: boolean; href?: string }) {
  return (
    <>
      <span class="person-line">
        <Show when={props.href} fallback={<span class="person-name">{props.display}</span>}>
          {(href) => (
            <A class="person-name oenv-link" href={href()}>
              {props.display}
            </A>
          )}
        </Show>
        <Show when={props.pending}>
          <Chips chips={NOT_SIGNED_IN} />
        </Show>
      </span>
      <span class="person-id mono">{props.handle}</span>
    </>
  );
}
