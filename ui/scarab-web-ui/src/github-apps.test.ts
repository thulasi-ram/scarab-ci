import { describe, it, expect } from "vitest";
import { connectionGithubApp, githubAppChips, installationLines, privateKeyProblem } from "./github-apps";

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

describe("the App a connection mints with", () => {
  it("reads a registered App's credential reference only", () => {
    expect(connectionGithubApp("github-app:42")).toBe(42);
    expect(connectionGithubApp("github-app")).toBeNull();
    expect(connectionGithubApp("github-app:x")).toBeNull();
    expect(connectionGithubApp("acme-credential")).toBeNull();
    expect(connectionGithubApp(undefined)).toBeNull();
  });
});

describe("installation lines", () => {
  it("say what became of each installation", () => {
    expect(
      installationLines([
        { installation_id: 5, account_login: "acme", outcome: "registered", connection: "github-install-5" },
        { installation_id: 6, account_login: "globex", outcome: "refused", connection: "github-install-6", reason: "wrong account" },
      ]),
    ).toEqual([
      "Installation 5 on acme: added as github-install-5.",
      "Installation 6 on globex: not added. wrong account",
    ]);
  });
});

describe("private key", () => {
  it("takes a PEM block and refuses anything else", () => {
    expect(privateKeyProblem("")).toBeNull();
    expect(privateKeyProblem("-----BEGIN RSA PRIVATE KEY-----\nabc\n-----END RSA PRIVATE KEY-----\n")).toBeNull();
    expect(privateKeyProblem("ghp_token")).not.toBeNull();
  });
});
