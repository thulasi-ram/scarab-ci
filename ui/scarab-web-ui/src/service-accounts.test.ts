import { afterEach, describe, expect, it, vi } from "vitest";
import { removeServiceAccountRole } from "./api/identity";
import { rolesLabel, serviceAccountNameError } from "./service-accounts";

afterEach(() => vi.unstubAllGlobals());

describe("what a service account can read", () => {
  // Kills: a list that shows a service account with the whole org as one that
  // reads a single repository.
  it("says the whole org when one of its roles is on the org", () => {
    expect(rolesLabel("acme", [{ project: "web" }, {}])).toBe("all of acme");
    expect(rolesLabel("acme", [{ project: "web" }, { project: "api" }])).toBe("web, api");
    expect(rolesLabel("acme", [])).toBeNull();
  });
});

describe("removing a role", () => {
  // Kills: removing the role on one repository and removing the one on the org
  // instead, or the other way round.
  it("names the repository, and leaves it out for the org", async () => {
    const sent: string[] = [];
    vi.stubGlobal("document", { cookie: "" });
    vi.stubGlobal("fetch", async (url: string) => {
      sent.push(url);
      return new Response(null, { status: 204 });
    });
    await removeServiceAccountRole("acme", "p_1", "web app");
    await removeServiceAccountRole("acme", "p_1", null);
    expect(sent).toEqual([
      "/v1/orgs/acme/service-accounts/p_1/roles?project=web%20app",
      "/v1/orgs/acme/service-accounts/p_1/roles",
    ]);
  });
});

describe("serviceAccountNameError", () => {
  it("takes the names the server takes", () => {
    expect(serviceAccountNameError("claude-payments-2")).toBeNull();
    expect(serviceAccountNameError("Claude")).not.toBeNull();
    expect(serviceAccountNameError("a/b")).not.toBeNull();
    expect(serviceAccountNameError("bot-")).not.toBeNull();
    expect(serviceAccountNameError("a".repeat(65))).not.toBeNull();
  });
});
