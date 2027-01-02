import { describe, expect, it } from "vitest";
import { resolveEntries } from "./approvers";
import { changedRules, environmentSentence, overlayAdds, ruleText, type RuleKey } from "./environment-rules";
import { planSave, toEditForm, type EnvironmentEditForm } from "./org-environments";
import { segmentsText } from "./repo-environments";

const env = {
  name: "prod",
  description: "",
  protection: {
    approvers: ["ops-lead"],
    allowed_refs: ["refs/heads/main", "refs/tags/v*"],
    wait_timer_s: 300,
    require_reason: true,
    approval_gate: {
      missing_gate_mode: "add" as const,
      added_gate_expiry_s: 86400,
      max_approval_age_s: 86400,
      replace_waiting_runs: "allow" as const,
      self_approval: "allow" as const,
      unknown_starter: "two_approvals" as const,
    },
  },
  eligibility: { all_projects: true, projects: [] },
};
const none = { approvers: [], allowed_refs: [], wait_timer_s: 0, require_reason: false };

/** A row's value and note as one string, for the form of `env` with `edit`
 *  made to it. */
function row(key: RuleKey, edit: (f: EnvironmentEditForm) => void = () => {}): string {
  const form = toEditForm(env);
  edit(form);
  const refs = form.baseline.approvers.split(", ").filter(Boolean);
  const { value, note } = ruleText(key, form, resolveEntries(refs, new Map()), "acme");
  return [segmentsText(value), ...(note ? [note] : [])].join(" | ");
}

describe("the rows", () => {
  it("say each rule in a few words", () => {
    expect(row("approvers")).toBe("ops-lead | All required · 1 person can approve now");
    expect(row("refs")).toBe("`main`, `v*` tags");
    expect(row("wait")).toBe("5 minutes · reason required");
    expect(row("gate")).toBe(
      "Added when missing | Gate expires in 1 day · approval valid for 1 day · newer run replaces waiting runs",
    );
    expect(row("projects")).toBe("All projects in acme");
  });

  it("say what an empty list means", () => {
    const noApprovers = (f: EnvironmentEditForm) => void (f.baseline.approvers = "");
    expect(row("approvers", noApprovers)).toBe("None");
    expect(row("wait", noApprovers)).toBe("No wait · reason required");
    expect(row("gate", noApprovers)).toBe("Not used | Needs an approver");
    expect(row("refs", (f) => void (f.baseline.allowedRefs = ""))).toBe("Any");
    expect(row("projects", (f) => void (f.allProjects = false))).toMatch(/^None \| Pipelines .* refused$/);
  });

  it("cut a long list, and count the rest", () => {
    expect(row("approvers", (f) => void (f.baseline.approvers = "a, b, c, d, e"))).toMatch(/^a, b, c and 2 more \|/);
  });

  it("say whose approval does not count", () => {
    expect(row("approvers", (f) => void (f.gate.selfApproval = "refuse"))).toBe(
      "ops-lead | All required · 1 person can approve now · not by whoever started the run",
    );
    const usual = (f: EnvironmentEditForm) =>
      void ((f.gate.selfApproval = "refuse"), (f.gate.unknownStarter = "usual_approvals"));
    expect(row("approvers", usual)).toMatch(/not by whoever started the run · no second approval when that is unknown$/);
  });

  it("show a half-typed number as typed", () => {
    expect(row("wait", (f) => void (f.baseline.waitTimerS = "1.5"))).toBe("“1.5” · reason required");
  });
});

