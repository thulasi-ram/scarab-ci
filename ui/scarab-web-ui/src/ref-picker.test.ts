import { describe, expect, it } from "vitest";
import type { ForgeRef } from "./api/runs";
import { refRows, refShown, typedCommit } from "./ref-picker";

const refs = (kind: string, ...names: string[]): ForgeRef[] => names.map((name) => ({ name, kind, short_sha: "0000000" }));
const many = refs("branch", ...Array.from({ length: 20 }, (_, i) => `chore/${String(i).padStart(2, "0")}`), "main", "mine", "old");
const own = [
  { git_ref: "refs/heads/old", at: 1 },
  { git_ref: "refs/heads/mine", at: 2 },
  { git_ref: "refs/heads/deleted", at: 3 },
  { git_ref: "refs/tags/v1.0.0", at: 4 },
];
const branches = (query: string, listed = many) =>
  refRows({ kind: "branch", query, refs: listed, defaultBranch: "main", own });

describe("the branch picker's rows", () => {
  /** Kills: a list of every branch; own branches in name order; and a branch
   * that was deleted offered because the viewer once ran from it. */
  it("starts with the default branch and the viewer's own, and counts the rest", () => {
    const { rows, more } = branches("");
    expect(rows.slice(0, 4).map((r) => r.name)).toEqual(["main", "mine", "old", "chore/00"]);
    expect(rows[0]!.note).toBe("default");
    expect(rows[1]!.note).toMatch(/^you, /);
    expect([rows.length, more]).toEqual([7, 16]);
  });

  /** Kills: Enter on `main` taking `backport/main-1.x`; and the viewer's own
   * branch left out of the seven rows by others that match. */
  it("puts an exact name first when typing, then the viewer's own", () => {
    const { rows, more } = branches("main", refs("branch", "backport/main-1.x", "main"));
    expect([rows.map((r) => r.name), more]).toEqual([["main", "backport/main-1.x"], 0]);
    expect(branches("m", refs("branch", "a-m", "b-m", "mine")).rows[0]!.name).toBe("mine");
  });

  /** Kills: a bare name for one that is both, which the server refuses; and
   * v1.10.0 listed under v1.9.0. */
  it("names a shared name in full, and lists tags newest version first", () => {
    const listed = [...refs("branch", "v1.9.0"), ...refs("tag", "v1.10.0", "v1.9.0")];
    const { rows } = refRows({ kind: "tag", query: "", refs: listed, defaultBranch: null, own: [] });
    expect(rows.map((r) => r.value)).toEqual(["v1.10.0", "refs/tags/v1.9.0"]);
  });

  it("tells a commit from a name", () => {
    expect(typedCommit(" 7C2E91D ")).toBe("7c2e91d");
    expect([typedCommit("7c2e9"), typedCommit("deadbeef-fix")]).toEqual([null, null]);
    expect(refShown("7c2e91d4b0a1f6e3c58d92a7b4e0f1c3d2a9b8e7")).toEqual({ text: "7c2e91d", kind: "commit" });
    expect(refShown("refs/tags/v1")).toEqual({ text: "v1", kind: "tag" });
  });
});
