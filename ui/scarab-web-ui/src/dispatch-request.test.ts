import { describe, expect, it } from "vitest";
import contract from "./fixtures/dispatch-requests.json";
import { dispatchRequest, formRefOfRun, formRefTyped, type FormRef } from "./dispatch-request";

// The server suite posts these same bodies (dispatch_contract.rs): a change
// to what the dialog sends fails one side or the other.
describe("the Run dialog's dispatch body", () => {
  for (const c of contract.cases) {
    it(`a form read at a ${c.name} sends the body the server is tested with`, () => {
      const body = dispatchRequest(c.at as FormRef, {
        sha: contract.sha,
        pipeline: "deploy",
        params: {},
        reason: "  ",
      });
      expect(body).toStrictEqual(c.body);
    });
  }

  it("carries a reason when one is given", () => {
    const body = dispatchRequest({ kind: "branch", name: "main" }, {
      sha: contract.sha,
      pipeline: "deploy",
      params: { version: "1.2.0" },
      reason: " hotfix ",
    });
    expect(body).toMatchObject({ ref: "refs/heads/main", reason: "hotfix", params: { version: "1.2.0" } });
  });
});

// The fixture's shapes are the ones the dialog's callers produce.
describe("the fixture's refs come from what the launcher and a run name", () => {
  const at = (name: string) => contract.cases.find((c) => c.name === name)!.at;
  const listed = [
    { name: "main", kind: "branch", short_sha: "1234567" },
    { name: "v1.0.0", kind: "tag", short_sha: "1234567" },
  ];
  it("from the launcher's ref field", () => {
    expect(formRefTyped("main", listed)).toEqual(at("branch"));
    expect(formRefTyped("v1.0.0", listed)).toEqual(at("tag"));
    expect(formRefTyped(contract.sha, listed)).toEqual(at("commit"));
    expect(formRefTyped("HEAD", listed)).toEqual(at("head"));
    // The ref list could not be read.
    expect(formRefTyped("main", [])).toEqual(at("bare-branch"));
    expect(formRefTyped(contract.sha.slice(0, 7), listed)).toEqual(at("short-sha"));
    expect(formRefTyped("refs/pull/7/head", listed)).toEqual(at("pull-request"));
  });
  it("from a run, for a new run with its inputs", () => {
    expect(formRefOfRun({ branch: "main", sha: contract.sha })).toEqual(at("branch"));
    expect(formRefOfRun({ branch: "refs/tags/v1.0.0", sha: contract.sha })).toEqual(at("tag"));
    expect(formRefOfRun({ branch: contract.sha, sha: contract.sha })).toEqual(at("commit"));
  });
});

describe("where the launcher's form was read", () => {
  const listed = [
    { name: "main", kind: "branch", short_sha: "1234567" },
    { name: "v1.0.0", kind: "tag", short_sha: "1234567" },
    { name: "both", kind: "branch", short_sha: "1234567" },
    { name: "both", kind: "tag", short_sha: "abcdef0" },
  ];
  it("qualifies a listed branch or tag", () => {
    expect(formRefTyped("main", listed)).toEqual({ kind: "branch", name: "main" });
    expect(formRefTyped("v1.0.0", listed)).toEqual({ kind: "tag", name: "v1.0.0" });
  });
  it("sends a full SHA as a commit and leaves other names to the server", () => {
    expect(formRefTyped(contract.sha, listed)).toEqual({ kind: "commit" });
    expect(formRefTyped("HEAD", listed)).toEqual({ kind: "name", name: "HEAD" });
    expect(formRefTyped("both", listed)).toEqual({ kind: "name", name: "both" });
    expect(formRefTyped("1234567", listed)).toEqual({ kind: "name", name: "1234567" });
    expect(formRefTyped("refs/heads/dev", [])).toEqual({ kind: "branch", name: "dev" });
  });
});

describe("where a new run with a run's inputs is read", () => {
  const sha = contract.sha;
  it("is the branch or tag the run recorded", () => {
    expect(formRefOfRun({ branch: "main", sha })).toEqual({ kind: "branch", name: "main" });
    // A tag dispatch's trigger names the tag ref as its branch.
    expect(formRefOfRun({ branch: "refs/tags/v1.0.0", sha })).toEqual({
      kind: "tag",
      name: "v1.0.0",
    });
  });
  it("is the commit when the run recorded no branch or tag", () => {
    expect(formRefOfRun({ branch: sha, sha })).toEqual({ kind: "commit" });
    expect(formRefOfRun({ sha })).toEqual({ kind: "commit" });
    expect(formRefOfRun({ branch: "refs/pull/7/head", sha })).toEqual({ kind: "commit" });
  });
});
