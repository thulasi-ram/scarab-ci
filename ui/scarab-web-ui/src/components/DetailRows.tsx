// Facts and settings as rows: the name at the left, its value beside it, the
// action at the right. The settings pages list what they show this way, so a
// value sits next to its name at any width.
//
//   <DetailRows>
//     <DetailRow label="Approvers" note="All required" action={<EditLink … />}>
//       <span class="mono">ops-lead</span>
//     </DetailRow>
//   </DetailRows>
//
// A row the viewer cannot change is `locked`: greyed, with the reason at the
// right in place of an action ("Org admins only", "Set by Helm"). When the
// same reason covers every row, lock the rows and put it once in the panel's
// heading.
//
// Rows that are the items of a list (connections, policies) sit each in a
// `DetailItem`, with what opens under the row, and the `DetailRows` names the
// list.
import { Show, type JSX } from "solid-js";

export function DetailRows(props: {
  /** The name of the list its `DetailItem`s make. */
  list?: string;
  children: JSX.Element;
}) {
  return (
    <div class="drows" role={props.list ? "list" : undefined} aria-label={props.list}>
      {props.children}
    </div>
  );
}

/** One item of a list: its row, and the form or result under it. */
export function DetailItem(props: { children: JSX.Element }) {
  return (
    <div class="drow-item" role="listitem">
      {props.children}
    </div>
  );
}

export function DetailRow(props: {
  label: JSX.Element;
  /** A quiet line under the value. */
  note?: JSX.Element;
  /** Buttons at the right. It stays usable on a locked row. */
  action?: JSX.Element;
  locked?: boolean;
  /** Why the row is locked; shown at the right when there is no `action`. */
  why?: string;
  children?: JSX.Element;
}) {
  return (
    <div class="drow" classList={{ locked: !!props.locked }}>
      <div class="drow-k">{props.label}</div>
      <div class="drow-v">
        {props.children}
        <Show when={props.note}>
          <div class="drow-n">{props.note}</div>
        </Show>
      </div>
      <Show
        when={props.action}
        fallback={
          <Show when={props.locked && props.why}>
            <div class="drow-a drow-why">{props.why}</div>
          </Show>
        }
      >
        <div class="drow-a">{props.action}</div>
      </Show>
    </div>
  );
}

/** The quiet action of a row: Edit, Close, Remove. */
export function RowAction(props: {
  onClick: () => void;
  "aria-label"?: string;
  disabled?: boolean;
  children: JSX.Element;
}) {
  return (
    <button
      type="button"
      class="row-act"
      aria-label={props["aria-label"]}
      disabled={props.disabled}
      onClick={props.onClick}
    >
      {props.children}
    </button>
  );
}
