// Where a run starts: a button that names the branch, tag or commit, and a
// list under it. The default branch comes first, then the viewer's own; a few
// rows show, and typing finds the rest (ref-picker.ts). A pasted commit is
// offered with what it costs. The focus stays in the box while the arrows
// move through the rows; Escape, a pick or leaving the list closes it.
import { createEffect, createMemo, createSignal, createUniqueId, For, on, onCleanup, Show } from "solid-js";
import type { ForgeRef } from "../api/client";
import { refRows, refShown, typedCommit, type OwnRef, type RefKind } from "../ref-picker";
import Icon from "./Icon";

/** The repository's branches and tags, or why they could not be listed. */
export type Listed = { refs: ForgeRef[]; defaultBranch: string | null; error?: string };

const ICON = { branch: "git-branch", tag: "tag", commit: "git-commit-horizontal" } as const;

export default function RefPicker(props: {
  /** The ref picked: a name, a full ref, a commit or `HEAD`. */
  value: string;
  /** Undefined while it loads. */
  listed: Listed | undefined;
  own: OwnRef[];
  onPick: (ref: string) => void;
}) {
  const listId = createUniqueId();
  const optId = (i: number) => `${listId}-${i}`;
  const [open, setOpen] = createSignal(false);
  const [query, setQuery] = createSignal("");
  const [kind, setKind] = createSignal<RefKind>("branch");
  const [hi, setHi] = createSignal(0);
  let box!: HTMLDivElement;
  let trigger!: HTMLButtonElement;
  let input: HTMLInputElement | undefined;

  // The picked ref's kind, from the list when its name alone does not say.
  const shown = () => {
    const s = refShown(props.value);
    const named = props.listed?.refs.filter((r) => r.name === props.value) ?? [];
    return named.length === 1 && named[0]!.kind === "tag" ? { ...s, kind: "tag" as const } : s;
  };
  const count = (k: RefKind) => props.listed?.refs.filter((r) => r.kind === k).length ?? 0;
  const found = createMemo(() =>
    refRows({
      kind: kind(),
      query: query(),
      refs: props.listed?.refs ?? [],
      defaultBranch: props.listed?.defaultBranch ?? null,
      own: props.own,
    }),
  );
  const commit = () => typedCommit(query());

  type Option = { value: string; text: string; note: string; commit?: boolean };
  const options = createMemo((): Option[] => {
    const rows = found().rows.map((r) => ({ value: r.value, text: r.name, note: r.note }));
    const sha = commit();
    if (sha) return [...rows, { value: sha, text: `Use commit ${sha.slice(0, 7)}`, note: "", commit: true }];
    const typed = query().trim();
    // The list may be older than the branch, and holds no ref such as
    // `refs/pull/7/head`: a name that is not in it is taken as it is typed.
    if (typed && !rows.some((r) => r.text === typed)) rows.push({ value: typed, text: `Use “${typed}”`, note: "" });
    return rows;
  });
  const isPicked = (o: Option) =>
    o.value === props.value || (kind() === "branch" && props.value === `refs/heads/${o.value}`);

  const show = () => {
    const k = shown().kind;
    setKind(k === "tag" ? "tag" : "branch");
    setQuery("");
    setHi(0);
    setOpen(true);
    input?.focus();
  };
  const close = (refocus: boolean) => {
    if (!open()) return;
    setOpen(false);
    if (refocus) trigger.focus();
  };
  const pick = (o: Option | undefined) => {
    if (!o) return;
    close(true);
    if (o.value !== props.value) props.onPick(o.value);
  };
  const onKey = (e: KeyboardEvent) => {
    const last = options().length - 1;
    if (e.key === "ArrowDown") setHi((h) => Math.min(h + 1, last));
    else if (e.key === "ArrowUp") setHi((h) => Math.max(h - 1, 0));
    else if (e.key === "Enter" && !e.metaKey && !e.ctrlKey) pick(options()[hi()]);
    else return;
    e.preventDefault();
  };

  // While open: a press outside closes it, and so does focus going elsewhere.
  createEffect(
    on(open, (isOpen) => {
      if (!isOpen) return;
      const onDown = (e: PointerEvent) => {
        if (!box.contains(e.target as Node)) close(false);
      };
      document.addEventListener("pointerdown", onDown, true);
      onCleanup(() => document.removeEventListener("pointerdown", onDown, true));
    }),
  );

  const nothing = () => {
    if (found().rows.length > 0 || commit()) return null;
    const typed = query().trim();
    const what = kind() === "branch" ? "branch" : "tag";
    return typed ? `No ${what} matches “${typed}”.` : `This repository has no ${what === "branch" ? "branches" : "tags"}.`;
  };

  return (
    <div
      class="rp-ref"
      ref={box}
      onFocusOut={(e) => {
        const to = e.relatedTarget;
        if (to instanceof Node && !box.contains(to)) close(false);
      }}
      onKeyDown={(e) => {
        if (e.key !== "Escape" || !open()) return;
        e.preventDefault();
        close(true);
      }}
    >
      <button
        ref={trigger}
        type="button"
        class="btn btn-ghost rp-ref-btn"
        aria-haspopup="dialog"
        aria-expanded={open()}
        aria-label={`Start from ${shown().kind} ${shown().text}`}
        onClick={() => (open() ? close(false) : show())}
      >
        <Icon icon={ICON[shown().kind]} size={14} />
        <span class="rp-ref-name" classList={{ mono: props.value !== "HEAD" }}>
          {shown().text}
        </span>
        <Icon icon="chevron-down" size={13} />
      </button>
      <Show when={open()}>
        <div
          class="rp-pop"
          role="dialog"
          aria-label="Start from"
          // On a phone the button can be at the foot of the window.
          ref={(el) => requestAnimationFrame(() => el.scrollIntoView({ block: "nearest" }))}
        >
          <label class="rp-search">
            <Icon icon="search" size={15} />
            <input
              ref={(el) => {
                input = el;
                queueMicrotask(() => el.focus());
              }}
              role="combobox"
              aria-label="Find a branch or tag, or paste a commit"
              aria-autocomplete="list"
              aria-expanded="true"
              aria-controls={listId}
              aria-activedescendant={options().length > 0 ? optId(hi()) : undefined}
              placeholder="Branch, tag or commit"
              autocomplete="off"
              autocapitalize="off"
              spellcheck={false}
              value={query()}
              onInput={(e) => {
                setQuery(e.currentTarget.value);
                setHi(0);
              }}
              onKeyDown={onKey}
            />
          </label>
          <Show when={props.listed && !props.listed.error}>
            <div class="rp-tabs" role="tablist" aria-label="Branches or tags">
              <For each={["branch", "tag"] as const}>
                {(k) => (
                  <button
                    type="button"
                    role="tab"
                    aria-selected={kind() === k}
                    onClick={() => {
                      setKind(k);
                      setHi(0);
                    }}
                  >
                    {k === "branch" ? "Branches" : "Tags"} <span class="rp-n">{count(k)}</span>
                  </button>
                )}
              </For>
            </div>
          </Show>
          <Show when={props.listed?.error}>
            {(e) => (
              <p class="rp-pop-note error" role="alert">
                Could not list branches and tags: {e()}. Type a full name or a commit.
              </p>
            )}
          </Show>
          <Show when={!props.listed}>
            <p class="rp-pop-note" role="status">
              <span class="btn-spin" aria-hidden="true" /> Loading branches and tags…
            </p>
          </Show>
          <div class="rp-opts" id={listId} role="listbox" aria-label="Where the run starts">
            <For each={options()}>
              {(o, i) => (
                <div
                  id={optId(i())}
                  role="option"
                  aria-selected={isPicked(o)}
                  class="rp-opt"
                  classList={{ hi: i() === hi() }}
                  title={o.text}
                  // Keeps the focus in the box.
                  onMouseDown={(e) => e.preventDefault()}
                  onMouseMove={() => setHi(i())}
                  onClick={() => pick(o)}
                >
                  <span class="mono rp-ref-name">{o.text}</span>
                  <span class="rp-opt-note">{o.note}</span>
                  <Show when={isPicked(o)}>
                    <Icon icon="check" size={14} />
                  </Show>
                </div>
              )}
            </For>
          </div>
          <Show when={commit()}>
            <p class="rp-pop-note">A run started at a commit gets no secrets and no cloud identities.</p>
          </Show>
          <Show when={props.listed && !props.listed.error}>
            <Show when={nothing()}>{(n) => <p class="rp-pop-note" role="status">{n()}</p>}</Show>
            <Show when={found().more > 0}>
              <p class="rp-pop-note">
                {found().more} more. {query().trim() ? "Keep typing." : "Type to find one."}
              </p>
            </Show>
          </Show>
        </div>
      </Show>
    </div>
  );
}
