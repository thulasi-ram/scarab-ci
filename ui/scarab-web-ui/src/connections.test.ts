import { describe, it, expect } from "vitest";
import {
  lastConnectionNotes,
  uncheckedRolesNote,
  accountLabel,
  connectionChips,
  connectionHost,
  connectionHref,
  connectionNotes,
  enabledReposLabel,
  forgeName,
  installationLine,
  lastDeliveryNote,
  newOrgNameProblem,
  orgNameProblem,
  resyncNote,
  unassignedConnections,
  waitingFacts,
  waitingIntro,
} from "./connections";

describe("unassigned connections", () => {
  it("keeps only the connections with no org", () => {
    const conns = [
      { id: "a", org: "acme" },
      { id: "b", org: null },
      { id: "c" },
      { id: "d", org: "globex" },
    ];
    expect(unassignedConnections(conns).map((c) => c.id)).toEqual(["b", "c"]);
  });
});

describe("re-sync note", () => {
  it("names the repositories that are not enabled, and binds none", () => {
    expect(resyncNote({ available: ["acme/api"], moved: [], confirmed: 2, skipped: [] })).toBe(
      "2 enabled repositories confirmed. 1 repository not enabled: acme/api. Enable them on the organization page.",
    );
  });

  it("says only what was confirmed when nothing else changed", () => {
    expect(resyncNote({ available: [], moved: [], confirmed: 3, skipped: [] })).toBe(
      "3 enabled repositories confirmed.",
    );
  });

  it("names the projects moved to this connection", () => {
    expect(resyncNote({ available: [], moved: ["acme/web"], confirmed: 0 })).toBe(
      "0 enabled repositories confirmed. Moved 1 repository to this connection: acme/web.",
    );
  });

  it("lists the repositories the server skipped", () => {
    const note = resyncNote({ available: [], confirmed: 1, skipped: ["globex/api", "other/x"] });
    expect(note).toContain("Not listed: globex/api, other/x");
    expect(note.startsWith("1 enabled repository confirmed.")).toBe(true);
  });
});

describe("new org name", () => {
  it("accepts a forge account name", () => {
    expect(orgNameProblem("acme")).toBeNull();
    expect(orgNameProblem("  acme-corp ")).toBeNull();
  });

  it("refuses an empty, reserved or multi-segment name", () => {
    expect(orgNameProblem("   ")).not.toBeNull();
    expect(orgNameProblem("_forge")).not.toBeNull();
    expect(orgNameProblem("acme/api")).not.toBeNull();
    expect(orgNameProblem("acme corp")).not.toBeNull();
  });
});

describe("forge names", () => {
  it("names the forge of a connection kind", () => {
    expect(forgeName("github")).toBe("GitHub");
    expect(forgeName("forgejo")).toBe("Forgejo");
    expect(forgeName(undefined)).toBe("the forge");
  });
});

describe("a connection's list row", () => {
  const healthy = {
    kind: "github",
    base_url: "https://api.github.com",
    web_url: "https://github.com",
    credential_present: true,
    last_delivery_at: 1,
    managed_by_config: false,
  };

  it("names the forge's web host, not its API host", () => {
    expect(connectionHost(healthy)).toBe("github.com");
    expect(connectionHost({ web_url: "", base_url: "https://git.acme.dev:3000/" })).toBe("git.acme.dev:3000");
    expect(connectionHost({ web_url: "not a url", base_url: "" })).toBe("not a url");
  });

  it("links to the connection's page under the org's Connections", () => {
    expect(connectionHref("acme", "forgejo-7f3a91c2")).toBe("/orgs/acme/settings/connections/forgejo-7f3a91c2");
    expect(connectionHref("a b", "x/y")).toBe("/orgs/a%20b/settings/connections/x%2Fy");
  });

  it("carries no tag when the credential resolves and a delivery came in", () => {
    expect(connectionChips(healthy)).toEqual([]);
  });

  it("tags only what is wrong; the rest are notes", () => {
    const c = {
      ...healthy,
      credential_present: false,
      last_delivery_at: null,
      managed_by_config: true,
      github_app_id: 42,
    };
    expect(connectionChips(c).map((x) => [x.label, x.tone])).toEqual([["credential missing", "danger"]]);
    const ago = (at: number) => `${at} ago`;
    expect(connectionNotes(c, ago)).toEqual(["no deliveries yet", "GitHub App 42", "managed by configuration"]);
    expect(connectionNotes(healthy, ago)).toEqual(["last delivery 1 ago"]);
  });

  it("tells an installation of another App from a check that could not ask GitHub", () => {
    const check = { installation_id: 157109213, app_id: 6093020, server_app: true };
    const notFound = { ...check, status: "not_found" };
    const failed = { ...check, status: "unknown", detail: "GitHub's answer is not known: timed out" };
    expect(connectionChips({ ...healthy, installation_check: notFound }).map((c) => [c.label, c.tone])).toEqual([
      ["installation unreachable", "danger"],
    ]);
    expect(installationLine(notFound)).toContain("another GitHub App");
    expect(connectionChips({ ...healthy, installation_check: failed }).map((c) => [c.label, c.tone])).toEqual([
      ["installation check failed", "muted"],
    ]);
    expect(installationLine(failed)).not.toContain("another GitHub App");
    expect(connectionChips({ ...healthy, installation_check: { ...check, status: "reachable" } })).toEqual([]);
  });

  it("says whose deliveries the last delivery counts", () => {
    expect(lastDeliveryNote({ kind: "github", github_app_id: 42 })).toContain("GitHub App 42");
    expect(lastDeliveryNote({ kind: "github" })).toContain("may be for another connection");
    expect(lastDeliveryNote({ kind: "forgejo" })).toContain("this connection's own webhook endpoint");
  });

  it("counts enabled repositories in words", () => {
    expect(enabledReposLabel(1)).toBe("1 enabled repository");
    expect(enabledReposLabel(0)).toBe("0 enabled repositories");
  });
});

