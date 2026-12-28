import { describe, expect, it } from "vitest";
import {
  namesSteps,
  reasonParts,
  runWithheld,
  stepsText,
  stepWithheld,
  withheldEntryLine,
  withheldEntryText,
  withheldLabel,
  withheldNoun,
} from "./withheld";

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

  // The Pipeline never declared it, so it is not in "less than declared".
  it("gives the Steps that run without the operator's ServiceAccount a notice of their own", () => {
    const split = runWithheld({
      steps: [],
      withheld: [
        { kind: "service_account", cause: "cloud_identity", steps: ["deploy"] },
        { kind: "resources", cause: "overridden", steps: ["deploy"] },
      ],
    });
    expect(split.serviceAccountSteps).toEqual(["deploy"]);
    expect(split.other.map((w) => w.kind)).toEqual(["resources"]);
    expect(withheldLabel("service_account")).toBe("ServiceAccount");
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
    expect(withheldEntryText({ kind: "widgets", cause: "later" })).toBe("widgets: later");
  });

  it("words results, artifacts and resources", () => {
    expect(withheldEntryText({ kind: "results", cause: "skipped" })).toBe("results: files not read");
    expect(withheldEntryText({ kind: "artifacts", cause: "no_match" })).toBe("artifacts: a glob matched nothing");
    expect(withheldEntryText({ kind: "resources", cause: "overridden" })).toBe(
      "resources: replaced by the operator's placement config",
    );
  });

  // Results that were not delivered are not the forge's doing, and a
  // repository's own `registry_auth` Step has no library to blame (flow
  // audit 0.14.0 L2).
  it("words results not delivered and a Step from no trusted library", () => {
    expect(withheldEntryText({ kind: "results", cause: "unavailable" })).toBe(
      "results: not delivered to the server",
    );
    expect(withheldEntryText({ kind: "registry_credential", cause: "not_trusted" })).toBe(
      "the registry credential: not from a library the org trusts with it",
    );
  });

  // A build Step whose library did not confirm BuildKit's process sandbox.
  it("words a build library that did not confirm the process sandbox", () => {
    const entry = { kind: "process_sandbox", cause: "not_confirmed", steps: ["build"] };
    expect(withheldEntryLine(entry)).toBe(
      "BuildKit's process sandbox: the build library did not confirm it (build)",
    );
    expect(withheldLabel("process_sandbox")).toBe("Process sandbox");
    expect(withheldEntryText({ kind: "process_sandbox", cause: "not_collected" })).toBe(
      "BuildKit's process sandbox: this server collects no results, so the confirmation is not read",
    );
  });

  // Every cause the server gives a cloud identity reads as words, not a code.
  it("words every cause a cloud identity is withheld for", () => {
    const causes = [
      "before_approval",
      "not_set",
      "not_set_up",
      "not_repository_code",
      "no_longer_admitted",
      "changed",
      "form_not_served",
      "environment_replaced",
      "not_chosen",
      "permission_removed",
      "other_library",
    ];
    for (const cause of causes) {
      const text = withheldEntryText({ kind: "cloud_identity", cause });
      expect(text.startsWith("a cloud identity: ")).toBe(true);
      expect(text).not.toContain(cause);
    }
    expect(withheldEntryText({ kind: "cloud_identity", cause: "not_set" })).toBe(
      "a cloud identity: no identity of that name is defined at a scope the step reads, or its targets do not match what the step names",
    );
    // The plugin of a certificate identity cannot serve it: the words name
    // the plugin, not a form this server lacks.
    expect(withheldEntryText({ kind: "cloud_identity", cause: "form_not_served" })).toMatch(
      /^a cloud identity: its plugin cannot serve it now/,
    );
    expect(withheldEntryText({ kind: "cloud_identity", cause: "form_not_served" })).toContain(
      "its exchange connection is not bound as passthrough",
    );
    expect(withheldNoun("cloud_identity", "fork_code")).toBe("a cloud identity");
    expect(withheldLabel("cloud_identity")).toBe("Cloud identity");
  });

  it("names the steps of a step entry, and none for an entry about the run", () => {
    const step = { kind: "results", cause: "not_collected", steps: ["build"] };
    const run = { kind: "concurrency", cause: "queued", steps: [] };
    expect(withheldEntryLine(step)).toBe("results: this server collects none (build)");
    expect(withheldEntryLine(run)).toBe(
      "cancel-in-progress: a deploy run, or one an Environment governs, waits its turn instead (replace-waiting replaces only runs that have not started deploying)",
    );
    expect(withheldEntryLine({ kind: "replace_waiting", cause: "environment_refuses", steps: [] })).toBe(
      "replace-waiting: the run's Environment does not let a newer run replace its runs, so this run waits its turn",
    );
    expect(namesSteps([run])).toBe(false);
    expect(namesSteps([run, step])).toBe(true);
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
