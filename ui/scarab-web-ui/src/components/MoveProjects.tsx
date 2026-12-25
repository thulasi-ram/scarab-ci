// Repairs › Move Projects: move every Project of one of the org's
// connections to another one. Three steps in one dialog: pick the two
// connections; the server checks each Project on the forge, a page at a time,
// and the rows say what it found; then one passkey moves the Projects shown
// as able to move, and the rows say how each ended.
//
// The passkey covers exactly the Projects the request names, with their
// repository ids, and the step-up dialog lists them. The server takes a
// limited number for one passkey, so a longer list is moved in parts, and the
// button says how many of them the next one moves.
import { createMemo, createSignal, For, onCleanup, Show } from "solid-js";
import { checkMoves, repairMoves, type Connection, type RepairMovesBody } from "../api/client";
import { RefusedError } from "../api/http";
import {
  checkedUpTo,
  moveSources,
  projects,
  repairBody,
  stateText,
  tally,
  withChecked,
  withLostAnswer,
  withRepaired,
  type MoveRow,
  type MoveState,
} from "../bulk-moves";
import { refetchDiagnoses } from "../open-repairs";
import { moveCandidates } from "../repairs";
import BusyButton, { useBusy } from "./BusyButton";
import { DetailItem, DetailRow, DetailRows } from "./DetailRows";
import { Field, Select } from "./Field";
import Modal, { ModalMessage } from "./Modal";
import Pill, { type PillTone } from "./Pill";

const TONE: Record<MoveState, PillTone> = {
  ready: "accent",
  moved: "ok",
  refused: "danger",
  not_checked: "warn",
  unknown: "warn",
};

