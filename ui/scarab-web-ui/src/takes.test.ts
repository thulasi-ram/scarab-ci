// Takes — the run-level version view, derived entirely client-side
// from the event log. This seam is where the real bugs lived (take-scoped
// duration, take-scoped live attempts, per-try outcome mapping), so it gets
// the densest coverage of the no-DOM tier.
import { describe, it, expect } from "vitest";
import {
  deriveTakes,
  replayTake,
  attemptCauses,
  attemptPlaces,
  tryLabel,
  carriedOfRecord,
  reusedOfRecord,
  rowWhy,
  artifactCount,
  ofRecordAttemptId,
  attemptN,
  stepTiming,
  visibleArtifacts,
  bucketOf,
  tally,
  versionRows,
  versionOutcome,
  versionChanges,
} from "./takes";
import type { Artifact } from "./api/client";
import {
  started,
  finished,
  transitioned,
  rerun,
  retryRequested,
  readoptedEv,
  twoTakeRun,
  TWO_TAKE_BOUNDARY_IDX,
} from "./event-fixtures";

describe("deriveTakes", () => {
  it("an empty event log is one open take", () => {
    const takes = deriveTakes([]);
    expect(takes).toHaveLength(1);
    expect(takes[0]).toEqual({
      n: 1,
      endIdx: 0,
      closedByTarget: null,
      closedBy: null,
      closedAt: null,
    });
  });

  it("a log with no rerun is one open take spanning everything", () => {
    const events = twoTakeRun().slice(0, TWO_TAKE_BOUNDARY_IDX); // drop the rerun + after
    const takes = deriveTakes(events);
    expect(takes).toHaveLength(1);
    expect(takes[0].n).toBe(1);
    expect(takes[0].endIdx).toBe(events.length);
    expect(takes[0].closedByTarget).toBeNull();
  });

  it("one rerun splits the log into a closed take + the open latest", () => {
    const events = twoTakeRun();
    const takes = deriveTakes(events);
    expect(takes).toHaveLength(2);
    // Take 1 ends AT the boundary event and records who/what/when closed it.
    expect(takes[0].endIdx).toBe(TWO_TAKE_BOUNDARY_IDX);
    expect(takes[0].closedByTarget).toBe("b");
    expect(takes[0].closedBy).toBe("a.kim");
    expect(takes[0].closedAt).toBe(8000);
    // The latest take is open: spans to the end, no closing boundary.
    expect(takes[1].n).toBe(2);
    expect(takes[1].endIdx).toBe(events.length);
    expect(takes[1].closedByTarget).toBeNull();
    expect(takes[1].closedAt).toBeNull();
  });

  it("multiple reruns yield consecutively numbered takes at each boundary", () => {
    const events = [
      ...twoTakeRun(),
      finished(12000, "c", "a2"),
      rerun(13000, "a", ["b", "c"], "j.lee"),
      started(14000, "a", "a2"),
    ];
    const takes = deriveTakes(events);
    expect(takes.map((t) => t.n)).toEqual([1, 2, 3]);
    expect(takes[0].closedByTarget).toBe("b");
    expect(takes[1].closedByTarget).toBe("a");
    expect(takes[1].closedBy).toBe("j.lee");
    expect(takes[2].closedByTarget).toBeNull();
  });

  it("a rerun pressed while a step is mid-flight still closes the take at that instant", () => {
    // c@a1 started at 7000 and never finished before the 8000 boundary.
    const takes = deriveTakes(twoTakeRun());
    expect(takes[0].closedAt).toBe(8000);
    expect(takes[0].endIdx).toBe(TWO_TAKE_BOUNDARY_IDX);
  });
});

