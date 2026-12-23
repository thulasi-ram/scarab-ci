import { describe, it, expect } from "vitest";
import {
  appliesToEnvironments,
  appliesToProjects,
  decisionVerdict,
  isCelPolicy,
  newSettingForm,
  runDecisionViews,
  policyBlocks,
  runPolicySummary,
  settingBody,
  settingFormErrors,
  settingFormOf,
  splitEntries,
  policyDecisionRows,
  typedSettingHome,
  type DecisionRecordLike,
  type StoredPolicyLike,
} from "./policies";

const decision = (results: [string, string, string?][], deny = false): DecisionRecordLike => ({
  id: "d",
  org: "acme",
  at: 0,
  decision: {
    checkpoint: "run.create",
    results: results.map(([policy_id, kind, mode = "enforce"]) => ({ policy_id, mode, outcome: { kind } })),
    outcome: deny ? { kind: "deny", messages: ["no"] } : { kind: "allow" },
  },
});

const stored = (id: string, policy: StoredPolicyLike["policy"], deleted = false): StoredPolicyLike => ({
  id,
  org: "acme",
  name: policy.name,
  level: "org",
  version: 1,
  content_hash: "h",
  created_at: 0,
  updated_at: 0,
  deleted,
  policy,
});

describe("decisionVerdict", () => {
  it("reads the decision's outcome", () => {
    expect(decisionVerdict(decision([], true))).toBe("denied");
    expect(decisionVerdict(decision([]))).toBe("allowed");
  });
});

describe("applies to", () => {
  it("says all projects, or the patterns with their exceptions", () => {
    expect(appliesToProjects({ name: "p", checkpoint: "run.create" })).toBe("all projects");
    expect(
      appliesToProjects({
        name: "p",
        checkpoint: "run.create",
        match: { projects: ["web-*"], except_projects: ["web-legacy"] },
      }),
    ).toBe("web-*, except web-legacy");
    expect(appliesToEnvironments({ name: "p", checkpoint: "run.create" })).toBe("any");
    expect(
      appliesToEnvironments({ name: "p", checkpoint: "run.create", match: { environments: ["prod"] } }),
    ).toBe("prod");
  });
});

describe("CEL Policies and typed settings", () => {
  const cel = stored("1", { name: "cel", checkpoint: "run.create", rules: [] });
  const gone = stored("2", { name: "gone", checkpoint: "run.create", rules: [] }, true);
  const libs = stored("3", {
    name: "libs",
    checkpoint: "run.create",
    setting: { libraries_allowed: { sources: ["github.com/acme/*"] } },
  });
  const plugins = stored("4", {
    name: "gates",
    checkpoint: "run.create",
    setting: { plugins_allowed: { installations: ["argocd"] } },
  });

  it("lists live CEL Policies only", () => {
    expect([cel, gone, libs].filter(isCelPolicy).map((p) => p.name)).toEqual(["cel"]);
  });

  it("sends a library or plugin list to its feature's policies panel, and nothing else anywhere", () => {
    expect(typedSettingHome("acme", libs.policy)).toEqual({
      label: "Libraries",
      href: "/orgs/acme/settings/libraries#library-policies",
    });
    expect(typedSettingHome("a b", plugins.policy)).toEqual({
      label: "Plugins",
      href: "/orgs/a%20b/settings/plugins#plugin-policies",
    });
    expect(typedSettingHome("acme", cel.policy)).toBeNull();
    expect(
      typedSettingHome("acme", { name: "x", checkpoint: "run.create", setting: { unknown_kind: { a: [] } } }),
    ).toBeNull();
  });
});

describe("policyDecisionRows", () => {
  const record = (
    id: string,
    at: number,
    results: { policy_id: string; mode?: string; outcome: Record<string, unknown> }[],
    extra: Partial<DecisionRecordLike> = {},
  ): DecisionRecordLike => ({
    id,
    org: "acme",
    at,
    ...extra,
    decision: {
      checkpoint: "run.create",
      results: results as DecisionRecordLike["decision"]["results"],
      outcome: { kind: "allow" },
    },
  });

  it("shows this Policy's outcome, newest first, and counts the decisions it did not match", () => {
    const { rows, notMatched } = policyDecisionRows(
      [
        record("a", 1, [
          { policy_id: "p1", outcome: { kind: "passed" } },
          { policy_id: "p2", outcome: { kind: "denied", messages: ["other"] } },
        ]),
        record("b", 3, [{ policy_id: "p1", mode: "audit", outcome: { kind: "would_deny", messages: ["no"] } }], {
          project: "web",
          run_id: "r1",
        }),
        record("c", 2, [{ policy_id: "p1", outcome: { kind: "not_matched" } }]),
        // Not this Policy's decision at all: neither listed nor counted.
        record("d", 4, [{ policy_id: "p2", outcome: { kind: "passed" } }]),
      ],
      "p1",
    );
    expect(rows.map((r) => [r.id, r.outcome, r.messages])).toEqual([
      ["b", "would_deny", ["no"]],
      ["a", "allowed", []],
    ]);
    expect(rows[0]).toMatchObject({ project: "web", runId: "r1", checkpoint: "run.create" });
    expect(notMatched).toBe(1);
  });
});

