import { describe, it, expect } from "vitest";
import { orphanedRows } from "./orphaned-secrets";

// acme holds values under two Environment names that no longer exist: the
// org's own DEPLOY_ROLE under `old-prod`, and web's two keys under `qa`.
describe("orphanedRows", () => {
  it("lists one row per key, with the scope that deletes it", () => {
    const rows = orphanedRows("acme", [
      { environment: "old-prod", project: null, keys: ["DEPLOY_ROLE"] },
      { environment: "qa", project: "web", keys: ["DB_PASSWORD", "TOKEN"] },
    ]);
    expect(rows).toEqual([
      {
        key: "DEPLOY_ROLE",
        where: "Org value for old-prod",
        scope: { org: "acme", environment: "old-prod" },
      },
      {
        key: "DB_PASSWORD",
        where: "web's value for qa",
        scope: { org: "acme", repo: "web", environment: "qa" },
      },
      {
        key: "TOKEN",
        where: "web's value for qa",
        scope: { org: "acme", repo: "web", environment: "qa" },
      },
    ]);
  });

  it("lists nothing when nothing is left", () => {
    expect(orphanedRows("acme", [])).toEqual([]);
  });
});
