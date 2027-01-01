import { describe, expect, it } from "vitest";
import type { PlannedStep } from "./api/runs";
import { plannedSteps, stepCount } from "./planned-steps";

const step = (id: string, more: Partial<PlannedStep> = {}): PlannedStep => ({
  id,
  needs: [],
  environment_approval_gate: false,
  deploy: false,
  origin: [],
  ...more,
});
const notes = (approvals: number | undefined, ...steps: PlannedStep[]) =>
  plannedSteps({ steps, environment: { name: "prod", approvals, reason_required: false } }).map((s) => s.note?.text ?? null);

describe("the steps of a pipeline that has not run", () => {
  /** Kills: a number of approvals the server did not give, or given for a
   * gate the Environment's approvers do not release. */
  it("gives the number of approvals only where it is known", () => {
    const approval = step("approve", { gate: "manual", environment_approval_gate: true });
    expect(notes(2, step("build"), approval, step("qa", { gate: "manual" }), step("soak", { gate: "timer" }))).toEqual([
      null,
      "2 approvals",
      "approval",
      "timer",
    ]);
    expect(notes(1, approval)).toEqual(["1 approval"]);
    expect(notes(undefined, approval)).toEqual(["approval"]);
  });

  it("does not count gates as steps", () => {
    expect(stepCount(plannedSteps({ steps: [step("a"), step("hold", { gate: "manual" })] }))).toBe("1 step");
  });
});