describe("replayTake", () => {
  const events = twoTakeRun();
  const takes = deriveTakes(events);

  it("closed take: re-armed in-flight attempt shows superseded; carried verdicts survive", () => {
    const view = replayTake(events, takes, takes[0]);
    expect(view.status["a"]).toBe("succeeded");
    // b was re-armed by the rerun but HAD a verdict in this take → keeps it.
    expect(view.status["b"]).toBe("succeeded");
    // c was in flight when Rerun was pressed and was re-armed → cut short.
    expect(view.status["c"]).toBe("superseded");
  });

  it("closed take: frontier/attempts/windowAttempts cover the whole first window", () => {
    const view = replayTake(events, takes, takes[0]);
    expect(view.frontier).toEqual({ a: "a1", b: "a2", c: "a1" });
    expect(view.attempts).toEqual({ a: 1, b: 2, c: 1 });
    expect(view.windowAttempts).toEqual({ a: ["a1"], b: ["a1", "a2"], c: ["a1"] });
  });

  it("latest take: window opens at the boundary — only THIS take's attempts count", () => {
    const view = replayTake(events, takes, takes[1]);
    // a was carried forward untouched: verdict kept, but ZERO attempts here.
    expect(view.status["a"]).toBe("succeeded");
    expect(view.attempts["a"]).toBeUndefined();
    expect(view.windowAttempts["a"]).toBeUndefined();
    // b and c re-ran: per-take attempt sets, not summed across takes.
    expect(view.windowAttempts["b"]).toEqual(["a3"]);
    expect(view.windowAttempts["c"]).toEqual(["a2"]);
    expect(view.attempts).toMatchObject({ b: 1, c: 1 });
    expect(view.frontier).toEqual({ b: "a3", c: "a2" });
    expect(view.status["c"]).toBe("running");
  });

  it("closed take: a re-armed step that never ran (and carries no verdict) is not_run", () => {
    const evs = [
      started(1000, "a", "a1"),
      finished(2000, "a", "a1"),
      transitioned(2100, "a", "running", "succeeded"),
      rerun(3000, "d", ["e"], "a.kim"),
      started(4000, "d", "a1"),
    ];
    const ts = deriveTakes(evs);
    const view = replayTake(evs, ts, ts[0]);
    expect(view.status["d"]).toBe("not_run");
    expect(view.status["e"]).toBe("not_run");
    expect(view.status["a"]).toBe("succeeded");
  });

  // Regression: the server sends the engine's status names ("Succeeded"); a
  // re-armed gate that had passed with no try in the window read as not_run.
  it("reads statuses in the server's casing", () => {
    const evs = [
      started(1000, "a", "a1"),
      finished(2000, "a", "a1", "step"),
      transitioned(2100, "a", "Running", "Failed"),
      transitioned(2200, "g", "Pending", "Succeeded"),
      transitioned(2300, "s", "Pending", "Skipped"),
      rerun(3000, "a", ["g", "s"], "a.kim"),
      started(4000, "a", "a2"),
    ];
    const ts = deriveTakes(evs);
    const view = replayTake(evs, ts, ts[0]);
    expect(view.status).toEqual({ a: "failed", g: "succeeded", s: "not_run" });
  });

  it("closed take: an in-flight step NOT re-armed genuinely straddles — stays running", () => {
    const evs = [
      started(1000, "a", "a1"), // never finishes, not re-armed
      started(2000, "b", "a1"),
      finished(3000, "b", "a1"),
      transitioned(3100, "b", "running", "succeeded"),
      rerun(4000, "b", [], "a.kim"),
      started(5000, "b", "a2"),
    ];
    const ts = deriveTakes(evs);
    const view = replayTake(evs, ts, ts[0]);
    expect(view.status["a"]).toBe("running");
    expect(view.status["b"]).toBe("succeeded"); // re-armed but had a verdict
  });

  it("pre-amendment boundary (no invalidated array) skips the re-arm classification", () => {
    const evs = [
      started(1000, "a", "a1"), // in flight at the boundary
      { version: 1, run: "run-1", at: 2000, kind: { RunRerunRequested: { target: "a" } } },
      started(3000, "a", "a2"),
    ];
    const ts = deriveTakes(evs);
    const view = replayTake(evs, ts, ts[0]);
    // No superseded/not_run rewrite on old logs: the step stays "running".
    expect(view.status["a"]).toBe("running");
  });

  // Regression: an older version dropped the mark, so a version whose only
  // failure was allowed read as failed.
  it("keeps each step's allowed mark as of the boundary, from its last try", () => {
    const evs = [
      started(1000, "lint", "a1"),
      finished(2000, "lint", "a1", "step", true),
      transitioned(2100, "lint", "Running", "Failed"),
      started(1000, "test", "a1"),
      finished(2000, "test", "a1", "step", true),
      transitioned(2100, "test", "Running", "Failed"),
      retryRequested(2500, "test", []),
      started(2600, "test", "a2"),
      finished(2700, "test", "a2", "timeout"),
      transitioned(2800, "test", "Running", "Failed"),
      rerun(3000, "lint", [], "a.kim"),
      started(4000, "lint", "a2"),
    ];
    const ts = deriveTakes(evs);
    const view = replayTake(evs, ts, ts[0]);
    expect(view.allowed).toEqual({ lint: true });
    // The header marks this version's last try of lint, not the live one.
    expect(view.asOf.lint).toBe("a1");
    // The latest take's new try of lint has no verdict yet: no mark.
    expect(replayTake(evs, ts, ts[1]).allowed).toEqual({});
    const rows = versionRows(evs, ts, [{ status: "running" }, { status: "failed" }], null, 1000);
    expect(rows[0].summary).toMatchObject({ allowed: 1, failed: 1 });
  });

  // The log does not name a step's lane, so an older version is told which
  // steps count toward one: their failure does not fail the Run there either.
  it("marks a failure of a step in a Check lane", () => {
    const evs = [
      started(1000, "scan", "a1"),
      finished(2000, "scan", "a1", "infra"),
      transitioned(2100, "scan", "Running", "Failed"),
    ];
    const ts = deriveTakes(evs);
    expect(replayTake(evs, ts, ts[0]).allowed).toEqual({});
    expect(replayTake(evs, ts, ts[0], new Set(["scan"])).allowed).toEqual({ scan: true });
  });

  // The server clears the mark when the step fails again without a new try
  // (a shared service that never became ready): a hard failure.
  it("drops the mark on a later status change of the step", () => {
    const evs = [
      started(1000, "lint", "a1"),
      finished(2000, "lint", "a1", "step", true),
      transitioned(2100, "lint", "Running", "Failed"),
      retryRequested(2500, "lint", []),
      transitioned(2600, "lint", "Failed", "Pending"),
      transitioned(2700, "lint", "Pending", "Failed"),
      rerun(3000, "lint", [], "a.kim"),
      started(4000, "lint", "a2"),
    ];
    const first = evs.slice(0, 3);
    expect(replayTake(first, deriveTakes(first), deriveTakes(first)[0]).allowed).toEqual({ lint: true });
    const ts = deriveTakes(evs);
    const view = replayTake(evs, ts, ts[0]);
    expect(view.status.lint).toBe("failed");
    expect(view.allowed).toEqual({});
  });
});

