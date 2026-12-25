// The Run page's pure helpers: matrix labels, root failures, the summary
// counts, the default selection, the URL state, the graph node's meta line,
// the band fit and the step header's words.
import { describe, expect, it } from "vitest";
import {
  aboutDuration,
  allowedFailuresText,
  allowedTryOf,
  checkLaneTitle,
  failedSteps,
  clampRunUrl,
  columnNodeWidth,
  compactDuration,
  defaultSelection,
  isAllowedFailure,
  tryLine,
  failureWords,
  fitBand,
  matrixHeading,
  nodeMeta,
  notLatestNote,
  parseMatrixId,
  parseRunUrl,
  rootFailures,
  runSummary,
  runUrlParams,
  segmentByMatrix,
  statusGlyph,
  stepDisplayName,
  stepName,
  statusWord,
  tryStatusWords,
  versionStatus,
  runBadge,
} from "./run-page";

describe("parseMatrixId", () => {
  it("splits a cell id into its step, keys and values", () => {
    expect(parseMatrixId("plan[cluster=acme-production,phase=aws-cluster]")).toEqual({
      base: "plan",
      keys: ["cluster", "phase"],
      values: ["acme-production", "aws-cluster"],
    });
  });

  it("keeps a matrixed invoke's coordinate in the base", () => {
    expect(parseMatrixId("ship[svc=api]/probe[n=1]")).toEqual({ base: "ship[svc=api]/probe", keys: ["n"], values: ["1"] });
  });

  it("is null for a step that is not a matrix cell", () => {
    expect(parseMatrixId("build")).toBeNull();
    expect(parseMatrixId("ship[svc=api]/probe")).toBeNull();
  });

  // The compiler does not escape values, so each of these makes the split a
  // guess; the page shows the full id instead.
  it.each([
    ["a comma in a value", "plan[msg=a,b]"],
    ["an equals sign in a value", "plan[expr=a=b]"],
    ["a closing bracket in a value", "plan[x=a]b]"],
    ["an opening bracket in a value", "plan[x=a[y=b]"],
    ["an empty value", "plan[x=]"],
    ["an empty coordinate", "plan[]"],
    ["a repeated key", "plan[x=1,x=2]"],
    ["no step name", "[x=1]"],
  ])("is null for %s", (_why, id) => {
    expect(parseMatrixId(id)).toBeNull();
  });
});

describe("segmentByMatrix", () => {
  const ids = [
    "git",
    "plan[cluster=a,phase=x]",
    "plan[cluster=a,phase=y]",
    "plan[cluster=b,phase=x]",
    "apply[cluster=a]",
    "report",
  ];

  it("groups consecutive cells of one matrix under one heading, values only", () => {
    const segs = segmentByMatrix(ids, (id) => id);
    expect(segs.map((s) => (s.matrix ? matrixHeading(s.matrix) : null))).toEqual([
      null,
      "plan · matrix · cluster · phase",
      "apply · matrix · cluster",
      null,
    ]);
    expect(segs[1].items.map((i) => i.label)).toEqual(["a · x", "a · y", "b · x"]);
    expect(segs[0].items[0].label).toBe("git");
  });

  it("does not merge cells whose keys disagree, and labels a null id as its own segment", () => {
    const segs = segmentByMatrix(["plan[a=1]", "plan[b=2]", null], (id) => id);
    expect(segs).toHaveLength(3);
    expect(segs[2]).toEqual({ matrix: null, items: [{ item: null, label: "" }] });
  });

  it("falls back to the full id for a cell that does not parse", () => {
    const segs = segmentByMatrix(["plan[msg=a,b]"], (id) => id);
    expect(segs[0].matrix).toBeNull();
    expect(segs[0].items[0].label).toBe("plan[msg=a,b]");
  });
});

describe("stepName", () => {
  it("names a cell by its step and values, any other step by its id", () => {
    expect(stepName("plan[cluster=a,phase=x]")).toEqual({ base: "plan", cell: "a · x" });
    expect(stepName("build")).toEqual({ base: "build", cell: null });
  });
});

