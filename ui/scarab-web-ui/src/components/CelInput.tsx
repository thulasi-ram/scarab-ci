// A rule's condition: a monospace textarea with field-name completion from
// the checkpoint's input schema. Tab or Enter takes the highlighted name, the
// arrows move it, Escape closes the list; a click takes one too.
import { createMemo, createSignal, For, Show, type JSX } from "solid-js";
import { applyCompletion, completionsAt, type CheckpointSchema, type Completion } from "../policy-editor";

export default function CelInput(props: {
  id: string;
  value: string;
  onValue: (v: string) => void;
  schema: CheckpointSchema | undefined;
  invalid: boolean;
}) {
  let ta: HTMLTextAreaElement | undefined;
  const [cursor, setCursor] = createSignal<number | null>(null);
  const [active, setActive] = createSignal(0);
  const [closed, setClosed] = createSignal(false);
  const found = createMemo(() => {
    const c = cursor();
    if (!props.schema || c === null || closed()) return { from: 0, items: [] as Completion[] };
    return completionsAt(props.schema, props.value, c);
  });
  const items = () => found().items.slice(0, 8);
  const track = () => {
    setCursor(ta?.selectionStart ?? null);
    setActive(0);
  };
  const pick = (c: Completion) => {
    const at = cursor();
    if (at === null) return;
    const [text, next] = applyCompletion(props.value, found().from, at, c.label);
    props.onValue(text);
    queueMicrotask(() => {
      ta?.focus();
      ta?.setSelectionRange(next, next);
      setCursor(next);
    });
  };
  const onKey: JSX.EventHandler<HTMLTextAreaElement, KeyboardEvent> = (e) => {
    const list = items();
    if (list.length === 0) return;
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      setActive((a) => (a + (e.key === "ArrowDown" ? 1 : list.length - 1)) % list.length);
    } else if (e.key === "Tab" || e.key === "Enter") {
      e.preventDefault();
      pick(list[active()]!);
    } else if (e.key === "Escape") {
      setClosed(true);
    }
  };
  return (
    <div class="cel-input">
      <div class={`f-ctl f-area${props.invalid ? " is-err" : ""}`}>
        <textarea
          ref={ta}
          id={props.id}
          class="f-inp mono"
          rows={3}
          spellcheck={false}
          value={props.value}
          placeholder="steps.exists(s, s.deploy)"
          aria-invalid={props.invalid || undefined}
          aria-autocomplete="list"
          onInput={(e) => {
            setClosed(false);
            props.onValue(e.currentTarget.value);
            track();
          }}
          onKeyDown={onKey}
          onKeyUp={(e) => {
            if (e.key.startsWith("Arrow") && items().length > 0 && (e.key === "ArrowDown" || e.key === "ArrowUp")) return;
            if (e.key !== "Escape") track();
          }}
          onClick={track}
          onBlur={() => setCursor(null)}
        />
      </div>
      <Show when={items().length > 0}>
        <ul class="cel-complete" role="listbox" aria-label="Field names">
          <For each={items()}>
            {(c, i) => (
              <li
                role="option"
                aria-selected={i() === active()}
                classList={{ on: i() === active() }}
                // Taken on mousedown, before the textarea's blur clears the list.
                onMouseDown={(e) => {
                  e.preventDefault();
                  pick(c);
                }}
              >
                <span class="mono">{c.label}</span>
                <span class="subtle mono">{c.detail}</span>
                <Show when={c.optional}>
                  <span class="cel-opt" title="It may be absent: test it with has() first">
                    optional
                  </span>
                </Show>
                <Show when={c.doc}>
                  <span class="cel-doc">{c.doc}</span>
                </Show>
              </li>
            )}
          </For>
        </ul>
      </Show>
    </div>
  );
}
