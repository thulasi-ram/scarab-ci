import { describe, it, expect } from "vitest";
import {
  canAskAnyway,
  conditionReadItems,
  skipConditionLines,
  waitingCutText,
  isGateOpen,
  isApprovable,
  gateBlockers,
  approvableGates,
  gateStatus,
  gateStatusText,
  currentResolution,
  isRejectable,
  actionableGateIds,
  actionableGates,
  rejectReasonError,
  gateWaitHint,
  isOwnRun,
  selfApprovalText,
  inboxRuns,
  agentForSegments,
  arrivedKeys,
  delegation,
  gateKindLabel,
  stepGateKind,
  stepGateEnvironment,
  gateWaitParts,
  groupWaitingByRun,
  listedGateKey,
  failedOutcomeSegments,
  failedSummarySegments,
  segmentsText,
  addedByEnvironment,
  approvalNote,
  approvalReleaseIn,
  environmentGateLabel,
  isEnvironmentApprovalGate,
  gateNoteFor,
  gateNoteOn,
  needMet,
  openWait,
  type NeedLike,
  expiryWaitSecs,
  rejecterSegments,
  waitText as writtenWait,
  conditionNotApproved,
  gateConditionLines,
} from "./gates";
import { mockRuns } from "./mock/runs";
import { tryWords, waitApprovers } from "./run-tabs";
import { ev, transitioned } from "./event-fixtures";

/** A step lookup over plain statuses: what the Run page looks needs up in. */
const byStatus =
  (statuses: Record<string, string>) =>
  (id: string): NeedLike | undefined =>
    statuses[id] === undefined ? undefined : { status: statuses[id]! };

const gate = (id: string, status: string, kind = "manual", needs: string[] = []) => ({
  id,
  status,
  gate: kind,
  needs,
});

describe("isGateOpen", () => {
  it("is false for a plain step, whatever its status", () => {
    // The discriminator is `gate`, not the status: a pending ordinary step is
    // pending because it has not started, which is not a decision to make.
    expect(isGateOpen({ status: "pending" })).toBe(false);
    expect(isGateOpen({ status: "running" })).toBe(false);
  });

  it("accepts every status a gate can legitimately hold", () => {
    // `pending` is what the server emits; `ready` is a real StepStatus variant;
    // `waiting` is mock-only fiction we tolerate so mock mode renders.
    for (const s of ["pending", "ready", "waiting"]) {
      expect(isGateOpen(gate("approve", s))).toBe(true);
    }
  });

  it("is false once the gate has settled", () => {
    // release_gate records Pending -> Succeeded, so a succeeded gate is exactly
    // the released one — re-offering it would 409.
    for (const s of ["succeeded", "failed", "skipped", "cancelled"]) {
      expect(isGateOpen(gate("approve", s))).toBe(false);
    }
  });
});

describe("isApprovable", () => {
  it("covers manual gates only", () => {
    // timer releases itself; external needs a signed token. Offering
    // Approve on either would always fail.
    expect(isApprovable(gate("g", "pending", "manual"))).toBe(true);
    expect(isApprovable(gate("g", "pending", "timer"))).toBe(false);
    expect(isApprovable(gate("g", "pending", "external"))).toBe(false);
  });
});

describe("gateBlockers", () => {
  const statuses: Record<string, string> = {
    build: "succeeded",
    test: "running",
    lint: "failed",
  };
  const statusOf = byStatus(statuses);

  it("is empty when every need succeeded — the only approvable state", () => {
    expect(gateBlockers(gate("g", "pending", "manual", ["build"]), statusOf)).toEqual([]);
  });

  it("names unmet needs, so 'not your turn yet' is distinguishable from 'yours'", () => {
    expect(gateBlockers(gate("g", "pending", "manual", ["build", "test"]), statusOf)).toEqual([
      "test",
    ]);
  });

  it("counts a FAILED need as blocking, not as resolved", () => {
    // Only `succeeded` clears a need. A failed upstream must never read as
    // "ready for your approval".
    expect(gateBlockers(gate("g", "pending", "manual", ["lint"]), statusOf)).toEqual(["lint"]);
  });

  it("treats an unknown need as blocking", () => {
    expect(gateBlockers(gate("g", "pending", "manual", ["ghost"]), statusOf)).toEqual(["ghost"]);
  });

  // Flow audit B2: the server opens a gate's wait once each need succeeded
  // or failed with an exit code its author allowed (`meets_needs`), and the
  // run detail sends such a need as `failed` with `allowed_failure: true`.
  // Counting it as a blocker disabled Approve and Reject on a gate that waits.
  it("counts an allowed failure as met, as the server does", () => {
    const steps: Record<string, NeedLike> = {
      lint: { status: "failed", allowed_failure: true },
      build: { status: "succeeded" },
      flaky: { status: "failed" },
      skipped: { status: "skipped" },
      cancelled: { status: "cancelled" },
    };
    const need = (id: string) => steps[id];
    const approve = gate("approve-prod", "pending", "manual", ["lint", "build"]);
    expect(gateBlockers(approve, need)).toEqual([]);
    expect(isRejectable(approve, need)).toBe(true);
    expect(gateWaitHint(approve, need)).toBe("waiting for a decision");
    expect(gateBlockers(gate("g", "pending", "manual", ["flaky", "skipped", "cancelled"]), need)).toEqual([
      "flaky",
      "skipped",
      "cancelled",
    ]);
    expect(needMet(undefined)).toBe(false);
  });
});