describe("attemptCauses", () => {
  const events = twoTakeRun();

  it("classifies initial / automatic retry / rerun (with its actor) for the rerun target", () => {
    const { causes } = attemptCauses(events, "b");
    expect(causes).toEqual({
      a1: { kind: "initial" },
      a2: { kind: "auto-retry" },
      a3: { kind: "rerun", by: "a.kim" },
    });
  });

  it("classifies the dragged-along descendant as cascade, naming the upstream step", () => {
    const { causes, superseded } = attemptCauses(events, "c");
    expect(causes).toEqual({
      a1: { kind: "initial" },
      a2: { kind: "cascade", by: "a.kim", upstream: "b", via: "rerun" },
    });
    expect(superseded).toEqual(new Set(["a1"]));
  });

  it("shadows earlier successes once a newer success is of record", () => {
    const { shadowed, superseded } = attemptCauses(events, "b");
    // b succeeded at a2 and again at a3 → a2 is shadowed; nothing superseded
    // (both b attempts had finished before the rerun).
    expect(shadowed).toEqual(new Set(["a2"]));
    expect(superseded).toEqual(new Set());
  });

  it("StepRetryRequested arms a manual retry (same take) and supersedes an in-flight try", () => {
    const evs = [
      started(1000, "b", "a1"), // in flight when the human retry lands
      retryRequested(2000, "b", []),
      started(3000, "b", "a2"),
    ];
    const { causes, superseded } = attemptCauses(evs, "b");
    expect(causes).toEqual({ a1: { kind: "initial" }, a2: { kind: "manual-retry", by: null } });
    expect(superseded).toEqual(new Set(["a1"]));
  });

  // Regression: a human pressing Retry was labelled "auto-retry", the same as
  // the engine retrying on its own.
  it("tells a human Retry from the engine's automatic retry and carries who retried", () => {
    const evs = [
      started(1000, "b", "a1"),
      finished(2000, "b", "a1", "step"),
      started(3000, "b", "a2"), // the engine's own retry: nothing armed it
      finished(4000, "b", "a2", "step"),
      retryRequested(5000, "b", ["c"], "a.kim"),
      started(6000, "b", "a3"),
    ];
    const { causes } = attemptCauses(evs, "b");
    expect(causes.a2).toEqual({ kind: "auto-retry" });
    expect(causes.a3).toEqual({ kind: "manual-retry", by: "a.kim" });
  });

  it("a step re-armed by a retry of its upstream is a cascade of that retry", () => {
    const evs = [
      started(1000, "c", "a1"),
      retryRequested(2000, "b", ["c"], "a.kim"),
      started(3000, "c", "a2"),
    ];
    expect(attemptCauses(evs, "c").causes.a2).toEqual({
      kind: "cascade",
      by: "a.kim",
      upstream: "b",
      via: "retry",
    });
  });

  it("marks re-adopted attempts (crash recovery is a marker, not a new try)", () => {
    const evs = [
      started(1000, "a", "a1"),
      readoptedEv(2000, "a", "a1"),
      finished(3000, "a", "a1"),
    ];
    const { causes, readopted } = attemptCauses(evs, "a");
    expect(readopted).toEqual(new Set(["a1"]));
    expect(causes).toEqual({ a1: { kind: "initial" } });
  });
});

