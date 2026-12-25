// Org settings › Repairs: what the server found wrong with this org's
// Projects, and the Repair of each. Two kinds: a repository deleted and
// created again on the forge under a Project's name (its pushes, dispatches
// and schedules are refused until an admin repairs it, which hands the
// Project to the new repository), and a Project's move to another
// connection of the org, which an admin asks for from the repository's
// Settings tab. The server reads the forge again before it applies a
// Repair, and every Repair asks for a passkey.
//
// Move Projects, for an org with two connections to one forge and account,
// moves the Projects of one to the other with one passkey (MoveProjects).
//
// The list is the one the sidebar counts (open-repairs.ts), so the count
// follows a Repair wherever its review was opened.
import { createResource, createSignal, For, onMount, Show } from "solid-js";
import { getDiagnosis, listConnections, repairDiagnosis } from "../api/client";
import { moveSources } from "../bulk-moves";
import { absTime, relTime } from "../fmt";
import { diagnoses, refetchDiagnoses } from "../open-repairs";
import { diagnosedRepo, factRows, repairBlocked, reviewCopy, stateLabel, untilRepaired } from "../repairs";
import BusyButton, { useBusy } from "./BusyButton";
import { DetailItem, DetailRow, DetailRows, RowAction } from "./DetailRows";
import Modal, { ModalMessage } from "./Modal";
import MoveProjects from "./MoveProjects";
import PageAction from "./PageAction";

export default function Repairs(props: { org: string }) {
  const [reviewing, setReviewing] = createSignal<string | null>(null);
  const [moving, setMoving] = createSignal(false);
  // Without the list the page still works; only Move Projects is not offered.
  const [connections, { refetch: refetchConnections }] = createResource(
    () => props.org,
    (org) => listConnections(org),
  );
  const conns = () => (connections.error ? [] : (connections.latest ?? []));
  // The sidebar may have read the list long ago: read it again on arrival.
  onMount(() => {
    if (!diagnoses.loading) void refetchDiagnoses();
  });
  // The page's list is of one org at a time; while another org's loads, the
  // rows of the last one are not this org's.
  const list = () => (diagnoses.error ? undefined : diagnoses.latest);
  const open = () => (list()?.open ?? []).filter((d) => d.org === props.org);
  const closed = () => (list()?.closed ?? []).filter((d) => d.org === props.org);
  return (
    <>
      <Show when={moveSources(conns()).length > 0}>
        <PageAction>
          <button class="btn btn-ghost btn-sm" type="button" onClick={() => setMoving(true)}>
            Move Projects
          </button>
        </PageAction>
      </Show>
      <div class="panel">
        <Show when={diagnoses.error}>
          <p class="panel-note error">
            {diagnoses.error instanceof Error ? diagnoses.error.message : "Could not list the Diagnoses."}
          </p>
        </Show>
        <Show
          when={open().length > 0}
          fallback={
            <Show when={!diagnoses.error}>
              <p class="panel-note subtle">
                {diagnoses.loading || !list()
                  ? "loading…"
                  : "Nothing to repair. A repository created again on the forge, and a move to another connection, show here."}
              </p>
            </Show>
          }
        >
          <DetailRows list="Open repairs">
            <For each={open()}>
              {(d) => (
                <DetailItem>
                  <DetailRow
                    label={<span class="mono">{diagnosedRepo(d.facts)}</span>}
                    note={
                      <>
                        {untilRepaired(d.facts)} · <span title={absTime(d.opened_at)}>found {relTime(d.opened_at)}</span>
                      </>
                    }
                    action={
                      <RowAction aria-label={`Review ${diagnosedRepo(d.facts)}`} onClick={() => setReviewing(d.id)}>
                        Review
                      </RowAction>
                    }
                  >
                    {d.summary}
                  </DetailRow>
                </DetailItem>
              )}
            </For>
          </DetailRows>
        </Show>
      </div>
      <Show when={closed().length > 0}>
        <div class="panel">
          <div class="panel-h">
            <span>Closed</span>
          </div>
          <DetailRows list="Closed repairs">
            <For each={closed()}>
              {(d) => (
                <DetailItem>
                  <DetailRow label={<span class="mono">{diagnosedRepo(d.facts)}</span>} note={stateLabel(d)}>
                    {d.summary}
                  </DetailRow>
                </DetailItem>
              )}
            </For>
          </DetailRows>
        </div>
      </Show>
      <Show when={reviewing()}>
        {(id) => <RepairReview org={props.org} id={id()} onClose={() => setReviewing(null)} />}
      </Show>
      <Show when={moving()}>
        <MoveProjects
          org={props.org}
          connections={conns()}
          onClose={() => {
            setMoving(false);
            void refetchConnections();
          }}
        />
      </Show>
    </>
  );
}

/** The review of one Diagnosis and its Repair. After a Repair, applied or
 *  refused, it reads the org's list again, then calls `onChanged`. */
export function RepairReview(props: { org: string; id: string; onClose: () => void; onChanged?: () => void }) {
  const [detail] = createResource(() => [props.org, props.id] as const, ([org, id]) => getDiagnosis(org, id));
  const busy = useBusy();
  const [error, setError] = createSignal<string | null>(null);
  const [done, setDone] = createSignal<string[] | null>(null);
  const blocked = () => {
    const d = detail.latest;
    return d ? repairBlocked(d) : "Reading the forge…";
  };
  const changed = () => {
    void refetchDiagnoses();
    props.onChanged?.();
  };
  const repair = () =>
    busy.run("repair", async () => {
      setError(null);
      const d = detail.latest;
      if (!d) return;
      try {
        const result = await repairDiagnosis(props.org, props.id, d.diagnosis.facts);
        setDone(result.follow_up);
        changed();
      } catch (e) {
        setError(e instanceof Error ? e.message : "The Repair was not applied.");
        changed();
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
            <dl class="kv dlg-kv">
              <For each={factRows(d().diagnosis.facts)}>
                {(row) => (
                  <>
                    <dt>{row.label}</dt>
                    <dd class="m" title={row.title}>{row.value}</dd>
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
