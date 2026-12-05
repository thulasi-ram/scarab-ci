import { describe, expect, it } from "vitest";
import { reasonParts, runWithheld, stepsText, stepWithheld, withheldEntryText, withheldNoun } from "./withheld";

describe("stepWithheld", () => {
  it("lists the server's items as they are", () => {
    const items = [{ kind: "oidc_token", cause: "capped", reason: "the token lives at most 3600 s" }];
    expect(stepWithheld({ withheld: items })).toEqual(items);
  });

  it("adds the secrets line for a server that sends only secrets_withheld, once", () => {
    const legacy = stepWithheld({ secrets_withheld: true });
    expect(legacy).toHaveLength(1);
    expect(legacy[0]).toMatchObject({ kind: "secrets", cause: "fork_code" });
    expect(legacy[0]!.reason).toContain("so this step gets none of the secrets it declares");
    const both = stepWithheld({
      secrets_withheld: true,
      withheld: [{ kind: "secrets", cause: "fork_code", reason: "from the server" }],
    });
    expect(both.map((w) => w.reason)).toEqual(["from the server"]);
  });
});

describe("runWithheld", () => {
  const step = (id: string, secrets_withheld = false) => ({ id, secrets_withheld }) as never;

  it("splits fork code from the rest", () => {
    const split = runWithheld({
      steps: [],
      withheld: [
        { kind: "secrets", cause: "fork_code", steps: ["ship"] },
        { kind: "oidc_token", cause: "capped", steps: ["plan"] },
        { kind: "registry_credential", cause: "fork_code", steps: ["image/push"] },
      ],
    });
    expect(split.fork.map((w) => w.kind)).toEqual(["secrets", "registry_credential"]);
    expect(split.other.map((w) => w.kind)).toEqual(["oidc_token"]);
  });

  it("builds the secrets entry from the steps when the server sends only secrets_withheld", () => {
    const split = runWithheld({ secrets_withheld: true, steps: [step("build"), step("ship", true)] });
    expect(split.fork).toEqual([{ kind: "secrets", cause: "fork_code", steps: ["ship"] }]);
    expect(split.other).toEqual([]);
  });
});

describe("wording", () => {
  it("names forge write access only for fork code", () => {
    expect(withheldNoun("forge_token", "fork_code")).toBe("forge write access");
    expect(withheldEntryText({ kind: "forge_token", cause: "unavailable" })).toBe("the forge token: the forge gave none");
  });

  it("shows a kind or cause it does not know as it is", () => {
    expect(withheldEntryText({ kind: "artifacts", cause: "no_match" })).toBe("artifacts: no_match");
  });

  it("names a few steps by display name and counts the rest", () => {
    expect(stepsText(["build"])).toBe("build");
    expect(stepsText(["build", "ship"])).toBe("build and ship");
    expect(stepsText(["plan[cluster=a,phase=b]", "b", "c", "d", "e"])).toBe("plan · a · b, b, c and 2 more");
  });

  it("sets backticked names apart", () => {
    expect(reasonParts("gets none of: `A`, `B`")).toEqual([
      { text: "gets none of: ", code: false },
      { text: "A", code: true },
      { text: ", ", code: false },
      { text: "B", code: true },
    ]);
    expect(reasonParts("no names")).toEqual([{ text: "no names", code: false }]);
  });
});