describe("approvableGates", () => {
  it("returns EVERY open manual gate, not just the first", () => {
    // The multi-gate case this UI exists for: a fan-out where two branches each
    // end in their own approval. A run-level action could not express this.
    const steps = [
      gate("approve-eu", "pending"),
      gate("build", "succeeded", "manual"),
      gate("approve-us", "ready"),
      { id: "compile", status: "pending" },
      gate("auto", "pending", "timer"),
    ];
    expect(approvableGates(steps).map((s) => s.id)).toEqual(["approve-eu", "approve-us"]);
  });

  it("is empty for a run with no gates", () => {
    expect(approvableGates([{ id: "a", status: "running" }])).toEqual([]);
  });
});

// --- slice b, criterion 5: verdicts and reject -----------------------------

const resolved = (passed: boolean, over: Record<string, unknown> = {}) => ({
  id: "live",
  status: passed ? "succeeded" : "failed",
  gate: "external",
  needs: ["bump"],
  attempt_list: [{ id: "a1" }],
  gate_resolution: {
    passed,
    reason: passed ? "smoke tests green" : "ImagePullBackOff",
    attempt: "a1",
  },
  ...over,
});

describe("gateStatus", () => {
  it("shows a passed verdict with its reason", () => {
    expect(gateStatus(resolved(true))).toEqual({
      tone: "passed",
      text: "passed: smoke tests green",
    });
  });

  it("shows a failed verdict with its reason", () => {
    expect(gateStatus(resolved(false))).toEqual({ tone: "failed", text: "failed: ImagePullBackOff" });
  });

  it("names who rejected a gate", () => {
    const s = resolved(false, {
      gate: "manual",
      gate_resolution: { passed: false, reason: "wrong build", attempt: "a1", by: "j.lee" },
    });
    expect(gateStatusText(s)).toBe("failed: wrong build (rejected by j.lee)");
  });

  it("has nothing to say for a plain step or an open manual gate", () => {
    expect(gateStatus({ status: "running" })).toBeNull();
    expect(gateStatus(gate("approve", "pending"))).toBeNull();
  });

  // Ticket 8b012f9: a released manual gate read "passed: released".
  it("names who approved a manual gate an approval released", () => {
    const approved = (reason: string, by?: string) =>
      resolved(true, { gate: "manual", gate_resolution: { passed: true, reason, attempt: "a1", by } });
    expect(gateStatusText(approved("released"), ["a.kim", "b.lee"])).toBe("approved by a.kim, b.lee");
    // The events are not in yet.
    expect(gateStatusText(approved("released"))).toBe("approved");
    expect(gateStatusText(approved("approved; the Environment's wait timer ran out"), ["a.kim"])).toBe(
      "approved by a.kim",
    );
    // A plugin's verdict names the plugin, not an approval.
    expect(gateStatusText(approved("released by plugin:argocd", "plugin:argocd"), ["a.kim"])).toBe(
      "passed: released by plugin:argocd",
    );
  });

  it("keeps passed for the gates no approval releases", () => {
    const timer = resolved(true, {
      gate: "timer",
      gate_resolution: { passed: true, reason: "timer elapsed (60s after its needs finished)", attempt: "a1" },
    });
    expect(gateStatusText(timer, ["a.kim"])).toBe("passed: timer elapsed (60s after its needs finished)");
    const external = resolved(true, { gate_resolution: { passed: true, reason: "released", attempt: "a1" } });
    expect(gateStatusText(external, ["a.kim"])).toBe("passed: released");
  });

  it("names only the approvals of the wait the verdict closed", () => {
    const events = [
      ev(1, { GateApproved: { step: "approve", by: "a.kim" } }),
      ev(2, { GateResolved: { step: "approve", attempt: "a1", passed: false, reason: "no", by: "b.lee" } }),
      transitioned(3, "approve", "failed", "pending"),
      ev(4, { GateApproved: { step: "approve", by: "c.diaz" } }),
      ev(5, { GateResolved: { step: "approve", attempt: "a2", passed: true, reason: "released" } }),
    ];
    const step = {
      id: "approve",
      status: "succeeded",
      gate: "manual",
      attempt_list: [{ id: "a1" }, { id: "a2" }],
      gate_resolution: { passed: true, reason: "released", attempt: "a2" },
    };
    expect(gateStatusText(step, waitApprovers(events, "approve", "a2"))).toBe("approved by c.diaz");
  });
});

