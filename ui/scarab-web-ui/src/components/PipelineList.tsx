// The pipelines of a repository on the Run pipeline page: a search box, the
// ones the viewer ran last, then every pipeline under its category
// (pipeline-list.ts). Each row shows its last runs as bars and how long ago
// it ran.
//
// Keys: `/` goes to the search box from anywhere on the page; Enter there
// picks the first match and Down goes to the rows; Up and Down move through
// the rows and headings, and Enter picks one.
import { createEffect, createMemo, createSignal, For, on, onCleanup, onMount, Show } from "solid-js";
import type { CatalogEntry, PipelineRecentRuns } from "../api/client";
import {
  groupOfPicked,
  pipelineGroups,
  readClosed,
  rowAge,
  lastRunText,
  unreadableFound,
  writeClosed,
  type Picked,
  type PipelineRow,
} from "../pipeline-list";
import Icon from "./Icon";
import RunBars from "./RunBars";

export default function PipelineList(props: {
  /** `org/repo`: which repository's closed categories to remember. */
  repo: string;
  rows: PipelineRow[];
  unreadable: CatalogEntry[];
  recent: PipelineRecentRuns | null;
  picked: Picked | null;
  onPick: (p: Picked) => void;
}) {
  const [query, setQuery] = createSignal("");
  const [closed, setClosed] = createSignal<string[]>([]);
  createEffect(on(() => props.repo, (repo) => setClosed(readClosed(repo))));

  const searching = () => query().trim() !== "";
  const groups = createMemo(() => pipelineGroups(props.rows, props.recent, query()));
  const pickedGroup = createMemo(() => groupOfPicked(groups(), props.picked));
  const unreadable = () => unreadableFound(props.unreadable, query());
  const isClosed = (key: string) => closed().includes(key);

  const toggle = (key: string) => {
    const next = isClosed(key) ? closed().filter((k) => k !== key) : [...closed(), key];
    setClosed(next);
    writeClosed(props.repo, next);
  };

  let search!: HTMLInputElement;
  let list!: HTMLDivElement;
  const stops = () => [...list.querySelectorAll<HTMLButtonElement>("button")];

  const onSearchKey = (e: KeyboardEvent) => {
    if (e.key === "Enter") {
      e.preventDefault();
      const first = searching() ? groups()[0]?.rows[0] : undefined;
      if (first) props.onPick({ name: first.entry.name, group: "found" });
    } else if (e.key === "ArrowDown") {
      e.preventDefault();
      stops()[0]?.focus();
    } else if (e.key === "Escape" && query()) {
      e.preventDefault();
      setQuery("");
    }
  };
  const onListKey = (e: KeyboardEvent) => {
    if (e.key !== "ArrowDown" && e.key !== "ArrowUp") return;
    const all = stops();
    const i = all.indexOf(document.activeElement as HTMLButtonElement);
    if (i < 0) return;
    e.preventDefault();
    if (e.key === "ArrowUp" && i === 0) search.focus();
    else all[i + (e.key === "ArrowDown" ? 1 : -1)]?.focus();
  };

  onMount(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "/" || e.metaKey || e.ctrlKey || e.altKey || e.defaultPrevented) return;
      const t = e.target instanceof Element ? e.target : null;
      if (t?.closest("input, textarea, select, [contenteditable], .dlg, .cmdk")) return;
      e.preventDefault();
      search.focus();
      search.select();
    };
    document.addEventListener("keydown", onKey);
    onCleanup(() => document.removeEventListener("keydown", onKey));
  });

  const Row = (p: { row: PipelineRow; group: string; first: boolean }) => {
    const name = () => p.row.entry.name;
    const on = () => props.picked?.name === name() && pickedGroup() === p.group;
    return (
      <button
        type="button"
        class="rp-row"
        classList={{ on: on(), hi: searching() && p.first }}
        aria-pressed={on()}
        aria-label={name()}
        title={[p.row.entry.run_name, lastRunText(p.row)].filter(Boolean).join(": ")}
        onClick={() => props.onPick({ name: name(), group: p.group })}
      >
        <span class="rp-row-name">{name()}</span>
        <RunBars runs={p.row.runs} max={10} />
        <span class="rp-row-age">{rowAge(p.row)}</span>
      </button>
    );
  };

  return (
    <section class="rp-list" aria-label="Pipelines">
      <label class="rp-search">
        <Icon icon="search" size={15} />
        <input
          ref={search}
          aria-label="Find a pipeline"
          aria-keyshortcuts="/"
          placeholder="Find a pipeline"
          autocomplete="off"
          spellcheck={false}
          value={query()}
          onInput={(e) => setQuery(e.currentTarget.value)}
          onKeyDown={onSearchKey}
        />
        <span class="rp-key" aria-hidden="true">/</span>
      </label>
      <div class="rp-scroll" ref={list} onKeyDown={onListKey}>
        <For each={groups()}>
          {(g) => (
            <Show
              when={g.rows.length > 0 || g.key !== "found"}
              fallback={<p class="rp-none" role="status">No pipeline matches “{query().trim()}”.</p>}
            >
              <div class="rp-group" role="group" aria-label={g.title}>
                <Show
                  when={g.closes}
                  fallback={
                    <h2 class="rp-group-h" role={g.key === "found" ? "status" : undefined}>
                      {g.title} <Show when={g.key !== "found"}><span class="rp-n">{g.rows.length}</span></Show>
                    </h2>
                  }
                >
                  <h2 class="rp-group-h closes">
                    <button type="button" aria-expanded={!isClosed(g.key)} onClick={() => toggle(g.key)}>
                      <Icon icon={isClosed(g.key) ? "chevron-right" : "chevron-down"} size={13} />
                      {g.title} <span class="rp-n">{g.rows.length}</span>
                    </button>
                  </h2>
                </Show>
                <Show when={!g.closes || !isClosed(g.key)}>
                  <For each={g.rows}>{(r, i) => <Row row={r} group={g.key} first={i() === 0} />}</For>
                </Show>
              </div>
            </Show>
          )}
        </For>
        <Show when={unreadable().length > 0}>
          <div class="rp-group" role="group" aria-label="Cannot be read">
            <h2 class="rp-group-h">
              Cannot be read <span class="rp-n">{unreadable().length}</span>
            </h2>
            <For each={unreadable()}>
              {(e) => (
                <div class="rp-bad">
                  {e.name}
                  <p class="error">{e.error}</p>
                </div>
              )}
            </For>
          </div>
        </Show>
      </div>
    </section>
  );
}
