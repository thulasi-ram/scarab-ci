// The Run page's gate bar: one row per gate awaiting a decision (a run can
// suspend on more than one, and "approve" has to say WHICH), each with its
// kind, what it waits on, its clocks, the note its last approve or reject
// left, and its own Approve and Reject. There is no run-level "approve"
// button, which would be ambiguous about what it approved. Reject is offered
// for every gate kind; a gate whose needs are unmet lists with both disabled.
import { createSignal, For, Show } from "solid-js";
import { approveGate, rejectGate, type StepStatus } from "../api/client";
import ConditionReads from "./ConditionReads";
import {
  actionableGateIds,
  actionableGates,
  addedByEnvironment,
  approvalNote,
  approvalReleaseIn,
  conditionNotApproved,
  conditionReadItems,
  conditionVerdictText,
  gateBlockers,
  gateNoteFor,
  gateNoteOn,
  gateWaitHint,
  isApprovable,
  isOwnRun,
  isRejectable,
  openWait,
  pluginGateLeft,
  rejectReasonError,
  selfApprovalText,
  stepGateEnvironment,
  stepGateKind,
  type GateNote,
  type RunEnvironmentLike,
} from "../gates";
import { clock, clockLow, gateConnections, GATE_CONNECTION_TITLE } from "../run-origin";
import { GateKindChip } from "./GateInbox";
import { clockTime } from "../fmt";
import Icon from "./Icon";
import BusyButton, { useBusy } from "./BusyButton";

// The wait a decision names: the open wait the page shows. With none (a
// Rerun armed the gate and its new wait has not opened yet) nothing is sent.
const NO_OPEN_WAIT = "its wait has not opened yet; try again in a moment";

