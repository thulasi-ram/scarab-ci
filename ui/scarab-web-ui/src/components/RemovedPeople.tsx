// The people whose access to the server was removed, latest first, for its
// owners: who removed them, which lists still name them, and a link to the
// person's page, where Finish and Restore are.
import { createResource, For, Show } from "solid-js";
import { A } from "@solidjs/router";
import { removedPeople } from "../api/client";
import { absTime, relTime } from "../fmt";
import { memberHref } from "../identities";
import { placeLabel } from "../person-access";
import PersonCell from "./PersonCell";

export default function RemovedPeople(props: { org: string }) {
  const [people] = createResource(removedPeople);
  return (
    <Show when={!people.error} fallback={<p class="error">Could not load the removed people.</p>}>
      <Show when={people()} fallback={<p class="empty">loading…</p>}>
        {(rows) => (
          <Show
            when={rows().length > 0}
            fallback={<p class="empty">Nobody. This lists people whose access to every org on this server was removed.</p>}
          >
            <div class="table-scroll">
              <table class="table lib-table person-table fold" aria-label="Removed people">
                <thead>
                  <tr>
                    <th>Person</th>
                    <th>Removed</th>
                    <th>Still named as</th>
                    <th class="acts" />
                  </tr>
                </thead>
                <tbody>
                  <For each={rows()}>
                    {(r) => (
                      <tr>
                        <td class="keep">
                          <PersonCell
                            display={r.person.display_name || r.person.handle}
                            handle={r.person.handle}
                            pending={false}
                            href={memberHref(props.org, r.person.id)}
                          />
                        </td>
                        <td data-th="Removed:">
                          <span class="subtle" title={absTime(r.removed_at)}>
                            {relTime(r.removed_at)} by {r.removed_by.display_name || r.removed_by.handle}
                          </span>
                        </td>
                        <td data-th="Still named as:">
                          <Show when={r.named_in.length > 0} fallback={<span class="subtle">nothing</span>}>
                            {r.named_in.map(placeLabel).join("; ")}
                          </Show>
                        </td>
                        <td class="acts keep">
                          <A class="row-act" href={memberHref(props.org, r.person.id)}>
                            Manage
                          </A>
                        </td>
                      </tr>
                    )}
                  </For>
                </tbody>
              </table>
            </div>
          </Show>
        )}
      </Show>
    </Show>
  );
}