describe("rootFailures", () => {
  it("keeps the failed steps whose needs all passed", () => {
    const steps = [
      { id: "a", status: "succeeded", needs: [] },
      { id: "b", status: "failed", needs: ["a"] },
      { id: "c", status: "failed", needs: ["b"] },
      { id: "d", status: "failed", needs: [] },
      { id: "e", status: "succeeded", needs: ["a"] },
    ];
    expect(rootFailures(steps)).toEqual(["b", "d"]);
  });

  it("counts a need the run does not list as passed", () => {
    expect(rootFailures([{ id: "x", status: "failed", needs: ["gone"] }])).toEqual(["x"]);
  });

  // Regression: the allowed failure was named the root and hid the step that
  // failed the Run.
  it("never names an allowed failure, and counts it as passed for the steps after it", () => {
    const steps = [
      { id: "clone", status: "succeeded", needs: [] },
      { id: "lint", status: "failed", allowed_failure: true, needs: ["clone"] },
      { id: "test", status: "failed", needs: ["lint"] },
    ];
    expect(rootFailures(steps)).toEqual(["test"]);
    expect(rootFailures(steps.slice(0, 2))).toEqual([]);
  });
});

describe("runSummary", () => {
  it("counts running steps apart from the ones an infra condition holds back", () => {
    const steps = [
      { id: "git", status: "succeeded" },
      { id: "p1", status: "running" },
      { id: "p2", status: "running" },
      { id: "p3", status: "running" },
      { id: "p4", status: "running" },
    ];
    const s = runSummary(steps, { p3: "waiting for a node", p4: "waiting for a node" });
    expect(s).toMatchObject({ total: 5, running: 2, passed: 1, failed: 0, roots: [] });
    expect(s.held).toEqual([{ text: "waiting for a node", count: 2 }]);
  });

  it("names root failures for a failed run", () => {
    const s = runSummary(
      [
        { id: "a", status: "failed", needs: [] },
        { id: "b", status: "failed", needs: ["a"] },
      ],
      {},
    );
    expect(s.failed).toBe(2);
    expect(s.roots).toEqual(["a"]);
  });

  it("counts allowed failures apart from the failures that fail the Run", () => {
    const s = runSummary(
      [
        { id: "lint", status: "failed", allowed_failure: true },
        { id: "test", status: "succeeded", needs: ["lint"] },
      ],
      {},
    );
    expect(s).toMatchObject({ failed: 0, allowed: 1, roots: [] });
  });
});

describe("defaultSelection", () => {
  const steps = [
    { id: "clone", status: "succeeded", needs: [] },
    { id: "build", status: "failed", needs: ["clone"] },
    { id: "test", status: "running", needs: ["clone"] },
    { id: "lint", status: "running", needs: ["clone"] },
  ];

  it("opens on a gate waiting for a decision first", () => {
    expect(defaultSelection({ steps, gates: ["approve"], held: ["lint"] })).toBe("approve");
  });

  it("then the first root failure", () => {
    expect(defaultSelection({ steps, gates: [], held: ["lint"] })).toBe("build");
  });

  it("then the first allowed failure", () => {
    const green = [
      { id: "clone", status: "succeeded", needs: [] },
      { id: "lint", status: "failed", allowed_failure: true, needs: ["clone"] },
      { id: "test", status: "succeeded", needs: ["lint"] },
    ];
    expect(defaultSelection({ steps: green, gates: [], held: [] })).toBe("lint");
    const red = [...green.slice(0, 2), { id: "test", status: "failed", needs: ["lint"] }];
    expect(defaultSelection({ steps: red, gates: [], held: [] })).toBe("test");
  });

  it("then a step an infra condition holds back, then the first running step", () => {
    const live = steps.map((s) => (s.id === "build" ? { ...s, status: "succeeded" } : s));
    expect(defaultSelection({ steps: live, gates: [], held: ["lint"] })).toBe("lint");
    expect(defaultSelection({ steps: live, gates: [], held: [] })).toBe("test");
  });

  it("then the last finished step, then the first step", () => {
    const done = [
      { id: "a", status: "succeeded" },
      { id: "b", status: "succeeded" },
      { id: "c", status: "skipped" },
    ];
    expect(defaultSelection({ steps: done, gates: [], held: [] })).toBe("b");
    expect(defaultSelection({ steps: [{ id: "a", status: "pending" }], gates: [], held: [] })).toBe("a");
    expect(defaultSelection({ steps: [], gates: [], held: [] })).toBeNull();
  });
});

