// Status pill (docs/DESIGN.md §4). succeeded → ok, failed → danger, skipped →
// muted; running/pending → teal-green with a copper hairline (the one place a
// copper edge signals "in motion"). Terminal-state mapping:
// dead_lettered (the operator signal) and cancelled render with the danger
// style; suspended (waiting on a gate) renders as in-motion. Unknown statuses
// fall back to skipped. A Run that succeeded with allowed failures keeps the
// green badge with a dashed copper edge (`allowedFailures`); a solid copper
// edge would read as running.
import Pill, { type PillTone } from "./Pill";

const TONE_OF: Record<string, PillTone> = {
  succeeded: "ok",
  failed: "danger",
  dead_lettered: "danger",
  cancelled: "danger",
  running: "motion",
  pending: "motion",
  suspended: "motion",
  // A failed Run whose every failed step is a gate someone rejected.
  rejected: "warn",
  skipped: "muted",
  superseded: "muted",
};

export default function StatusBadge(props: { status: string; allowedFailures?: boolean; title?: string }) {
  return (
    <Pill
      tone={TONE_OF[props.status] ?? "muted"}
      look="solid"
      title={props.title}
      class={props.allowedFailures ? "pill-allowed" : undefined}
    >
      {props.status}
    </Pill>
  );
}
