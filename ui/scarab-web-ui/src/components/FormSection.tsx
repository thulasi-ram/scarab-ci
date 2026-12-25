// A titled part of a long form on a page: the title at the left, its fields
// beside it, as a dialog's ModalSection lays them out. No numbers: the parts
// have no order.
import { Show, type JSX } from "solid-js";

export default function FormSection(props: { title: string; note?: string; children: JSX.Element }) {
  return (
    <section class="fsec">
      <h2 class="fsec-h">{props.title}</h2>
      <div class="fsec-b">
        <Show when={props.note}>
          <p class="fieldnote">{props.note}</p>
        </Show>
        {props.children}
      </div>
    </section>
  );
}
