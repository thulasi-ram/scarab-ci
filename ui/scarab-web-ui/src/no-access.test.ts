import { describe, expect, it } from "vitest";
import { noAccessText, type Refused } from "./no-access";

const amy = { handle: "github:amy", no_role: false };

describe("what a page says to someone who may not read it", () => {
  // Kills: an empty page, or "no repositories enabled yet", for a person who
  // has to ask for a role; and one that does not say which name to send.
  it("says on every page that they hold no role at all, and names their handle", () => {
    const places: Refused[] = [
      { kind: "nothing" },
      { kind: "org", org: "acme" },
      { kind: "repo", org: "acme", repo: "web" },
      { kind: "run" },
    ];
    for (const refused of places) {
      const said = noAccessText(refused, { ...amy, no_role: true });
      expect(said.title).toBe("You have no role yet");
      expect(said.handle).toBe("github:amy");
    }
  });

  // Kills: telling someone with a role elsewhere that they have none, and a
  // page that says a Run or a repository exists which they may not read.
  it("names the place that refused someone who holds a role elsewhere, and never says it exists", () => {
    const org = noAccessText({ kind: "org", org: "acme" }, amy);
    expect(org.title).toBe("You have no role on acme");
    const repo = noAccessText({ kind: "repo", org: "acme", repo: "web" }, amy);
    expect(repo.title).toBe("You cannot read acme/web");
    const run = noAccessText({ kind: "run" }, amy);
    expect(run.title).toBe("You cannot read this Run");
    for (const said of [org, repo, run]) expect(said.text).toMatch(/there is no such/);
  });

  it("leaves the handle out until it is known", () => {
    expect(noAccessText({ kind: "run" }, undefined).handle).toBeNull();
  });
});