describe("runDecisionViews", () => {
  const record = (
    id: string,
    at: number,
    results: { policy_id: string; name?: string; mode?: string; outcome: Record<string, unknown> }[],
    extra: Partial<DecisionRecordLike> = {},
  ): DecisionRecordLike => ({
    id,
    org: "acme",
    at,
    ...extra,
    decision: {
      checkpoint: extra.step_id ? "step.admit" : "run.create",
      input: { project: { name: "web" } },
      results: results as DecisionRecordLike["decision"]["results"],
      outcome: results.some((r) => r.outcome.kind === "denied") ? { kind: "deny", messages: ["no"] } : { kind: "allow" },
    },
  });

  it("leaves out decisions no Policy matched, and the results that did not match", () => {
    const views = runDecisionViews([
      record("b", 2, [
        { policy_id: "p1", name: "one", outcome: { kind: "denied", messages: ["Release from main."] } },
        { policy_id: "p2", name: "two", outcome: { kind: "not_matched" } },
      ]),
      record("a", 1, [{ policy_id: "p2", name: "two", outcome: { kind: "not_matched" } }]),
    ]);
    expect(views.map((v) => v.id)).toEqual(["b"]);
    expect(views[0]!.results).toEqual([
      { policyId: "p1", name: "one", level: "", outcome: "denied", messages: ["Release from main."] },
    ]);
    expect(views[0]!.verdict).toBe("denied");
    expect(views[0]!.input).toEqual({ project: { name: "web" } });
  });

  it("names a failed rule by its mode, and sorts oldest first", () => {
    const views = runDecisionViews([
      record("late", 9, [{ policy_id: "a", mode: "audit", outcome: { kind: "error", message: "boom" } }], {
        step_id: "deploy",
        attempt: 2,
      }),
      record("early", 1, [{ policy_id: "e", mode: "enforce", outcome: { kind: "error", message: "boom" } }]),
    ]);
    expect(views.map((v) => [v.id, v.results[0]!.outcome])).toEqual([
      ["early", "denied"],
      ["late", "would_deny"],
    ]);
    expect(views[1]!.step).toBe("deploy");
    expect(views[1]!.attempt).toBe(2);
  });

  it("is empty for a Run with no decisions", () => {
    expect(runDecisionViews([])).toEqual([]);
  });

  it("blocks while a denial holds: no later decision, and the Step did not go on", () => {
    const deny = [{ policy_id: "p", name: "no-latest", outcome: { kind: "denied", messages: ["Pin the image."] } }];
    const records = [
      record("a", 1, deny, { step_id: "build", attempt: 1 }),
      record("b", 2, deny, { step_id: "deploy", attempt: 1 }),
      record("c", 3, deny, { step_id: "smoke", attempt: 1 }),
      record("d", 4, [{ policy_id: "p", outcome: { kind: "would_deny", messages: ["x"] } }]),
    ];
    const status: Record<string, string> = { build: "failed", deploy: "failed", smoke: "succeeded" };
    const stepOf = (s: string) => ({ status: status[s]!, attempts: 1 });
    const blocks = policyBlocks(runDecisionViews(records), stepOf);
    expect(blocks).toMatchObject([
      { policies: ["no-latest"], builtin: false, stopped: "steps", steps: ["build", "deploy"], messages: ["Pin the image."] },
    ]);
    // Launched again after the Policy was changed: it matches nothing now.
    records.push(record("e", 5, [{ policy_id: "p", outcome: { kind: "not_matched" } }], { step_id: "deploy", attempt: 1 }));
    expect(policyBlocks(runDecisionViews(records), stepOf)[0]!.steps).toEqual(["build"]);
  });

  it("blocks no longer once the Step's next Attempt failed for its own reason, with no decision recorded", () => {
    const denied = record("a", 1, [{ policy_id: "p", outcome: { kind: "denied", messages: ["no"] } }], {
      step_id: "deploy",
      attempt: 1,
    });
    const blocks = (step: { status: string; attempts: number }) =>
      policyBlocks(runDecisionViews([denied]), () => step).length;
    expect(blocks({ status: "failed", attempts: 1 })).toBe(1);
    // Rerun: waiting to launch, running, then failed on its own.
    for (const status of ["pending", "running", "failed"]) expect(blocks({ status, attempts: 2 })).toBe(0);
    // Rerun, and the Run cancelled before the launch.
    for (const status of ["pending", "cancelled"]) expect(blocks({ status, attempts: 1 })).toBe(0);
    // The dialog of all decisions still has it.
    expect(runDecisionViews([denied]).map((v) => v.verdict)).toEqual(["denied"]);
  });

  it("blocks a gate only while it waits: not once a person rejected it, nor when it waits anew", () => {
    const denied = record("a", 5, [{ policy_id: "p", outcome: { kind: "denied", messages: ["no"] } }], {
      step_id: "approve",
    });
    denied.decision.checkpoint = "gate.resolve";
    const blocks = (status: string, ended: (number | null)[]) =>
      policyBlocks(runDecisionViews([denied]), () => ({
        gate: "manual",
        status,
        attempts: ended.length,
        attempt_list: ended.map((finished_at) => ({ finished_at })),
      }));
    // Refused at 5, after an earlier wait that ended at 2.
    expect(blocks("pending", [2, null])).toMatchObject([{ stopped: "gates", steps: ["approve"] }]);
    for (const status of ["failed", "succeeded", "skipped", "cancelled"]) expect(blocks(status, [2, 7])).toEqual([]);
    expect(blocks("pending", [2, 7, null])).toEqual([]);
  });

  it("summarises denied decisions and audit-mode would-denies", () => {
    const views = runDecisionViews([
      record("a", 1, [{ policy_id: "p", outcome: { kind: "would_deny", messages: ["x"] } }]),
      record("b", 2, [{ policy_id: "q", outcome: { kind: "denied", messages: ["y"] } }]),
    ]);
    expect(runPolicySummary(views)).toBe("2 decisions · 1 denied · 1 would deny in audit mode");
  });
});

