// Activity-rail event rendering: categorisation (glyph/colour) and the
// step-chip split, over representative event shapes.
import { describe, it, expect } from "vitest";
import {
  describeEvent,
  eventParts,
  eventCategory,
  eventStatus,
  EVENT_GLYPH,
  activeInfraConditions,
  heldBeforeStart,
  infraReasonText,
} from "./events";
import {
  ev,
  started,
  finished,
  transitioned,
  rerun,
  retryRequested,
  readoptedEv,
  infraCondition,
} from "./event-fixtures";

describe("eventCategory", () => {
  it("unit variants (bare string kind) are info", () => {
    expect(eventCategory(ev(1, "RunCreated"))).toBe("info");
  });

  it("transitions categorise by destination status", () => {
    expect(eventCategory(transitioned(1, "b", "running", "succeeded"))).toBe("ok");
    expect(eventCategory(transitioned(1, "b", "running", "failed"))).toBe("err");
    expect(eventCategory(transitioned(1, "b", "pending", "cancelled"))).toBe("err");
    expect(eventCategory(transitioned(1, "b", "ready", "running"))).toBe("run");
    expect(eventCategory(transitioned(1, "b", "pending", "ready"))).toBe("info");
    expect(eventCategory(ev(1, { RunTransitioned: { from: "running", to: "succeeded" } }))).toBe(
      "ok",
    );
  });

  // Regression: the server sends the engine's status names; every transition
  // fell through to info.
  it("transitions in the server's casing categorise the same way", () => {
    expect(eventCategory(transitioned(1, "b", "Running", "Succeeded"))).toBe("ok");
    expect(eventCategory(transitioned(1, "b", "Running", "Failed"))).toBe("err");
    expect(eventCategory(transitioned(1, "b", "Pending", "Cancelled"))).toBe("err");
    expect(eventCategory(transitioned(1, "b", "Ready", "Running"))).toBe("run");
    expect(eventCategory(transitioned(1, "b", "Running", "Ready"))).toBe("info");
    expect(eventCategory(ev(1, { RunTransitioned: { from: "Running", to: "Succeeded" } }))).toBe("ok");
    expect(eventCategory(ev(1, { RunTransitioned: { from: "Running", to: "Failed" } }))).toBe("err");
  });

  it("eventStatus maps the engine's names to the UI's and leaves the UI's alone", () => {
    expect(eventStatus("Running")).toBe("running");
    expect(eventStatus("DeadLettered")).toBe("dead_lettered");
    expect(eventStatus("dead_lettered")).toBe("dead_lettered");
    expect(eventStatus(undefined)).toBe("");
    expect(describeEvent(ev(1, { RunTransitioned: { from: "Running", to: "DeadLettered" } }))).toBe(
      "Run running → dead_lettered",
    );
  });

  it("attempts: started is run; finished is ok unless it carries a failure", () => {
    expect(eventCategory(started(1, "b", "a1"))).toBe("run");
    expect(eventCategory(finished(2, "b", "a1"))).toBe("ok");
    expect(eventCategory(finished(2, "b", "a1", "step"))).toBe("err");
  });

  it("a human rerun is the take boundary; a retry is NOT (just a re-execution)", () => {
    expect(eventCategory(rerun(1, "b", ["c"]))).toBe("take");
    expect(eventCategory(retryRequested(1, "b", []))).toBe("run");
  });

  it("gate release and crash re-adoption get their own categories", () => {
    expect(eventCategory(ev(1, { GateReleased: { step: "deploy" } }))).toBe("gate");
    expect(eventCategory(readoptedEv(1, "b", "a1"))).toBe("recover");
  });
});