export default function RunGateBar(props: {
  runId: string;
  /** The run's steps, as last read. */
  steps: StepStatus[];
  /** The Environment the Run names, with its display name. */
  environment: RunEnvironmentLike | null;
  /** The page's 1 s clock, in ms. */
  now: number;
  /** An older version is in view: the rows are hidden but keep their space. */
  hidden: boolean;
  /** Read the run again after a decision was recorded. A failure leaves the
   *  note; the page's poll reads again. */
  onDecided: () => Promise<void>;
}) {
  // Each gate's last approve/reject note, kept with its wait (gateNoteFor).
  const [gateNotes, setGateNotes] = createSignal<Record<string, GateNote>>({});
  // Reject: the gate whose in-page reason form is open, its draft reason, and
  // the wait it rejects. Confirmation is the form itself (a required reason
  // and an explicit second click), never a browser `confirm()`, which the
  // embedded viewers refuse.
  const [rejectFor, setRejectFor] = createSignal<string | null>(null);
  const [rejectReason, setRejectReason] = createSignal("");
  // Taken when the form opened: a poll that brings a new wait while the
  // reason is typed does not move it.
  const [rejectWait, setRejectWait] = createSignal<string | null>(null);
  // Approve and Reject run per gate, keyed by its id: a request on one gate
  // leaves the other gates' buttons alone.
  const gateActs = useBusy();

  const pendingGates = () => actionableGates(props.steps);
  // The bar iterates IDs, which survive a poll that replaces every step
  // object, so an open row (and its Reject form) is never re-mounted.
  const pendingGateIds = () => actionableGateIds(props.steps);
  const gateStep = (gid: string) => pendingGates().find((s) => s.id === gid);
  const needOf = (step: string) => props.steps.find((s) => s.id === step);
  const blockersOf = (g: StepStatus) => gateBlockers(g, needOf);
  const blockedTitle = (g: StepStatus) => `blocked — ${blockersOf(g).join(", ")} has not succeeded`;

  const noteGate = (step: string, text: string) =>
    setGateNotes({ ...gateNotes(), [step]: gateNoteOn(gateStep(step) ?? {}, text) });

  // The decision is recorded whether or not the read after it works.
  const readAgain = async () => {
    try {
      await props.onDecided();
    } catch {
      // The page's poll reads the run again.
    }
  };

  function onApprove(step: string) {
    const wait = openWait(gateStep(step) ?? {});
    if (wait === null) {
      noteGate(step, NO_OPEN_WAIT);
      return;
    }
    void gateActs.run(step, async () => {
      try {
        const res = await approveGate(props.runId, step, wait);
        // `released: false` is normal: the approval counted, and either more
        // approvals are needed or the wait timer still runs.
        noteGate(step, approvalNote(res, (ms) => clockTime(ms, { now: props.now })));
      } catch (e) {
        noteGate(step, e instanceof Error ? e.message : "approve failed");
        return;
      }
      await readAgain();
    });
  }

  function openReject(step: string) {
    setRejectFor(step);
    setRejectReason("");
    setRejectWait(openWait(gateStep(step) ?? {}));
  }

  function onReject(step: string) {
    const reason = rejectReason();
    const invalid = rejectReasonError(reason);
    if (invalid) {
      noteGate(step, invalid);
      return;
    }
    const wait = rejectWait() ?? openWait(gateStep(step) ?? {});
    if (wait === null) {
      noteGate(step, NO_OPEN_WAIT);
      return;
    }
    void gateActs.run(step, async () => {
      try {
        await rejectGate(props.runId, step, wait, reason.trim());
      } catch (e) {
        // The server's own words; the reason form stays open to fix and retry.
        noteGate(step, e instanceof Error ? e.message : "reject failed");
        return;
      }
      noteGate(step, "rejected");
      // The form closes once the run is read again, so its button shows the
      // request running until then.
      await readAgain();
      setRejectFor(null);
      setRejectReason("");
    });
  }

  return (
    <div class="gate-bar" classList={{ reserved: props.hidden }} aria-hidden={props.hidden ? "true" : undefined}>
      {/* Keyed by gate ID: a poll replaces every step object, and a row
          keyed by object would re-mount an open Reject form. */}
      <For each={pendingGateIds()}>
        {(gid) => (
          <Show when={gateStep(gid)}>
            {(g) => (
              <div class="gate-row" classList={{ blocked: blockersOf(g()).length > 0 }}>
                <Icon icon="shield-check" size={14} class="gate-ico" />
                <GateKindChip kind={stepGateKind(g())} />
                {/* The step says which gate, so it shows only when two or
                    more wait. */}
                <Show when={pendingGates().length > 1}>
                  <span class="gate-step mono">{g().id}</span>
                </Show>
                <Show when={stepGateEnvironment(g(), props.environment)}>
                  {(text) => (
                    <span
                      class="gate-env"
                      title={
                        addedByEnvironment(g()) !== null
                          ? "The pipeline has no approval gate here: the environment added this one. Its approvers release it."
                          : "A step after this gate uses the environment's authority (its secrets, a privilege grant, a k8s_overlay, a write forge token or the deploy mark): its approvers release it."
                      }
                    >
                      {text()}
                    </span>
                  )}
                </Show>
                <span class="gate-hint" title={gateWaitHint(g(), needOf)}>
                  {gateWaitHint(g(), needOf)}
                </span>
                <Show when={selfApprovalText(g())}>{(text) => <span class="gate-note">{text()}</span>}</Show>
                {/* Its approve_when did not approve it when it was reached:
                    the condition, what it read, and why. A value too long
                    for the line (a whole list) goes below, indented, in a
                    box that scrolls. */}
                <Show when={conditionNotApproved(g())}>
                  {(c) => (
                    <ConditionReads
                      class="gate-cond"
                      lead={<span class="mono">{c().expression}</span>}
                      reads={conditionReadItems(c().values)}
                      verdict={conditionVerdictText(c())}
                    />
                  )}
                </Show>
                <Show when={approvalReleaseIn(g(), props.now)}>
                  {(left) => (
                    <span class="gate-clock">
                      releases at <b class="mono">{clockTime(g().approval_release_at!, { now: props.now })}</b> · in{" "}
                      <b class="mono">{clock(left())}</b>
                    </span>
                  )}
                </Show>
                <Show when={g().plugin_gate}>
                  {(pg) => (
                    <>
                      <span class="gate-who">
                        {pg().releaser}/{pg().gate}
                      </span>
                      <Show when={gateConnections(pg().connections)}>
                        {(c) => (
                          <span class="gate-conn" title={GATE_CONNECTION_TITLE}>
                            {c().label}{" "}
                            <For each={c().items}>
                              {(it, i) => (
                                <>
                                  {i() > 0 ? ", " : ""}
                                  {it.slot ? `${it.slot}: ` : ""}
                                  <b class="mono">{it.name}</b>
                                </>
                              )}
                            </For>
                          </span>
                        )}
                      </Show>
                      <Show when={pluginGateLeft(g(), props.now) != null}>
                        <span class="gate-clock" classList={{ low: clockLow(pluginGateLeft(g(), props.now)!) }}>
                          expires in <b class="mono">{clock(pluginGateLeft(g(), props.now)!)}</b>
                        </span>
                      </Show>
                      <Show when={pg().plugin_state === "killed"}>
                        <span class="gate-note" style={{ color: "var(--danger)" }}>
                          {pg().installation} is killed: this gate waits for its expiry or a reject
                        </span>
                      </Show>
                      <Show when={pg().plugin_state === "unreadable"}>
                        <span class="gate-note" style={{ color: "var(--danger)" }}>
                          this server cannot read {pg().installation}: this gate waits until it can, its expiry or a
                          reject
                        </span>
                      </Show>
                    </>
                  )}
                </Show>
                <Show when={gateNoteFor(g(), gateNotes()[g().id])}>
                  {(note) => <span class="gate-note">{note()}</span>}
                </Show>
                <Show
                  when={rejectFor() === g().id}
                  fallback={
                    <span class="gate-actions">
                      <button
                        class="btn btn-sm btn-ghost"
                        onClick={() => openReject(g().id)}
                        disabled={gateActs.busy(g().id) || !isRejectable(g(), needOf)}
                        title={
                          blockersOf(g()).length > 0
                            ? blockedTitle(g())
                            : `reject ${g().id} — fail it with a reason; the run fails`
                        }
                      >
                        Reject
                      </button>
                      <Show when={isApprovable(g())}>
                        <BusyButton
                          class="btn btn-sm btn-primary"
                          onClick={() => onApprove(g().id)}
                          busy={gateActs.busy(g().id)}
                          busyLabel="Approving…"
                          disabled={blockersOf(g()).length > 0 || isOwnRun(g())}
                          title={
                            blockersOf(g()).length > 0
                              ? blockedTitle(g())
                              : isOwnRun(g())
                                ? "you started or reran this run"
                                : `approve ${g().id}`
                          }
                        >
                          Approve
                        </BusyButton>
                      </Show>
                    </span>
                  }
                >
                  {/* The in-page confirm: a required reason, then an explicit
                      "Reject gate". */}
                  <form
                    class="gate-reject"
                    onSubmit={(e) => {
                      e.preventDefault();
                      onReject(g().id);
                    }}
                  >
                    <input
                      class="input input-sm"
                      type="text"
                      required
                      maxlength={1024}
                      placeholder="why reject? (required)"
                      aria-label={`reason for rejecting ${g().id}`}
                      value={rejectReason()}
                      onInput={(e) => setRejectReason(e.currentTarget.value)}
                      ref={(el) => queueMicrotask(() => el.focus())}
                    />
                    <BusyButton
                      type="submit"
                      class="btn btn-sm btn-danger"
                      busy={gateActs.busy(g().id)}
                      busyLabel="Rejecting gate…"
                      disabled={rejectReasonError(rejectReason()) !== null}
                    >
                      Reject gate
                    </BusyButton>
                    <button
                      type="button"
                      class="btn btn-sm btn-ghost"
                      onClick={() => setRejectFor(null)}
                      disabled={gateActs.busy(g().id)}
                    >
                      Cancel
                    </button>
                  </form>
                </Show>
              </div>
            )}
          </Show>
        )}
      </For>
    </div>
  );
}
