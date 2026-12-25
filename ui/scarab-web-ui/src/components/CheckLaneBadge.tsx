// One Check lane of a Run beside the Run's status: its name and its verdict.
// When a step failed it, a button to that step.
import { Show } from "solid-js";
import StatusBadge from "./StatusBadge";
import { checkLaneTitle } from "../run-page";
import type { CheckLane } from "../api/runs";

export default function CheckLaneBadge(props: { lane: CheckLane; onOpen: (step: string) => void }) {
  const culprit = () => props.lane.failed?.[0] ?? props.lane.not_run?.[0];
  const label = () => (
    <>
      {props.lane.name} <StatusBadge status={props.lane.verdict} />
    </>
  );
  return (
    <Show
      when={culprit()}
      fallback={
        <span class="rh-lane" title={checkLaneTitle(props.lane)}>
          {label()}
        </span>
      }
    >
      {(step) => (
        <button
          type="button"
          class="rh-lane"
          title={`${checkLaneTitle(props.lane)}. Show ${step()}`}
          onClick={() => props.onOpen(step())}
        >
          {label()}
        </button>
      )}
    </Show>
  );
}
