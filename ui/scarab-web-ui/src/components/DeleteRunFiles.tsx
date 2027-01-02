// "Delete files" on the Run page: an org admin deletes what an ended run stored, before
// its retention ends. The dialog says what would be kept and why before anything is
// sent. Each request asks for its own passkey: the client's step-up retry opens that
// dialog on the way.
import { createResource, createSignal, For, Show } from "solid-js";
import { deleteRunFiles, previewFileDeletion } from "../api/client";
import { absTime } from "../fmt";
import type { FileDeletion } from "../api/runs";
import { blockedText, keptText, MAX_REASON, needingLabel, reasonProblem } from "../file-deletions";
import { failureText } from "../busy";
import BusyButton, { useAction } from "./BusyButton";
import { Checkbox, Field, Input } from "./Field";
import Icon from "./Icon";
import Modal, { ModalMessage } from "./Modal";

export default function DeleteRunFiles(props: {
  runId: string;
  org: string;
  repo: string;
  /** "#131", or the start of the run's id. */
  label: string;
  onDeleted: (d: FileDeletion) => void;
  onClose: () => void;
}) {
  const [logs, setLogs] = createSignal(false);
  const [artifacts, setArtifacts] = createSignal(false);
  const [outputs, setOutputs] = createSignal(false);
  const [reason, setReason] = createSignal("");
  const [preview] = createResource(
    () => props.runId,
    (run) =>
      previewFileDeletion(run).then(
        (p) => ({ ...p, failed: null }),
        (e: unknown) => ({ failed: failureText(e, "Could not read what this would delete.") }),
      ),
  );
  const known = () => {
    const p = preview();
    return p && p.failed === null ? p : null;
  };
  const refused = () => known()?.refused ?? preview()?.failed ?? null;
  const any = () => logs() || artifacts() || outputs();
  const ready = () => !!known() && !refused() && any() && !!reason().trim() && !reasonProblem(reason());

  const act = useAction(async () => {
    const done = await deleteRunFiles(props.runId, {
      logs: logs(),
      artifacts: artifacts(),
      outputs: outputs(),
      reason: reason().trim(),
    });
    props.onDeleted(done);
    props.onClose();
  });
  const go = () => {
    if (ready()) void act.run();
  };

  return (
    <Modal
      title={`Delete files of run ${props.label}?`}
      purpose="Before their retention ends. Nobody can read them in Scarab from then on, and this cannot be undone."
      busy={act.busy()}
      onClose={props.onClose}
      footer={
        <>
          <Show when={act.failure()}>{(msg) => <ModalMessage>{msg()}</ModalMessage>}</Show>
          <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={act.busy()}>
            Cancel
          </button>
          <BusyButton
            class="btn btn-destroy"
            type="button"
            busy={act.busy()}
            busyLabel="Deleting files…"
            disabled={!ready()}
            onClick={go}
          >
            <Icon icon="trash-2" size={14} /> Delete files
          </BusyButton>
        </>
      }
    >
      <Show when={!preview.loading} fallback={<p class="empty" role="status">Reading what other runs need…</p>}>
        <Show when={!refused()} fallback={<p class="dlg-text" role="alert">{refused()}</p>}>
          <div class="rfd-kinds" role="group" aria-label="What to delete">
            <Checkbox
              checked={logs()}
              onChecked={setLogs}
              disabled={act.busy()}
              label="Logs"
              help="What the steps and services printed."
            />
            <Checkbox
              checked={artifacts()}
              onChecked={setArtifacts}
              disabled={act.busy()}
              label="Artifacts"
              help="A published file is in its step's stored output too."
            />
            <Checkbox
              checked={outputs()}
              onChecked={setOutputs}
              disabled={act.busy() || !!known()?.outputs_refused}
              label="Stored outputs and inputs"
              help={
                known()?.outputs_refused ??
                "The workspaces the steps left, the files uploaded for this run and the secrets typed for it."
              }
            />
          </div>
          <Show when={outputs() && known()}>
            {(p) => (
              <div class="dlg-text rfd-kept">
                <Show when={p().outputs_needed == null}>
                  <p>
                    The server cannot tell now which runs need these outputs, and will refuse to delete them. Try again
                    later.
                  </p>
                </Show>
                <Show when={keptText(p())}>
                  {(text) => (
                    <p>
                      {text()}
                      <Show when={p().needed_by.length > 0}>
                        {" "}
                        Needed by <NeedingRuns runs={p().needed_by} org={props.org} repo={props.repo} newTab />
                        {p().needed_by_more ? " and more." : "."}
                      </Show>
                    </p>
                  )}
                </Show>
                <Show when={p().caches > 0}>
                  <p>
                    {p().caches === 1 ? "1 cache" : `${p().caches} caches`} this run was the last to save will be
                    forgotten. The next run that wants one starts without it.
                  </p>
                </Show>
                <p title={p().outputs_finished_about != null ? absTime(p().outputs_finished_about!) : undefined}>
                  {blockedText(p())}
                </p>
              </div>
            )}
          </Show>
          <Show when={known()?.approved_gate || known()?.deploy_run}>
            <p class="dlg-text">
              {known()?.approved_gate ? "Somebody approved a gate of this run" : "This run deploys"}
              {known()?.approved_gate && known()?.deploy_run ? ", and it deploys" : ""}: its files can be the record of
              what was released.
            </p>
          </Show>
          <p class="dlg-text">
            The run, its results and its parameters stay, and so do backups and old versions in the bucket. What other
            runs made of these files is not touched.
          </p>
          <Field
            label="Reason"
            required
            help={`Kept for good and shown to everybody who can read the run: do not paste what leaked. Up to ${MAX_REASON} characters.`}
            error={reasonProblem(reason())}
          >
            <Input
              value={reason()}
              onValue={setReason}
              disabled={act.busy()}
              placeholder="A token was printed"
              onKeyDown={(e) => {
                if (e.key === "Enter") go();
              }}
            />
          </Field>
          <p class="dlg-text">You will be asked for your passkey.</p>
        </Show>
      </Show>
    </Modal>
  );
}

/** The Runs that need a file, as links. */
export function NeedingRuns(props: {
  runs: FileDeletion["kinds"][number]["needed_by"];
  org: string;
  repo: string;
  /** In a dialog, which a link in the same tab would close. */
  newTab?: boolean;
}) {
  return (
    <For each={props.runs}>
      {(r, i) => (
        <>
          {i() > 0 ? ", " : ""}
          <a
            href={`/${encodeURIComponent(props.org)}/${encodeURIComponent(r.repository)}/runs/${encodeURIComponent(r.id)}`}
            target={props.newTab ? "_blank" : undefined}
          >
            {needingLabel(r, props.repo)}
          </a>
        </>
      )}
    </For>
  );
}