describe("parseRunUrl", () => {
  it("reads well-formed params", () => {
    expect(parseRunUrl({ step: "3", v: "2", try: "1", tab: "activity", ptab: "source" })).toEqual({
      step: 3,
      v: 2,
      try: 1,
      tab: "activity",
      ptab: "source",
    });
  });

  it("drops malformed values instead of failing", () => {
    expect(
      parseRunUrl({ step: "build", service: "-1", v: "0", try: "1.5", tab: "pipeline", ptab: "origin" }),
    ).toEqual({});
  });

  it("reads the Manifest tab", () => {
    expect(parseRunUrl({ tab: "manifest" })).toEqual({ tab: "manifest" });
    // The Outputs tab became part of Results: an old link opens Results.
    expect(parseRunUrl({ ptab: "outputs" })).toEqual({ ptab: "results" });
  });

  it("takes the first of a repeated param", () => {
    expect(parseRunUrl({ step: ["2", "5"] })).toEqual({ step: 2 });
  });

  it("reads the Artifacts step filter only with the Artifacts tab", () => {
    expect(parseRunUrl({ tab: "artifacts", from: "2" })).toEqual({ tab: "artifacts", from: 2 });
    expect(parseRunUrl({ from: "2" })).toEqual({});
    expect(parseRunUrl({ tab: "artifacts", from: "build" })).toEqual({ tab: "artifacts" });
  });
});

describe("clampRunUrl", () => {
  const ctx = {
    steps: 4,
    services: 1,
    versions: 3,
    triesOf: (step: number, v: number) => (step === 1 ? v : 1),
  };

  it("keeps params that exist in the run", () => {
    expect(clampRunUrl({ step: 1, v: 2, try: 2, ptab: "results" }, ctx)).toEqual({ step: 1, v: 2, try: 2, ptab: "results" });
  });

  it("drops a try past the version's tries, and a step past the end", () => {
    expect(clampRunUrl({ step: 1, v: 1, try: 4 }, ctx)).toEqual({ step: 1, v: 1 });
    expect(clampRunUrl({ step: 9, try: 1 }, ctx)).toEqual({});
  });

  it("drops the latest version (its absence means latest) and one past it", () => {
    expect(clampRunUrl({ v: 3 }, ctx)).toEqual({});
    expect(clampRunUrl({ v: 7 }, ctx)).toEqual({});
  });

  it("counts tries in the latest version when v is absent", () => {
    expect(clampRunUrl({ step: 1, try: 3 }, ctx)).toEqual({ step: 1, try: 3 });
  });

  it("drops an Artifacts step filter past the end", () => {
    expect(clampRunUrl({ tab: "artifacts", from: 3 }, ctx)).toEqual({ tab: "artifacts", from: 3 });
    expect(clampRunUrl({ tab: "artifacts", from: 4 }, ctx)).toEqual({ tab: "artifacts" });
  });

  it("keeps a service until the list loads, then drops one past the end; a step wins", () => {
    expect(clampRunUrl({ service: 5 }, { ...ctx, services: null })).toEqual({ service: 5 });
    expect(clampRunUrl({ service: 5 }, ctx)).toEqual({});
    expect(clampRunUrl({ service: 0, step: 0 }, ctx)).toEqual({ step: 0 });
  });
});

describe("runUrlParams", () => {
  it("writes every key, undefined for one to remove", () => {
    expect(runUrlParams({ step: 0, try: 2 })).toEqual({
      step: "0",
      service: undefined,
      v: undefined,
      try: "2",
      tab: undefined,
      ptab: undefined,
      from: undefined,
    });
    expect(runUrlParams({ tab: "activity", from: 1 }).from).toBeUndefined();
  });

  it("round-trips through parseRunUrl", () => {
    const s = { service: 1, v: 2, tab: "artifacts" as const, ptab: "workspace" as const, from: 3 };
    const params = runUrlParams(s);
    expect(parseRunUrl(params)).toEqual(s);
  });
});

