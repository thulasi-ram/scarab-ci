import { describe, it, expect } from "vitest";
import { confirmationLine, githubAppChips, installationLines, needingConfirmation, privateKeyProblem } from "./github-apps";

describe("registered GitHub App chips", () => {
  it("are empty for a confirmed App with a connection", () => {
    expect(githubAppChips({ app_id: 1, webhook_confirmed: true, shadowed: false, connections: ["c"] })).toEqual([]);
  });

  it("put the server's own App first, then an unconfirmed webhook, then not installed", () => {
    const labels = githubAppChips({ app_id: 1, webhook_confirmed: false, shadowed: true, connections: [] }).map(
      (c) => c.label,
    );
    expect(labels).toEqual(["server's own App", "webhook not confirmed", "not installed"]);
  });
});

describe("installation lines", () => {
  it("say what became of each installation", () => {
    expect(
      installationLines([
        { installation_id: 5, account_login: "acme", account_id: 1, outcome: "registered", connection: "github-install-5" },
        { installation_id: 6, account_login: "globex", account_id: 2, outcome: "refused", connection: "github-install-6", reason: "wrong account" },
      ]),
    ).toEqual([
      "Installation 5 on acme: added as github-install-5.",
      "Installation 6 on globex: not added. wrong account",
    ]);
  });
});

describe("installations that need confirming", () => {
  const waiting = {
    installation_id: 7,
    account_login: "acme",
    account_id: 99,
    outcome: "needs_confirmation",
    connection: "",
  };
  const done = { ...waiting, installation_id: 8, outcome: "registered", connection: "github-install-8" };

  it("are the ones the server held back", () => {
    expect(needingConfirmation([done, waiting])).toEqual([waiting]);
  });

  it("name the account by login and id, and the line says it is not added yet", () => {
    expect(confirmationLine(waiting)).toContain("acme (id 99)");
    expect(installationLines([waiting])).toEqual(["Installation 7 on acme: not added until you confirm it."]);
  });
});

describe("private key", () => {
  it("takes a PEM block and refuses anything else", () => {
    expect(privateKeyProblem("")).toBeNull();
    expect(privateKeyProblem("-----BEGIN RSA PRIVATE KEY-----\nabc\n-----END RSA PRIVATE KEY-----\n")).toBeNull();
    expect(privateKeyProblem("ghp_token")).not.toBeNull();
  });
});