describe("ofRecordAttemptId", () => {
  const a = (id: string, outcome: string, failed = false) => ({ id, outcome, failed });

  it("the LAST succeeded attempt wins", () => {
    expect(ofRecordAttemptId([a("a1", "succeeded"), a("a2", "succeeded")])).toBe("a2");
    // A later failure does not displace an earlier success.
    expect(ofRecordAttemptId([a("a1", "succeeded"), a("a2", "failed", true)])).toBe("a1");
  });

  it("falls back to the last attempt with a real verdict when nothing succeeded", () => {
    // Old-server shape: outcome absent-ish, failed=false → still of record.
    expect(ofRecordAttemptId([a("a1", ""), a("a2", "superseded")])).toBe("a1");
  });

  it("failed / superseded / running / cancelled are never of record", () => {
    expect(
      ofRecordAttemptId([
        a("a1", "failed", true),
        a("a2", "superseded"),
        a("a3", "running"),
        a("a4", "cancelled"),
      ]),
    ).toBeNull();
  });

  it("an empty list has nothing of record", () => {
    expect(ofRecordAttemptId([])).toBeNull();
  });
});

describe("attemptN", () => {
  it("parses the numeric part of an attempt id, 0 when malformed", () => {
    expect(attemptN("a3")).toBe(3);
    expect(attemptN("a12")).toBe(12);
    expect(attemptN("bogus")).toBe(0);
  });
});

