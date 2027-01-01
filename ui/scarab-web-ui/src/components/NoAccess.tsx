// The panel a page shows instead of its content when the signed-in person may
// not read it: what is missing, whom to ask, and the handle to send them.
import { Show } from "solid-js";
import { noAccessText, type Refused } from "../no-access";
import { me } from "../session";
import CopyButton from "./CopyButton";

export default function NoAccess(props: { refused: Refused }) {
  const said = () => noAccessText(props.refused, me());
  return (
    <div class="panel no-access" role="status">
      <h2 class="no-access-title">{said().title}</h2>
      <p>{said().text}</p>
      <Show when={said().handle}>
        {(handle) => (
          <p class="no-access-handle">
            <span class="mono">{handle()}</span>
            <CopyButton text={handle()} label="Copy" aria-label="Copy your handle" />
          </p>
        )}
      </Show>
    </div>
  );
}
