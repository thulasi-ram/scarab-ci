// Org settings › Repairs › Move Projects, the pure part: which connections
// have Projects to move, what the check and the Repair said of each Project,
// kept as one row a Project, and exactly what a passkey is asked for.
import type {
  CheckMovesResult,
  Connection,
  DiagnosisFacts,
  RepairMovesBody,
  RepairMovesResult,
} from "./api/connections";
import { moveCandidates } from "./repairs";

export type MoveFacts = Extract<DiagnosisFacts, { kind: "connection_move" }>;

/** What is known of one Project's move. `ready`: checked, and not moved yet.
 *  `unknown`: a Repair was asked for, and its answer did not say. */
export type MoveState = "ready" | "refused" | "not_checked" | "moved" | "unknown";

export interface MoveRow {
  owner: string;
  name: string;
  state: MoveState;
  /** The open move, while it is `ready`. */
  move: { diagnosis: string; facts: MoveFacts } | null;
  /** Why it is not ready, or was not moved. */
  message: string | null;
  /** What is left for a person to do for it. */
  followUp: string[];
}

/** The connections with a Project to move and another connection to move it
 *  to. */
export function moveSources(connections: Connection[]): Connection[] {
  return connections.filter((c) => c.enabled_repos > 0 && moveCandidates(connections, c).length > 0);
}

/** `rows` with a page of the check in: a Project checked again replaces its
 *  row. By name, the order the server pages in. */
export function withChecked(rows: MoveRow[], page: CheckMovesResult): MoveRow[] {
  const byName = new Map(rows.map((r) => [r.name, r]));
  for (const c of page.results) {
    const facts = c.diagnosis?.facts;
    const ready = c.outcome === "ready" && c.diagnosis && facts?.kind === "connection_move";
    byName.set(c.name, {
      owner: c.owner,
      name: c.name,
      // A `ready` Project without its facts could not be shown, so it is not
      // offered.
      state: ready || c.outcome !== "ready" ? c.outcome : "not_checked",
      move: ready ? { diagnosis: c.diagnosis!.id, facts: facts as MoveFacts } : null,
      message: c.message ?? null,
      followUp: [],
    });
  }
  return [...byName.values()].sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
}

/** Where a check goes on for the Projects not checked: after the Project
 *  before the first of them; `undefined` to start from the first. */
export function checkedUpTo(rows: MoveRow[]): string | undefined {
  const first = rows.findIndex((r) => r.state === "not_checked");
  return first > 0 ? rows[first - 1]!.name : undefined;
}

/** What one passkey is asked for: the ready Projects that move between the
 *  same connections as the first one, at most `limit`; `null` when none is
 *  ready. Every one of them is in the body, and no other Project moves. */
export function repairBody(rows: MoveRow[], limit: number): RepairMovesBody | null {
  const ready = rows.flatMap((r) => (r.state === "ready" && r.move ? [r.move] : []));
  const first = ready[0]?.facts;
  if (!first) return null;
  const setFacts = (f: MoveFacts) => ({
    from_connection_id: f.from_connection_id,
    to_connection_id: f.to_connection_id,
    account_id: f.account_id,
    to_installation_id: f.to_installation_id ?? null,
    to_github_app_id: f.to_github_app_id ?? null,
  });
  const key = JSON.stringify(setFacts(first));
  return {
    ...setFacts(first),
    projects: ready
      .filter((m) => JSON.stringify(setFacts(m.facts)) === key)
      .slice(0, limit)
      .map((m) => ({
        diagnosis_id: m.diagnosis,
        owner: m.facts.owner,
        name: m.facts.name,
        forge_repo_id: m.facts.forge_repo_id,
      })),
  };
}

/** `rows` with how each Project of a Repair ended. One not applied is still
 *  ready: its move is open. */
export function withRepaired(rows: MoveRow[], result: RepairMovesResult): MoveRow[] {
  const byDiagnosis = new Map(result.results.map((r) => [r.diagnosis_id, r]));
  return rows.map((row) => {
    const r = row.move && byDiagnosis.get(row.move.diagnosis);
    if (!r) return row;
    if (r.outcome === "not_applied") {
      return { ...row, message: r.message ? `Not moved: ${r.message}` : "Not moved yet." };
    }
    return { ...row, state: r.outcome, move: null, message: r.message ?? null, followUp: r.follow_up };
  });
}

/** `rows` when the answer to a Repair of `body` was lost: whether its
 *  Projects moved is not known. */
export function withLostAnswer(rows: MoveRow[], body: RepairMovesBody): MoveRow[] {
  const sent = new Set(body.projects.map((p) => p.diagnosis_id));
  return rows.map((row) =>
    row.move && sent.has(row.move.diagnosis) ? { ...row, state: "unknown", move: null, message: null } : row,
  );
}

const LABEL: Record<MoveState, string> = {
  ready: "can move",
  refused: "cannot move",
  not_checked: "not checked",
  moved: "moved",
  unknown: "not known",
};

export function stateText(state: MoveState): string {
  return LABEL[state];
}

export function projects(n: number): string {
  return n === 1 ? "1 Project" : `${n} Projects`;
}

/** The rows in one line: `60 Projects: 57 can move, 2 cannot move, 1 not
 *  checked`. States no row has are left out. */
export function tally(rows: MoveRow[]): string {
  const states: MoveState[] = ["moved", "ready", "refused", "not_checked", "unknown"];
  const parts = states.flatMap((s) => {
    const n = rows.filter((r) => r.state === s).length;
    return n > 0 ? [`${n} ${LABEL[s]}`] : [];
  });
  return parts.length > 0 ? `${projects(rows.length)}: ${parts.join(", ")}` : projects(0);
}