describe("currentResolution", () => {
  it("drops a verdict the gate was re-armed past", () => {
    // A retry minted a2 and the gate waits again: the a1 verdict is history.
    const retried = resolved(false, { status: "pending", attempt_list: [{ id: "a1" }, { id: "a2" }] });
    expect(currentResolution(retried)).toBeNull();
    // A rerun put it back to pending before minting: still not current.
    expect(currentResolution(resolved(true, { status: "pending" }))).toBeNull();
    // A settled gate whose verdict closed a1 but whose latest attempt is a2.
    expect(currentResolution(resolved(true, { attempt_list: [{ id: "a1" }, { id: "a2" }] }))).toBeNull();
  });

  it("keeps the verdict of a settled gate's latest attempt", () => {
    expect(currentResolution(resolved(true))?.passed).toBe(true);
  });
});

describe("isRejectable", () => {
  const statusOf = byStatus({ bump: "succeeded", test: "running" });

  it("covers every gate kind once its needs succeeded", () => {
    for (const kind of ["manual", "timer", "external", "plugin"]) {
      expect(isRejectable(gate("g", "pending", kind, ["bump"]), statusOf)).toBe(true);
    }
  });

  it("is false while a need is unfinished — the server 409s 'not reached yet'", () => {
    expect(isRejectable(gate("g", "pending", "external", ["test"]), statusOf)).toBe(false);
  });

  it("is false for a settled gate and for a plain step", () => {
    expect(isRejectable(gate("g", "failed", "manual", ["bump"]), statusOf)).toBe(false);
    expect(isRejectable({ status: "pending", needs: ["bump"] }, statusOf)).toBe(false);
  });
});

describe("actionableGates", () => {
  it("lists every open gate a human can approve or reject, timer and external included", () => {
    const steps = [
      gate("approve", "pending"),
      gate("wait", "pending", "timer"),
      gate("live", "pending", "external"),
      gate("done", "succeeded", "external"),
      { id: "build", status: "pending" },
    ];
    expect(actionableGates(steps).map((s) => s.id)).toEqual(["approve", "wait", "live"]);
  });
});

describe("actionableGateIds", () => {
  it("is the same ids, in step order, across polls that replace every step object", () => {
    // Two polls of one run: fresh objects, same gates. The gate bar keys its
    // rows by these, so an open Reject form survives the second poll.
    const poll = () => [gate("approve", "pending"), gate("live", "pending", "external")];
    const first = poll();
    const second = poll();
    expect(first[1]).not.toBe(second[1]);
    expect(actionableGateIds(first)).toEqual(["approve", "live"]);
    expect(actionableGateIds(second)).toEqual(actionableGateIds(first));
  });
});

describe("rejectReasonError", () => {
  it("requires a reason once trimmed", () => {
    expect(rejectReasonError("")).toBe("a reason is required");
    expect(rejectReasonError("   ")).toBe("a reason is required");
    expect(rejectReasonError(" wrong build ")).toBeNull();
  });

  it("bounds it in bytes, as the server does", () => {
    expect(rejectReasonError("x".repeat(1024))).toBeNull();
    expect(rejectReasonError("x".repeat(1025))).toBe("at most 1024 bytes");
    // 342 three-byte characters = 1026 bytes, though only 342 chars.
    expect(rejectReasonError("€".repeat(342))).toBe("at most 1024 bytes");
  });
});

describe("gateWaitHint", () => {
  const statusOf = (s: string) => ({ status: s === "bump" ? "succeeded" : "running" });

  it("says what an external gate waits for once reached", () => {
    expect(gateWaitHint(gate("live", "pending", "external", ["bump"]), statusOf)).toBe(
      "waiting for an external release",
    );
  });

  it("names unmet needs first", () => {
    expect(gateWaitHint(gate("live", "pending", "external", ["test"]), statusOf)).toBe("waiting on test");
  });

  it("says a plugin gate waits for its plugin, which no person can pass", () => {
    expect(gateWaitHint(gate("live", "pending", "plugin", ["bump"]), statusOf)).toBe("waiting for its plugin");
    // The plugin's latest note says why (shown as text).
    const noted = { ...gate("live", "pending", "plugin", ["bump"]), gate_note: { note: "awaiting auto-sync", at: 1 } };
    expect(gateWaitHint(noted, statusOf)).toBe("waiting for its plugin · awaiting auto-sync");
    expect(isApprovable(gate("live", "pending", "plugin"))).toBe(false);
  });
});

// --- git-bug c489346: the dashboard inbox follows reached gates -------------