export default function MoveProjects(props: { org: string; connections: Connection[]; onClose: () => void }) {
  const sources = createMemo(() => moveSources(props.connections));
  const [from, setFrom] = createSignal(moveSources(props.connections)[0]?.id ?? "");
  const targets = createMemo(() => {
    const current = props.connections.find((c) => c.id === from());
    return current ? moveCandidates(props.connections, current) : [];
  });
  const [picked, setPicked] = createSignal("");
  // The pick, while the connection moved from still offers it.
  const to = () => targets().find((c) => c.id === picked())?.id ?? targets()[0]?.id ?? "";

  // `null` until a check answered.
  const [rows, setRows] = createSignal<MoveRow[] | null>(null);
  const [total, setTotal] = createSignal(0);
  const [limit, setLimit] = createSignal(0);
  const [notes, setNotes] = createSignal<string[]>([]);
  const [message, setMessage] = createSignal<string | null>(null);
  const busy = useBusy();
  let closed = false;
  onCleanup(() => (closed = true));

  const unchecked = () => (rows() ?? []).some((r) => r.state === "not_checked");
  const unknown = () => (rows() ?? []).some((r) => r.state === "unknown");
  const body = createMemo(() => repairBody(rows() ?? [], limit()));
  const readyCount = () => (rows() ?? []).filter((r) => r.state === "ready").length;

  /** Check from `after`, page by page, until none is left, the server stops,
   *  or the dialog closes. A page adds to `kept`. */
  const check = (kept: MoveRow[], after?: string) =>
    busy.run("check", async () => {
      setMessage(null);
      let all = kept;
      let next = after;
      try {
        for (;;) {
          const page = await checkMoves(props.org, from(), to(), next);
          if (closed) return;
          all = withChecked(all, page);
          setRows(all);
          // The Projects moved here before are not bound through it any more.
          setTotal(page.total + all.filter((r) => r.state === "moved").length);
          setLimit(page.moved_per_request);
          setNotes(page.notes);
          if (page.stopped) {
            setMessage(`The check stopped: ${page.stopped}.`);
            break;
          }
          if (!page.resume_after || page.resume_after === next) break;
          next = page.resume_after;
        }
      } catch (e) {
        const why = e instanceof Error ? e.message : "the server did not answer";
        setMessage(all.length > 0 ? `The check stopped after ${projects(all.length)}: ${why}` : why);
      } finally {
        // Each Project that can move is an open Repair on the page now.
        void refetchDiagnoses();
      }
    });

  const move = (asked: RepairMovesBody) =>
    busy.run("move", async () => {
      setMessage(null);
      try {
        const done = await repairMoves(props.org, asked);
        setRows((r) => withRepaired(r ?? [], done));
        setNotes(done.notes);
        if (done.stopped) setMessage(`The move stopped: ${done.stopped}.`);
      } catch (e) {
        if (e instanceof RefusedError && e.status < 500 && e.status !== 408) {
          // Refused as a whole, or the passkey was cancelled: nothing moved.
          setMessage(e.message);
          return;
        }
        setRows((r) => withLostAnswer(r ?? [], asked));
        setMessage("The answer did not arrive, so some of these Projects may have moved. Check again: those that moved are not listed any more.");
      } finally {
        void refetchDiagnoses();
      }
    });

  const moveLabel = () => {
    const n = body()?.projects.length ?? 0;
    return n < readyCount() ? `Move ${n} of ${projects(readyCount())}` : `Move ${projects(n)}`;
  };
  const checkedCount = () => (rows() ?? []).filter((r) => r.state !== "not_checked").length;
  const progress = () => (rows() ? `Checked ${checkedCount()} of ${total()}…` : "Reading the forge…");

  return (
    <Modal
      title="Move Projects to another connection"
      purpose="Each Project of the connection is checked on the forge through the new one: it must answer the same repository id, owned by the same account. Nothing moves until you confirm the list with your passkey."
      size="wide"
      busy={busy.busy("move")}
      onClose={props.onClose}
      footer={
        <>
          <Show when={message()}>
            <ModalMessage>{message()}</ModalMessage>
          </Show>
          <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={busy.busy("move")}>
            {rows() ? "Close" : "Cancel"}
          </button>
          <Show when={!rows() || unchecked() || unknown() || busy.busy("check")}>
            <BusyButton
              class={rows() ? "btn btn-ghost" : "btn btn-primary"}
              type="button"
              busy={busy.busy("check")}
              busyLabel={progress()}
              disabled={!to() || busy.busy("move")}
              onClick={() => void (unknown() ? check([]) : check(rows() ?? [], checkedUpTo(rows() ?? [])))}
            >
              {!rows() ? "Check the moves" : unknown() ? "Check again" : "Check the rest"}
            </BusyButton>
          </Show>
          <Show when={body()}>
            {(b) => (
              <BusyButton
                class="btn btn-danger"
                type="button"
                busy={busy.busy("move")}
                busyLabel="Moving…"
                disabled={busy.busy("check")}
                onClick={() => void move(b())}
              >
                {moveLabel()}
              </BusyButton>
            )}
          </Show>
        </>
      }
    >
      <Show
        when={rows()}
        fallback={
          <>
            <Field label="From" help="The connection whose Projects move.">
              <Select mono value={from()} onValue={setFrom} disabled={busy.busy("check")}>
                <For each={sources()}>
                  {(c) => (
                    <option value={c.id}>
                      {c.id} ({projects(c.enabled_repos)})
                    </option>
                  )}
                </For>
              </Select>
            </Field>
            <Field label="To" help="The org's other connections to the same forge and account.">
              <Select mono value={to()} onValue={setPicked} disabled={busy.busy("check")}>
                <For each={targets()}>
                  {(c) => (
                    <option value={c.id}>
                      {c.id}
                      {c.account_login ? ` (${c.account_login})` : ""}
                    </option>
                  )}
                </For>
              </Select>
            </Field>
          </>
        }
      >
        {(list) => (
          <>
            <p class="dlg-text">
              From <span class="mono">{from()}</span> to <span class="mono">{to()}</span>. {tally(list())}.
            </p>
            <Show when={body() && body()!.projects.length < readyCount()}>
              <p class="dlg-text">
                One passkey moves the first {body()!.projects.length} Projects that can move. Confirm again for the
                rest.
              </p>
            </Show>
            <For each={notes()}>{(line) => <p class="dlg-text">{line}</p>}</For>
            <DetailRows list="Projects to move">
              <For each={list()}>
                {(r) => (
                  <DetailItem>
                    <DetailRow
                      label={
                        <span class="mono">
                          {r.owner}/{r.name}
                        </span>
                      }
                      note={r.move ? `repository id ${r.move.facts.forge_repo_id}` : undefined}
                    >
                      <Pill tone={TONE[r.state]}>{stateText(r.state)}</Pill>
                      <Show when={r.message}>
                        <div>{r.message}</div>
                      </Show>
                      <For each={r.followUp}>{(line) => <div>{line}</div>}</For>
                    </DetailRow>
                  </DetailItem>
                )}
              </For>
            </DetailRows>
          </>
        )}
      </Show>
    </Modal>
  );
}
