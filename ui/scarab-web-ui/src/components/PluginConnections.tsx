// The Connections section of a plugin's page: one table per connection slot
// the manifest declares, one row per connection bound in it.
//
// A row shows the connection's name, its destination, whether its credential
// is set, the plugin's last call through it (a link to those calls in the
// broker journal below), how many open waits chose it, and, for each link
// slot set once per connection of this slot, the address that link opens
// under. Rebind, Suspend or Resume, and Remove sit at the row's end; below
// 640px the table folds into two-line rows and those actions move into one
// menu. Every form and confirmation is a dialog with its action at the
// bottom.
//
// Add and Rebind ask for a passkey every time, and so does setting a link
// to a URL other than its last one; Resume asks unless a step-up window is
// open. The API layer turns the server's refusal into that prompt. Suspend
// and Remove need none. Remove is refused while an open wait chose the
// connection: the dialog then lists those waits and offers Suspend instead.
import { createEffect, createResource, createSignal, For, on, onCleanup, onMount, Show, type JSX, type Resource } from "solid-js";
import { A, useLocation } from "@solidjs/router";
import {
  ConnectionChosenError,
  deletePluginLinkConnection,
  deletePluginSlotConnection,
  LinkChangedError,
  listPluginOpenWaits,
  putPluginLinkConnection,
  putPluginSlotConnection,
  resumePluginConnection,
  suspendPluginConnection,
  type PluginConnection,
  type PluginLink,
  type PluginOpenWait,
  type PluginSlotConnection,
} from "../api/client";
import {
  connectionBaseUrlError,
  credentialBadge,
  INSECURE_HTTP_WARNING,
  isInsecureHttp,
  passthroughBaseUrlError,
  ruleLabel,
  toConnectionBody,
  toLinkBody,
  type ConnectionForm,
} from "../plugins";
import {
  connectionLabel,
  connectionNameError,
  connectionNotice,
  DEFAULT_CONNECTION,
  hostChanged,
  initialBaseUrl,
  journalConnectionHref,
  linkCell,
  MAX_CONNECTIONS_PER_SLOT,
  perConnectionLinks,
  openWaitRunHref,
  removeRefusedLine,
  shortRunId,
  shownUrl,
  resumeWaitsLine,
  slotView,
  suspendWaitsLine,
  templateSetting,
  waitCount,
  waitsChoosing,
} from "../plugin-connections";
import { absTime, relTime } from "../fmt";
import BusyButton, { useAction } from "./BusyButton";
import { Field, Input, Textarea } from "./Field";
import Icon from "./Icon";
import Modal, { ModalMessage } from "./Modal";
import Pill from "./Pill";
import { confirmsName } from "../org-environments";

/** A resource's last value, or `undefined` while it has none or after it
 *  failed: Solid's `latest` (and the resource itself) throw a failed
 *  load's error into the reader, which the page would not catch. */
export function settled<T>(r: Resource<T | undefined>): T | undefined {
  if (r.error) return undefined;
  try {
    return r.latest;
  } catch {
    return undefined;
  }
}

/** Which dialog is open, and on which connection. */
type Dialog =
  | { kind: "add"; slot: string }
  | { kind: "rebind" | "suspend" | "resume" | "remove"; slot: string; name: string }
  | { kind: "link"; slot: string; name: string; link: string };