describe("connections waiting for an organization", () => {
  const install = {
    kind: "github",
    web_url: "https://github.com",
    enabled_repos: 0,
    installation_id: 90211,
    account_id: 1029384,
    account_login: "acme",
  };
  const legacy = {
    kind: "forgejo",
    web_url: "https://git.umbrella.dev",
    enabled_repos: 2,
    installation_id: null,
    account_id: null,
    account_login: null,
  };

  it("lists the forge, the account, the installation and how many repositories are enabled", () => {
    expect(waitingFacts(install)).toEqual({
      facts: ["GitHub · github.com", "account acme (id 1029384)"],
      notes: ["installation 90211", "no enabled repositories"],
    });
    expect(waitingFacts(legacy)).toEqual({
      facts: ["Forgejo · git.umbrella.dev"],
      notes: ["2 enabled repositories"],
    });
  });

  it("names the account by login and id, by whichever is known, or not at all", () => {
    expect(accountLabel({ account_login: "acme", account_id: 7 })).toBe("acme (id 7)");
    expect(accountLabel({ account_login: null, account_id: 7 })).toBe("id 7");
    expect(accountLabel({ account_login: "acme" })).toBe("acme");
    expect(accountLabel({ account_login: " ", account_id: null })).toBeNull();
    expect(accountLabel({})).toBeNull();
  });

  it("refuses an existing org's name for a new org, and every name orgNameProblem refuses", () => {
    expect(newOrgNameProblem("acme", ["acme", "globex"])).toBe(
      "acme is already an organization. Assign the connection to it instead.",
    );
    expect(newOrgNameProblem(" umbrella ", ["acme"])).toBeNull();
    expect(newOrgNameProblem("_new", ["acme"])).toBe(orgNameProblem("_new"));
    expect(newOrgNameProblem("", [])).toBe("Name the organization.");
  });

  it("says why they wait, for one or several", () => {
    expect(waitingIntro(1)).toBe(
      "Scarab could not prove this account owns an organization of the same name, so it serves none until you choose.",
    );
    expect(waitingIntro(2)).toMatch(/^Scarab could not prove these accounts own organizations/);
  });
});

describe("roles the forge gave", () => {
  const one = { id: "one", kind: "forgejo" };
  const roles = { people: 3, including_you: false, admins_kept: 0, only_connection: "one" };

  // Kills: a dialog that takes access away without the number, or that warns
  // about a connection another one stands beside.
  it("says how many people lose a role with the last connection only", () => {
    expect(lastConnectionNotes("acme", one, roles)[0]).toContain("3 people lose the roles the forge gave them");
    expect(lastConnectionNotes("acme", one, { ...roles, people: 1 })[0]).toContain("1 person loses");
    expect(lastConnectionNotes("acme", one, { ...roles, only_connection: null })).toEqual([]);
    expect(lastConnectionNotes("acme", one, { ...roles, people: 0 })).toEqual([]);
  });

  // Kills: an admin who takes their own role without a word, and a way back
  // the server refuses: its own App does not join an org that exists.
  it("says that you are one of them, and how each kind of connection comes back", () => {
    const notes = (c: object, r = roles) => lastConnectionNotes("acme", { ...one, ...c }, r).join(" ");
    expect(notes({})).not.toContain("you are one of them");
    expect(notes({}, { ...roles, including_you: true })).toContain("and you are one of them");
    expect(notes({})).toContain("add a connection again");
    expect(notes({ kind: "github" })).toContain("register a GitHub App of acme's own");
    expect(notes({ kind: "github", github_app_id: 7 })).toContain("choose Find installations");
  });

  it("says that an org's only admins stay", () => {
    const notes = lastConnectionNotes("acme", one, { ...roles, people: 0, admins_kept: 1 });
    expect(notes).toEqual([
      "1 admin keeps a role the forge gave, because nobody else can administer acme.",
    ]);
  });

  // Kills: a time made up for an org whose connection went before it was kept.
  it("warns that nobody checks, and since when only if that is known", () => {
    const at = (ms: number) => `t${ms}`;
    const note = (since: number | null) =>
      uncheckedRolesNote({ ...roles, unchecked: { people: 2, reason: "no_connection", since } }, at);
    expect(note(7)).toContain("2 people with a role from the forge are still there: no connection serves this org, since t7.");
    expect(note(null)).toContain("no connection serves this org. Somebody");
    expect(uncheckedRolesNote({ ...roles, unchecked: null }, at)).toBeNull();
  });
});
