// The Run page's notice about files an admin has had deleted: who, when and why, how
// far each kind is, and which runs still need one. And the line in place of each file.
import { createEffect, createMemo, createResource, createSignal, For, onCleanup, Show } from "solid-js";
import { listFileDeletions } from "../api/client";
import type { FileDeletion } from "../api/runs";
import { deletedText, deleting, deletionTitle, progressOf, shownKinds, type DeletedKind } from "../file-deletions";
import { absTime } from "../fmt";
import { NeedingRuns } from "./DeleteRunFiles";
import Icon from "./Icon";

/** The deletions of the run `id`, read again every minute while one is not finished.
 *  What was read stays when a read fails: "nothing was deleted" would be wrong. */
export function createFileDeletions(id: () => string) {
  const [tick, setTick] = createSignal(0);
  const [read, { mutate }] = createResource(
    () => [id(), tick()] as const,
    async ([run], prev: { value?: { run: string; list: FileDeletion[] } }) => {
      const before = prev.value?.run === run ? prev.value.list : [];
      return { run, list: await listFileDeletions(run).catch(() => before) };
    },
  );
  const deletions = createMemo((): FileDeletion[] => {
    const last = read.latest;
    return last?.run === id() ? last.list : [];
  });
  createEffect(() => {
    if (!deleting(deletions())) return;
    const timer = setInterval(() => setTick((n) => n + 1), 60_000);
    onCleanup(() => clearInterval(timer));
  });
  const addDeletion = (d: FileDeletion) => mutate({ run: id(), list: [d, ...deletions()] });
  return { deletions, addDeletion };
}

export default function RunFileDeletions(props: { deletions: FileDeletion[]; org: string; repo: string }) {
  return (
    <Show when={props.deletions.length > 0}>
      <div class="rfd" role="status">
        <For each={props.deletions}>
          {(d) => (
            <div class="rfd-one">
              <p class="rfd-title" title={absTime(d.requested_at)}>
                <Icon icon="trash-2" size={13} /> {deletionTitle(d)}
              </p>
              <p class="rfd-why">Reason: {d.reason}</p>
              <ul class="rfd-list">
                <For each={shownKinds(d)}>
                  {(k) => {
                    const p = () => progressOf(k);
                    return (
                      <li>
                        <b>{p().kind}</b>: {p().state}
                        {p().detail ? ` (${p().detail})` : ""}
                        <Show when={k.kept > 0 && k.needed_by.length > 0}>
                          . Needed by <NeedingRuns runs={k.needed_by} org={props.org} repo={props.repo} />
                        </Show>
                      </li>
                    );
                  }}
                </For>
              </ul>
              <Show when={d.approved_gate || d.deploy_run || d.late_artifacts > 0}>
                <p class="rfd-why">
                  {d.approved_gate ? "Somebody had approved a gate of this run. " : ""}
                  {d.deploy_run ? "This run deploys. " : ""}
                  {d.late_artifacts > 0
                    ? `${d.late_artifacts} ${d.late_artifacts === 1 ? "artifact" : "artifacts"} stored later ${d.late_artifacts === 1 ? "was" : "were"} deleted too.`
                    : ""}
                </p>
              </Show>
            </div>
          )}
        </For>
        <Show when={deleting(props.deletions)}>
          <p class="rfd-why">
            Nobody can read these files. Until all of them are deleted, this run cannot be rerun, retried or kept.
          </p>
        </Show>
      </div>
    </Show>
  );
}

/** In place of a file that was deleted. */
export function FilesDeleted(props: { deletion: FileDeletion; kind: DeletedKind }) {
  return (
    <p class="empty rfd-in-place">
      <Icon icon="trash-2" size={13} /> {deletedText(props.deletion, props.kind)} Reason: {props.deletion.reason}
    </p>
  );
}