export default function PluginConnections(props: {
  org: string;
  installation: string;
  /** The installation's connection slots, read by the page. */
  connections: Resource<PluginConnection[] | undefined>;
  /** Read them again (after a change, or Try again). */
  onReload: () => void;
  /** The installation's link slots, read by the page; a per-connection
   *  link slot is a column of its connection slot's table. */
  links: Resource<PluginLink[] | undefined>;
  onLinksChanged: () => void;
}) {
  const location = useLocation();
  const [error, setError] = createSignal<string | null>(null);
  const [notice, setNotice] = createSignal<string | null>(null);
  // The row the last add or rebind saved, marked until the next change.
  const [marked, setMarked] = createSignal<string | null>(null);
  const [dialog, setDialog] = createSignal<Dialog | null>(null);

  // The open waits, to count them per connection and to name them when a
  // removal is refused. Read again with the connections.
  const [waitsEpoch, setWaitsEpoch] = createSignal(0);
  const [waits] = createResource(
    () => ({ org: props.org, name: props.installation, epoch: waitsEpoch() }),
    (k) => listPluginOpenWaits(k.org, k.name),
  );
  // The last list read stays while it is read again; `null` only when it
  // could not be read.
  const openWaits = () => (waits.error ? null : (settled(waits)?.waits ?? []));
  const waitsTruncated = () => !!settled(waits)?.truncated;

  const changed = (msg: string, at: { slot: string; name: string }, mark = false) => {
    setError(null);
    setNotice(msg);
    setMarked(mark ? `${at.slot}/${at.name}` : null);
    setRefocus(at);
    props.onReload();
    setWaitsEpoch((e) => e + 1);
  };
  // The last list read stays on screen while it is read again.
  const slots = () => settled(props.connections) ?? [];
  const slotOf = (slot: string) => slots().find((s) => s.slot === slot);
  const connectionOf = (slot: string, name: string) => slotOf(slot)?.connections.find((c) => c.name === name);
  const links = () => settled(props.links) ?? [];

  // A reload rebuilds the rows, so the button a dialog returned focus to is
  // gone: focus goes to the changed connection's row again (its Rebind, or
  // its ⋯ on a narrow screen), or to the slot's Add after a removal.
  const [refocus, setRefocus] = createSignal<{ slot: string; name: string } | null>(null);
  createEffect(
    on(
      () => [settled(props.connections), settled(props.links)] as const,
      () => {
        const r = refocus();
        if (!r || props.connections.loading) return;
        setRefocus(null);
        queueMicrotask(() => {
          const root = document.querySelector(`[data-slot="${CSS.escape(r.slot)}"]`);
          for (const sel of [`[aria-label="Rebind ${r.name}"]`, `[aria-label="Actions for ${r.name}"]`, ".pc-slot-h button"]) {
            const el = root?.querySelector<HTMLElement>(sel);
            if (el && el.offsetParent !== null) return el.focus();
          }
        });
      },
      { defer: true },
    ),
  );

  return (
    <div class="pc">
      <div role="status" aria-live="polite">
        <Show when={notice()}>
          <p class="notice-ok pc-notice">{notice()}</p>
        </Show>
      </div>
      <div role="alert">
        <Show when={error()}>
          <p class="error pc-notice">{error()}</p>
        </Show>
      </div>
      <Show
        when={!props.connections.error || props.connections.loading}
        fallback={
          <div class="plg-body">
            <p class="error">
              Could not load the connections: {props.connections.error instanceof Error ? props.connections.error.message : "the server did not answer"}.
            </p>
            <div>
              <BusyButton class="btn btn-ghost btn-sm" busy={props.connections.loading} busyLabel="Trying again…" onClick={props.onReload}>
                Try again
              </BusyButton>
            </div>
          </div>
        }
      >
        <Show
          when={settled(props.connections) !== undefined}
          fallback={
            <div class="plg-body" aria-busy="true">
              <span class="pc-skel" style={{ width: "40%" }} />
              <span class="pc-skel" style={{ width: "85%" }} />
              <span class="pc-skel" style={{ width: "70%" }} />
              <p class="empty">loading…</p>
            </div>
          }
        >
          <For each={slots()} fallback={<p class="empty plg-body">This plugin declares no connections.</p>}>
            {(s) => (
              <SlotBlock
                slot={s}
                links={perConnectionLinks(links(), s.slot)}
                waits={openWaits()}
                waitsTruncated={waitsTruncated()}
                marked={marked()}
                journalHref={(name) => journalConnectionHref(location.pathname, s.slot, name)}
                open={setDialog}
              />
            )}
          </For>
          <p class="subtle pc-foot">
            <small>
              <Icon icon="shield-check" size={12} /> The plugin never holds a credential: the broker adds it to the
              plugin's reads and sends them to that connection's destination only. A step picks a connection with{" "}
              <code>connections: {"{"} {slots()[0]?.slot ?? "slot"}: name {"}"}</code> under <code>invoke:</code>; a
              step that names none uses <span class="mono">{DEFAULT_CONNECTION}</span>.
            </small>
          </p>
        </Show>
      </Show>

      <Show when={dialog()} keyed>
        {(d) => {
          const close = () => setDialog(null);
          const s = slotOf(d.slot);
          if (!s) return null;
          const base = { org: props.org, installation: props.installation, slot: s, onClose: close };
          if (d.kind === "add") {
            return (
              <ConnectionDialog
                {...base}
                onSaved={(c) => {
                  close();
                  changed(connectionNotice.bound(s.slot, c.name, c.base_url), { slot: s.slot, name: c.name }, true);
                }}
              />
            );
          }
          if (d.kind === "link") {
            const l = links().find((x) => x.slot === d.link);
            const c = connectionOf(d.slot, d.name);
            if (!l || !c) return null;
            return (
              <LinkDialog
                org={props.org}
                installation={props.installation}
                link={l}
                connection={c}
                onClose={close}
                onSaved={(msg) => {
                  close();
                  setError(null);
                  setNotice(msg);
                  setMarked(null);
                  setRefocus({ slot: s.slot, name: c.name });
                  props.onLinksChanged();
                }}
                onStale={(msg) => {
                  close();
                  setNotice(null);
                  setError(msg);
                  props.onLinksChanged();
                }}
              />
            );
          }
          const c = connectionOf(d.slot, d.name);
          if (!c) return null;
          const chose = () => {
            const w = openWaits();
            return w ? waitsChoosing(w, s.slot, c.name) : null;
          };
          if (d.kind === "rebind") {
            return (
              <ConnectionDialog
                {...base}
                connection={c}
                onSaved={(saved) => {
                  close();
                  changed(connectionNotice.bound(s.slot, saved.name, saved.base_url), { slot: s.slot, name: saved.name }, true);
                }}
              />
            );
          }
          if (d.kind === "suspend") {
            return (
              <SuspendDialog
                {...base}
                connection={c}
                chose={chose()}
                onDone={() => {
                  close();
                  changed(connectionNotice.suspended(s.slot, c.name), { slot: s.slot, name: c.name });
                }}
              />
            );
          }
          if (d.kind === "resume") {
            return (
              <ResumeDialog
                {...base}
                connection={c}
                chose={chose()}
                onDone={() => {
                  close();
                  changed(connectionNotice.resumed(s.slot, c.name), { slot: s.slot, name: c.name });
                }}
              />
            );
          }
          return (
            <RemoveDialog
              {...base}
              connection={c}
              onDone={() => {
                close();
                changed(connectionNotice.removed(s.slot, c.name), { slot: s.slot, name: c.name });
              }}
              onSuspendInstead={() => setDialog({ kind: "suspend", slot: s.slot, name: c.name })}
              onWaitsRead={() => setWaitsEpoch((e) => e + 1)}
            />
          );
        }}
      </Show>
    </div>
  );
}

/** One slot: its header, what it may read, and its connections as a table
 *  (and, below 640px, as folded rows). */