describe("nodeMeta", () => {
  const now = 1_000_000;

  it("names the try that passed after earlier failures, replacing ×N", () => {
    expect(nodeMeta({ status: "succeeded", tries: 3, durationMs: 131_000 }, now)).toEqual({
      text: "passed on try 3 · 2m11s",
      tone: null,
    });
  });

  it("counts failed tries when every try failed", () => {
    expect(nodeMeta({ status: "failed", tries: 2, failedTries: 2, durationMs: 121_000 }, now)).toEqual({
      text: "failed 2 of 2 tries · 2m01s",
      tone: "failed",
    });
  });

  it("reads a single try plainly", () => {
    expect(nodeMeta({ status: "succeeded", tries: 1, durationMs: 156_000 }, now).text).toBe("passed · 2m36s");
    expect(nodeMeta({ status: "failed", tries: 1, durationMs: 126_000 }, now).text).toBe("failed · 2m06s");
  });

  it("says how long an infra condition has held a running step, in the warning tone", () => {
    const m = nodeMeta(
      { status: "running", tries: 1, note: { tone: "warning", text: "waiting for a node", since: now - 70_000 } },
      now,
    );
    expect(m).toEqual({ text: "waiting for a node · 1m10s", tone: "warning" });
  });

  it("shows a running clock, a gate and a verdict note", () => {
    expect(nodeMeta({ status: "running", tries: 1, runningSince: now - 72_000 }, now).text).toBe("running · 1m12s");
    expect(nodeMeta({ status: "waiting", tries: 0, gate: "manual" }, now).text).toBe("gate · manual");
    expect(nodeMeta({ status: "waiting", tries: 0, gate: "manual", approvalGate: true }, now).text).toBe(
      "gate · approval",
    );
    expect(nodeMeta({ status: "failed", tries: 1, note: { tone: "failed", text: "refused · yanked" } }, now)).toEqual({
      text: "refused · yanked",
      tone: "failed",
    });
  });
});

// Regression: "acme-shared-tools-eu-1 · aws-clus…" was cut at a fixed 320px.
describe("columnNodeWidth", () => {
  it("fits the column's longest label, between the minimum and the maximum", () => {
    const w = columnNodeWidth(["acme-shared-tools-eu-1 · aws-post-cluster", "git"]);
    expect(w).toBe(Math.round(41 * 7.5 + 68));
    expect(columnNodeWidth(["git"])).toBe(196);
    expect(columnNodeWidth(["x".repeat(200)])).toBe(460);
  });

  it("keeps room for the meta line", () => {
    expect(columnNodeWidth(["git"], { minChars: 26 })).toBe(Math.round(26 * 7.5 + 68));
  });
});

describe("fitBand", () => {
  it("draws at 100% when the graph fits the width, however tall it is", () => {
    expect(fitBand({ bandW: 1000, contentW: 700, contentH: 900, maxH: 480, pad: 24 })).toEqual({
      scale: 1,
      bandH: 480,
      pannable: true,
    });
    expect(fitBand({ bandW: 1000, contentW: 700, contentH: 200, maxH: 480, pad: 24 })).toEqual({
      scale: 1,
      bandH: 248,
      pannable: false,
    });
  });

  it("opens at the viewer's remembered zoom", () => {
    const f = fitBand({ bandW: 1000, contentW: 700, contentH: 200, maxH: 480, pad: 24, zoom: 1.2 });
    expect(f.scale).toBe(1.2);
    expect(f.bandH).toBe(Math.round(200 * 1.2 + 48));
  });

  it("never shrinks a wider graph: it pans sideways", () => {
    const a = fitBand({ bandW: 948, contentW: 1000, contentH: 100, maxH: 480, pad: 24 });
    expect(a.scale).toBe(1);
    expect(a.pannable).toBe(true);
    // A caller can still allow a shrink.
    const b = fitBand({ bandW: 948, contentW: 1000, contentH: 100, maxH: 480, pad: 24, minScale: 0.8 });
    expect(b.scale).toBeCloseTo(0.9);
    expect(b.pannable).toBe(false);
  });
});

describe("tryStatusWords", () => {
  const now = 10_000_000;
  it("says what the selected try did and for how long", () => {
    expect(tryStatusWords({ outcome: "succeeded", startedAt: 0, finishedAt: 131_000 }, now).text).toBe(
      "✓ Passed in 2m11s",
    );
    expect(
      tryStatusWords({ outcome: "failed", failure: "step", startedAt: 0, finishedAt: 126_000 }, now).text,
    ).toBe("✕ Failed after 2m06s: step error");
    expect(tryStatusWords({ outcome: "running", startedAt: now - 72_000 }, now).text).toBe("● Running for 1m12s");
  });

  it("says what an infra condition holds the try back on", () => {
    expect(tryStatusWords({ outcome: "running", startedAt: 0 }, now, "waiting for a node")).toEqual({
      text: "◷ Waiting for a node",
      tone: "warning",
    });
  });
});

