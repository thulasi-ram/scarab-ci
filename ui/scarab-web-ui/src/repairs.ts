// Org settings › Repairs, the pure part: what a Diagnosis's facts say, row
// by row, what its review dialog says of each kind, whether a Repair may be
// applied now, and which connections a Project may move to.
import type { Connection, Diagnosis, DiagnosisDetail, DiagnosisFacts } from "./api/connections";
import { clockTime, clockTitle, type ClockOpts } from "./fmt";

/** One labelled line of a Diagnosis's facts. */
export interface FactRow {
  label: string;
  value: string;
  /** Hover text, when the value is a time. */
  title?: string;
}

/** A Diagnosis's facts, as labelled lines. */
export function factRows(f: DiagnosisFacts): FactRow[] {
  if (f.kind === "connection_move") {
    const rows: FactRow[] = [
      { label: "Repository", value: diagnosedRepo(f) },
      { label: "Bound through now", value: f.from_connection_id },
      { label: "Moves to", value: f.to_connection_id },
      { label: "Repository id", value: String(f.forge_repo_id) },
      { label: "Account", value: `${f.account_login ?? "unknown"} (id ${f.account_id})` },
    ];
    if (f.to_github_app_id != null) {
      const installation = f.to_installation_id != null ? `, installation ${f.to_installation_id}` : "";
      rows.push({ label: "GitHub App", value: `${f.to_github_app_id}${installation}` });
    }
    return rows;
  }
  const rows: FactRow[] = [
    { label: "Repository", value: diagnosedRepo(f) },
    { label: "Connection", value: f.connection_id },
    { label: "Id the Project records", value: String(f.recorded_id) },
    { label: "Id the forge answers", value: String(f.new_id) },
  ];
  if (f.new_owner_login || f.new_owner_id != null) {
    const id = f.new_owner_id != null ? ` (id ${f.new_owner_id})` : "";
    rows.push({ label: "New repository's owner", value: `${f.new_owner_login ?? "unknown"}${id}` });
  }
  if (f.new_created_at) {
    rows.push(createdAt(f.new_created_at));
  }
  return rows;
}

/** The repository a Diagnosis is about, as its row names it. */
export function diagnosedRepo(f: DiagnosisFacts): string {
  return `${f.owner}/${f.name}`;
}

/** What holds until the Repair is applied, by kind. */
export function untilRepaired(f: Pick<DiagnosisFacts, "kind">): string {
  return f.kind === "connection_move"
    ? "Closes in a day if it is not applied"
    : "Runs nothing until it is repaired or disabled";
}

/** What the review dialog says of a kind: its title, what the Repair does,
 *  and what to check before applying it. */
export function reviewCopy(f: DiagnosisFacts): {
  title: string;
  purpose: string;
  caution: string;
  /** The apply button's label, and its label while it runs. */
  action: string;
  busyAction: string;
} {
  if (f.kind === "connection_move") {
    return {
      title: "Move to another connection",
      purpose: `After the move, the Project is bound through ${f.to_connection_id}: its events, clones and commit statuses use that connection. Its secrets, grants, role bindings and history stay.`,
      caution: `The forge answered through ${f.to_connection_id} with the repository id the Project records. Events sent within seconds of the move may be taken twice or not at all.`,
      action: "Move",
      busyAction: "Moving…",
    };
  }
  return {
    title: "Repository created again",
    purpose: "The new repository takes over the Project: its secrets, grants, role bindings and history.",
    caution:
      "Repair only if your org deleted the repository and created it again. Anyone who can create a repository of this name could have done so, and the Project's secrets would reach their code.",
    action: "Repair",
    busyAction: "Repairing…",
  };
}

/** The connections a Project bound through `current` may be moved to: the
 *  org's other connections to the same forge, serving the same known
 *  account. The server checks the rest (the forge's answer through the new
 *  connection). */
export function moveCandidates(connections: Connection[], current: Connection): Connection[] {
  const host = (c: Connection) => c.base_url.replace(/\/+$/, "");
  return connections.filter(
    (c) =>
      c.id !== current.id &&
      c.org === current.org &&
      c.kind === current.kind &&
      host(c) === host(current) &&
      current.account_id != null &&
      c.account_id === current.account_id,
  );
}

/** The row for an RFC 3339 creation time: the clock time with its zone, and
 *  the UTC instant on hover; the text as given when it does not parse. */
export function createdAt(rfc3339: string, opts: ClockOpts = {}): FactRow {
  const label = "New repository created";
  const t = Date.parse(rfc3339);
  if (Number.isNaN(t)) return { label, value: rfc3339 };
  return { label, value: clockTime(t, opts), title: clockTitle(t, opts) };
}

/** Why the Repair cannot be applied now, or `null` when it can. */
export function repairBlocked(detail: DiagnosisDetail): string | null {
  if (detail.diagnosis.state !== "open") return `This Diagnosis is ${stateLabel(detail.diagnosis)}.`;
  const review = detail.review;
  if (!review) return "The forge was not read.";
  if (review.blocked) return review.blocked;
  if (review.forge_answers_id == null) {
    return detail.diagnosis.facts.kind === "connection_move"
      ? "The forge did not confirm the move through the new connection."
      : "The forge could not say which repository the name is.";
  }
  return null;
}

/** A Diagnosis's state in words. */
export function stateLabel(d: Diagnosis): string {
  switch (d.state) {
    case "open":
      return "open";
    case "repaired":
      return d.repaired_by ? `repaired by ${d.repaired_by}` : "repaired";
    default:
      return d.cleared_because ? `cleared (${clearedLabel(d.cleared_because)})` : "cleared";
  }
}

const CLEARED: Record<string, string> = {
  condition_gone: "the forge answers the recorded id again",
  superseded: "replaced by a newer Diagnosis",
  project_disabled: "the repository was disabled",
  project_moved: "the Project moved",
  repository_gone: "the forge has no repository of the name",
  expired: "nobody applied it within a day",
};

function clearedLabel(why: string): string {
  return CLEARED[why] ?? why.replaceAll("_", " ");
}