function SlotBlock(props: {
  slot: PluginConnection;
  links: PluginLink[];
  waits: PluginOpenWait[] | null;
  /** The open waits listed are the first 100: counts are lower bounds. */
  waitsTruncated: boolean;
  marked: string | null;
  journalHref: (name: string) => string;
  open: (d: Dialog) => void;
}) {
  const s = () => props.slot;
  const v = () => slotView(s());
  const empty = () => s().connections.length === 0;
  const add = () => props.open({ kind: "add", slot: s().slot });
  const chose = (name: string) => (props.waits ? waitsChoosing(props.waits, s().slot, name).length : null);
  const capTitle = `A slot holds at most ${MAX_CONNECTIONS_PER_SLOT} connections.`;

  return (
    <section class="pc-slot" aria-label={`Connection slot ${s().slot}`} data-slot={s().slot}>
      <div class="pc-slot-h">
        <span class="mono pc-slot-name">{s().slot}</span>
        <span class="subtle">{v().summary}</span>
        <span class="pc-sp" />
        <Show when={s().multiple || empty()}>
          <button
            type="button"
            class={`btn btn-sm ${empty() ? "btn-primary" : "btn-ghost"}`}
            aria-disabled={v().canAdd ? undefined : "true"}
            title={v().full ? capTitle : undefined}
            onClick={() => v().canAdd && add()}
          >
            <Icon icon="plus" size={14} /> Add connection
          </button>
        </Show>
      </div>
      <div class="pc-slot-meta subtle">
        <Show
          when={!v().passthrough}
          fallback={<>step credential exchange requests only, as the manifest declares</>}
        >
          reads only <span class="mono">{s().read_rules.map(ruleLabel).join(", ")}</span>
        </Show>
      </div>
      <Show when={s().connections.some((c) => hostChanged(s(), c.base_url))}>
        <p class="pc-slot-meta plg-warn" role="note">
          <Icon icon="alert-triangle" size={12} /> The host the plugin's manifest declares changed since this
          connection was bound. The broker refuses its requests, and steps get no credential from the plugin, until
          you rebind it.
        </p>
      </Show>
      <Show when={v().full}>
        <p class="pc-slot-meta plg-warn" role="note">
          <Icon icon="alert-triangle" size={12} /> {MAX_CONNECTIONS_PER_SLOT} of {MAX_CONNECTIONS_PER_SLOT}: a slot
          holds at most {MAX_CONNECTIONS_PER_SLOT} connections. Remove one to add another.
        </p>
      </Show>
      <Show
        when={!empty()}
        fallback={
          <p class="empty pc-slot-empty">
            No connection yet. The broker refuses the plugin's calls on {s().slot} until one is added.
            <Show when={s().multiple}>
              {" "}Name it <span class="mono">{DEFAULT_CONNECTION}</span> if steps that name none should use it.
            </Show>
          </p>
        }
      >
        <div class="pc-table-wrap">
          <table class="table pc-table" aria-label={`Connections of ${s().slot}`}>
            <thead>
              <tr>
                <th scope="col">Name</th>
                <th scope="col" class="pc-col-dest">Destination</th>
                <th scope="col">Credential</th>
                <th scope="col">Last call</th>
                <th scope="col" title="Open waits">Waits</th>
                <For each={props.links}>
                  {(l) => (
                    <th scope="col" class="pc-col-link">
                      Link <span class="mono subtle">{l.slot}</span>
                    </th>
                  )}
                </For>
                <th scope="col">
                  <span class="sr-only">Actions</span>
                </th>
              </tr>
            </thead>
            <tbody>
              <For each={s().connections}>
                {(c) => (
                  <tr
                    classList={{ "pc-susp": !!c.suspended_at, "pc-hl": props.marked === `${s().slot}/${c.name}` }}
                  >
                    <th scope="row">
                      <NameCell connection={c} />
                    </th>
                    <td class="pc-col-dest">
                      <DestinationCell connection={c} />
                    </td>
                    <td class="pc-nowrap">
                      <CredentialPill connection={c} />
                    </td>
                    <td class="pc-nowrap">
                      <LastCall slot={s().slot} connection={c} href={props.journalHref(c.name)} />
                    </td>
                    <td class="pc-nowrap">
                      <WaitsCount
                        n={chose(c.name)}
                        more={props.waitsTruncated}
                        name={c.name}
                        href={props.journalHref(c.name)}
                      />
                    </td>
                    <For each={props.links}>
                      {(l) => (
                        <td class="pc-col-link">
                          <LinkCellView
                            link={l}
                            name={c.name}
                            onOpen={() => props.open({ kind: "link", slot: s().slot, name: c.name, link: l.slot })}
                          />
                        </td>
                      )}
                    </For>
                    <td class="pc-acts">
                      <button
                        type="button"
                        class="btn btn-ghost btn-xs"
                        aria-label={`Rebind ${c.name}`}
                        onClick={() => props.open({ kind: "rebind", slot: s().slot, name: c.name })}
                      >
                        Rebind
                      </button>
                      <button
                        type="button"
                        class="btn btn-ghost btn-xs"
                        aria-label={`${c.suspended_at ? "Resume" : "Suspend"} ${c.name}`}
                        onClick={() =>
                          props.open({ kind: c.suspended_at ? "resume" : "suspend", slot: s().slot, name: c.name })
                        }
                      >
                        {c.suspended_at ? "Resume" : "Suspend"}
                      </button>
                      <button
                        type="button"
                        class="btn btn-ghost btn-xs pc-danger"
                        aria-label={`Remove ${c.name}`}
                        onClick={() => props.open({ kind: "remove", slot: s().slot, name: c.name })}
                      >
                        Remove
                      </button>
                    </td>
                  </tr>
                )}
              </For>
            </tbody>
          </table>
        </div>
        <ul class="pc-nlist" aria-label={`Connections of ${s().slot}`}>
          <For each={s().connections}>
            {(c) => {
              const n = () => chose(c.name);
              return (
                <li classList={{ "pc-nrow": true, "pc-susp": !!c.suspended_at, "pc-hl": props.marked === `${s().slot}/${c.name}` }}>
                  <div class="pc-l1">
                    <span class="mono">{c.name}</span>
                    <Show when={c.suspended_at}>
                      <SuspendedPill />
                    </Show>
                    <CredentialPill connection={c} />
                  </div>
                  <div class="pc-l2 mono">
                    <span class="pc-trunc" title={c.base_url}>
                      {shownUrl(c.base_url)}
                    </span>
                    <span class="pc-nowrap">
                      ·{" "}
                      <LastCall slot={s().slot} connection={c} href={props.journalHref(c.name)} />
                    </span>
                    <Show when={n() != null && n()! > 0}>
                      <span class="pc-nowrap">
                        · {n()}
                        {props.waitsTruncated ? "+" : ""} open {n() === 1 && !props.waitsTruncated ? "wait" : "waits"}
                      </span>
                    </Show>
                  </div>
                  <RowMenu
                    label={`Actions for ${c.name}`}
                    items={[
                      { label: "Rebind", icon: "rotate-cw", run: () => props.open({ kind: "rebind", slot: s().slot, name: c.name }) },
                      c.suspended_at
                        ? { label: "Resume", icon: "play", run: () => props.open({ kind: "resume", slot: s().slot, name: c.name }) }
                        : { label: "Suspend", icon: "pause", run: () => props.open({ kind: "suspend", slot: s().slot, name: c.name }) },
                      ...props.links.map((l) => ({
                        label: props.links.length > 1 ? `Set the ${l.slot} link` : "Set link",
                        icon: "external-link",
                        run: () => props.open({ kind: "link", slot: s().slot, name: c.name, link: l.slot }),
                      })),
                      { label: "Remove", icon: "trash-2", danger: true, rule: true, run: () => props.open({ kind: "remove", slot: s().slot, name: c.name }) },
                    ]}
                  />
                </li>
              );
            }}
          </For>
        </ul>
      </Show>
    </section>
  );
}

