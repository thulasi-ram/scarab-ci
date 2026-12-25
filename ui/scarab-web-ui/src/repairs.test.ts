import { describe, expect, it } from "vitest";
import type { Connection, DiagnosisDetail, DiagnosisFacts } from "./api/connections";
import { createdAt, factRows, moveCandidates, repairBlocked, reviewCopy, stateLabel, untilRepaired } from "./repairs";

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

  it("says what holds until the Repair: a recreated repository is stopped, a move only expires", () => {
    expect(untilRepaired(facts)).toBe("Runs nothing until it is repaired or disabled");
    expect(untilRepaired({ kind: "connection_move" })).toBe("Closes in a day if it is not applied");
  });

  it("formats the creation time and keeps text it cannot parse", () => {
    const o = { timeZone: "UTC", locale: "en-US", now: Date.parse("2026-12-08T10:00:00Z") };
    expect(createdAt("2026-12-07T08:30:00Z", o).value).toBe("7 Dec 08:30:00 UTC");
    expect(createdAt("2026-12-07T08:30:00Z", o).title).toContain("2026-12-07T08:30:00.000Z (UTC)");
    expect(createdAt("yesterday").value).toBe("yesterday");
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

  it("shows a move's connections the way round the admin confirms", () => {
    const rows = factRows({
      kind: "connection_move",
      owner: "acme",
      name: "app",
      from_connection_id: "github-install-1",
      to_connection_id: "github-install-2",
      forge_repo_id: 11,
      account_id: 7,
    });
    expect(rows.find((r) => r.label === "Bound through now")?.value).toBe("github-install-1");
    expect(rows.find((r) => r.label === "Moves to")?.value).toBe("github-install-2");
  });

  it("offers the org's other connections to the same forge and account", () => {
    const conn = (over: Partial<Connection>): Connection =>
      ({
        id: "a",
        org: "acme",
        kind: "forgejo",
        base_url: "https://git.acme.dev",
        account_id: 7,
        ...over,
      }) as Connection;
    const current = conn({});
    const offered = moveCandidates(
      [
        current,
        conn({ id: "b", base_url: "https://git.acme.dev/" }),
        conn({ id: "other-org", org: "globex" }),
        conn({ id: "other-host", base_url: "https://git.globex.dev" }),
        conn({ id: "other-kind", kind: "github" }),
        conn({ id: "other-account", account_id: 8 }),
        conn({ id: "account-unknown", account_id: null }),
      ],
      current,
    );
    expect(offered.map((c) => c.id)).toEqual(["b"]);
    expect(moveCandidates([current, conn({ id: "b" })], conn({ account_id: null }))).toEqual([]);
  });

  it("labels a move's apply button Move", () => {
    const move = reviewCopy({
      kind: "connection_move",
      owner: "acme",
      name: "app",
      from_connection_id: "a",
      to_connection_id: "b",
      forge_repo_id: 11,
      account_id: 7,
    } as DiagnosisFacts);
    expect([move.action, move.busyAction]).toEqual(["Move", "Moving…"]);
    expect(move.purpose.startsWith("After the move")).toBe(true);
  });
});