describe("inboxRuns", () => {
  it("includes a RUNNING run whose gate is reached while a sibling still runs", () => {
    const running = { id: "r1", status: "running", waiting_gates: [{ step: "approve", kind: "manual", since: 1 }] };
    expect(inboxRuns([running])).toEqual([running]);
  });

  it("leaves out a running run with no waiting gate, and terminal runs", () => {
    expect(
      inboxRuns([
        { status: "running" },
        { status: "running", waiting_gates: [] },
        { status: "succeeded" },
      ]),
    ).toEqual([]);
  });

  it("still lists a suspended run an older server sends without waiting_gates", () => {
    expect(inboxRuns([{ status: "suspended" }])).toHaveLength(1);
  });

  it("over the mock: both suspended runs and the running one with a reached gate", () => {
    const ids = inboxRuns(mockRuns).map((r) => r.id);
    expect(ids).toEqual([
      "01984f10a1b24c7e8f0012ab34cd56ef",
      "01984f22bb334d8e9a1122cd44ef6600",
      "01984f35cc445e9fab2233de55f07711",
    ]);
  });
});

describe("Environment approval gates", () => {
  const prod = { name: "production", display_name: "Production" };
  const authored = { ...gate("approve", "pending", "manual", ["build"]), environment_approval_gate: true };
  const added = {
    ...gate("environment-approval", "pending", "manual", ["build"]),
    environment_approval_gate: true,
    origin: [{ kind: "environment", name: "production" }],
  };
  const plain = { ...gate("qa", "pending", "manual", ["build"]), environment_approval_gate: false };
  const statusOf = (s: string) => ({ status: s === "build" ? "succeeded" : "pending" });

  it("names the Environment by its display name and its name, and the one that added a gate", () => {
    expect(environmentGateLabel(authored, prod)).toBe("Environment approval gate · Production (production)");
    expect(environmentGateLabel(added, prod)).toBe(
      "Environment approval gate · added by Production (production)",
    );
    // A display name cannot pass prod off as another Environment.
    expect(environmentGateLabel(authored, { name: "production", display_name: "Staging" })).toBe(
      "Environment approval gate · Staging (production)",
    );
    expect(environmentGateLabel(authored, { name: "production", display_name: "production" })).toBe(
      "Environment approval gate · production",
    );
    expect(environmentGateLabel(authored, { name: "production" })).toBe(
      "Environment approval gate · production",
    );
    expect(addedByEnvironment(added)).toBe("production");
    expect(addedByEnvironment(authored)).toBeNull();
  });

  it("gives a plain gate no label and no mention of approvers", () => {
    expect(isEnvironmentApprovalGate(plain)).toBe(false);
    expect(environmentGateLabel(plain, prod)).toBeNull();
    expect(gateWaitHint(plain, statusOf)).toBe("waiting for a decision");
    expect(gateWaitHint({ ...authored, approvers_needed: true }, statusOf)).toBe(
      "waiting for the environment's approvers",
    );
    // An Environment with no approvers: the first approval releases it.
    expect(gateWaitHint(authored, statusOf)).toBe("waiting for a decision");
  });

  it("says whose approval does not count, and why", () => {
    const own = { asked_by: ["alice"], you_asked: false, starter_unknown: false, two_people_needed: false, nobody_left: false };
    const of = (p: Partial<typeof own>) => selfApprovalText({ ...authored, self_approval: { ...own, ...p } });
    expect(selfApprovalText(authored)).toBeNull();
    expect(of({})).toBe("alice started or reran this run, so an approval from alice does not count.");
    expect(of({ you_asked: true, nobody_left: true })).toBe(
      "You started or reran this run, so your approval does not count. No other approver can release this gate. An admin has to add one.",
    );
    expect(of({ asked_by: [], starter_unknown: true, two_people_needed: true })).toBe(
      "Scarab does not know who started this run, so two different people must approve.",
    );
    expect(of({ asked_by: [], starter_unknown: true })).toBe(
      "Scarab does not know who started this run. Whoever approves it may have started it.",
    );
    // A schedule: nobody is left out.
    expect(of({ asked_by: [] })).toBeNull();
    expect(isOwnRun({ ...authored, self_approval: { ...own, you_asked: true } })).toBe(true);
    expect(gateWaitHint({ ...authored, self_approval: own }, statusOf)).toBe(
      "waiting for somebody who did not start the run",
    );
  });

  it("a Run page gate row names the kind once, then the Environment", () => {
    expect(stepGateKind(added)).toBe("environment_approval");
    expect(stepGateEnvironment(added, prod)).toBe("added by Production (production)");
    expect(stepGateKind(authored)).toBe("environment_approval");
    expect(stepGateEnvironment(authored, prod)).toBe("Production (production)");
    expect(stepGateKind(plain)).toBe("manual");
    expect(stepGateEnvironment(plain, prod)).toBeNull();
    const fork = { ...gate("trust-fork", "pending", "manual", []), origin: [{ kind: "fork_run_approval_gate", name: "" }] };
    expect(stepGateKind(fork)).toBe("fork_approval");
    expect(stepGateKind(gate("wait", "pending", "timer", []))).toBe("timer");
  });

  it("only a manual gate is one, whatever the mark says", () => {
    expect(isEnvironmentApprovalGate({ ...authored, gate: "external" })).toBe(false);
  });

  it("counts down to the release once the approvals are in, and not after", () => {
    const timed = { ...added, approval_release_at: 10_000 };
    expect(approvalReleaseIn(added, 0)).toBeNull();
    expect(approvalReleaseIn(timed, 4_000)).toBe(6_000);
    expect(approvalReleaseIn(timed, 12_000)).toBe(0);
    expect(approvalReleaseIn({ ...timed, status: "succeeded" }, 4_000)).toBeNull();
    expect(gateWaitHint(timed, statusOf)).toBe("approvals in · waiting for the wait timer");
  });

  it("words a 202 that did not release the gate as recorded, never as failed", () => {
    const at = (ms: number) => `t${ms}`;
    expect(approvalNote({ released: true }, at)).toBe("released");
    expect(approvalNote({ released: false, approvals: ["a"], releases_at: 99 }, at)).toBe(
      "approval recorded · the gate releases at t99, when the wait timer runs out",
    );
    expect(approvalNote({ released: false, approvals: ["a"] }, at)).toBe("1 approval recorded · awaiting more");
    // A forge team that could not be read: the server's sentence, as sent.
    const note = "The approval is recorded. GitHub did not answer, so Scarab cannot check who is in `acme/platform`.";
    expect(approvalNote({ released: false, approvals: ["a"], note }, at)).toBe(note);
  });
});