describe("describeEvent / eventParts", () => {
  it("names the run-created unit variant", () => {
    expect(describeEvent(ev(1, "RunCreated"))).toBe("Run created");
  });

  it("splits step-scoped events into a chip + message", () => {
    expect(eventParts(started(1, "build", "a1"))).toEqual({
      step: "build",
      text: "attempt started",
    });
    expect(eventParts(finished(1, "build", "a1", "step"))).toEqual({
      step: "build",
      text: "attempt failed (step)",
    });
    expect(eventParts(transitioned(1, "build", "ready", "running"))).toEqual({
      step: "build",
      text: "ready → running",
    });
    expect(eventParts(ev(1, { StepSkipped: { step: "deploy", reason: "filtered" } }))).toEqual({
      step: "deploy",
      text: "skipped (filtered)",
    });
  });

  it("a rerun (no step field) stays a whole-line message naming target and actor", () => {
    const parts = eventParts(rerun(1, "b", ["c"], "a.kim"));
    expect(parts.step).toBeNull();
    expect(parts.text).toBe("b reran by a.kim — new version");
  });

  it("names the snapshot pin and unpin, with their actor", () => {
    // Keeping a run's Workspace Snapshots past the retention window costs storage, so the
    // rail records both directions and attributes both. Neither is an execution
    // event, so neither gets a louder category than `info`.
    expect(describeEvent(ev(1, { RunSnapshotsPinned: { by: "priya" } }))).toBe(
      "Workspace snapshots pinned by priya — kept past the retention window",
    );
    expect(describeEvent(ev(2, { RunSnapshotsUnpinned: { by: "priya" } }))).toBe(
      "Workspace snapshots unpinned by priya — back to the retention window",
    );
    // `by` is null when auth is off — the line must still read.
    expect(describeEvent(ev(3, { RunSnapshotsPinned: { by: null } }))).toBe(
      "Workspace snapshots pinned — kept past the retention window",
    );
  });

  it("does not give a retention decision an execution category", () => {
    // A category is a claim that something RAN — it picks the rail's glyph and
    // colour. A pin is a storage decision, so it must stay `info`.
    //
    // `info` is also `eventCategory`'s fall-through, which makes the naive
    // assertion (`toBe("info")` on a pin, alone) unfalsifiable: it passes whether
    // the kind is handled, unhandled, or misspelled. So assert the CONTRAST — a
    // real Take boundary in the same breath — which is what actually distinguishes
    // "deliberately quiet" from "eventCategory has stopped discriminating".
    const pin = eventCategory(ev(1, { RunSnapshotsPinned: { by: "priya" } }));
    const unpin = eventCategory(ev(2, { RunSnapshotsUnpinned: { by: "priya" } }));
    const take = eventCategory(rerun(3, "b", ["c"], "a.kim"));
    expect(take).toBe("take");
    expect(pin).toBe("info");
    expect(unpin).toBe("info");
    expect(pin).not.toBe(take);
    // And the glyph really is a distinct mark, not the same one twice — the rail
    // is the surface a reader scans, so two categories that render identically
    // would make the contrast above invisible where it matters.
    expect(EVENT_GLYPH[pin]).not.toBe(EVENT_GLYPH[take]);
  });
});

describe("WorkspaceInputCollisions (ticket 2e1a458)", () => {
  const collisions = (count: number, sample: Array<{ path: string; winner: string; loser: string }>) =>
    ev(1, { WorkspaceInputCollisions: { step: "e", attempt: "a1", count, sample } });

  it("is a WARNING — its own visible mark, never the info fall-through, never err", () => {
    const cat = eventCategory(collisions(1, [{ path: "shared.txt", winner: "c", loser: "b" }]));
    expect(cat).toBe("warning");
    // The not-silent bar: the mark must be distinct from the fall-through's,
    // or an unhandled tag would render identically and the arm would be
    // unfalsifiable (same trap the pin/unpin test documents).
    expect(EVENT_GLYPH[cat]).toBeTruthy();
    expect(EVENT_GLYPH[cat]).not.toBe(EVENT_GLYPH["info"]);
    // And it is NOT an error: nothing failed — last-input-wins is the
    // documented rule, the event only makes it loud.
    expect(cat).not.toBe("err");
  });

  it("renders the count and the first sampled paths, step split into the chip", () => {
    const parts = eventParts(
      collisions(3, [
        { path: "dist/app.js", winner: "c", loser: "b" },
        { path: "dist/app.css", winner: "c", loser: "b" },
        { path: "dist/index.html", winner: "c", loser: "b" },
      ]),
    );
    expect(parts.step).toBe("e");
    expect(parts.text).toBe(
      "3 workspace input collisions — last input wins: dist/app.js, dist/app.css, …",
    );
  });

  it("singular count, and a count that outruns its truncated sample stays authoritative", () => {
    expect(eventParts(collisions(1, [{ path: "shared.txt", winner: "c", loser: "b" }])).text).toBe(
      "1 workspace input collision — last input wins: shared.txt",
    );
    // The k8s transport caps the sample at 8; the count is the truth.
    const parts = eventParts(collisions(40, [{ path: "a.txt", winner: "c", loser: "b" }]));
    expect(parts.text).toContain("40 workspace input collisions");
    expect(parts.text).toContain("a.txt, …");
  });

  it("an empty sample (fully truncated transport) still reads", () => {
    const parts = eventParts(collisions(12, []));
    expect(parts.step).toBe("e");
    expect(parts.text).toBe("12 workspace input collisions — last input wins");
  });

  it("the whole-line form names the step", () => {
    expect(describeEvent(collisions(1, [{ path: "shared.txt", winner: "c", loser: "b" }]))).toBe(
      "e — 1 workspace input collision — last input wins: shared.txt",
    );
  });
});