function SuspendedPill() {
  return (
    <Pill tone="warn" look="tint" title="The broker refuses the plugin's calls on it until it is resumed.">
      suspended
    </Pill>
  );
}

function CredentialPill(props: { connection: PluginSlotConnection }) {
  const b = () => credentialBadge({ configured: true, ...props.connection });
  return (
    <Pill tone={b().tone} look="solid" title={b().title}>
      {b().label}
    </Pill>
  );
}

function NameCell(props: { connection: PluginSlotConnection }) {
  const c = () => props.connection;
  return (
    <span class="pc-name">
      <span class="mono">{c().name}</span>
      <Show when={c().suspended_at}>
        {(at) => (
          <>
            {" "}
            <SuspendedPill />
            <span class="pc-sub pc-nowrap plg-warn" title={absTime(at())}>
              by {c().suspended_by ?? "?"} · {relTime(at())}
            </span>
          </>
        )}
      </Show>
      <Show when={!c().suspended_at && c().name === DEFAULT_CONNECTION}>
        <span class="pc-sub subtle">used when a step names none</span>
      </Show>
    </span>
  );
}

function DestinationCell(props: { connection: PluginSlotConnection }) {
  const c = () => props.connection;
  return (
    <>
      <span class="mono pc-trunc" title={c().base_url}>
        {shownUrl(c().base_url)}
      </span>
      <Show when={c().ca_pem}>
        <span class="pc-under subtle" title="These CA certificates are the only trust anchors for this destination.">
          <Icon icon="shield-check" size={12} /> custom CA
        </span>
      </Show>
      <Show when={c().insecure_http}>
        <span class="pc-under plg-killed" title={INSECURE_HTTP_WARNING}>
          <Icon icon="alert-triangle" size={12} /> plain http
        </span>
      </Show>
    </>
  );
}

/** When the plugin last called through it, linked to those calls in the
 *  broker journal. */
function LastCall(props: { slot: string; connection: PluginSlotConnection; href: string }) {
  return (
    <Show when={props.connection.last_call_at} fallback={<span class="subtle">none in 14 days</span>}>
      {(at) => (
        <A
          href={props.href}
          title={`Last call ${absTime(at())}. Show ${props.connection.name}'s calls in the broker journal.`}
          aria-label={`${connectionLabel(props.slot, props.connection.name)}: last call ${relTime(at())}, show its calls`}
        >
          {relTime(at())}
        </A>
      )}
    </Show>
  );
}

function WaitsCount(props: { n: number | null; more: boolean; name: string; href: string }) {
  const label = () => `${waitCount(props.n!, props.more)} chose ${props.name}`;
  return (
    <Show when={props.n != null} fallback={<span class="subtle" title="The open waits could not be read.">?</span>}>
      <Show when={props.n! > 0} fallback={<span class="mono subtle">{props.more ? "0+" : "0"}</span>}>
        <A
          class="mono"
          href={props.href}
          title={`${label()}. Show its calls in the broker journal.`}
          aria-label={`${label()}, show its calls`}
        >
          {props.n}
          {props.more ? "+" : ""}
        </A>
      </Show>
    </Show>
  );
}

