// The last panel of a manage page: the one action that cannot be undone
// (Remove connection, Uninstall plugin), what goes with it, and the button
// that opens its confirm.
import type { JSX } from "solid-js";
import { DetailRow, DetailRows } from "./DetailRows";

export default function DangerPanel(props: {
  label: string;
  /** The button's text, the same as the confirm's. */
  action: string;
  onAction: () => void;
  /** What is lost. */
  children: JSX.Element;
}) {
  return (
    <div class="panel env-danger">
      <DetailRows>
        <DetailRow
          label={props.label}
          action={
            <button type="button" class="btn btn-danger btn-sm" onClick={() => props.onAction()}>
              {props.action}
            </button>
          }
        >
          {props.children}
        </DetailRow>
      </DetailRows>
    </div>
  );
}