// The infra-condition channel. These events exist because a step
// whose Pod never started has an empty log stream by construction, so the
// activity rail is the only place its diagnosis can appear.
describe("StepInfraCondition", () => {
  const onset = (reason: string, message?: string) =>
    ev(1, { StepInfraCondition: { step: "build", attempt: "a1", reason, message } });
  const close = (reason: string, held_ms: number, observations: number) =>
    ev(2, { StepInfraCondition: { step: "build", attempt: "a1", reason, held_ms, observations } });

  it("an onset leads with the backend reason and its message", () => {
    expect(describeEvent(onset("Unschedulable", "0/3 nodes are available: 3 Insufficient cpu"))).toBe(
      "build — Unschedulable: 0/3 nodes are available: 3 Insufficient cpu",
    );
  });

  it("a reason with no message still reads", () => {
    expect(eventParts(onset("ContainerCreating")).text).toBe("ContainerCreating");
  });

  it("a close leads with how long it held, not how many polls saw it", () => {
    // Duration is what an operator acts on; the observation count is an artifact
    // of the backend's own backoff schedule.
    expect(eventParts(close("ImagePullBackOff", 252_000, 8)).text).toBe(
      "ImagePullBackOff cleared after 4m12s",
    );
  });

  it("splits the step into a chip like other step-scoped events", () => {
    expect(eventParts(onset("Unschedulable")).step).toBe("build");
  });

  it("warns while it holds and goes quiet once it has cleared", () => {
    // A Pod that could not schedule for two minutes and then ran is a fact, not
    // an alarm — and neither is `err`: nothing has failed yet.
    expect(eventCategory(onset("Unschedulable"))).toBe("warning");
    expect(eventCategory(close("Unschedulable", 120_000, 4))).toBe("info");
  });
});

describe("RunDeadLettered", () => {
  const dl = (reason: string) => ev(9, { RunDeadLettered: { reason } });

  it("renders the reason instead of the bare tag", () => {
    // This is the one place the diagnosis is durably written. It used to fall
    // through to `default` and render as "RunDeadLettered", so the run that most
    // needed explaining explained nothing.
    expect(describeEvent(dl("step `build`: Unschedulable: 0/3 nodes are available"))).toBe(
      "Run dead-lettered — step `build`: Unschedulable: 0/3 nodes are available",
    );
  });

  it("is an error, not the quietest thing on the rail", () => {
    expect(eventCategory(dl("whatever"))).toBe("err");
  });
});