function LinkCellView(props: { link: PluginLink; name: string; onOpen: () => void }) {
  const cell = () => linkCell(props.link, props.name);
  return (
    <Show
      when={cell().host}
      fallback={
        <button
          type="button"
          class="pc-textbtn"
          aria-label={`Set the ${props.link.slot} link for ${props.name}`}
          onClick={props.onOpen}
        >
          Set link
        </button>
      }
    >
      {(host) => (
        <button
          type="button"
          class="pc-textbtn mono pc-trunc"
          title={cell().url ?? undefined}
          aria-label={`Change the ${props.link.slot} link for ${props.name}: ${cell().url}`}
          onClick={props.onOpen}
        >
          {host()}
        </button>
      )}
    </Show>
  );
}

type MenuItem = { label: string; icon: string; run: () => void; danger?: boolean; rule?: boolean };

/** The ⋯ menu of a folded row. Enter or Space opens it on its first item,
 *  the arrow keys move between items, Escape closes it and returns focus to
 *  the button. */
function RowMenu(props: { label: string; items: MenuItem[] }) {
  const [open, setOpen] = createSignal(false);
  let button: HTMLButtonElement | undefined;
  let menu: HTMLDivElement | undefined;
  const items = () => Array.from(menu?.querySelectorAll<HTMLButtonElement>("[role=menuitem]") ?? []);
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
    <span class="rmenu pc-menu">
      <button
        type="button"
        class="btn btn-ghost btn-xs rmenu-btn"
        ref={button}
        aria-haspopup="menu"
        aria-expanded={open()}
        aria-label={props.label}
        title={props.label}
        onClick={() => {
          if (open()) return close(false);
          setOpen(true);
          queueMicrotask(() => items()[0]?.focus());
        }}
      >
        ⋯
      </button>
      <Show when={open()}>
        <div class="vdrop-backdrop" aria-hidden="true" onClick={() => close(false)} />
        <div
          class="rmenu-pop pc-menu-pop"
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
                  <hr class="pc-menu-rule" />
                </Show>
                <button
                  type="button"
                  role="menuitem"
                  class="rmenu-item"
                  classList={{ "pc-danger": !!it.danger }}
                  onClick={() => {
                    // Focus goes back to ⋯ first, so the dialog returns it there.
                    close();
                    it.run();
                  }}
                >
                  <Icon icon={it.icon} size={14} class="rmenu-ico" />
                  <span class="rmenu-lbl">{it.label}</span>
                </button>
              </>
            )}
          </For>
        </div>
      </Show>
    </span>
  );
}

/** The passkey line of a dialog whose action asks for one. */
function StepUpLine(props: { children: JSX.Element }) {
  return (
    <p class="pc-step">
      <Icon icon="key-round" size={13} />
      <span>{props.children}</span>
    </p>
  );
}

type DialogBase = { org: string; installation: string; slot: PluginConnection; onClose: () => void };

/** Add a connection to a slot, or rebind one (`connection` given): the name,
 *  the base URL, the credential (typed again on every save) and a CA. */
