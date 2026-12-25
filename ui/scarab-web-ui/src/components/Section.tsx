// A panel of a manage page: a heading with an optional line or tag at its
// right, then the panel's body.
import { Show, type JSX } from "solid-js";

export function Section(props: {
  title: JSX.Element;
  aside?: JSX.Element;
  foot?: JSX.Element;
  /** Marks a panel whose action cannot be undone. */
  danger?: boolean;
  children: JSX.Element;
}) {
  return (
    <div class="panel" classList={{ "env-danger": !!props.danger }}>
      <div class="panel-h">
        <span>{props.title}</span>
        <Show when={props.aside}>{props.aside}</Show>
      </div>
      {props.children}
      <Show when={props.foot}>
        <div class="panel-foot">{props.foot}</div>
      </Show>
    </div>
  );
}
