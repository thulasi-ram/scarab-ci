// The steps of a pipeline that has not run, as the graph draws them
// (`components/Dag.tsx`, `planned`). Pure, so it is tested without a DOM.
import type { PipelineInterface, PlannedStep } from "./api/runs";
import type { DagStep } from "./components/Dag";
import { addedByLabel, isEnvironmentApprovalGate } from "./gates";

const isApproval = (s: PlannedStep) => isEnvironmentApprovalGate({ ...s, status: "pending" });

/** What a gate waits for. The number of approvals is given only when the
 * server knows it before the run. */
function gateWaits(s: PlannedStep, approvals: number | null | undefined): string {
  if (s.gate !== "manual") return s.gate ?? "";
  if (!isApproval(s) || approvals == null) return "approval";
  return approvals === 1 ? "1 approval" : `${approvals} approvals`;
}

export function plannedSteps(iface: Pick<PipelineInterface, "steps" | "environment">): DagStep[] {
  return (iface.steps ?? []).map((s) => ({
    id: s.id,
    status: "pending",
    attempts: 0,
    needs: s.needs,
    gate: s.gate,
    deploy: s.deploy,
    origin: s.origin,
    note: s.gate ? { tone: "waiting", text: gateWaits(s, iface.environment?.approvals) } : null,
    addedBy: addedByLabel({ ...s, status: "pending" }, null),
  }));
}

/** "4 steps": gates are not counted. */
export function stepCount(steps: DagStep[]): string {
  const n = steps.filter((s) => !s.gate).length;
  return n === 1 ? "1 step" : `${n} steps`;
}