function ConnectionDialog(props: DialogBase & { connection?: PluginSlotConnection; onSaved: (c: PluginSlotConnection) => void }) {
  const s = () => props.slot;
  const rebinding = () => !!props.connection;
  const passthrough = () => slotView(s()).passthrough;
  // A slot without `multiple` holds only `default`.
  const fixedName = () => props.connection?.name ?? (s().multiple ? null : DEFAULT_CONNECTION);
  const [name, setName] = createSignal(fixedName() ?? "");
  // The credential is never prefilled: the server cannot give it back.
  const [form, setForm] = createSignal<ConnectionForm>({
    base_url: initialBaseUrl(props.slot, props.connection?.base_url),
    credential: "",
    ca_pem: props.connection?.ca_pem ?? "",
  });
  const set = (k: keyof ConnectionForm, v: string) => setForm((f) => ({ ...f, [k]: v }));
  const nameProblem = () =>
    rebinding()
      ? { field: null, taken: null }
      : connectionNameError(name(), s().slot, s().connections.map((c) => c.name));
  const template = () => s().base_url_template ?? null;
  const built = () => toConnectionBody(form(), passthrough(), template());
  const urlProblem = () =>
    passthrough() ? passthroughBaseUrlError(form().base_url, template()) : connectionBaseUrlError(form().base_url);
  // A form error other than the URL's (shown at its field), once the admin
  // has typed what it is about.
  const formProblem = () => {
    const e = built().error;
    if (!e || urlProblem() || form().base_url.trim() === "") return null;
    return passthrough() || form().credential !== "" || form().ca_pem.trim() !== "" ? e : null;
  };
  const ready = () => !!built().body && name().trim() !== "" && !nameProblem().field && !nameProblem().taken;
  const shown = () => name().trim() || "name";

  const saving = useAction(async () => {
    const body = built().body;
    if (!body || !ready()) return;
    props.onSaved(await putPluginSlotConnection(props.org, props.installation, s().slot, name().trim(), body));
  });
  const others = () =>
    s()
      .connections.map((c) => c.name)
      .filter((n) => n !== props.connection?.name);

  return (
    <Modal
      eyebrow={
        rebinding()
          ? `${props.org} · ${props.installation} · ${connectionLabel(s().slot, props.connection!.name)}`
          : `${props.org} · ${props.installation} · slot ${s().slot}`
      }
      title={rebinding() ? `Rebind ${props.connection!.name}` : `Add a connection to ${s().slot}`}
      purpose={
        rebinding()
          ? `Replace its destination or credential. Pipelines keep naming ${props.connection!.name}.`
          : s().multiple
            ? `The plugin can call it as soon as it is saved. ${s().connections.length} of ${MAX_CONNECTIONS_PER_SLOT} connections are bound in this slot.`
            : "The plugin can call it as soon as it is saved."
      }
      busy={saving.busy()}
      onClose={props.onClose}
      after={{
        value: rebinding() ? (
          <>
            a stream the plugin has open on the old binding is cut within seconds
            <Show when={others().length > 0}>; {others().join(" and ")} {others().length === 1 ? "is" : "are"} not touched</Show>
          </>
        ) : (
          <>
            a step reaches it with{" "}
            <code>
              connections: {"{"} {s().slot}: {shown()} {"}"}
            </code>
            ; whoami lists it on the plugin's next standby check
          </>
        ),
      }}
      footer={
        <>
          <Show when={nameProblem().taken}>
            <ModalMessage>{nameProblem().taken}</ModalMessage>
          </Show>
          <Show when={formProblem()}>
            <ModalMessage>{formProblem()}</ModalMessage>
          </Show>
          <Show when={saving.failure()}>
            <ModalMessage>{saving.failure()}</ModalMessage>
          </Show>
          <StepUpLine>Saving asks for your passkey, each time.</StepUpLine>
          <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={saving.busy()}>
            Cancel
          </button>
          <BusyButton
            class="btn btn-primary"
            type="button"
            busy={saving.busy()}
            busyLabel="Saving…"
            disabled={!ready()}
            onClick={() => void saving.run()}
          >
            Save
          </BusyButton>
        </>
      }
    >
      <Field
        label="Name"
        error={nameProblem().field}
        help={
          rebinding() ? (
            "Fixed once bound."
          ) : fixedName() ? (
            <>This slot holds only {DEFAULT_CONNECTION}.</>
          ) : (
            <>
              Lowercase letters, digits and <span class="mono">-</span>, at most 63, starting and ending with a letter or
              digit. The name is fixed once saved: to change it, add a new connection, move the pipelines, then remove
              this one.
            </>
          )
        }
      >
        <Input mono value={name()} onValue={setName} readOnly={!!fixedName()} autofocus={!fixedName()} placeholder="staging" />
      </Field>
      <Field
        label="Base URL"
        error={urlProblem()}
        help={
          <Show
            when={template()}
            fallback="Every request the plugin sends on this connection goes here, and nowhere else."
          >
            {(t) => (
              <>
                The host the plugin's manifest declares is <span class="mono">{t()}</span>. Each cloud identity's{" "}
                <span class="mono">{templateSetting(t())}</span> setting fills in the placeholder; the plugin does not
                choose it. To send every identity's requests to one host, give a fixed{" "}
                <span class="mono">https://host[:port]</span> instead.
              </>
            )}
          </Show>
        }
      >
        <Input
          mono
          autofocus={!!fixedName()}
          placeholder={template() ?? "https://argocd.example.com"}
          value={form().base_url}
          onValue={(v) => set("base_url", v)}
        />
      </Field>
      <Show when={!urlProblem() && isInsecureHttp(form().base_url)}>
        <p class="plg-killed pc-m0">
          <Icon icon="alert-triangle" size={12} /> {INSECURE_HTTP_WARNING}
        </p>
      </Show>
      <Show when={!passthrough()}>
        <Field
          label="Credential"
          help={
            <>
              Sent upstream as <span class="mono">Authorization: Bearer …</span>. Write-only: it is never shown again.
              <Show when={rebinding()}> Every save needs it: a new destination never keeps a credential entered for another.</Show>
            </>
          }
        >
          <Input
            mono
            type="password"
            autocomplete="new-password"
            placeholder={props.connection?.credential_set ? "set: enter it again to save" : "bearer token"}
            value={form().credential}
            onValue={(v) => set("credential", v)}
          />
        </Field>
      </Show>
      <Field
        label="CA (optional)"
        help="For an internal CA: these certificates replace the platform's roots for this destination. https only."
      >
        <Textarea
          mono
          rows={3}
          placeholder="-----BEGIN CERTIFICATE-----"
          value={form().ca_pem}
          onValue={(v) => set("ca_pem", v)}
        />
      </Field>
    </Modal>
  );
}

/** Suspend a connection: its calls are refused, its binding and waits kept.
 *  Needs no passkey. */
function SuspendDialog(props: DialogBase & { connection: PluginSlotConnection; chose: PluginOpenWait[] | null; onDone: () => void }) {
  const c = () => props.connection;
  const others = () => props.slot.connections.length > 1;
  const suspending = useAction(async () => {
    await suspendPluginConnection(props.org, props.installation, props.slot.slot, c().name);
    props.onDone();
  });
  return (
    <Modal
      size="narrow"
      eyebrow={`${props.org} · ${props.installation} · ${connectionLabel(props.slot.slot, c().name)}`}
      title={`Suspend ${c().name}?`}
      purpose={`Stops the plugin's calls on ${c().name} now, without removing it. Needs no passkey.`}
      busy={suspending.busy()}
      onClose={props.onClose}
      footer={
        <>
          <Show when={suspending.failure()}>
            <ModalMessage>{suspending.failure()}</ModalMessage>
          </Show>
          <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={suspending.busy()}>
            Cancel
          </button>
          <BusyButton
            class="btn btn-danger"
            type="button"
            busy={suspending.busy()}
            busyLabel="Suspending…"
            onClick={() => void suspending.run()}
          >
            <Icon icon="pause" size={14} /> Suspend connection
          </BusyButton>
        </>
      }
    >
      <dl class="pc-facts">
        <dt>Calls</dt>
        <dd>
          refused at once, journaled as <span class="mono">suspended</span>
        </dd>
        <dt>Open streams</dt>
        <dd>cut within seconds</dd>
        <dt>Binding</dt>
        <dd>kept: destination and credential stay</dd>
        <dt>Open waits</dt>
        <dd>{props.chose ? suspendWaitsLine(c().name, props.chose.length) : "kept: they carry on after a resume"}</dd>
        <Show when={others()}>
          <dt>Other connections</dt>
          <dd>not touched</dd>
        </Show>
      </dl>
    </Modal>
  );
}