describe("Raw note", () => {
  const note = ev(11, {
    Raw: {
      note: "changed paths unknown: new branch; the path filter in `when:` was not applied (on.push)",
    },
  });

  it("renders the note line as a warning; other Raw payloads keep their tag", () => {
    expect(describeEvent(note)).toBe(
      "changed paths unknown: new branch; the path filter in `when:` was not applied (on.push)",
    );
    expect(eventCategory(note)).toBe("warning");
    const trigger = ev(12, { Raw: { trigger: { event: { kind: "push" } } } });
    expect(describeEvent(trigger)).toBe("Raw");
    expect(eventCategory(trigger)).toBe("info");
  });

  it("renders a shared service's failure with its reason as an error", () => {
    const failed = ev(13, {
      Raw: { event: "SharedServiceFailed", take: 1, service: "db", reason: "its launch was refused: no" },
    });
    expect(describeEvent(failed)).toBe("shared service `db` failed: its launch was refused: no");
    expect(eventCategory(failed)).toBe("err");
  });

  it("renders what a launch withheld from a step, with its reason, as a warning", () => {
    const withheld = ev(14, {
      Raw: {
        event: "StepWithheld",
        step: "ship",
        attempt: "a1",
        kind: "secrets",
        cause: "not_set",
        reason: "secret `TOKEN` is not set for Environment `prod`, this repository or its org, so the step was not started",
      },
    });
    expect(describeEvent(withheld)).toBe(
      "ship — secret `TOKEN` is not set for Environment `prod`, this repository or its org, so the step was not started",
    );
    expect(eventCategory(withheld)).toBe("warning");
  });

  // Kills: "given [object Object]" for the registry credential, which the log
  // holds as an object and the API as text.
  it("renders what a step was given by name, on one line", () => {
    const given = ev(17, {
      Raw: {
        event: "StepCredentials",
        v: 1,
        step: "ship",
        attempt: "a1",
        secrets: ["DEPLOY_TOKEN", "NPM_TOKEN"],
        cloud_identities: [
          { name: "aws-app-secrets-read", id: "ci1", target: "data" },
          { name: "aws-plan", id: "ci2", usable_before_approval: true },
        ],
        forge_token: { repository: "acme/web", access: "write", minted: true },
        registry_credential: { source: "secret" },
      },
    });
    expect(describeEvent(given)).toBe(
      "ship — given secrets DEPLOY_TOKEN, NPM_TOKEN; cloud identity aws-app-secrets-read, target data; " +
        "cloud identity aws-plan, usable before approval; forge token: write on acme/web; registry credential from the REGISTRY_AUTH secret",
    );
    expect(eventCategory(given)).toBe("info");
  });

  it("renders a step waiting for the Data Depot as a warning", () => {
    const deferred = ev(15, {
      Raw: { event: "StepRetryDeferred", step: "test", attempt: "a2", not_before: 1_700_000_000_000 },
    });
    expect(describeEvent(deferred)).toBe(
      "test — waits for the Data Depot, then is launched again without using an attempt",
    );
    expect(eventCategory(deferred)).toBe("warning");
  });

  it("renders a guarded-off step as an info line", () => {
    const off = ev(16, { Raw: { event: "StepGuardedOff", step: "meta" } });
    expect(describeEvent(off)).toBe("meta — guarded off by its `when:` for this run's event; stays skipped");
    expect(eventCategory(off)).toBe("info");
  });
});

describe("RunCreationFailed", () => {
  const failed = ev(10, {
    RunCreationFailed: { reason: "pipeline error: step `checkout`: a clone step needs a sha" },
  });

  it("renders the creation error as an error", () => {
    expect(describeEvent(failed)).toBe(
      "Run creation failed — pipeline error: step `checkout`: a clone step needs a sha",
    );
    expect(eventCategory(failed)).toBe("err");
  });
});

// Ticket 8b012f9: an approval read as the bare tag "GateApproved".
describe("GateApproved", () => {
  it("names who approved, and the agent when a token or a plugin acted", () => {
    const approved = (via?: Record<string, unknown>) => ev(1, { GateApproved: { step: "ship", by: "a.kim", via } });
    expect(describeEvent(approved())).toBe("ship — approved by a.kim");
    expect(eventCategory(approved())).toBe("gate");
    const cases: [Record<string, unknown>, string][] = [
      [{}, "approved by a.kim"],
      [
        { token_kind: "oauth", token_id: "tok_1", plugin_installation: "inst_8f3a91c2" },
        "approved by an agent for a.kim through inst_8f3a91c2",
      ],
      [{ token_kind: "oauth", token_id: "tok_1", oauth_client: "claude.ai" }, "approved by an agent for a.kim through the app claude.ai"],
      [{ token_kind: "oauth", token_id: "tok_1" }, "approved by an agent for a.kim through an app's token"],
      [{ token_kind: "issued", token_id: "tok_90ff31" }, "approved by an agent for a.kim with the API token tok_90ff31"],
      [{ token_kind: "issued", token_id: "tok_90ff31", token_name: "ci-bot" }, "approved by an agent for a.kim with the API token ci-bot"],
    ];
    for (const [via, text] of cases) {
      expect(eventParts(approved(Object.keys(via).length ? via : undefined))).toEqual({ step: "ship", text });
    }
  });

  it("names the agent behind a rejection", () => {
    const rejected = ev(2, {
      GateResolved: {
        step: "ship",
        attempt: "a1",
        passed: false,
        reason: "not today",
        by: "a.kim",
        via: { token_kind: "oauth", token_id: "tok_1", plugin_installation: "inst_8f3a91c2" },
      },
    });
    expect(eventParts(rejected).text).toBe("gate rejected by an agent for a.kim through inst_8f3a91c2 — not today");
  });
});

