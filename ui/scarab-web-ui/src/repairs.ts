// Org settings › Repairs, the pure part: what a Diagnosis's facts say, row
// by row, and whether a Repair may be applied now.
import type { Diagnosis, DiagnosisDetail, DiagnosisFacts } from "./api/repairs";

/** One labelled line of a Diagnosis's facts. */
export interface FactRow {
  label: string;
  value: string;
}

/** The facts of a repository created again, as labelled lines. */
export function factRows(f: DiagnosisFacts): FactRow[] {
  const rows: FactRow[] = [
    { label: "Repository", value: `${f.owner}/${f.name}` },
    { label: "Connection", value: f.connection_id },
    { label: "Id the Project records", value: String(f.recorded_id) },
    { label: "Id the forge answers", value: String(f.new_id) },
  ];
  if (f.new_owner_login || f.new_owner_id != null) {
    const id = f.new_owner_id != null ? ` (id ${f.new_owner_id})` : "";
    rows.push({ label: "New repository's owner", value: `${f.new_owner_login ?? "unknown"}${id}` });
  }
  if (f.new_created_at) {
    rows.push({ label: "New repository created", value: createdAt(f.new_created_at) });
  }
  return rows;
}

/** An RFC 3339 time as `2026-12-07 08:30 UTC`; the text as given when it
 *  does not parse. */
export function createdAt(rfc3339: string): string {
  const t = Date.parse(rfc3339);
  if (Number.isNaN(t)) return rfc3339;
  return `${new Date(t).toISOString().slice(0, 16).replace("T", " ")} UTC`;
}

/** Why the Repair cannot be applied now, or `null` when it can. */
export function repairBlocked(detail: DiagnosisDetail): string | null {
  if (detail.diagnosis.state !== "open") return `This Diagnosis is ${stateLabel(detail.diagnosis)}.`;
  const review = detail.review;
  if (!review) return "The forge was not read.";
  if (review.blocked) return review.blocked;
  if (review.forge_answers_id == null) return "The forge could not say which repository the name is.";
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
};

function clearedLabel(why: string): string {
  return CLEARED[why] ?? why.replaceAll("_", " ");
}
