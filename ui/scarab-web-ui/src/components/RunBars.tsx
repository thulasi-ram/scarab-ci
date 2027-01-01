// A repo's recent runs as a thin duration sparkline: oldest → newest, one bar
// per run. Colour = outcome (green pass / red fail / grey cancelled / amber gate
// / yellow in-flight); HEIGHT = how long the run took (`duration_ms`), sqrt-scaled
// against the strip's peak so one long run doesn't flatten the rest, with a floor
// so short runs stay visible. Fed by GET /v1/repos/{org}/{repo}/runs.
import { For } from "solid-js";
import type { RunSummary } from "../api/client";

/** What a bar reads of a run. */
type Bar = Pick<RunSummary, "status"> & Partial<Pick<RunSummary, "duration_ms" | "allowed_failures">>;
import { duration } from "../fmt";
import { allowedFailuresText } from "../run-page";

function tone(status: string): string {
  if (status === "succeeded") return "ok";
  if (status === "failed") return "fail";
  if (status === "cancelled") return "cancelled";
  if (status === "suspended") return "warn";
  if (status === "running") return "run";
  return "idle"; // pending
}

const FLOOR = 18; // %, so the shortest runs still read

export default function RunBars(props: { runs: Bar[]; max?: number }) {
  // Newest first from the API; render oldest → newest so "now" is on the right.
  const bars = () => props.runs.slice(0, props.max ?? 16).reverse();
  const peak = () => Math.max(1, ...bars().map((r) => r.duration_ms ?? 0));
  const height = (ms: number) =>
    Math.round(FLOOR + (100 - FLOOR) * Math.sqrt(Math.max(0, ms) / peak()));

  return (
    <div class="runbars" aria-hidden="true">
      <For each={bars()}>
        {(r) => (
          <span
            class={`runbar ${tone(r.status)}`}
            style={{ height: `${height(r.duration_ms ?? 0)}%` }}
            title={[r.status, duration(0, r.duration_ms ?? 0), allowedFailuresText(r.allowed_failures ?? 0)]
              .filter(Boolean)
              .join(" · ")}
          />
        )}
      </For>
    </div>
  );
}
