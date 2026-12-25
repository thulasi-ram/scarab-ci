// The Journal tab of a plugin installation's page: the requests the plugin
// sent to the broker in the last 14 days, newest first, a page at a time: what
// was forwarded, what was refused and why. Query values are never shown, only
// the parameter names.
import { createEffect, createMemo, createSignal, For, on, Show } from "solid-js";
import { useSearchParams } from "@solidjs/router";
import { getPluginBrokerJournal, type BrokerJournalEntry, type PluginConnection } from "../api/client";
import { absTime, relTime } from "../fmt";
import {
  appendJournalPage,
  journalEmptyText,
  journalEntryView,
  journalParams,
  type JournalFilter,
  type JournalPhaseFilter,
} from "../plugins";
import {
  JOURNAL_CONNECTION_PARAM,
  connectionLabel,
  journalConnectionKey,
  parseJournalConnectionKey,
} from "../plugin-connections";
import BusyButton from "./BusyButton";
import { Checkbox, Field, Select } from "./Field";
import Pill from "./Pill";

export default function PluginJournal(props: {
  org: string;
  installation: string;
  /** The connection slots, for the Connection filter's choices. */
  connections: () => readonly PluginConnection[];
}) {
  // The connection filter lives in the address, so a connection's Last call
  // links here; the other filters are local.
  const [search, setSearch] = useSearchParams();
  const connectionKey = () => {
    const v = search[JOURNAL_CONNECTION_PARAM];
    const k = Array.isArray(v) ? v[0] : v;
    return parseJournalConnectionKey(k) ? k! : "";
  };
  const [local, setLocal] = createSignal<{ phase: JournalPhaseFilter; deniedOnly: boolean }>({
    phase: "",
    deniedOnly: false,
  });
  const filter = createMemo<JournalFilter>(() => ({ ...local(), connection: connectionKey() }), local(), {
    equals: (a, b) => a.phase === b.phase && a.deniedOnly === b.deniedOnly && a.connection === b.connection,
  });
  const setConnection = (key: string) =>
    setSearch({ [JOURNAL_CONNECTION_PARAM]: key || undefined }, { replace: true, scroll: false });
  // Every connection bound now, and the filtered one even when it is not
  // (removed, or named by an old link).
  const choices = () => {
    const keys = props.connections().flatMap((s) =>
      s.connections.map((c) => ({ key: journalConnectionKey(s.slot, c.name), label: connectionLabel(s.slot, c.name) })),
    );
    const k = connectionKey();
    const at = parseJournalConnectionKey(k);
    return at && !keys.some((x) => x.key === k) ? [...keys, { key: k, label: connectionLabel(at.slot, at.connection) }] : keys;
  };
  const [entries, setEntries] = createSignal<BrokerJournalEntry[]>([]);
  const [nextBefore, setNextBefore] = createSignal<number | null>(null);
  const [loading, setLoading] = createSignal(false);
  const [loaded, setLoaded] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);
  // Each load is numbered; a page that comes back after the filter changed
  // is dropped.
  let generation = 0;

  const load = async (before: number | null) => {
    const mine = before == null ? ++generation : generation;
    setLoading(true);
    setError(null);
    try {
      const page = await getPluginBrokerJournal(props.org, props.installation, journalParams(filter(), before));
      if (mine !== generation) return;
      setEntries((shown) => (before == null ? page.entries : appendJournalPage(shown, page.entries)));
      setNextBefore(page.next_before ?? null);
      setLoaded(true);
    } catch (e) {
      if (mine !== generation) return;
      setError(e instanceof Error ? e.message : "Could not load the broker journal.");
    } finally {
      if (mine === generation) setLoading(false);
    }
  };

  createEffect(
    on(
      () => [props.org, props.installation, filter()] as const,
      () => void load(null),
    ),
  );

  return (
    <div class="panel">
      <div class="plg-body">
        <div class="secrets-actions sec-filter evlog-filter">
          <Field label="Connection">
            <Select value={filter().connection ?? ""} onValue={setConnection}>
              <option value="">All connections</option>
              <For each={choices()}>{(c) => <option value={c.key}>{c.label}</option>}</For>
            </Select>
          </Field>
          <Field label="Phase">
            <Select
              value={local().phase}
              onValue={(v) => setLocal((f) => ({ ...f, phase: v as JournalPhaseFilter }))}
            >
              <option value="">All phases</option>
              <option value="refused">refused</option>
              <option value="head">head</option>
              <option value="end">end</option>
            </Select>
          </Field>
          <Checkbox
            checked={local().deniedOnly}
            onChecked={(v) => setLocal((f) => ({ ...f, deniedOnly: v }))}
            label="Refused or cut short only"
          />
        </div>
        <p class="subtle">Kept for 14 days. Query values are not shown, only the parameter names.</p>
        <Show when={error()}>
          <p class="error">{error()}</p>
        </Show>
      </div>
      <Show when={loaded()} fallback={<Show when={!error()}><p class="empty panel-note">loading…</p></Show>}>
        <Show when={entries().length > 0} fallback={<p class="empty panel-note">{journalEmptyText(filter())}</p>}>
          <div class="table-scroll">
            <table class="table plg-journal fold" aria-label="Broker journal">
              <thead>
                <tr>
                  <th>Time</th>
                  <th>Connection</th>
                  <th>Phase</th>
                  <th>Request</th>
                  <th>Status</th>
                  <th>Size and time</th>
                </tr>
              </thead>
              <tbody>
                <For each={entries()}>
                  {(e) => {
                    const v = journalEntryView(e);
                    return (
                      <tr title={`request ${e.request_id} · slot ${e.slot}`}>
                        <td class="nowrap" title={absTime(e.started_at)}>
                          {relTime(e.started_at)}
                        </td>
                        <td class="nowrap">
                          <span class="mono">{e.slot ? connectionLabel(e.slot, e.connection || "default") : ""}</span>
                        </td>
                        <td>
                          <Pill tone={v.tone} look="solid">{v.phase}</Pill>
                        </td>
                        <td class="plg-journal-request">
                          <span class="mono">
                            {e.method} {v.path}
                          </span>
                          <Show when={v.rule}>
                            <span class="mono subtle">rule {v.rule}</span>
                          </Show>
                          <Show when={v.reason}>
                            <span class="mono plg-killed">{v.reason}</span>
                          </Show>
                        </td>
                        <td>
                          <span class="mono">{v.status}</span>
                        </td>
                        <td class="nowrap subtle">{[v.bytes, v.duration].filter(Boolean).join(" · ")}</td>
                      </tr>
                    );
                  }}
                </For>
              </tbody>
            </table>
          </div>
        </Show>
        <Show when={nextBefore()}>
          {(before) => (
            <div class="panel-note">
              <BusyButton
                class="btn btn-ghost btn-sm"
                busy={loading()}
                busyLabel="Loading…"
                onClick={() => void load(before())}
              >
                Load older
              </BusyButton>
            </div>
          )}
        </Show>
      </Show>
    </div>
  );
}