describe("stepTiming", () => {
  const events = twoTakeRun();

  it("unwindowed: first AttemptStarted → last AttemptFinished per step", () => {
    const m = stepTiming(events, null);
    expect(m["a"]).toEqual({ start: 1000, end: 2000 });
    expect(m["b"]).toEqual({ start: 3000, end: 10000 }); // spans all three tries
    expect(m["c"]).toEqual({ start: 7000 }); // still running — no end
  });

  it("take-windowed: only THIS take's attempts count (rerun must not grow durations)", () => {
    const takes = deriveTakes(events);
    const view = replayTake(events, takes, takes[1]);
    const m = stepTiming(events, view.windowAttempts);
    expect(m["b"]).toEqual({ start: 9000, end: 10000 }); // a3 only
    expect(m["c"]).toEqual({ start: 11000 }); // a2 only
    // a has no window entry (carried forward) → unfiltered, keeps its timing.
    expect(m["a"]).toEqual({ start: 1000, end: 2000 });
  });
});

describe("visibleArtifacts", () => {
  const art = (o: Partial<Artifact> & { name: string }): Artifact => ({
    attempt: "a1",
    content_type: "application/octet-stream",
    of_record: false,
    size: 1,
    step: "b",
    succeeded: true,
    ...o,
  });

  it("latest view (no take view) passes artifacts through untouched", () => {
    const all = [art({ name: "bin", of_record: true })];
    expect(visibleArtifacts(all, null)).toBe(all);
  });

  it("time-travel: drops versions from attempts beyond the boundary frontier", () => {
    const events = twoTakeRun();
    const takes = deriveTakes(events);
    const tv = replayTake(events, takes, takes[0]); // frontier b→a2
    const rows = visibleArtifacts(
      [
        art({ name: "bin", attempt: "a2" }),
        art({ name: "bin", attempt: "a3", of_record: true }), // from take 2
      ],
      tv,
    );
    expect(rows.map((r) => r.attempt)).toEqual(["a2"]);
    // …and of-record is recomputed within the horizon (server flag was on a3).
    expect(rows[0].of_record).toBe(true);
  });

  it("time-travel: a step with no frontier in this take contributes nothing; provenance-less rows survive", () => {
    const events = twoTakeRun();
    const takes = deriveTakes(events);
    const tv = replayTake(events, takes, takes[0]);
    const rows = visibleArtifacts(
      [
        art({ name: "x.tar", step: "zz", attempt: "a1" }), // step never ran
        art({ name: "old.tar", step: "" }), // an old row: no provenance
      ],
      tv,
    );
    expect(rows.map((r) => r.name)).toEqual(["old.tar"]);
  });

  // Regression: an older version hid the files of every step it reused, since
  // only steps that ran inside the version had a frontier.
  it("time-travel: a step the version reused keeps its files, of record", () => {
    const events = [
      started(1000, "a", "a1"),
      finished(2000, "a", "a1"),
      started(3000, "c", "a1"),
      finished(4000, "c", "a1"),
      rerun(5000, "c", []),
      started(6000, "c", "a2"),
      finished(7000, "c", "a2"),
      rerun(8000, "c", []),
      started(9000, "c", "a3"),
      finished(10000, "c", "a3"),
    ];
    const takes = deriveTakes(events);
    const tv = replayTake(events, takes, takes[1]); // version 2 reran only c
    const rows = visibleArtifacts(
      [
        art({ name: "a.tar", step: "a", attempt: "a1", of_record: true }),
        art({ name: "c.tar", step: "c", attempt: "a2" }),
        art({ name: "c.tar", step: "c", attempt: "a3", of_record: true }), // version 3
      ],
      tv,
    );
    expect(rows.map((r) => `${r.step}@${r.attempt}:${r.of_record}`)).toEqual(["a@a1:true", "c@a2:true"]);
  });

  it("of-record within the horizon is the LAST succeeded version of each name", () => {
    const events = twoTakeRun();
    const takes = deriveTakes(events);
    const tv = replayTake(events, takes, takes[0]);
    const rows = visibleArtifacts(
      [
        art({ name: "bin", attempt: "a1", succeeded: true }),
        art({ name: "bin", attempt: "a2", succeeded: false }),
      ],
      tv,
    );
    expect(rows.map((r) => r.of_record)).toEqual([true, false]);
  });
});