describe("library and plugin list forms", () => {
  it("splits entries on lines and commas, dropping blanks and repeats", () => {
    expect(splitEntries(" github.com/acme/*\n\ngithub.com/x, github.com/acme/* ")).toEqual([
      "github.com/acme/*",
      "github.com/x",
    ]);
  });

  it("starts a library list in audit mode and a plugin list enforced", () => {
    expect(newSettingForm("libraries_allowed").mode).toBe("audit");
    expect(newSettingForm("plugins_allowed").mode).toBe("enforce");
    expect(newSettingForm("libraries_blocked").name).toBe("libraries-blocked");
  });

  it("builds an org body with its match and a project body without one", () => {
    const form = {
      ...newSettingForm("libraries_allowed"),
      entries: "github.com/acme/*",
      projects: "web-*",
      exceptProjects: "web-legacy",
    };
    expect(settingBody(form, "org")).toEqual({
      name: "libraries-allowed",
      checkpoint: "run.create",
      mode: "audit",
      setting: { libraries_allowed: { sources: ["github.com/acme/*"] } },
      match: { projects: ["web-*"], except_projects: ["web-legacy"], environments: [], trigger_kinds: [] },
    });
    expect(settingBody(form, "project").match).toBeUndefined();
  });

  it("reads a stored list back into the form", () => {
    const body = settingBody({ ...newSettingForm("plugins_allowed"), entries: "argocd\nflux" }, "org");
    expect(settingFormOf(body)).toMatchObject({ kind: "plugins_allowed", entries: "argocd\nflux", mode: "enforce" });
  });

  it("refuses what the server would: a bad name, no entries, a misplaced *", () => {
    expect(settingFormErrors({ ...newSettingForm("libraries_allowed"), name: "has space" })).toEqual({
      name: "1 to 100 letters, digits, -, _ or .",
      entries: "Add at least one entry.",
    });
    expect(
      settingFormErrors({ ...newSettingForm("libraries_allowed"), entries: "github.com/*/libs" }).entries,
    ).toMatch(/prefix ending in \*/);
    expect(settingFormErrors({ ...newSettingForm("plugins_allowed"), entries: "argo*" }).entries).toMatch(
      /no \*/,
    );
    expect(settingFormErrors({ ...newSettingForm("libraries_allowed"), entries: "github.com/acme/*" })).toEqual({});
  });
});
