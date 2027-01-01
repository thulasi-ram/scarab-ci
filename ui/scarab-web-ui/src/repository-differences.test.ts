import { expect, test } from "vitest";
import type { Difference } from "./api/client";
import { countLinks, historyHref, notShown, opens, summaryText } from "./repository-differences";

const difference = (more: Partial<Difference>): Difference => ({
  repository: "web",
  repository_state: "enabled",
  kind: "secret",
  name: "NPM_TOKEN",
  verdict: "different",
  org: "The org's default",
  here: "Its own default",
  explanation: "",
  ...more,
});

// Kills: a list that lacks a part and reads as if there were none of it.
test("a part that is not in the list is named, with why", () => {
  expect(notShown({ secrets: "read", cloud_identities: "not_configured" }, "acme")).toEqual([]);
  expect(notShown({ secrets: "admin_only", cloud_identities: "admin_only" }, "acme")).toEqual([
    "Secrets and cloud identities are not in this list. Only an admin of acme can read their names.",
  ]);
  expect(notShown({ secrets: "failed", cloud_identities: "read" }, "acme")[0]).toContain("could not be read");
});

// Kills: a link to an admin's page for a Reader, or to the pages of a
// repository that has none because it is not enabled.
test("a row leads only where the person can go", () => {
  const grant = difference({ kind: "privilege_grant", name: "prod", environment: "prod" });
  expect(opens("acme", grant, true)?.href).toBe("/orgs/acme/settings/environments/prod/manage");
  expect(opens("acme", grant, false)).toBeNull();
  expect(opens("acme", { ...grant, repository_state: "left" }, true)).not.toBeNull();
  expect(opens("acme", difference({ kind: "policy" }), false)?.href).toBe("/acme/web?tab=settings&section=policies");
  expect(opens("acme", difference({ repository_state: "left" }), true)).toBeNull();
  expect(opens("acme", difference({ kind: "something_newer" }), true)).toBeNull();
});

// Kills: a History that looks for a target the log does not write: a rule's
// names the Environment before the repository, a secret's after it.
test("history asks the log for the setting's own target", () => {
  const target = (d: Partial<Difference>) =>
    new URL(historyHref("acme", difference(d)), "http://x").searchParams.get("target");
  expect(target({})).toBe("acme/web/NPM_TOKEN");
  expect(target({ environment: "prod" })).toBe("acme/web/prod/NPM_TOKEN");
  expect(target({ kind: "environment_rules", name: "prod", environment: "prod" })).toBe("acme/prod/web");
  expect(target({ kind: "policy_exception", name: "no-forks", id: "p1" })).toBe("p1");
});

test("counts are said in words, and a page links only what there is", () => {
  const summary = { repositories: 1, differing: 1, weaker: 1, different: 0, stricter: 0, own: 0, by_kind: {} };
  expect(summaryText(summary)).toBe("1 of 1 repository differs");
  expect(summaryText({ ...summary, repositories: 4, differing: 3 })).toBe("3 of 4 repositories differ");
  expect(countLinks("acme", { secret: 2, policy: 1 }, ["policy_exception", "policy"])).toEqual([
    { label: "1 policy", href: "/orgs/acme/settings/differences?kind=policy" },
  ]);
  expect(countLinks("acme", { environment_rules: 2 }, ["environment_rules"])[0]!.label).toBe(
    "2 sets of environment rules",
  );
});
