// Trigger-kind presentation, shared by the run detail bar and the runs list so
// "trigger" reads the same everywhere. The kind (push / pull_request / manual /
// …) is distinct from the Actor who caused it ("triggered by").

/** Display token for a trigger kind (`pull_request` → `PR`). `run` when absent. */
export function triggerText(kind?: string | null): string {
  if (!kind) return "run";
  return kind === "pull_request" ? "PR" : kind;
}

/** An icon that reads for the trigger kind (from the small brand icon set). */
export function triggerIcon(kind?: string | null): string {
  switch (kind) {
    case "pull_request":
      return "git-pull-request";
    case "push":
      return "git-commit-horizontal";
    case "tag":
    case "release":
      return "tag";
    case "manual":
    case "api":
      return "play";
    case "cron":
      return "clock";
    default:
      return "circle-dot";
  }
}

/** What started a Run, as its first event recorded it. `actor` is the forge
 *  login or the person that did. */
export type RunTrigger = {
  kind?: string;
  actor?: string;
  branch?: string;
  ref?: string;
  sha?: string;
  /** The tag a tag push or a release recorded. */
  tag?: string;
  /** A pull request: whether its code is a fork's. */
  fork?: boolean;
  owner?: string;
  name?: string;
  /** PR number, when the trigger was a pull request. */
  pr?: number;
};

/** The server's record, a `Raw` event: `{trigger: {event}, actor}`. The actor
 *  is beside the trigger; only a manual or an API trigger names it in the
 *  event too, since a Pipeline may read it there. */
type TriggerRecord = {
  trigger?: {
    event?: Omit<RunTrigger, "owner" | "name" | "pr"> & { repo?: { owner?: string; name?: string }; number?: number };
  };
  actor?: string;
};

/** The trigger in a Run's event log, or `null` before it is read. */
export function runTrigger(events: readonly { kind: unknown }[]): RunTrigger | null {
  for (const { kind } of events) {
    const record = (kind as { Raw?: TriggerRecord | null } | null)?.Raw;
    const t = record?.trigger?.event;
    if (!t) continue;
    return {
      kind: t.kind,
      actor: record.actor ?? t.actor,
      branch: t.branch,
      ref: t.ref,
      sha: t.sha,
      tag: t.tag,
      fork: t.fork,
      owner: t.repo?.owner,
      name: t.repo?.name,
      pr: t.number,
    };
  }
  return null;
}
