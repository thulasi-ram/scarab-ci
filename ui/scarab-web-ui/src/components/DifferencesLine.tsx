// One line on an org's page of a setting: how many repositories' settings of
// that kind are not the org's, each count leading to them on Repository
// differences. It shows nothing where there are none, and nothing to somebody
// who may not read the org.
import { createResource, For, Show } from "solid-js";
import { A } from "@solidjs/router";
import { isForbidden, repositoryDifferences } from "../api/client";
import { countLinks, differencesHref } from "../repository-differences";

export default function DifferencesLine(props: { org: string; kinds: readonly string[] }) {
  const [read] = createResource(
    () => props.org,
    async (org) => {
      try {
        const { summary, secrets, cloud_identities } = await repositoryDifferences(org, { limit: 0 });
        const failed =
          (props.kinds.includes("secret") && secrets === "failed") ||
          (props.kinds.includes("cloud_identity") && cloud_identities === "failed");
        return failed ? "failed" : summary.by_kind;
      } catch (e) {
        return isForbidden(e) ? {} : "failed";
      }
    },
  );
  const links = () => {
    const counts = read();
    return counts && counts !== "failed" ? countLinks(props.org, counts, props.kinds) : [];
  };
  return (
    <>
      <Show when={read() === "failed"}>
        <p class="rdiff-line">
          What repositories set differently could not be counted.{" "}
          <A href={differencesHref(props.org)}>Repository differences</A>
        </p>
      </Show>
      <Show when={links().length > 0}>
        <p class="rdiff-line">
          Repositories differ from the org in{" "}
          <For each={links()}>
            {(l, i) => (
              <>
                {i() > 0 ? " and " : ""}
                <A href={l.href}>{l.label}</A>
              </>
            )}
          </For>
          .
        </p>
      </Show>
    </>
  );
}