// Flow audit C11: the Run page kept a gate's note by step id, so a gate
// rejected and then armed again by a Rerun showed "rejected" (or "1 approval
// recorded") on its new wait.
describe("a gate's note belongs to the wait it was left on", () => {
  const attempt = (id: string, outcome: string) => ({ id, outcome });
  const waiting = { attempt_list: [attempt("a1", "running")] };
  const rejected = { attempt_list: [attempt("a1", "failed")] };
  const rearmed = { attempt_list: [attempt("a1", "failed")] }; // pending again, not reached yet
  const second = { attempt_list: [attempt("a1", "failed"), attempt("a2", "running")] };

  it("names the open wait only while its Attempt runs", () => {
    expect(openWait(waiting)).toBe("a1");
    expect(openWait(rejected)).toBeNull();
    expect(openWait({ attempt_list: [] })).toBeNull();
    expect(openWait({})).toBeNull();
  });

  it("shows a note on its own wait and not on a later one", () => {
    const note = { wait: openWait(waiting), text: "rejected" };
    expect(gateNoteFor(waiting, note)).toBe("rejected");
    expect(gateNoteFor(rearmed, note)).toBeNull();
    expect(gateNoteFor(second, note)).toBeNull();
    expect(gateNoteFor(second, { wait: "a2", text: "1 approval recorded · awaiting more" })).toBe(
      "1 approval recorded · awaiting more",
    );
    expect(gateNoteFor(waiting, undefined)).toBeNull();
  });

  // Review L4: Approve clicked after a Rerun re-armed the gate and before the
  // scheduler opened its new wait. The refusal was stored with no wait and
  // never shown.
  it("shows a note left while no wait was open, until the gate's Attempts change", () => {
    const refused = gateNoteOn(rearmed, "only an approver of `prod` may approve this gate");
    expect(gateNoteFor(rearmed, refused)).toBe("only an approver of `prod` may approve this gate");
    // The new wait opens: the note does not speak for it.
    expect(gateNoteFor(second, refused)).toBeNull();
    // That wait is rejected and a Rerun re-arms the gate again: no wait is
    // open, as when the note was left, and the note still does not come back.
    const rejectedAgain = { attempt_list: [attempt("a1", "failed"), attempt("a2", "failed")] };
    expect(gateNoteFor(rejectedAgain, refused)).toBeNull();
    // A note left on an open wait is unchanged.
    expect(gateNoteFor(waiting, gateNoteOn(waiting, "rejected"))).toBe("rejected");
    expect(gateNoteFor(rearmed, gateNoteOn(waiting, "rejected"))).toBeNull();
  });
});

// --- git-bug ffedf7e: the dashboard's gate lists -----------------------------

const wait = (o: Partial<Parameters<typeof gateWaitParts>[0]> = {}) => ({
  run_id: "r1",
  org: "acme",
  project: "web",
  step: "approve",
  kind: "manual",
  attempt: "a1",
  reached_at: 100,
  approvals: { given: 0, needed: 1 },
  ...o,
});
const waitText = (o: Parameters<typeof wait>[0]) => gateWaitParts(wait(o)).map(segmentsText);