/** Resume a suspended connection. Asks for a passkey, as Enable after a
 *  kill does. */
function ResumeDialog(props: DialogBase & { connection: PluginSlotConnection; chose: PluginOpenWait[] | null; onDone: () => void }) {
  const c = () => props.connection;
  const resuming = useAction(async () => {
    await resumePluginConnection(props.org, props.installation, props.slot.slot, c().name);
    props.onDone();
  });
  return (
    <Modal
      size="narrow"
      eyebrow={`${props.org} · ${props.installation} · ${connectionLabel(props.slot.slot, c().name)}`}
      title={`Resume ${c().name}?`}
      purpose={`The broker forwards the plugin's calls on ${c().name} again.`}
      busy={resuming.busy()}
      onClose={props.onClose}
      footer={
        <>
          <Show when={resuming.failure()}>
            <ModalMessage>{resuming.failure()}</ModalMessage>
          </Show>
          <StepUpLine>Resuming asks for your passkey, unless a step-up window is open.</StepUpLine>
          <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={resuming.busy()}>
            Cancel
          </button>
          <BusyButton
            class="btn btn-primary"
            type="button"
            busy={resuming.busy()}
            busyLabel="Resuming…"
            onClick={() => void resuming.run()}
          >
            <Icon icon="play" size={14} /> Resume connection
          </BusyButton>
        </>
      }
    >
      <Show when={c().suspended_at}>
        {(at) => (
          <p class="dlg-text" title={absTime(at())}>
            Suspended by <b>{c().suspended_by ?? "?"}</b> {relTime(at())}.
          </p>
        )}
      </Show>
      <dl class="pc-facts">
        <dt>Destination</dt>
        <dd class="mono">{c().base_url}</dd>
        <Show when={props.chose}>
          {(w) => (
            <>
              <dt>Open waits</dt>
              <dd>{resumeWaitsLine(c().name, w().length)}</dd>
            </>
          )}
        </Show>
      </dl>
    </Modal>
  );
}

/** Remove a connection: type its name to confirm. A refusal because open
 *  waits chose it lists them, and offers to suspend it instead. */
function RemoveDialog(
  props: DialogBase & {
    connection: PluginSlotConnection;
    onDone: () => void;
    onSuspendInstead: () => void;
    /** The open waits were read again: the table's counts follow. */
    onWaitsRead: () => void;
  },
) {
  const c = () => props.connection;
  const [typed, setTyped] = createSignal("");
  const matches = () => confirmsName(typed(), c().name);
  // Set when the server refused because open waits chose it: those waits,
  // read again, or `null` when they could not be read.
  const [refused, setRefused] = createSignal<{ message: string; waits: PluginOpenWait[] | null; more: boolean } | null>(
    null,
  );
  const removing = useAction(async () => {
    setRefused(null);
    try {
      await deletePluginSlotConnection(props.org, props.installation, props.slot.slot, c().name);
    } catch (e) {
      if (!(e instanceof ConnectionChosenError)) throw e;
      let waits: PluginOpenWait[] | null = null;
      let more = false;
      try {
        const all = await listPluginOpenWaits(props.org, props.installation);
        waits = waitsChoosing(all.waits, props.slot.slot, c().name);
        more = all.truncated;
      } catch {
        waits = null;
      }
      setRefused({ message: e.message, waits, more });
      props.onWaitsRead();
      return;
    }
    props.onDone();
  });
  const go = () => {
    if (matches()) void removing.run();
  };
  const isDefault = () => c().name === DEFAULT_CONNECTION;
  return (
    <Modal
      eyebrow={`${props.org} · ${props.installation} · ${connectionLabel(props.slot.slot, c().name)}`}
      title={`Remove ${c().name}?`}
      purpose={`The plugin's calls on ${c().name} are refused from now on. Needs no passkey.`}
      busy={removing.busy()}
      onClose={props.onClose}
      footer={
        <>
          <Show when={refused()}>
            {(r) => (
              <div class="dlg-msg pc-refused" role="alert">
                <p class="pc-refused-line">
                  <Icon icon="alert-triangle" size={13} />
                  <span>{r().waits ? removeRefusedLine(c().name, r().waits!.length, r().more) : r().message}</span>
                </p>
                <Show when={r().waits && r().waits!.length > 0}>
                  <OpenWaitList org={props.org} waits={r().waits!} />
                </Show>
              </div>
            )}
          </Show>
          <Show when={removing.failure()}>
            <ModalMessage>{removing.failure()}</ModalMessage>
          </Show>
          <Show when={refused() && !c().suspended_at}>
            <button class="btn btn-ghost" type="button" onClick={props.onSuspendInstead}>
              <Icon icon="pause" size={14} /> Suspend instead
            </button>
          </Show>
          <span class="sp" />
          <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={removing.busy()}>
            Cancel
          </button>
          <BusyButton
            class="btn btn-destroy"
            type="button"
            busy={removing.busy()}
            busyLabel="Removing connection…"
            disabled={!matches()}
            onClick={go}
          >
            <Icon icon="trash-2" size={14} /> Remove connection
          </BusyButton>
        </>
      }
    >
      <p class="dlg-text">
        Its credential is deleted.{" "}
        {isDefault()
          ? `A step that names no ${props.slot.slot} connection is refused when its Run is created.`
          : `A pipeline that still names ${c().name} is refused when its Run is created, with the names ${props.slot.slot} has.`}
      </p>
      <Field
        plainLabel
        label={
          <>
            Type <b class="mono">{c().name}</b> to confirm
          </>
        }
      >
        <Input
          mono
          autofocus
          value={typed()}
          onValue={setTyped}
          onKeyDown={(e) => {
            if (e.key === "Enter") go();
          }}
        />
      </Field>
    </Modal>
  );
}