describe("GateResolved (slice b: gates fail with a reason)", () => {
  const passed = ev(1, {
    GateResolved: { step: "approve", attempt: "a1", passed: true, reason: "released" },
  });
  const failedGate = ev(2, {
    GateResolved: {
      step: "approve",
      attempt: "a2",
      passed: false,
      reason: "not released within 300s of its needs finishing",
    },
  });

  it("a failed gate is an error on the rail; a passed one is a gate mark", () => {
    expect(eventCategory(passed)).toBe("gate");
    expect(eventCategory(failedGate)).toBe("err");
  });

  it("names the verdict and its reason, step in the chip", () => {
    expect(eventParts(failedGate)).toEqual({
      step: "approve",
      text: "gate failed — not released within 300s of its needs finishing",
    });
    expect(describeEvent(passed)).toBe("approve — gate passed — released");
  });

  it("names who rejected a gate", () => {
    const rejected = ev(3, {
      GateResolved: { step: "approve", attempt: "a1", passed: false, reason: "wrong build", by: "j.lee" },
    });
    expect(eventParts(rejected)).toEqual({ step: "approve", text: "gate rejected by j.lee — wrong build" });
    expect(eventCategory(rejected)).toBe("err");
  });
});

// Regression: a failed event used the circular-arrow glyph, which reads as
// "retry". It now uses the failure mark the rest of the run page uses.
describe("EVENT_GLYPH err", () => {
  it("is the failure mark, not a retry arrow", () => {
    expect(EVENT_GLYPH[eventCategory(finished(1, "b", "a1", "step"))]).toBe("✗");
    expect(EVENT_GLYPH.err).not.toBe("↻");
  });
});

// Regression: a step whose Pod waited for a node read as "running" on the
// graph. The graph reads the open condition of each step's current attempt.
describe("activeInfraConditions", () => {
  it("an onset with no close is active on the step's current attempt", () => {
    const evs = [started(1, "build", "a1"), infraCondition(2, "build", "a1", "Unschedulable")];
    expect(activeInfraConditions(evs)).toEqual({
      build: { attempt: "a1", reason: "Unschedulable", since: 2 },
    });
  });

  it("carries the backend's message when it gave one", () => {
    const onset = ev(2, {
      StepInfraCondition: {
        step: "build",
        attempt: "a1",
        reason: "Unschedulable",
        message: "0/3 nodes are available",
      },
    });
    expect(activeInfraConditions([started(1, "build", "a1"), onset]).build?.message).toBe(
      "0/3 nodes are available",
    );
  });

  it("the closing event (with held_ms) clears it", () => {
    const evs = [
      started(1, "build", "a1"),
      infraCondition(2, "build", "a1", "Unschedulable"),
      infraCondition(3, "build", "a1", "Unschedulable", 120_000),
    ];
    expect(activeInfraConditions(evs)).toEqual({});
  });

  it("a changed condition replaces the old one (close, then a new onset)", () => {
    const evs = [
      started(1, "build", "a1"),
      infraCondition(2, "build", "a1", "Unschedulable"),
      infraCondition(3, "build", "a1", "Unschedulable", 60_000),
      infraCondition(3, "build", "a1", "ImagePullBackOff"),
    ];
    expect(activeInfraConditions(evs).build?.reason).toBe("ImagePullBackOff");
  });

  it("a finished attempt or a newer attempt holds nothing, even with no close", () => {
    const finishedEvs = [
      started(1, "build", "a1"),
      infraCondition(2, "build", "a1", "Unschedulable"),
      finished(3, "build", "a1", "infra"),
    ];
    expect(activeInfraConditions(finishedEvs)).toEqual({});
    const replaced = [
      started(1, "build", "a1"),
      infraCondition(2, "build", "a1", "Unschedulable"),
      started(3, "build", "a2"),
    ];
    expect(activeInfraConditions(replaced)).toEqual({});
  });

  it("a late onset for an older attempt does not mark the current one", () => {
    const evs = [
      started(1, "build", "a1"),
      started(2, "build", "a2"),
      infraCondition(3, "build", "a1", "Unschedulable"),
    ];
    expect(activeInfraConditions(evs)).toEqual({});
  });

  it("keeps steps apart", () => {
    const evs = [
      started(1, "build", "a1"),
      started(1, "test", "a1"),
      infraCondition(2, "test", "a1", "ContainerCreating"),
    ];
    expect(Object.keys(activeInfraConditions(evs))).toEqual(["test"]);
  });
});

