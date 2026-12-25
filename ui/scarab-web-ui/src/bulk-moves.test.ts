import { describe, expect, it } from "vitest";
import type { CheckedMove, CheckMovesResult, Connection } from "./api/connections";
import {
  checkedUpTo,
  moveSources,
  repairBody,
  tally,
  withChecked,
  withLostAnswer,
  withRepaired,
  type MoveRow,
} from "./bulk-moves";

const ready = (name: string, id: number, app: number | null = null): CheckedMove => ({
  owner: "acme",
  name,
  outcome: "ready",
  diagnosis: {
    id: `dg_${name}`,
    org: "acme",
    state: "open",
    summary: "",
    opened_at: 1,
    last_seen_at: 1,
    facts: {
      kind: "connection_move",
      owner: "acme",
      name,
      from_connection_id: "a",
      to_connection_id: "b",
      forge_repo_id: id,
      account_id: 7,
      to_github_app_id: app,
    },
  },
});
const not = (name: string, outcome: "refused" | "not_checked"): CheckedMove => ({
  owner: "acme",
  name,
  outcome,
  message: outcome === "refused" ? "another account owns it" : null,
});
const page = (...results: CheckedMove[]): CheckMovesResult => ({
  total: results.length,
  results,
  notes: [],
  moved_per_request: 100,
});
const checked = (...results: CheckedMove[]): MoveRow[] => withChecked([], page(...results));

describe("moving many Projects", () => {
  it("asks a passkey for the ready Projects only, each with its repository id", () => {
    const rows = checked(ready("api", 1), not("cli", "refused"), not("docs", "not_checked"), ready("web", 4));
    expect(repairBody(rows, 100)).toEqual({
      from_connection_id: "a",
      to_connection_id: "b",
      account_id: 7,
      to_installation_id: null,
      to_github_app_id: null,
      projects: [
        { diagnosis_id: "dg_api", owner: "acme", name: "api", forge_repo_id: 1 },
        { diagnosis_id: "dg_web", owner: "acme", name: "web", forge_repo_id: 4 },
      ],
    });
    expect(repairBody(rows, 1)?.projects.map((p) => p.name)).toEqual(["api"]);
    expect(repairBody(checked(not("cli", "refused")), 100)).toBeNull();
  });

  it("leaves a Project out whose new connection changed during the check", () => {
    const rows = checked(ready("api", 1, 42), ready("web", 4, 43));
    expect(repairBody(rows, 100)?.projects.map((p) => p.name)).toEqual(["api"]);
  });

  it("goes on with the check before the first Project not checked", () => {
    const rows = checked(ready("api", 1), not("cli", "not_checked"), ready("docs", 3), not("web", "not_checked"));
    expect(checkedUpTo(rows)).toBe("api");
    const after = withChecked(rows, page(ready("cli", 2), ready("docs", 3), ready("web", 4)));
    expect(after.map((r) => `${r.name} ${r.state}`)).toEqual(["api ready", "cli ready", "docs ready", "web ready"]);
    expect(checkedUpTo(checked(not("api", "not_checked")))).toBeUndefined();
  });

  it("shows a partial result as one, and offers what was not applied again", () => {
    const rows = withRepaired(checked(ready("api", 1), ready("cli", 2), ready("web", 4)), {
      results: [
        { diagnosis_id: "dg_api", owner: "acme", name: "api", outcome: "moved", follow_up: ["remove the webhook"] },
        { diagnosis_id: "dg_cli", owner: "acme", name: "cli", outcome: "refused", message: "ids", follow_up: [] },
        { diagnosis_id: "dg_web", owner: "acme", name: "web", outcome: "not_applied", follow_up: [] },
      ],
      notes: [],
    });
    expect(tally(rows)).toBe("3 Projects: 1 moved, 1 can move, 1 cannot move");
    expect(rows[0]!.followUp).toEqual(["remove the webhook"]);
    expect(repairBody(rows, 100)?.projects.map((p) => p.name)).toEqual(["web"]);
  });

  it("does not call a Project moved or ready when the answer was lost", () => {
    const rows = checked(ready("api", 1), ready("web", 4));
    const lost = withLostAnswer(rows, repairBody(rows, 1)!);
    expect(lost.map((r) => r.state)).toEqual(["unknown", "ready"]);
  });

  it("offers a connection with Projects and another one to move them to", () => {
    const conn = (id: string, over: Partial<Connection> = {}): Connection =>
      ({
        id,
        org: "acme",
        kind: "github",
        base_url: "https://api.github.com",
        account_id: 7,
        enabled_repos: 2,
        ...over,
      }) as Connection;
    const list = [conn("a"), conn("empty", { enabled_repos: 0 }), conn("alone", { kind: "forgejo" })];
    expect(moveSources(list).map((c) => c.id)).toEqual(["a"]);
  });
});
