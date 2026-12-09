// Org settings › Repairs: what the server found wrong with this org's
// Projects, and the Repair of each. Two kinds: a repository deleted and
// created again on the forge under a Project's name (its pushes, dispatches
// and schedules are refused until an admin repairs it, which hands the
// Project to the new repository), and a Project's move to another
// connection of the org, which an admin asks for from the repository's
// Settings tab. The server reads the forge again before it applies a
// Repair, and every Repair asks for a passkey.
import { createResource, createSignal, For, Show } from "solid-js";
import { getDiagnosis, listDiagnoses, repairDiagnosis, type Diagnosis } from "../api/client";
import { factRows, repairBlocked, reviewCopy, stateLabel } from "../repairs";
import BusyButton, { useBusy } from "./BusyButton";
import Modal, { ModalMessage } from "./Modal";

export default function Repairs(props: { org: string }) {
  const [data, { refetch }] = createResource(() => props.org, listDiagnoses);
  const [reviewing, setReviewing] = createSignal<string | null>(null);
  return (
    <>
      <div class="panel">
        <div class="panel-h">
          <span>Open</span>
        </div>
        <div class="secrets-body">
          <p class="f-help">
            A repository created again on the forge (or another repository renamed onto its name)
            runs nothing until it is repaired or the Project is disabled. A move to another
            connection, asked for on a repository's Settings tab, waits here for its Repair; one
            not applied within a day is closed. Review one to see what the forge says now.
          </p>
          <Show when={data.error}>
            <p class="f-help">{data.error instanceof Error ? data.error.message : "Could not list the Diagnoses."}</p>
          </Show>
          <Show when={data.latest} fallback={<p class="f-help">Reading…</p>}>
            {(list) => (
              <Show when={list().open.length > 0} fallback={<p class="f-help">Nothing to repair.</p>}>
                <ul>
                  <For each={list().open}>
                    {(d) => (
                      <li>
                        {d.summary}{" "}
                        <button class="btn btn-ghost btn-sm" type="button" onClick={() => setReviewing(d.id)}>
                          Review
                        </button>
                      </li>
                    )}
                  </For>
                </ul>
              </Show>
            )}
          </Show>
        </div>
      </div>
      <Show when={(data.latest?.closed.length ?? 0) > 0}>
        <div class="panel">
          <div class="panel-h">
            <span>Closed</span>
          </div>
          <div class="secrets-body">
            <ul>
              <For each={data.latest!.closed}>
                {(d: Diagnosis) => (
                  <li>
                    {d.summary} · {stateLabel(d)}
                  </li>
                )}
              </For>
            </ul>
          </div>
        </div>
      </Show>
      <Show when={reviewing()}>
        {(id) => (
          <RepairReview
            org={props.org}
            id={id()}
            onClose={() => setReviewing(null)}
            onChanged={() => void refetch()}
          />
        )}
      </Show>
    </>
  );
}

export function RepairReview(props: { org: string; id: string; onClose: () => void; onChanged: () => void }) {
  const [detail] = createResource(() => [props.org, props.id] as const, ([org, id]) => getDiagnosis(org, id));
  const busy = useBusy();
  const [error, setError] = createSignal<string | null>(null);
  const [done, setDone] = createSignal<string[] | null>(null);
  const blocked = () => {
    const d = detail.latest;
    return d ? repairBlocked(d) : "Reading the forge…";
  };
  const repair = () =>
    busy.run("repair", async () => {
      setError(null);
      const d = detail.latest;
      if (!d) return;
      try {
        const result = await repairDiagnosis(props.org, props.id, d.diagnosis.facts);
        setDone(result.follow_up);
        props.onChanged();
      } catch (e) {
        setError(e instanceof Error ? e.message : "The Repair was not applied.");
        props.onChanged();
      }
    });
  const copy = () => {
    const d = detail.latest;
    return d
      ? reviewCopy(d.diagnosis.facts)
      : { title: "Repair", purpose: "", caution: "", action: "Repair", busyAction: "Repairing…" };
  };
  return (
    <Modal
      title={copy().title}
      purpose={copy().purpose}
      busy={busy.any()}
      onClose={props.onClose}
      footer={
        <>
          <Show when={error()}>
            <ModalMessage>{error()}</ModalMessage>
          </Show>
          <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={busy.any()}>
            {done() ? "Close" : "Cancel"}
          </button>
          <Show when={!done()}>
            <BusyButton
              class="btn btn-danger"
              type="button"
              busy={busy.busy("repair")}
              busyLabel={copy().busyAction}
              disabled={blocked() !== null}
              onClick={() => void repair()}
            >
              {copy().action}
            </BusyButton>
          </Show>
        </>
      }
    >
      <Show when={detail.error}>
        <p class="dlg-text">{detail.error instanceof Error ? detail.error.message : "Could not read the Diagnosis."}</p>
      </Show>
      <Show when={detail.latest}>
        {(d) => (
          <>
            <dl class="dlg-text">
              <For each={factRows(d().diagnosis.facts)}>
                {(row) => (
                  <>
                    <dt>{row.label}</dt>
                    <dd class="mono" title={row.title}>{row.value}</dd>
                  </>
                )}
              </For>
            </dl>
            <Show when={done()} fallback={
              <>
                <p class="dlg-text">{blocked() ?? copy().caution}</p>
                <For each={d().review?.notes ?? []}>{(line) => <p class="dlg-text">{line}</p>}</For>
              </>
            }>
              {(lines) => (
                <For each={lines()}>{(line) => <p class="dlg-text">{line}</p>}</For>
              )}
            </Show>
          </>
        )}
      </Show>
    </Modal>
  );
}
