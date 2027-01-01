import { expect, test } from "vitest";
import { accessReviewPath, type PersonAccess } from "./api/client";
import { isWholeCsv } from "./api/http";
import { endsAtOnce, needsSomebodyElse, unfinished } from "./person-access";

const nothing: PersonAccess = {
  person: { id: "p1", handle: "ada" },
  sessions: 0,
  tokens: 0,
  connected_apps: 0,
  passkeys: 0,
  roles: [],
  only_owner_of: [],
  named_in: [],
};

// Kills: a dialog that leaves out something the removal ends, or lists zeros.
test("the preview names everything that ends and nothing that is not there", () => {
  expect(endsAtOnce(nothing)).toEqual([]);
  expect(
    endsAtOnce({
      ...nothing,
      sessions: 1,
      tokens: 2,
      connected_apps: 1,
      passkeys: 3,
      all_orgs_role: "admin",
      roles: [
        { org: "acme", role: "member" },
        { org: "acme", repository: "web", role: "admin" },
      ],
    }),
  ).toEqual(["their roles in all orgs, acme, acme/web", "1 session", "2 API tokens", "1 connected app", "3 passkeys"]);
});

// Kills: an environment whose last approver goes without a word.
test("what is left for somebody else is said before the removal", () => {
  const named = { org: "acme", name: "production", only_one: true, kept: false };
  const said = needsSomebodyElse({
    ...nothing,
    only_owner_of: ["globex"],
    named_in: [
      { ...named, place: "approver" },
      { ...named, place: "approver", name: "staging", only_one: false },
      { ...named, place: "service_account_contact", name: "monitor", kept: true },
    ],
  });
  expect(said).toHaveLength(3);
  expect(said[1]).toContain("only approver of acme/production");
  expect(unfinished([{ ...named, place: "approver", kept: true }, { ...named, place: "maintainer" }])).toHaveLength(1);
});

test("an access review's address names the org only when there is one", () => {
  expect(accessReviewPath("a&b", "csv")).toBe("/v1/access-review?org=a%26b&format=csv");
  expect(accessReviewPath(null, "csv")).toBe("/v1/access-review?format=csv");
});

// Kills: a download that is saved as an access review, or as the repository
// differences, with rows missing.
test.each(["end_of_review", "end_of_differences"])("only a list with its last row, %s, is whole", (last) => {
  const rows = '"kind","name"\r\n"org_role",""\r\n';
  expect(isWholeCsv(`${rows}"${last}","1"\r\n`, last)).toBe(true);
  expect(isWholeCsv(rows, last)).toBe(false);
  expect(isWholeCsv(`${rows}"${last}","1`, last)).toBe(false);
  expect(isWholeCsv(`${rows}"org_role","\r\n""${last}"",x"\r\n`, last)).toBe(false);
});