describe("infraReasonText", () => {
  it("says a Pod the scheduler cannot place is waiting for a node", () => {
    expect(infraReasonText("Unschedulable")).toBe("waiting for a node");
    expect(infraReasonText("NotScheduled")).toBe("waiting for a node");
  });

  it("names the common container waits in plain words", () => {
    expect(infraReasonText("ImagePullBackOff")).toBe("cannot pull its image");
    expect(infraReasonText("ContainerCreating")).toBe("starting its container");
  });

  it("splits an unknown token into words rather than hiding it", () => {
    expect(infraReasonText("SomeNewReason")).toBe("some new reason");
  });
});

// The step's status line says how long a try waited for a node before it started:
// the closed episodes of that one attempt, never another attempt's.
describe("heldBeforeStart", () => {
  it("sums the closed node waits of one attempt", () => {
    const evs = [
      started(1, "plan", "a1"),
      infraCondition(2, "plan", "a1", "Unschedulable"),
      infraCondition(40_000, "plan", "a1", "Unschedulable", 38_000),
      infraCondition(41_000, "plan", "a1", "NotScheduled", 20_000),
    ];
    expect(heldBeforeStart(evs, "plan", "a1")).toBe(58_000);
  });

  it("ignores other attempts, other steps, open onsets and other reasons", () => {
    const evs = [
      infraCondition(2, "plan", "a2", "Unschedulable", 9_000),
      infraCondition(3, "apply", "a1", "Unschedulable", 9_000),
      infraCondition(4, "plan", "a1", "Unschedulable"),
      infraCondition(5, "plan", "a1", "ImagePullBackOff", 9_000),
    ];
    expect(heldBeforeStart(evs, "plan", "a1")).toBeNull();
  });
});

describe("activeInfraConditions since", () => {
  it("is the onset's time, so the graph can say how long the step has waited", () => {
    const evs = [started(1, "plan", "a1"), infraCondition(5_000, "plan", "a1", "Unschedulable")];
    expect(activeInfraConditions(evs).plan?.since).toBe(5_000);
  });
});

describe("a gate's approve_when on the rail", () => {
  const condition = { expression: "outputs.coverage.percent >= 80", values: { "outputs.coverage.percent": 91.2 } };

  it("an approval by condition names the condition and what it read", () => {
    const e = ev(1, {
      GateResolved: { step: "approve", attempt: "a1", passed: true, reason: "approved by its condition", condition },
    });
    expect(eventParts(e)).toEqual({
      step: "approve",
      text: "approved by condition: outputs.coverage.percent >= 80 · outputs.coverage.percent = 91.2",
    });
    expect(eventCategory(e)).toBe("gate");
  });

  it("a condition that did not approve says why, and that a person decides", () => {
    // A Raw entry, so a server of an older version reads the Run's log.
    const e = ev(1, {
      Raw: {
        event: "GateConditionNotApproved",
        step: "approve",
        condition: { expression: "outputs.trivy.critical == 0", values: {} },
        reason: "`outputs.trivy.critical` has no value",
      },
    });
    expect(describeEvent(e)).toBe(
      "approve — not approved by its condition: `outputs.trivy.critical` has no value (outputs.trivy.critical == 0) — waits for a person",
    );
    expect(eventParts(e)).toEqual({
      step: "approve",
      text: "not approved by its condition: `outputs.trivy.critical` has no value (outputs.trivy.critical == 0) — waits for a person",
    });
    expect(eventCategory(e)).toBe("gate");
  });

  it("a gate rejected earlier in the run says it waits for a person", () => {
    const e = ev(1, { Raw: { event: "GateAskedAgain", step: "approve", rejected_by: "github:carol", rejected_at: 5 } });
    expect(eventParts(e)).toEqual({
      step: "approve",
      text: "github:carol rejected it earlier in this run, so its conditions are not decided — waits for a person",
    });
    expect(eventCategory(e)).toBe("gate");
  });
});