describe("bucketOf / tally", () => {
  it("buckets the five named statuses and folds the rest into other", () => {
    expect(bucketOf("succeeded")).toBe("succeeded");
    expect(bucketOf("failed")).toBe("failed");
    expect(bucketOf("superseded")).toBe("superseded");
    expect(bucketOf("not_run")).toBe("notRun");
    expect(bucketOf("running")).toBe("running");
    expect(bucketOf("pending")).toBe("other");
    expect(bucketOf("skipped")).toBe("other");
  });

  it("tallies a status list into per-bucket counts", () => {
    expect(
      tally(
        ["succeeded", "succeeded", "failed", "not_run", "running", "pending", "skipped"].map((status) => ({ status })),
      ),
    ).toEqual({ succeeded: 2, failed: 1, allowed: 0, superseded: 0, notRun: 1, running: 1, other: 2 });
  });

  it("an allowed failure has its own bucket; the mark on a step that did not fail is ignored", () => {
    expect(bucketOf("failed", true)).toBe("allowed");
    expect(bucketOf("succeeded", true)).toBe("succeeded");
    expect(
      tally([
        { status: "failed", allowed_failure: true },
        { status: "failed", allowed_failure: false },
        { status: "running", allowed_failure: true },
      ]),
    ).toMatchObject({ failed: 1, allowed: 1, running: 1 });
  });
});

describe("versionRows", () => {
  const events = twoTakeRun();
  const takes = deriveTakes(events);
  const liveStatuses = ["succeeded", "succeeded", "running"].map((status) => ({ status })); // a, b, c live

  it("one row per take: closed takes replay their snapshot, the latest tallies live statuses", () => {
    const rows = versionRows(events, takes, liveStatuses, null, 1000);
    expect(rows).toHaveLength(2);
    expect(rows[0].label).toBe("original run");
    expect(rows[0].isLatest).toBe(false);
    // Take 1 snapshot: a succeeded, b succeeded, c superseded.
    expect(rows[0].summary).toMatchObject({ succeeded: 2, superseded: 1, running: 0 });
    expect(rows[1].label).toBe("latest");
    expect(rows[1].isLatest).toBe(true);
    expect(rows[1].summary).toMatchObject({ succeeded: 2, running: 1 });
  });

  it("each row says why the version exists, and who opened it", () => {
    const rows = versionRows(events, takes, liveStatuses, null, 1000, "PR #12");
    expect(rows[0].why).toBe("PR #12");
    expect(rows[1].why).toBe("you reran from b");
    expect(rows[1].sub).toContain("by a.kim");
    expect(versionRows(events, takes, liveStatuses, null, 1000)[0].why).toBe("original run");
  });

  it("selection: null selects the latest; a take number selects that row", () => {
    expect(versionRows(events, takes, liveStatuses, null, 1000).map((r) => r.isSelected)).toEqual(
      [false, true],
    );
    expect(versionRows(events, takes, liveStatuses, 1, 1000).map((r) => r.isSelected)).toEqual([
      true,
      false,
    ]);
  });
});

