import { describe, expect, it } from "vitest";
import contract from "./fixtures/dispatch-requests.json";
import {
  dispatchRequest,
  formRefOfRun,
  formRefTyped,
  matchRefs,
  pickedRef,
  relaunchAt,
  startsAtCommit,
  type FormRef,
} from "./dispatch-request";
import { requestKeys } from "./request-keys";

// The server suite posts these same bodies (dispatch_contract.rs): a change
// to what the dialog sends fails one side or the other.
describe("the Run dialog's dispatch body", () => {
  for (const c of contract.cases) {
    it(`a form read at a ${c.name} sends the body the server is tested with`, () => {
      const body = dispatchRequest(c.at as FormRef, {
        sha: contract.sha,
        pipeline: "deploy",
        params: {},
        reason: "reason" in c ? c.reason : "  ",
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

// Kills: a second run by a second click after a lost answer, and a changed form
// refused because its key belongs to the request before the change.
describe("the idempotency key of a dialog's request", () => {
  const body = (params: Record<string, unknown>, reason = "", sha = contract.sha) =>
    dispatchRequest({ kind: "branch", name: "main" }, { sha, pipeline: "deploy", params, reason });
  const counted = () => {
    let n = 0;
    return requestKeys(() => `k${++n}`);
  };

  it("stays while the form does not change", () => {
    const keyOf = counted();
    expect([keyOf(body({ region: "eu" })), keyOf(body({ region: "eu" }))]).toEqual(["k1", "k1"]);
  });

  it("is another one when an input, the reason or the commit changes", () => {
    const keyOf = counted();
    const keys = [
      body({ region: "eu" }),
      body({ region: "us" }),
      body({ region: "eu" }, "hotfix"),
      body({ region: "eu" }, "", "abcdefabcdefabcdefabcdefabcdefabcdefabcd"),
    ].map(keyOf);
    expect(keys).toEqual(["k1", "k2", "k3", "k4"]);
  });

  it("is the first one again when the change is undone", () => {
    const keyOf = counted();
    expect([body({ region: "eu" }), body({ region: "us" }), body({ region: "eu" })].map(keyOf)).toEqual(["k1", "k2", "k1"]);
  });

  it("differs between two dialogs, and is one the server takes", () => {
    const [a, b] = [requestKeys()(body({})), requestKeys()(body({}))];
    expect(a).not.toBe(b);
    expect(a).toMatch(/^[!-~]{1,128}$/);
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

// The server records a name that is no branch or tag as the commit it
// resolves to, and a run started at a commit is treated as code from a fork:
// the dialog says so for a short SHA as for a full one.
describe("whether a dispatch starts at a commit", () => {
  const sha = contract.sha;
  it("is true for a commit and for a short SHA of the commit the form was read at", () => {
    expect(startsAtCommit({ kind: "commit" }, sha)).toBe(true);
    expect(startsAtCommit({ kind: "name", name: sha.slice(0, 7) }, sha)).toBe(true);
    expect(startsAtCommit({ kind: "name", name: sha.slice(0, 7).toUpperCase() }, sha)).toBe(true);
  });
  it("is false for a branch, a tag, HEAD, and before the commit is known", () => {
    expect(startsAtCommit({ kind: "branch", name: "main" }, sha)).toBe(false);
    expect(startsAtCommit({ kind: "tag", name: "v1.0.0" }, sha)).toBe(false);
    expect(startsAtCommit({ kind: "name", name: "HEAD" }, sha)).toBe(false);
    expect(startsAtCommit({ kind: "name", name: "main" }, sha)).toBe(false);
    expect(startsAtCommit({ kind: "name", name: sha.slice(0, 7) }, undefined)).toBe(false);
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

// Enter in the launcher's ref field loads the first suggestion: a ref named
// exactly what was typed comes first, ahead of names that contain it
// (flow audit C1).
describe("the launcher's ref suggestions", () => {
  const listed = [
    { name: "backport/main-1.x", kind: "branch", short_sha: "1234567" },
    { name: "main", kind: "branch", short_sha: "1234567" },
    { name: "Main-docs", kind: "branch", short_sha: "1234567" },
  ];
  it("put the exact name first", () => {
    expect(matchRefs("main", listed).map((r) => r.name)).toEqual(["main", "backport/main-1.x", "Main-docs"]);
  });
  it("keep the server's order otherwise, and list all for an empty field", () => {
    expect(matchRefs("MAIN-", listed).map((r) => r.name)).toEqual(["backport/main-1.x", "Main-docs"]);
    expect(matchRefs(" ", listed)).toEqual(listed);
  });
});

// A name that is both a branch and a tag is refused by the server; picked
// from the list, the row says which one, so the field takes the full ref
// (flow audit 0.14.0 L7, old C2).
describe("the ref a picked suggestion fills in", () => {
  const listed = [
    { name: "release", kind: "branch", short_sha: "1234567" },
    { name: "release", kind: "tag", short_sha: "89abcde" },
    { name: "main", kind: "branch", short_sha: "1234567" },
  ];
  it("is the name when only one ref has it", () => {
    expect(pickedRef(listed[2]!, listed)).toBe("main");
  });
  it("is the full ref of the picked kind when a branch and a tag share the name", () => {
    expect(pickedRef(listed[0]!, listed)).toBe("refs/heads/release");
    expect(pickedRef(listed[1]!, listed)).toBe("refs/tags/release");
    expect(formRefTyped(pickedRef(listed[1]!, listed), listed)).toEqual({ kind: "tag", name: "release" });
  });
});

// "New run with these inputs" reads the form where the run started: its
// branch, else its commit, else the tag a tag push or a release recorded.
// A comment's run records none of them (flow audit C5).
describe("where a new run with a run's inputs starts", () => {
  const sha = contract.sha;
  it("is the branch, with the default branch as the fallback when it is gone", () => {
    expect(relaunchAt({ branch: "main", sha })).toEqual({
      gitRef: "main",
      refName: "main",
      at: { kind: "branch", name: "main" },
      branchMayBeGone: true,
    });
  });
  // A pull request's run records `{kind, number, sha, fork}` and no branch;
  // the branch is the Run's `origin_pr_head` (git-bug 5b654f2).
  const commit = { gitRef: sha, refName: null, at: { kind: "commit" }, branchMayBeGone: false };
  const pr = { kind: "pull_request", sha, fork: false };
  it("is the head branch for a run of the repository's own pull request", () => {
    expect(relaunchAt(pr, "repro-branch")).toEqual({
      gitRef: "repro-branch",
      refName: "repro-branch",
      at: { kind: "branch", name: "repro-branch" },
      branchMayBeGone: true,
    });
  });
  it("is the commit for a fork's pull request, or one that does not say", () => {
    expect(relaunchAt({ ...pr, fork: true }, "repro-branch")).toEqual(commit);
    expect(relaunchAt({ kind: "pull_request", sha }, "repro-branch")).toEqual(commit);
    expect(relaunchAt({ sha }, "repro-branch")).toEqual(commit);
  });
  it("is the commit when the pull request's head is no branch", () => {
    // Forgejo AGit: `head.ref` is `refs/pull/N/head`.
    expect(relaunchAt(pr, "refs/pull/7/head")).toEqual(commit);
    expect(relaunchAt(pr, null)).toEqual(commit);
    expect(relaunchAt(pr, "")).toEqual(commit);
  });
  const at = { gitRef: "refs/tags/v1.0.0", refName: "refs/tags/v1.0.0", at: { kind: "tag", name: "v1.0.0" }, branchMayBeGone: false };
  // The server records `{kind, tag, ref, sha}` once it resolved the tag.
  it("is the tag for a tag push's run and a release's run", () => {
    for (const kind of ["tag", "release"]) {
      expect(relaunchAt({ kind, tag: "v1.0.0", ref: "refs/tags/v1.0.0", sha })).toEqual(at);
    }
  });
  it("is the tag for a manual run started at a tag", () => {
    const ref = "refs/tags/v1.0.0";
    expect(relaunchAt({ kind: "manual", branch: ref, ref, sha, fork: false })).toEqual(at);
  });
  it("is the tag for a run that recorded no commit", () => {
    expect(relaunchAt({ ref: "refs/tags/v1.0.0" })).toEqual(at);
    expect(relaunchAt({ tag: "v1.0.0" })).toEqual(at);
  });
  it("is nowhere for a comment's run", () => {
    expect(relaunchAt({})).toBeNull();
  });
});
