import { describe, expect, it } from "vitest";
import type { DiagnosisDetail, DiagnosisFacts } from "./api/repairs";
import { createdAt, factRows, repairBlocked, stateLabel } from "./repairs";

const facts: DiagnosisFacts = {
  kind: "repository_recreated",
  connection_id: "fj",
  owner: "acme",
  name: "app",
  recorded_id: 11,
  new_id: 13,
  new_owner_id: 7,
  new_owner_login: "acme",
  new_created_at: "2026-12-07T08:30:00Z",
};

const detail = (over: Partial<DiagnosisDetail> = {}): DiagnosisDetail => ({
  diagnosis: {
    id: "dg_1",
    org: "acme",
    state: "open",
    summary: "acme/app was created again",
    opened_at: 1,
    last_seen_at: 1,
    facts,
  },
  review: { forge_answers_id: 13 },
  ...over,
});

describe("repairs", () => {
  it("lists both ids and the new owner", () => {
    const rows = factRows(facts);
    expect(rows.find((r) => r.label === "Id the Project records")?.value).toBe("11");
    expect(rows.find((r) => r.label === "Id the forge answers")?.value).toBe("13");
    expect(rows.find((r) => r.label === "New repository's owner")?.value).toBe("acme (id 7)");
  });

  it("formats the creation time and keeps text it cannot parse", () => {
    expect(createdAt("2026-12-07T08:30:00Z")).toBe("2026-12-07 08:30 UTC");
    expect(createdAt("yesterday")).toBe("yesterday");
  });

  it("allows a Repair only for an open Diagnosis the forge confirms", () => {
    expect(repairBlocked(detail())).toBeNull();
    expect(repairBlocked(detail({ review: { forge_answers_id: 13, blocked: "renamed away" } }))).toBe(
      "renamed away",
    );
    expect(repairBlocked(detail({ review: {} }))).not.toBeNull();
    expect(repairBlocked(detail({ review: null }))).not.toBeNull();
    const closed = detail();
    closed.diagnosis = { ...closed.diagnosis, state: "cleared", cleared_because: "project_disabled" };
    expect(repairBlocked(closed)).toBe("This Diagnosis is cleared (the repository was disabled).");
  });

  it("names who repaired", () => {
    expect(stateLabel({ ...detail().diagnosis, state: "repaired", repaired_by: "operator:repair" })).toBe(
      "repaired by operator:repair",
    );
  });
});