// Regression: the Artifacts pill and the step pane printed raw attempt ids
// (`plan@a4`) while the tries menu counted "try 2" within the version.
describe("attemptPlaces + tryLabel", () => {
  const events = twoTakeRun();
  const places = attemptPlaces(events);

  it("counts tries within each version, restarting after a rerun", () => {
    expect(places.b).toEqual({
      a1: { take: 1, try: 1 },
      a2: { take: 1, try: 2 },
      a3: { take: 2, try: 1 },
    });
    expect(places.c).toEqual({ a1: { take: 1, try: 1 }, a2: { take: 2, try: 1 } });
  });

  it("agrees with the take windows replayTake derives", () => {
    const takes = deriveTakes(events);
    for (const t of takes) {
      const view = replayTake(events, takes, t);
      for (const [step, ids] of Object.entries(view.windowAttempts)) {
        ids.forEach((id, i) => expect(places[step][id]).toEqual({ take: t.n, try: i + 1 }));
      }
    }
  });

  it("a manual retry stays in the version and only advances the try", () => {
    const p = attemptPlaces([
      started(1, "b", "a1"),
      retryRequested(2, "b", []),
      started(3, "b", "a2"),
    ]);
    expect(p.b.a2).toEqual({ take: 1, try: 2 });
  });

  it("names the version only when the attempt belongs to another one", () => {
    expect(tryLabel(places, "b", "a3", 2)).toBe("b · try 1");
    expect(tryLabel(places, "b", "a2", 2)).toBe("b · version 1 · try 2");
    expect(tryLabel(places, "b", "a2", 1)).toBe("b · try 2");
    expect(tryLabel(places, "b", "a2", null)).toBe("b · version 1 · try 2");
  });

  it("falls back to the raw id for an attempt the log does not know", () => {
    expect(tryLabel(places, "b", "a9", 2)).toBe("b · a9");
  });

  it("uses the display name in place of the step id when given one", () => {
    expect(tryLabel(places, "b", "a3", 2, "build · eu")).toBe("build · eu · try 1");
    expect(tryLabel(places, "b", "a2", 2, "build · eu")).toBe("build · eu · version 1 · try 2");
  });
});

// Regression: a step carried forward into a later version showed "nothing of
// record" under Outputs, though downstream steps read its earlier outputs.
describe("carriedOfRecord", () => {
  const events = twoTakeRun();
  const places = attemptPlaces(events);
  const att = (id: string, outcome: string) => ({ id, outcome, failed: outcome === "failed" });

  it("resolves the of-record attempt of an earlier version", () => {
    // `a` ran once in version 1 and was carried into version 2.
    expect(carriedOfRecord([att("a1", "succeeded")], places.a, 2)).toEqual({
      id: "a1",
      take: 1,
      try: 1,
    });
  });

  it("prefers the latest success of the earlier versions", () => {
    const list = [att("a1", "failed"), att("a2", "succeeded"), att("a3", "succeeded")];
    // Viewing a hypothetical version 3 where b did not run: version 2's a3 wins.
    expect(carriedOfRecord(list, places.b, 3)?.id).toBe("a3");
    // Viewing version 2 as if b had not run there: only version 1 counts.
    expect(carriedOfRecord(list, places.b, 2)).toEqual({ id: "a2", take: 1, try: 2 });
  });

  it("never borrows an attempt from the version in view or a later one", () => {
    expect(carriedOfRecord([att("a1", "succeeded")], places.a, 1)).toBeNull();
  });

  it("is null when nothing earlier is of record", () => {
    expect(carriedOfRecord([att("a1", "failed")], { a1: { take: 1, try: 1 } }, 2)).toBeNull();
    expect(carriedOfRecord([att("a1", "succeeded")], undefined, 2)).toBeNull();
  });
});