describe("changedRules", () => {
  const changed = (edit: (f: EnvironmentEditForm) => void) => {
    const form = toEditForm(env);
    edit(form);
    return changedRules(toEditForm(env), form);
  };

  it("names the rows with an edit, in page order", () => {
    expect(changed(() => {})).toEqual([]);
    expect(
      changed((f) => {
        f.allProjects = false;
        f.gate.requiredApprovals = "1";
        f.baseline.requireReason = false;
      }),
    ).toEqual(["approvers", "wait", "projects"]);
  });

  it("counts neither spacing nor what no Save would send", () => {
    expect(changed((f) => void (f.baseline.allowedRefs = " refs/heads/main\n\nrefs/tags/v* "))).toEqual([]);
    expect(changed((f) => void (f.patterns = "web-*"))).toEqual([]);
    // With no approvers the wait is not editable; only the approvers changed.
    expect(
      changed((f) => {
        f.baseline.approvers = "";
        f.baseline.waitTimerS = "0";
      }),
    ).toEqual(["approvers"]);
  });
});

describe("changedRules and planSave", () => {
  // A row named as unsaved with nothing to send leaves a Save that is off and
  // says nothing.
  const edits: [string, (f: EnvironmentEditForm) => void, boolean][] = [
    ["the validity's default left blank", (f) => void (f.gate.maxApprovalAgeS = ""), false],
    ["a leading zero", (f) => void (f.baseline.waitTimerS = "0300"), false],
    ["the wait left blank", (f) => void (f.baseline.waitTimerS = ""), true],
    ["the expiry left blank", (f) => void (f.gate.addedGateExpiryS = ""), true],
    ["who may approve their own run", (f) => void (f.gate.selfApproval = "refuse"), true],
    ["what an unknown starter needs", (f) => void (f.gate.unknownStarter = "usual_approvals"), true],
    ["a count of every approver", (f) => void (f.gate.requiredApprovals = "1"), true],
  ];
  it.each(edits)("agree on %s", (_, edit, changes) => {
    const form = toEditForm(env);
    edit(form);
    expect(changedRules(toEditForm(env), form).length > 0).toBe(changes);
    expect((planSave(env, form).writes?.length ?? 0) > 0).toBe(changes);
  });

  it("agree that a wait of 0 left blank is no change", () => {
    const noWait = { ...env, protection: { ...env.protection, wait_timer_s: 0 } };
    const form = toEditForm(noWait);
    form.baseline.waitTimerS = "";
    expect(changedRules(toEditForm(noWait), form)).toEqual([]);
    expect(planSave(noWait, form)).toEqual({ writes: [] });
  });
});

describe("environmentSentence", () => {
  it("says what a deploy needs", () => {
    const s = environmentSentence(env);
    expect(segmentsText(s.text)).toBe(
      "A deploy from `main` or a `v*` tag needs approval from ops-lead and a reason, then waits 5 minutes.",
    );
    expect(s).toMatchObject({ open: false, problem: null });
  });

  it("says that nothing protects it, unless no project may deploy", () => {
    const open = environmentSentence({ ...env, protection: none });
    expect(segmentsText(open.text)).toBe("Not protected. A deploy from any branch or tag needs no approval.");
    expect(open.open).toBe(true);
    const closed = environmentSentence({ protection: none, eligibility: { all_projects: false, projects: [] } });
    expect(segmentsText(closed.text)).toBe("No project may deploy here.");
    expect(closed.open).toBe(false);
  });

  it("counts the approvers the chart names and nobody is found for", () => {
    const helm = (approvers: string[], waiting: number) =>
      environmentSentence({
        ...env,
        protection: { ...env.protection, approvers },
        managed_by_chart: { waiting: Array(waiting).fill({}) },
      }).problem;
    expect(helm(["ops-lead", "~person:t.nguyen", "~group:x"], 2)).toBe(
      "2 approvers were not found, so nothing can be approved.",
    );
    // Someone who left was taken off the list: the rest can still approve.
    expect(helm(["ops-lead"], 1)).toBe("1 approver was not found.");
  });
});

describe("overlayAdds", () => {
  it("lists what a project adds", () => {
    expect(
      segmentsText(
        overlayAdds({ approvers: ["j.lee"], allowed_refs: ["refs/heads/main"], wait_timer_s: 300, require_reason: true }),
      ),
    ).toBe("Adds 1 approver, a reason, a wait of 5 minutes, only `main`");
    expect(segmentsText(overlayAdds(none))).toBe("Adds no rule");
  });
});