describe("tryLine", () => {
  const tries = [
    { outcome: "failed", failureDetail: "the node was drained" },
    { outcome: "failed", failureDetail: "exit 1" },
    { outcome: "succeeded" },
  ];

  it("gives a failed try's reason, and how long it waited for a node", () => {
    expect(tryLine({ tries, selected: 1, heldBeforeMs: 65_000 })).toEqual({
      reason: "exit 1",
      waited: "waited about 1m for a node",
    });
  });

  // The status already says the try passed and the try strip shows the failed
  // ones before it.
  it("has nothing to add for a passing try, earlier failures or not", () => {
    expect(tryLine({ tries, selected: 2 })).toEqual({});
    expect(tryLine({ tries: [{ outcome: "failed" }], selected: 0 })).toEqual({});
  });

  it("names the version and try a step that did not run was reused from", () => {
    expect(tryLine({ tries: [], selected: null, carried: { take: 2, try: 1 } })).toEqual({
      reused: { take: 2, try: 1 },
    });
  });

  // Regression: a downstream step a rerun re-armed, still pending, read as
  // "Reused from version 1". The pane passes `carried` only for a step the
  // version reused (takes.ts `reusedOfRecord`).
  it("has nothing to say for a step that is pending in this version", () => {
    expect(tryLine({ tries: [], selected: null, carried: null })).toEqual({});
  });

  it("gives an active condition's message as the reason", () => {
    expect(
      tryLine({ tries: [{ outcome: "running" }], selected: 0, held: { text: "waiting for a node", message: "0/14 nodes" } }),
    ).toEqual({ reason: "0/14 nodes" });
  });
});

describe("notLatestNote", () => {
  it("says what the newest try is doing when an older one is selected", () => {
    const tries = [{ outcome: "failed" }, { outcome: "failed" }, { outcome: "running" }];
    expect(notLatestNote(tries, 0)).toEqual({ text: "Not the latest try: try 3 is running", latest: 2 });
    expect(notLatestNote(tries, 2)).toBeNull();
    expect(notLatestNote(tries, null)).toBeNull();
  });
});

describe("stepDisplayName", () => {
  it("joins a matrix cell's values to its step, and leaves any other id alone", () => {
    expect(stepDisplayName("plan[cluster=prod,phase=aws]")).toBe("plan · prod · aws");
    expect(stepDisplayName("build")).toBe("build");
  });
});

describe("statusGlyph", () => {
  it("has a glyph per status, and a hollow one for the rest", () => {
    expect(statusGlyph("succeeded")).toBe("✓");
    expect(statusGlyph("failed")).toBe("✕");
    expect(statusGlyph("superseded")).toBe("⊘");
    expect(statusGlyph("pending")).toBe("○");
  });
});

describe("failureWords", () => {
  it("names a failure class, and passes an unknown one through", () => {
    expect(failureWords("timeout")).toBe("timed out");
    expect(failureWords(null)).toBe("failed");
    expect(failureWords("oom")).toBe("oom");
  });
});

describe("compactDuration", () => {
  it("keeps a tenth of a second under 10s, then whole units", () => {
    expect(compactDuration(4_200)).toBe("4.2s");
    expect(compactDuration(72_000)).toBe("1m12s");
    expect(compactDuration(3_780_000)).toBe("1h03m");
    expect(compactDuration(-5)).toBe("0.0s");
  });
});

describe("aboutDuration", () => {
  it("rounds to the largest unit", () => {
    expect(aboutDuration(40_000)).toBe("about 40s");
    expect(aboutDuration(65_000)).toBe("about 1m");
    expect(aboutDuration(2 * 3_600_000)).toBe("about 2h");
  });
});