describe("waiting gates", () => {
  it("groups the gates by Run, a Run in the place of its newest gate, aged by its oldest", () => {
    const groups = groupWaitingByRun([
      wait({ run_id: "a", step: "prod", reached_at: 300 }),
      wait({ run_id: "b", step: "fork", reached_at: 200 }),
      wait({ run_id: "a", step: "qa", reached_at: 100 }),
    ]);
    expect(groups.map((g) => [g.run.run_id, g.gates.map((x) => x.step), g.since])).toEqual([
      ["a", ["prod", "qa"], 100],
      ["b", ["fork"], 200],
    ]);
  });

  it("says what each kind waits for, item by item", () => {
    const approvals = { given: 1, needed: 2 };
    expect(waitText({ kind: "environment_approval", environment: "production", approvals })).toEqual([
      "production",
      "1 of 2 approvals",
    ]);
    expect(waitText({ kind: "environment_approval", approvals })).toEqual([
      "its Environment's approvers",
      "1 of 2 approvals",
    ]);
    // Fork code is not always a pull request, and whoever started the Run
    // may have dispatched it: the line claims neither.
    expect(waitText({ kind: "fork_approval", fork_author: "octo" })).toEqual(["code from a fork, started by octo"]);
    expect(waitText({ kind: "fork_approval" })).toEqual(["code from a fork"]);
    // The plugin's note is its own line under the gate, not part of this text.
    expect(waitText({ kind: "plugin", plugin: { name: "license-check" }, gate_note: { note: "3 of 9 checked" } })).toEqual(
      ["waiting for license-check"],
    );
    expect(waitText({ kind: "timer" })).toEqual(["waiting for its timer"]);
    expect(waitText({ kind: "manual" })).toEqual(["waiting for a decision"]);
  });

  it("gives a chip only to the kinds it knows", () => {
    expect(gateKindLabel("environment_approval")).toBe("Environment approval");
    expect(gateKindLabel("fork_approval")).toBe("fork approval");
    expect(gateKindLabel("quorum")).toBeNull();
  });

  it("marks as arrived only the rows the last poll did not hold, and none on the first load", () => {
    const keys = [wait({ step: "a" }), wait({ step: "b" })].map(listedGateKey);
    expect(arrivedKeys(null, keys)).toEqual(new Set());
    expect(arrivedKeys(new Set([keys[0]!]), keys)).toEqual(new Set([keys[1]]));
  });
});

describe("failed gates", () => {
  const trail = (o: Record<string, string | null> = {}) => ({ token_kind: "issued", token_id: "tok_1", ...o });

  it("reads which agent acted from the DelegationTrail", () => {
    expect(delegation(null)).toBeNull();
    expect(delegation(trail({ plugin_installation: "inst_1", plugin_name: "change-window" }))).toEqual({
      through: "plugin",
      name: "change-window",
    });
    expect(delegation(trail({ plugin_installation: "inst_1", plugin_name: null }))).toEqual({
      through: "removed plugin",
      installation: "inst_1",
    });
    expect(delegation(trail({ token_kind: "oauth", oauth_client: "release-cli" }))).toEqual({
      through: "oauth",
      client: "release-cli",
    });
    expect(delegation(trail({ token_name: "ci-bot" }))).toEqual({ through: "token", name: "ci-bot" });
    expect(delegation(trail())).toEqual({ through: "token", name: "tok_1" });
    expect(segmentsText(agentForSegments("j.lee", trail({ token_kind: "agent", token_name: "reviewer" })))).toBe(
      "for j.lee with an agent's API token reviewer",
    );
  });

  it("says each row's outcome: who rejected it, through which agent, or that it expired", () => {
    const outcome = (o: Parameters<typeof failedOutcomeSegments>[0]) => segmentsText(failedOutcomeSegments(o));
    expect(outcome({ outcome: "rejected", by: "j.lee" })).toBe("Rejected by j.lee");
    expect(
      outcome({ outcome: "rejected", by: "j.lee", via: trail({ plugin_installation: "i", plugin_name: "change-window" }) }),
    ).toBe("Rejected by an agent for j.lee through change-window");
    // An expiry has no rejector: nothing about a person or an agent.
    expect(outcome({ outcome: "expired" })).toBe("Expired");
    expect(segmentsText(agentForSegments("j.lee", trail({ plugin_installation: "inst_8f", plugin_name: null })))).toBe(
      "for j.lee through a plugin since removed (inst_8f)",
    );
    expect(segmentsText(agentForSegments("j.lee", trail({ token_kind: "oauth", oauth_client: "release-cli" })))).toBe(
      "for j.lee through the app release-cli",
    );
  });

  it("sums up the window in one line and names the newest agent rejection", () => {
    const latest = {
      run_id: "r",
      org: "acme",
      project: "web",
      step: "ship",
      kind: "manual",
      attempt: "a1",
      outcome: "rejected",
      failed_at: 1,
      by: "a.kim",
      via: trail({ plugin_installation: "i", plugin_name: "change-window" }),
    };
    const line = (total: number, agent_total: number, latest_agent: typeof latest | null = latest) =>
      segmentsText(failedSummarySegments({ total, expired_total: 1, agent_total, latest_agent }));
    expect(line(3, 0, null)).toBe("3 gates rejected or expired in the last 7 days");
    expect(line(3, 1)).toBe(
      "3 gates rejected or expired in the last 7 days, one of them by an agent for a.kim through change-window",
    );
    expect(line(1, 1)).toBe("1 gate rejected or expired in the last 7 days, by an agent for a.kim through change-window");
    expect(line(5, 2)).toBe(
      "5 gates rejected or expired in the last 7 days, 2 of them by agents, the latest for a.kim through change-window",
    );
    expect(line(5, 2, null)).toBe("5 gates rejected or expired in the last 7 days, 2 of them by agents");
  });
});