// Regression: a downstream step a rerun re-armed, still pending, read as
// "Reused from version 1" and showed version 1's outputs as of record.
describe("reusedOfRecord", () => {
  const places = attemptPlaces(twoTakeRun());
  const list = [{ id: "a1", outcome: "succeeded", failed: false }];

  it("names the earlier try only for a step the version reused", () => {
    expect(reusedOfRecord({ reused: true, list, places: places.a, viewedTake: 2 })).toEqual({
      id: "a1",
      take: 1,
      try: 1,
    });
  });

  it("is null for a step that is pending or did not run in this version", () => {
    expect(reusedOfRecord({ reused: false, list, places: places.a, viewedTake: 2 })).toBeNull();
    expect(reusedOfRecord({ reused: true, list, places: places.a, viewedTake: null })).toBeNull();
  });
});

describe("rowWhy", () => {
  it("names the trigger for the first version and the rerun for a later one", () => {
    const takes = deriveTakes(twoTakeRun());
    expect(rowWhy(takes, takes[0], "PR #131")).toBe("PR #131");
    expect(rowWhy(takes, takes[0])).toBe("original run");
    expect(rowWhy(takes, takes[1], "PR #131")).toBe("you reran from b");
  });
});

// Regression: the Artifacts header said "N versions", counting one copy per
// try, while "version" elsewhere on the page means a run version.
describe("artifactCount", () => {
  it("counts distinct file names", () => {
    expect(artifactCount([{ name: "app.tar" }, { name: "report.html" }])).toBe("2 files");
    expect(artifactCount([{ name: "app.tar" }])).toBe("1 file");
    expect(artifactCount([])).toBe("0 files");
  });

  it("adds the copy count when tries published the same file more than once", () => {
    expect(
      artifactCount([{ name: "app.tar" }, { name: "app.tar" }, { name: "report.html" }]),
    ).toBe("2 files · 3 copies");
  });
});

describe("versionOutcome", () => {
  const c = (
    o: Partial<Record<"succeeded" | "failed" | "allowed" | "superseded" | "notRun" | "running" | "other", number>>,
  ) => ({
    succeeded: 0, failed: 0, allowed: 0, superseded: 0, notRun: 0, running: 0, other: 0, ...o,
  });
  it("a failed step makes the version failed, before anything else", () => {
    expect(versionOutcome(c({ succeeded: 8, failed: 1, running: 1 }))).toBe("failed");
  });
  it("then running, then superseded, then succeeded", () => {
    expect(versionOutcome(c({ succeeded: 2, running: 1 }))).toBe("running");
    expect(versionOutcome(c({ succeeded: 2, superseded: 1, notRun: 1 }))).toBe("superseded");
    expect(versionOutcome(c({ succeeded: 9 }))).toBe("succeeded");
    expect(versionOutcome(c({ notRun: 3 }))).toBe("other");
  });
  // Regression: a version whose only failures were allowed read as failed.
  it("a version whose only failures are allowed succeeded", () => {
    expect(versionOutcome(c({ succeeded: 2, allowed: 1 }))).toBe("succeeded");
    expect(versionOutcome(c({ allowed: 1, failed: 1 }))).toBe("failed");
  });
});

describe("versionChanges", () => {
  // The dwh run's version 2: bump failed there and passed in version 3; the
  // eight other steps were carried over from version 1.
  it("lists steps that ran here and ended differently in the latest, and counts the carried ones", () => {
    const viewed = [
      { id: "meta", status: "succeeded", reused: true },
      { id: "manifest/index", status: "succeeded", reused: true },
      { id: "bump", status: "failed" },
    ];
    const latest = [
      { id: "meta", status: "succeeded" },
      { id: "manifest/index", status: "succeeded" },
      { id: "bump", status: "succeeded" },
    ];
    expect(versionChanges(viewed, latest)).toEqual({
      changes: [{ id: "bump", here: "failed", latest: "succeeded" }],
      carried: 2,
    });
  });
  it("leaves out a step with the same outcome or one the latest lacks", () => {
    expect(
      versionChanges(
        [{ id: "a", status: "succeeded" }, { id: "gone", status: "failed" }],
        [{ id: "a", status: "succeeded" }],
      ),
    ).toEqual({ changes: [], carried: 0 });
  });
});
