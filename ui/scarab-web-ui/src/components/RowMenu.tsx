// A menu behind one button: the less used actions of a row or a page. The
// button is ⋯ in a row and a word ("More") beside a page title.
//
// Enter or Space opens it on its first item, the arrow keys, Home and End move
// between the items that can be picked, and Escape closes it and returns focus
// to the button. An item that cannot be used stays in the menu, greyed, and
// says why under its label.
import { For, Show, createSignal, onCleanup, onMount } from "solid-js";
import Icon from "./Icon";

export type RowMenuItem = {
  label: string;
  icon: string;
  run: () => void;
  /** A line under the label: what the action does. */
  note?: string;
  /** Why the item cannot be used; shown in place of `note`. */
  off?: string;
  danger?: boolean;
  /** A rule above the item. */
  rule?: boolean;
};

export default function RowMenu(props: {
  /** What the menu is for, for assistive technology ("Actions for web"). */
  label: string;
  items: RowMenuItem[];
  /** The button's text; ⋯ without one. */
  text?: string;
}) {
  const [open, setOpen] = createSignal(false);
  let button: HTMLButtonElement | undefined;
  let menu: HTMLDivElement | undefined;
  const items = () =>
    Array.from(menu?.querySelectorAll<HTMLButtonElement>("[role=menuitem]") ?? []).filter((b) => !b.disabled);
  const close = (refocus = true) => {
    setOpen(false);
    if (refocus) button?.focus();
  };
  onMount(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape" && open()) close();
    };
    document.addEventListener("keydown", onKey);
    onCleanup(() => document.removeEventListener("keydown", onKey));
  });
  const onMenuKey = (e: KeyboardEvent) => {
    const rows = items();
    const i = rows.indexOf(document.activeElement as HTMLButtonElement);
    const next =
      e.key === "ArrowDown"
        ? (i + 1) % rows.length
        : e.key === "ArrowUp"
          ? (i - 1 + rows.length) % rows.length
          : e.key === "Home"
            ? 0
            : e.key === "End"
              ? rows.length - 1
              : null;
    if (next == null) return;
    e.preventDefault();
    rows[next]?.focus();
  };
  return (
    <span class="rmenu row-menu">
      <button
        type="button"
        class={props.text ? "btn btn-ghost btn-sm" : "btn btn-ghost btn-xs rmenu-btn"}
        ref={button}
        aria-haspopup="menu"
        aria-expanded={open()}
        aria-label={props.label}
        title={props.text ? undefined : props.label}
        onClick={() => {
          if (open()) return close(false);
          setOpen(true);
          queueMicrotask(() => items()[0]?.focus());
        }}
      >
        <Show when={props.text} fallback="⋯">
          {props.text} <Icon icon="chevron-down" size={13} />
        </Show>
      </button>
      <Show when={open()}>
        <div class="vdrop-backdrop" aria-hidden="true" onClick={() => close(false)} />
        <div
          class="rmenu-pop row-menu-pop"
          classList={{ wide: props.items.some((it) => it.note || it.off) }}
          role="menu"
          aria-label={props.label}
          ref={menu}
          onKeyDown={onMenuKey}
          onFocusOut={(e) => {
            // Tab out of the menu closes it.
            const to = e.relatedTarget as Node | null;
            if (to && !menu?.contains(to) && to !== button) close(false);
          }}
        >
          <For each={props.items}>
            {(it) => (
              <>
                <Show when={it.rule}>
                  <hr class="row-menu-rule" />
                </Show>
                <button
                  type="button"
                  role="menuitem"
                  class="rmenu-item"
                  classList={{ "is-danger": !!it.danger && !it.off }}
                  disabled={!!it.off}
                  onClick={() => {
                    // Focus goes back to the button first, so a dialog the
                    // action opens returns it there.
                    close();
                    it.run();
                  }}
                >
                  <Icon icon={it.icon} size={14} class="rmenu-ico" />
                  <span class="rmenu-lbl">{it.label}</span>
                  <Show when={it.off ?? it.note}>
                    <small>{it.off ?? it.note}</small>
                  </Show>
                </button>
              </>
            )}
          </For>
        </div>
      </Show>
    </span>
  );
}