/** Set, change or clear the address a per-connection link slot opens under
 *  for one connection. */
function LinkDialog(props: {
  org: string;
  installation: string;
  link: PluginLink;
  connection: PluginSlotConnection;
  onClose: () => void;
  onSaved: (msg: string) => void;
  /** Someone else's change beat the save (409): the links are read again. */
  onStale: (msg: string) => void;
}) {
  const l = () => props.link;
  const c = () => props.connection;
  const cell = () => linkCell(l(), c().name);
  const [url, setUrl] = createSignal(cell().url ?? cell().last ?? "");
  const problem = () => connectionBaseUrlError(url());
  const body = () => toLinkBody(url()).body;
  const saving = useAction(async () => {
    const b = body();
    if (!b) return;
    try {
      const set = await putPluginLinkConnection(props.org, props.installation, l().slot, c().name, b);
      props.onSaved(connectionNotice.linkSet(l().slot, c().name, set.binding?.base_url ?? b.base_url));
    } catch (e) {
      if (e instanceof LinkChangedError) props.onStale(e.message);
      else throw e;
    }
  });
  const clearing = useAction(async () => {
    await deletePluginLinkConnection(props.org, props.installation, l().slot, c().name);
    props.onSaved(connectionNotice.linkCleared(l().slot, c().name));
  });
  const busy = () => saving.busy() || clearing.busy();
  return (
    <Modal
      eyebrow={`${props.org} · ${props.installation} · link ${l().slot} · ${c().name}`}
      title={`Set the ${l().slot} link for ${c().name}`}
      purpose={`The Run page opens a step's link under this URL when the step chose ${c().name}.`}
      busy={busy()}
      onClose={props.onClose}
      footer={
        <>
          <Show when={saving.failure() ?? clearing.failure()}>
            {(m) => <ModalMessage>{m()}</ModalMessage>}
          </Show>
          <StepUpLine>Saving a URL other than the last one asks for your passkey, each time.</StepUpLine>
          {/* A host template (`{region}`) is no address a link can open. */}
          <Show when={!c().base_url.includes("{")}>
            <button class="btn btn-ghost" type="button" disabled={busy()} onClick={() => setUrl(c().base_url)}>
              Use the base URL
            </button>
          </Show>
          <Show when={cell().url}>
            <BusyButton
              class="btn btn-ghost"
              type="button"
              busy={clearing.busy()}
              busyLabel="Clearing…"
              disabled={saving.busy()}
              onClick={() => void clearing.run()}
            >
              Clear
            </BusyButton>
          </Show>
          <span class="sp" />
          <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={busy()}>
            Cancel
          </button>
          <BusyButton
            class="btn btn-primary"
            type="button"
            busy={saving.busy()}
            busyLabel="Saving…"
            disabled={!body() || clearing.busy()}
            onClick={() => void saving.run()}
          >
            Save
          </BusyButton>
        </>
      }
    >
      <Field
        label="Opens under"
        error={problem()}
        help="A viewer's browser opens this, so it can differ from the connection's base URL, which is often an address only the cluster reaches."
      >
        <Input mono autofocus placeholder="https://argocd.example.com" value={url()} onValue={setUrl} />
      </Field>
      <Show when={cell().last}>
        {(last) => (
          <p class="dlg-text">
            Last set to <span class="mono">{last()}</span>.
          </p>
        )}
      </Show>
    </Modal>
  );
}

/** Open waits, one line each: the Run (a link to its page, with its
 *  repository), the gate step, the connection each slot chose (when
 *  `showChoices`), and how long it has waited. */
export function OpenWaitList(props: {
  org: string;
  waits: readonly PluginOpenWait[];
  showChoices?: boolean;
  truncated?: boolean;
}) {
  return (
    <ul class="pc-waits">
      <For each={props.waits}>
        {(w) => (
          <li>
            <Show when={w.project} fallback={<span class="mono" title={w.run_id}>Run {shortRunId(w.run_id)}</span>}>
              {(project) => (
                <>
                  <A class="mono" href={openWaitRunHref(props.org, project(), w.run_id)} title={w.run_id}>
                    Run {shortRunId(w.run_id)}
                  </A>
                  <span class="subtle">{project()}</span>
                </>
              )}
            </Show>
            <span class="mono">step {w.step}</span>
            <Show when={props.showChoices}>
              <For each={Object.entries(w.connections)}>
                {([slot, name]) => (
                  <span class="mono subtle">
                    {slot}: {name}
                  </span>
                )}
              </For>
            </Show>
            <span class="pc-sp" />
            <span class="subtle" title={absTime(w.waiting_since)}>
              opened {relTime(w.waiting_since)}
            </span>
          </li>
        )}
      </For>
      <Show when={props.truncated}>
        <li class="subtle">More waits are open than listed.</li>
      </Show>
    </ul>
  );
}

/** Scroll the Broker journal section into view when the address names a
 *  connection's calls: a Last call link was followed, or the page opened
 *  from one. */
export function useScrollToJournal(key: () => string | null, id: string) {
  createEffect(
    on(key, (k) => {
      if (k) queueMicrotask(() => document.getElementById(id)?.scrollIntoView({ block: "start" }));
    }),
  );
}
