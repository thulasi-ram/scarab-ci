// The main action of a settings section, drawn beside the page title by the
// section's own component: the button and the dialog it opens stay in one
// place, and the list under the title needs no heading of its own to hold it.
//
// `PageActionSlot` is the place in the page's heading; a `PageAction` anywhere
// under the same `PageActions` shows there. Outside one (a repository's
// Settings, which has no page title) it shows where it is written.
import { createContext, createSignal, Show, useContext, type Accessor, type JSX } from "solid-js";
import { Portal } from "solid-js/web";

type Slot = { el: Accessor<HTMLElement | undefined>; setEl: (el: HTMLElement) => void };
const SlotContext = createContext<Slot>();

export function PageActions(props: { children: JSX.Element }) {
  const [el, setEl] = createSignal<HTMLElement>();
  return <SlotContext.Provider value={{ el, setEl }}>{props.children}</SlotContext.Provider>;
}

export function PageActionSlot() {
  const slot = useContext(SlotContext);
  return <div class="page-actions" ref={(el) => slot?.setEl(el)} />;
}

export default function PageAction(props: { children: JSX.Element }) {
  const slot = useContext(SlotContext);
  return (
    <Show when={slot} fallback={<div class="page-actions inline">{props.children}</div>}>
      {(s) => (
        <Show when={s().el()}>
          {(el) => (
            <Portal mount={el()} ref={(box) => box.classList.add("page-action")}>
              {props.children}
            </Portal>
          )}
        </Show>
      )}
    </Show>
  );
}
