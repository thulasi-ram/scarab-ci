// A table of security events — the OrgSecurityEventLog on
// Settings → Security and your own events on Account → Security. Rows are
// shaped by `eventRow` (security.ts); this only lays them out.
import { For, Show } from "solid-js";
import type { SecurityEvent } from "../api/client";
import { absTime, relTime } from "../fmt";
import { eventRow } from "../security";

export default function SecurityEventTable(props: {
  events: SecurityEvent[];
  /** Hide the "who" column (your own events are all about you). */
  hideWho?: boolean;
  empty?: string;
}) {
  return (
    <Show
      when={props.events.length > 0}
      fallback={<p class="empty">{props.empty ?? "No security events yet."}</p>}
    >
      <div class="table-scroll">
        <table class="table sec-table fold">
          <thead>
            <tr>
              <th>When</th>
              <th>Event</th>
              <Show when={!props.hideWho}>
                <th>Who</th>
              </Show>
              <th>Via</th>
              <th>What</th>
              <th>Note</th>
            </tr>
          </thead>
          <tbody>
            <For each={props.events.map(eventRow)}>
              {(r) => (
                <tr>
                  <td data-th="When:" title={absTime(r.at)}>
                    {relTime(r.at)}
                  </td>
                  <td>
                    <span class={`sec-kind sec-${r.tone}`} title={r.kind}>
                      {r.label}
                    </span>
                  </td>
                  <Show when={!props.hideWho}>
                    <td class="mono" data-th="Who:">{r.who}</td>
                  </Show>
                  <td data-th="Via:">{r.via}</td>
                  <td class="mono" data-th="What:">{r.what}</td>
                  <td class="subtle">{r.note}</td>
                </tr>
              )}
            </For>
          </tbody>
        </table>
      </div>
    </Show>
  );
}
