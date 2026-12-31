// The box a secret value is typed or pasted into, for a Field:
//
//   <Field label="Value" required>
//     <SecretInput value={value()} onValue={setValue} disabled={saving()} />
//   </Field>
//
// The value shows as dots. The eye shows it, and it hides again after 20
// seconds without typing, when the window loses focus, and when the box is
// disabled (its form is being sent). When focus moves on to another text box
// the value folds to one line with its size, the eye and Edit.
//
// It is a textarea with its text masked, not `type="password"`: a browser
// takes the line breaks out of a password box, so a pasted private key was
// saved broken. `oneLine` is for a token, which never holds one.
import { createEffect, createSignal, on, onCleanup, onMount, Show } from "solid-js";
import { useFieldAttrs } from "./Field";
import Icon from "./Icon";

/** How long a shown value stays shown with nothing typed. */
const SHOWN_MS = 20_000;
/** The tallest the box grows before it scrolls. */
const MAX_HEIGHT = 150;

export default function SecretInput(props: {
  value: string;
  onValue: (v: string) => void;
  placeholder?: string;
  autofocus?: boolean;
  disabled?: boolean;
  /** The value is one line: line breaks in it are left out. */
  oneLine?: boolean;
}) {
  const a = useFieldAttrs({});
  const [shown, setShown] = createSignal(false);
  const [editing, setEditing] = createSignal(true);
  const folded = () => !editing() && props.value !== "";
  let box!: HTMLDivElement;
  let area: HTMLTextAreaElement | undefined;

  let timer: ReturnType<typeof setTimeout> | undefined;
  const hide = () => {
    clearTimeout(timer);
    setShown(false);
  };
  const show = () => {
    clearTimeout(timer);
    timer = setTimeout(hide, SHOWN_MS);
    setShown(true);
  };
  onMount(() => {
    const left = () => document.hidden && hide();
    window.addEventListener("blur", hide);
    document.addEventListener("visibilitychange", left);
    onCleanup(() => {
      clearTimeout(timer);
      window.removeEventListener("blur", hide);
      document.removeEventListener("visibilitychange", left);
    });
  });
  createEffect(() => props.disabled && hide());

  // As tall as its text, up to MAX_HEIGHT.
  createEffect(
    on([() => props.value, shown, folded], () => {
      if (!area || folded()) return;
      area.style.height = "28px";
      area.style.height = `${Math.min(MAX_HEIGHT, Math.max(28, area.scrollHeight))}px`;
    }),
  );

  const typed = (el: HTMLTextAreaElement) => {
    if (props.oneLine && /[\r\n]/.test(el.value)) {
      const at = withoutBreaks(el.value.slice(0, el.selectionStart)).length;
      el.value = withoutBreaks(el.value);
      el.setSelectionRange(at, at);
    }
    if (shown()) show();
    setEditing(true);
    props.onValue(el.value);
  };
  const edit = () => {
    setEditing(true);
    area?.focus();
  };

  return (
    <div
      ref={box}
      onFocusOut={(e) => {
        if (foldsOn(e.relatedTarget, box)) setEditing(false);
      }}
    >
      <Show
        when={folded()}
        fallback={
          <div class={`f-ctl f-sec${a.invalid() ? " is-err" : ""}${props.disabled ? " is-dis" : ""}`}>
            <textarea
              ref={area}
              id={a.id()}
              class={`f-inp mono${shown() ? "" : " is-masked"}`}
              rows={1}
              value={props.value}
              placeholder={props.placeholder}
              disabled={props.disabled}
              autofocus={props.autofocus}
              spellcheck={false}
              autocomplete="off"
              autocapitalize="off"
              autocorrect="off"
              data-1p-ignore
              data-lpignore="true"
              // Writing assistants read a textarea, and send it to their servers.
              data-gramm="false"
              data-gramm_editor="false"
              data-enable-grammarly="false"
              data-lt-active="false"
              aria-describedby={a.describedBy()}
              aria-invalid={a.invalid() || undefined}
              onInput={(e) => typed(e.currentTarget)}
            />
            <Eye shown={shown()} disabled={props.disabled || props.value === ""} onToggle={() => (shown() ? hide() : show())} />
          </div>
        }
      >
        <div class="fp-done">
          <span class="fp-ic">
            <Icon icon="key-round" size={15} />
          </span>
          <span class="fp-tx">
            <span class="fp-nm f-sec-v">{shown() ? props.value : "••••••••"}</span>
            <span class="fp-sub">{secretSize(props.value)}</span>
          </span>
          <Eye shown={shown()} disabled={props.disabled} onToggle={() => (shown() ? hide() : show())} />
          <button type="button" class="btn btn-ghost btn-sm" aria-label="Edit value" disabled={props.disabled} onClick={edit}>
            Edit
          </button>
        </div>
      </Show>
      <Show when={!props.oneLine && endsInSpace(props.value)}>
        {(what) => (
          <p class="f-sec-warn">
            <Icon icon="alert-triangle" size={13} />
            <span>
              Ends with {what()}, which will be part of the value.{" "}
              <button type="button" class="f-sec-fix" disabled={props.disabled} onClick={() => props.onValue(props.value.trimEnd())}>
                Remove it
              </button>
            </span>
          </p>
        )}
      </Show>
    </div>
  );
}

/** The eye. Pressing it leaves the caret where it was in the box. */
function Eye(props: { shown: boolean; disabled?: boolean; onToggle: () => void }) {
  return (
    <button
      type="button"
      class="f-eye"
      aria-label="Show value"
      aria-pressed={props.shown}
      title={props.shown ? "Hide" : "Show"}
      disabled={props.disabled}
      onMouseDown={(e) => e.preventDefault()}
      onClick={() => props.onToggle()}
    >
      <Icon icon={props.shown ? "eye-off" : "eye"} size={15} />
    </button>
  );
}

const withoutBreaks = (v: string) => v.replace(/[\r\n]+/g, "");

/**
 * Whether focus going to `next` folds the box `box`: only another text box
 * does. Folding changes the height of the form, so a button or a checkbox
 * pressed below would move from under the pointer before the click.
 */
function foldsOn(next: EventTarget | null, box: HTMLElement): boolean {
  return (
    next instanceof HTMLElement &&
    !box.contains(next) &&
    next.matches("textarea, input:not([type=checkbox], [type=radio], [type=file], [type=button], [type=submit])")
  );
}

/** "28 characters", "1704 characters · 28 lines". A line break at the end
 *  starts no new line. */
export function secretSize(value: string): string {
  const n = [...value].length;
  const lines = value.replace(/\r?\n$/, "").split("\n").length;
  return `${n} character${n === 1 ? "" : "s"}${lines > 1 ? ` · ${lines} lines` : ""}`;
}

/** What a one-line value ends with that is probably not meant, or null. A
 *  value of several lines (a key file) ends with a line break as a rule. */
export function endsInSpace(value: string): string | null {
  const body = value.trimEnd();
  if (body === value || body === "" || body.includes("\n")) return null;
  return /[\r\n]/.test(value.slice(body.length)) ? "a line break" : "a space";
}
