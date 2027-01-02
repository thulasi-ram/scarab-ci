// The Run page's Inputs tab: the launch inputs this run was started with, as
// the server stored them, one row per input. A bar above names the pipeline
// and starts a new run filled in with these inputs. File inputs get their own
// table under the others: the file, who uploaded it or the run it came from,
// and a Download link, or when it expired. A secret input shows what the
// server says of it; the value itself never comes back.
import { For, Show } from "solid-js";
import Icon from "./Icon";
import { paramValueText, type RunFileParam, type RunSecretParam } from "../params";
import { formatSize } from "../format";
import { dayMonth } from "../fmt";
import { runLabel } from "../file-upload";
import type { FileDeletion } from "../api/runs";
import { deletionOf } from "../file-deletions";
import { FilesDeleted } from "./RunFileDeletions";

export default function RunInputs(props: {
  org: string;
  repo: string;
  runId: string;
  params: Record<string, unknown>;
  /** The run's file inputs (`file_params`). */
  files: RunFileParam[];
  /** The run's secret inputs (`secret_params`). */
  secrets: RunSecretParam[];
  /** Whether the run's files have passed their retention, and when. */
  retention: { expired: boolean; expires_at?: number | null } | null;
  /** The run's files that an admin has had deleted. */
  deletions: FileDeletion[];
  pipeline: string | null;
  onNewRun: () => void;
}) {
  const fileNames = () => new Set(props.files.map((f) => f.name));
  type Row = { name: string; value?: unknown; secret?: RunSecretParam };
  const rows = (): Row[] =>
    [
      ...Object.entries(props.params)
        .filter(([k]) => !fileNames().has(k))
        .map(([name, value]) => ({ name, value })),
      ...props.secrets.map((secret) => ({ name: secret.name, secret })),
    ].sort((a, b) => a.name.localeCompare(b.name));
  const files = () => [...props.files].sort((a, b) => a.name.localeCompare(b.name));
  const filesDeleted = () => deletionOf(props.deletions, "uploaded_files", "run");
  const secretsDeleted = () => deletionOf(props.deletions, "secret_inputs", "run");
  const download = (name: string) =>
    `/v1/runs/${encodeURIComponent(props.runId)}/params/${encodeURIComponent(name)}/file`;
  return (
    <div class="panel ri">
      <div class="ri-bar">
        <span class="ri-what">
          <Show when={props.pipeline} fallback="Launch inputs">
            {(p) => (
              <>
                Launch inputs of <span class="mono">{p()}</span>
              </>
            )}
          </Show>
        </span>
        <button type="button" class="btn btn-ghost btn-sm" onClick={props.onNewRun}>
          <Icon icon="play" size={13} /> New run with these inputs
        </button>
      </div>
      <Show
        when={rows().length > 0 || files().length > 0}
        fallback={<p class="empty ri-empty">This run was started with no inputs.</p>}
      >
        <Show when={rows().length > 0}>
          <dl class="ri-list">
            <For each={rows()}>
              {(row) => (
                <div class="ri-row">
                  <dt class="mono">{row.name}</dt>
                  <Show
                    when={row.secret}
                    fallback={
                      <dd class="mono" classList={{ str: typeof row.value === "string" }}>
                        {paramValueText(row.value)}
                      </dd>
                    }
                  >
                    {(s) => (
                      <dd class="ri-secret">
                        <Icon icon="key-round" size={13} />
                        <span>Secret, {s().shown}</span>
                        <Show when={s().expired || secretsDeleted()}>
                          <span class="ri-gone">Value deleted</span>
                        </Show>
                      </dd>
                    )}
                  </Show>
                </div>
              )}
            </For>
          </dl>
        </Show>
        <Show when={files().length > 0}>
          <div class="ri-sub">
            Files
            <span class="sp" />
            <Show when={!filesDeleted()}>
              <span class="ri-sub-note">
                <Icon icon="eye" size={13} /> Anyone who can view this project's Runs can download these.
              </span>
            </Show>
          </div>
          <Show when={filesDeleted()}>{(d) => <FilesDeleted deletion={d()} kind="uploaded_files" />}</Show>
          <table class="ri-files">
            <thead>
              <tr>
                <th>Input</th>
                <th>File</th>
                <th>Uploaded</th>
                <th>
                  <span class="sr-only">Download</span>
                </th>
              </tr>
            </thead>
            <tbody>
              <For each={files()}>
                {(f) => (
                  <tr>
                    <td class="mono">{f.name}</td>
                    <td>
                      <div class="mono" classList={{ dim: !!props.retention?.expired || !!filesDeleted() }}>
                        {f.filename}
                      </div>
                      <div class="mono dim">
                        {formatSize(f.size)} · sha256 {f.sha256.slice(0, 8)}
                      </div>
                      <div class="mono dim">at {f.path}</div>
                    </td>
                    <td>
                      <Show when={f.uploader}>{(u) => <div>by {u()}</div>}</Show>
                      <Show
                        when={f.from_run}
                        fallback={
                          <Show when={f.uploaded_at}>{(at) => <div class="dim">{dayMonth(at())}</div>}</Show>
                        }
                      >
                        {(src) => (
                          <div class="dim">
                            from{" "}
                            <a href={`/${props.org}/${props.repo}/runs/${src().id}`}>
                              {runLabel(src().id, src().number)}
                            </a>
                          </div>
                        )}
                      </Show>
                    </td>
                    <td class="ri-dl">
                      <Show
                        when={!props.retention?.expired && !filesDeleted()}
                        fallback={
                          <span class="ri-gone">
                            {filesDeleted()
                              ? "Deleted"
                              : props.retention?.expires_at ? `Expired on ${dayMonth(props.retention.expires_at)}`
                                : "Expired"}
                          </span>
                        }
                      >
                        <a class="btn btn-ghost btn-sm" href={download(f.name)} download={f.filename}>
                          <Icon icon="download" size={13} /> Download
                        </a>
                      </Show>
                    </td>
                  </tr>
                )}
              </For>
            </tbody>
          </table>
        </Show>
      </Show>
    </div>
  );
}