describe("waitingCutText", () => {
  it("says nothing when the list was not cut", () => {
    expect(waitingCutText({ total: 3 })).toBeNull();
    expect(waitingCutText({ total: 3, truncated: false })).toBeNull();
  });

  it("says how many it shows when the list was cut", () => {
    expect(waitingCutText({ total: 1000, truncated: true })).toBe(
      "Showing the newest 1000. Older ones are on their Runs' pages.",
    );
  });
});

describe("an expired gate's wait", () => {
  it("is read from the engine's expiry reason and written in its largest units", () => {
    expect(expiryWaitSecs("not released within 1800s of its needs finishing")).toBe(1800);
    expect(expiryWaitSecs("not today")).toBeNull();
    expect(expiryWaitSecs(null)).toBeNull();
    const cases: [number, string][] = [
      [45, "45s"],
      [90, "1m30s"],
      [1800, "30m"],
      [5400, "1h30m"],
      [86400, "24h"],
    ];
    for (const [secs, text] of cases) expect(writtenWait(secs), String(secs)).toBe(text);
  });
});

describe("rejecterSegments", () => {
  it("names a person, an agent acting for one, or an external check", () => {
    expect(segmentsText(rejecterSegments("a.kim", null))).toBe("a.kim");
    expect(segmentsText(rejecterSegments("external:live", null))).toBe("an external check");
    const via = { token_kind: "pat", token_id: "tok-1", token_name: "ci-bot" };
    expect(segmentsText(rejecterSegments("a.kim", via))).toBe("an agent for a.kim with the API token ci-bot");
    expect(segmentsText(rejecterSegments(null, null))).toBe("an unknown person");
  });
});

describe("a gate approved by condition", () => {
  const condition = {
    approved: true,
    expression: "outputs.coverage.percent >= 80",
    values: { "outputs.coverage.percent": 91.2 },
  };
  const approved = {
    id: "approve-coverage",
    status: "succeeded",
    gate: "manual",
    approve_when: condition.expression,
    attempt_list: [{ id: "a1" }],
    gate_resolution: { passed: true, reason: "approved by its condition", attempt: "a1" },
    gate_condition: condition,
  };

  it("shows as approved by condition with what it read, never a person", () => {
    expect(gateStatus(approved, ["a.kim"])).toEqual({
      tone: "passed",
      text: "approved by condition",
      detail: "approved by condition: outputs.coverage.percent >= 80 · outputs.coverage.percent = 91.2",
    });
    expect(gateConditionLines(approved)).toEqual({
      expression: "outputs.coverage.percent >= 80",
      reads: [{ path: "outputs.coverage.percent", text: "91.2", long: false }],
      verdict: null,
    });
    expect(tryWords(1, { id: "a1", outcome: "succeeded" }, "Wait", approved.gate_resolution)).toBe(
      "Wait 1 · approved by condition",
    );
  });

  it("a waiting gate says why its condition did not approve it", () => {
    const waiting = {
      id: "approve-vulns",
      status: "pending",
      gate: "manual",
      approve_when: "outputs.trivy.critical == 0",
      gate_condition: {
        approved: false,
        expression: "outputs.trivy.critical == 0",
        values: {},
        reason: "`outputs.trivy.critical` has no value",
      },
    };
    expect(conditionNotApproved(waiting)).toBe(waiting.gate_condition);
    expect(gateConditionLines(waiting)?.verdict).toBe(
      "not approved by its condition: `outputs.trivy.critical` has no value",
    );
    // A plain false has no reason.
    const plainFalse = { ...waiting, gate_condition: { ...waiting.gate_condition, reason: null } };
    expect(gateConditionLines(plainFalse)?.verdict).toBe("not approved by its condition: it is false");
    // Approved by a person since: the bar no longer lists it.
    expect(conditionNotApproved({ ...waiting, status: "succeeded" })).toBeNull();
  });

  it("keeps a short value on the line and indents a whole list", () => {
    const plan = [
      { matrix: { phase: "base" }, results: { changes: 3 }, status: "succeeded" },
      { matrix: { phase: "app" }, results: {}, status: "failed" },
    ];
    const [status, list] = conditionReadItems({ "run.steps.trivy.status": "failed", "outputs.plan": plan });
    expect(status).toEqual({ path: "run.steps.trivy.status", text: '"failed"', long: false });
    expect(list.long).toBe(true);
    expect(list.text).toBe(JSON.stringify(plan, null, 2));
    // An empty list fits on the line.
    expect(conditionReadItems({ "outputs.plan": [] })[0]).toEqual({ path: "outputs.plan", text: "[]", long: false });
  });

  it("a gate not reached yet shows its condition, undecided", () => {
    expect(gateConditionLines({ status: "pending", gate: "manual", approve_when: "inputs.fast" })).toEqual({
      expression: "inputs.fast",
      reads: [],
      verdict: "decided when the gate is reached",
    });
    expect(gateConditionLines(gate("approve", "pending"))).toBeNull();
  });

  it("a gate asked anyway, or one rejected earlier, says its condition is not decided", () => {
    const waits = { status: "pending", gate: "manual", approve_when: "inputs.fast", attempt_list: [{ id: "a1" }] };
    const asked = { ...waits, skip_condition: { state: "asked_anyway" as const, expression: "", values: {}, by: "a.kim" } };
    expect(gateConditionLines(asked)?.verdict).toBe("not decided for this wait: a person was asked");
    // A gate with no skip_when: the run detail still says who rejected it.
    const again = { ...waits, skip_condition: { state: "asked_again" as const, expression: "", values: {}, by: "c.lee" } };
    expect(gateConditionLines(again)?.verdict).toBe(
      "not decided for this wait: asks a person: c.lee rejected it earlier in this run",
    );
  });
});

