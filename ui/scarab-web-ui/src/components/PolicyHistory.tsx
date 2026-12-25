// The History tab of one org Policy: every saved version, newest first, with
// who saved it, why, whether a passkey confirmed it, and a line diff against
// the version before.
import { createMemo, createResource, For, Show } from "solid-js";
import { listOrgPolicyVersions, type PolicyVersionRecord } from "../api/client";
import { absTime, relTime } from "../fmt";
import { diffStat, lineDiff, type DiffLine } from "../line-diff";
import type { PolicyBody } from "../policies";
import { policyYaml } from "../policy-editor";
import { actorName } from "../security";
import Pill from "./Pill";

export default function PolicyHistory(props: { org: string; id: string }) {
  const [versions] = createResource(() => listOrgPolicyVersions(props.org, props.id));
  // Newest first, each with the version before it.
  const rows = () => {
    const vs = versions() ?? [];
    return vs
      .map((v, i) => ({ v, prev: i > 0 ? vs[i - 1] : undefined }))
      .reverse();
  };
  // A version saved from YAML diffs as its text, so a comment change shows.
  const yamlOf = (v: PolicyVersionRecord) => v.yaml ?? policyYaml(v.policy as unknown as PolicyBody);
  return (
    <div class="panel">
      <div class="panel-h">
        <span>History</span>
        <Show when={(versions() ?? []).length > 0}>
          <span class="tok-count">{versions()!.length}</span>
        </Show>
      </div>
      <div class="secrets-body">
        <Show when={!versions.error} fallback={<p class="error">Could not load the history.</p>}>
          <Show when={versions()} fallback={<p class="empty">loading…</p>}>
            <ul class="tok-list" aria-label="Versions">
              <For each={rows()}>
                {({ v, prev }, i) => {
                  // `null` when the two texts are too long to compare line
                  // by line: the version is shown whole.
                  const diff = createMemo(() => lineDiff(prev ? yamlOf(prev) : "", v.deleted ? "" : yamlOf(v)));
                  const shown = (): DiffLine[] =>
                    diff() ??
                    (v.deleted ? "" : yamlOf(v)).split("\n").map((text) => ({ kind: "same" as const, text }));
                  return (
                    <li class="tok">
                      <div class="tok-head">
                        <span class="tok-name mono">version {v.version}</span>
                        <Show when={v.deleted}>
                          <Pill tone="danger">deleted</Pill>
                        </Show>
                        <Show when={v.step_up_ref}>
                          <Pill tone="copper" title={`step-up ${v.step_up_ref}`}>
                            confirmed with a passkey
                          </Pill>
                        </Show>
                        <span class="mono subtle">{actorName(v.author)}</span>
                        <span class="subtle" title={absTime(v.at)}>
                          {relTime(v.at)}
                        </span>
                      </div>
                      <Show when={v.reason}>
                        <div class="tok-facts">{v.reason}</div>
                      </Show>
                      <details class="pol-diff" open={i() === 0}>
                        <summary>
                          {prev ? `Changes from version ${prev.version}` : "The first version"}
                          <Show
                            when={diff()}
                            fallback={" · too long to compare line by line, shown whole"}
                          >
                            {(d) => (
                              <>
                                {" · "}+{diffStat(d()).added} −{diffStat(d()).removed}
                              </>
                            )}
                          </Show>
                        </summary>
                        <pre class="mono">
                          <For each={shown()}>
                            {(l) => (
                              <span class={`pol-diff-${l.kind}`}>
                                {l.kind === "add" ? "+ " : l.kind === "del" ? "- " : "  "}
                                {l.text}
                                {"\n"}
                              </span>
                            )}
                          </For>
                        </pre>
                      </details>
                    </li>
                  );
                }}
              </For>
            </ul>
          </Show>
        </Show>
      </div>
    </div>
  );
}
