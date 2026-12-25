// The library sources an org trusts, each with what the trust gives and the
// installed libraries that come from it. The org's Libraries section and a
// repository's Settings › Policies show the same list.
//
// Trust is given on a library's page. It is stopped there too, except in a
// source no installed library comes from: that has no page, so its row here
// has Stop trusting (`onStop`, on the Libraries section only).
import { For, Show } from "solid-js";
import { A } from "@solidjs/router";
import type { LibraryInstallation, TrustedSource } from "../api/client";
import { absTime, relTime } from "../fmt";
import { grantLabel, libraryId, libraryManageHref, trustedSourceRows } from "../libraries";
import { RowAction } from "./DetailRows";
import { Section } from "./Section";

export default function TrustedSources(props: {
  org: string;
  trusted: readonly TrustedSource[];
  installed: readonly LibraryInstallation[];
  onStop?: (t: TrustedSource) => void;
}) {
  const rows = () => trustedSourceRows(props.trusted, props.installed);
  return (
    <Section title="Trusted sources">
      <Show
        when={rows().length > 0}
        fallback={<p class="empty panel-note">None. A source is trusted on the page of a library that comes from it.</p>}
      >
        <div class="table-scroll">
          <table class="table lib-table fold" aria-label="Trusted sources">
            <thead>
              <tr>
                <th>Source</th>
                <th>Trusted with</th>
                <th>Libraries</th>
                <th>Trusted</th>
                <Show when={props.onStop}>
                  <th />
                </Show>
              </tr>
            </thead>
            <tbody>
              <For each={rows()}>
                {(t) => (
                  <tr>
                    <td class="lib-src">{t.source}</td>
                    <td data-th="Trusted with">{grantLabel(t.grant)}</td>
                    <td data-th="Libraries">
                      <Show when={t.libraries.length > 0} fallback={<span class="subtle">none installed</span>}>
                        <For each={t.libraries}>
                          {(l, k) => (
                            <>
                              {k() > 0 ? ", " : ""}
                              <A class="mono oenv-link" href={libraryManageHref(props.org, l)}>
                                {libraryId(l)}
                              </A>
                            </>
                          )}
                        </For>
                      </Show>
                    </td>
                    <td data-th="Trusted by" title={absTime(t.trusted_at)}>
                      <span class="mono">{t.trusted_by}</span>, <span class="subtle nowrap">{relTime(t.trusted_at)}</span>
                    </td>
                    <Show when={props.onStop}>
                      {(stop) => (
                        <td class="acts">
                          <Show when={t.libraries.length === 0}>
                            <RowAction onClick={() => stop()(t)}>Stop trusting</RowAction>
                          </Show>
                        </td>
                      )}
                    </Show>
                  </tr>
                )}
              </For>
            </tbody>
          </table>
        </div>
      </Show>
    </Section>
  );
}