describe("a step skipped by condition", () => {
  const expression = "outputs.plan.all(i, i.results.changes == 0)";
  const skipped = {
    status: "skipped",
    gate: "manual",
    skip_when: expression,
    skip_condition: { state: "skipped" as const, expression, values: { "outputs.plan": [] } },
  };

  it("shows the condition, what it read, and that it skipped the step; a gate offers Ask anyway", () => {
    expect(skipConditionLines(skipped)).toEqual({
      expression,
      reads: [{ path: "outputs.plan", text: "[]", long: false }],
      verdict: "skipped by condition",
    });
    expect(canAskAnyway(skipped)).toBe(true);
    // A container step has no Ask anyway: rerun it instead.
    expect(canAskAnyway({ ...skipped, gate: null })).toBe(false);
    // Only a manual gate asks a person.
    expect(canAskAnyway({ ...skipped, gate: "timer" })).toBe(false);
    expect(canAskAnyway({ ...skipped, gate: "external" })).toBe(false);
  });

  it("a gate not skipped says why, and one asked for anyway names who asked", () => {
    const notSkipped = {
      ...skipped,
      status: "pending",
      skip_condition: { state: "not_skipped" as const, expression, values: {}, reason: "`outputs.plan` has no value", error: true },
    };
    expect(skipConditionLines(notSkipped)?.verdict).toBe("not skipped: `outputs.plan` has no value");
    // A container step it failed, before any attempt started.
    expect(skipConditionLines({ ...notSkipped, gate: null, status: "failed" })?.verdict).toBe(
      "failed (config) before it started: `outputs.plan` has no value",
    );
    expect(canAskAnyway(notSkipped)).toBe(false);
    const asked = { ...skipped, status: "pending", skip_condition: { state: "asked_anyway" as const, expression, values: {}, by: "a.kim" } };
    expect(skipConditionLines(asked)).toEqual({ expression, reads: [], verdict: "asked anyway by a.kim" });
    expect(canAskAnyway(asked)).toBe(false);
    // A gate rejected earlier in the run.
    const again = {
      ...asked,
      skip_condition: { state: "asked_again" as const, expression, values: {}, reason: "rejected earlier in this run", by: "c.lee" },
    };
    expect(skipConditionLines(again)).toEqual({
      expression,
      reads: [],
      verdict: "asks a person: c.lee rejected it earlier in this run",
    });
  });

  it("keeps a whole list it read off the line, indented", () => {
    const plan = [
      { matrix: { phase: "base" }, results: { changes: 0 }, status: "succeeded" },
      { matrix: { phase: "app" }, results: { changes: 0 }, status: "succeeded" },
    ];
    const lines = skipConditionLines({ ...skipped, skip_condition: { ...skipped.skip_condition, values: { "outputs.plan": plan } } });
    expect(lines?.reads).toEqual([{ path: "outputs.plan", text: JSON.stringify(plan, null, 2), long: true }]);
  });

  it("a step not reached yet shows its condition, undecided", () => {
    expect(skipConditionLines({ status: "pending", skip_when: expression })?.verdict).toBe(
      "decided when the step is reached",
    );
    expect(skipConditionLines({ status: "pending" })).toBeNull();
  });
});