describe("allowed failures", () => {
  const now = 1_000_000;
  it("says a failure was allowed in the row, the node and the step header", () => {
    expect(statusWord("failed", true)).toBe("Failed (allowed)");
    expect(statusWord("failed")).toBe("Failed");
    expect(statusWord("succeeded", true)).toBe("Passed");
    expect(nodeMeta({ status: "failed", tries: 1, durationMs: 126_000, allowedFailure: true }, now)).toEqual({
      text: "failed (allowed) · 2m06s",
      tone: "failed",
    });
    expect(
      nodeMeta({ status: "failed", tries: 2, failedTries: 2, durationMs: 121_000, allowedFailure: true }, now).text,
    ).toBe("failed (allowed) 2 of 2 tries · 2m01s");
    expect(
      tryStatusWords({ outcome: "failed", failure: "step", startedAt: 0, finishedAt: 126_000 }, now, null, true),
    ).toEqual({ text: "✕ Failed (allowed) after 2m06s: step error", tone: "failed" });
  });
  it("names the Check lane that has the failure", () => {
    expect(statusWord("failed", true, "security")).toBe("Failed (security lane)");
    expect(statusWord("succeeded", false, "security")).toBe("Passed");
    expect(nodeMeta({ status: "failed", tries: 1, allowedFailure: true, checkLane: "security" }, now).text).toBe(
      "failed (security lane)",
    );
    expect(tryStatusWords({ outcome: "failed", failure: "infra" }, now, null, true, "security").text).toBe(
      "✕ Failed (security lane): infrastructure error",
    );
    expect(checkLaneTitle({ name: "security", verdict: "failed", failed: ["trivy"], not_run: ["sbom"] })).toContain(
      "failed: trivy; not run, a step before failed: sbom",
    );
  });
  it("is a failed step with the mark", () => {
    expect(isAllowedFailure({ status: "failed", allowed_failure: true })).toBe(true);
    expect(isAllowedFailure({ status: "failed", allowed_failure: false })).toBe(false);
    expect(isAllowedFailure({ status: "failed" })).toBe(false);
    expect(isAllowedFailure({ status: "succeeded", allowed_failure: true })).toBe(false);
  });
  it("words the count, and says nothing for none", () => {
    expect(allowedFailuresText(0)).toBe("");
    expect(allowedFailuresText(1)).toBe("1 allowed failure");
    expect(allowedFailuresText(3)).toBe("3 allowed failures");
    expect(allowedFailuresText(0, true)).toBe("");
    expect(allowedFailuresText(1, true)).toBe("1 allowed");
    expect(allowedFailuresText(3, true)).toBe("3 allowed");
  });
});

// Regression: an older version whose only failure was allowed showed the
// badge "failed".
describe("versionStatus", () => {
  const st = (status: string, allowed_failure = false) => ({ id: status, status, allowed_failure });
  it("ignores allowed failures", () => {
    expect(versionStatus([st("succeeded"), st("failed", true), st("skipped")], "running")).toBe("succeeded");
    expect(versionStatus([st("failed", true), st("failed")], "running")).toBe("failed");
  });
  it("then cancelled, then superseded, else the fallback", () => {
    expect(versionStatus([st("dead_lettered")], "x")).toBe("failed");
    expect(versionStatus([st("cancelled"), st("superseded")], "x")).toBe("cancelled");
    expect(versionStatus([st("succeeded"), st("superseded")], "x")).toBe("superseded");
    expect(versionStatus([st("succeeded"), st("running")], "x")).toBe("x");
    expect(versionStatus([], "x")).toBe("x");
  });
});

// Regression: the List view's "Failed N" counted allowed failures on a green
// Run.
describe("failedSteps", () => {
  it("keeps only the failures that fail the Run", () => {
    const steps = [
      { id: "lint", status: "failed", allowedFailure: true },
      { id: "test", status: "failed", allowedFailure: false },
      { id: "build", status: "failed" },
      { id: "clone", status: "succeeded" },
    ];
    expect(failedSteps(steps).map((s) => s.id)).toEqual(["test", "build"]);
    expect(failedSteps([{ id: "lint", status: "failed", allowedFailure: true }])).toEqual([]);
  });
});

// Regression: the step header read the mark from the live step, so an older
// version whose step ran again later lost "(allowed)".
describe("allowedTryOf", () => {
  it("is the last try in the version in view, only for an allowed failure there", () => {
    expect(allowedTryOf({ status: "failed", allowed_failure: true, lastTry: "a1" })).toBe("a1");
    expect(allowedTryOf({ status: "running", allowed_failure: true, lastTry: "a2" })).toBeNull();
    expect(allowedTryOf({ status: "failed", allowed_failure: false, lastTry: "a1" })).toBeNull();
    expect(allowedTryOf({ status: "failed", allowed_failure: true })).toBeNull();
  });
});

describe("runBadge", () => {
  const rejection = { step: "approve", outcome: "rejected" as const, by: "a.kim", reason: "not today" };
  it("a failed Run a person stopped at a gate reads rejected, with who and why", () => {
    expect(runBadge({ status: "failed", rejection }, null)).toEqual({ status: "rejected", title: "rejected by a.kim: not today" });
    expect(runBadge({ status: "failed", rejection: { ...rejection, reason: null } }, null).title).toBe("rejected by a.kim");
  });
  it("any other Run, and an older version in view, keep their status", () => {
    expect(runBadge({ status: "failed" }, null)).toEqual({ status: "failed", title: null });
    expect(runBadge({ status: "running", rejection }, null).status).toBe("running");
    expect(runBadge({ status: "failed", rejection }, "succeeded")).toEqual({ status: "succeeded", title: null });
    expect(runBadge(null, null)).toEqual({ status: "", title: null });
  });
});
