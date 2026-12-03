import { describe, expect, it } from "vitest";
import { diffStat, lineDiff, MAX_DIFF_CELLS } from "./line-diff";

describe("lineDiff", () => {
  it("keeps equal texts as unchanged lines", () => {
    expect(lineDiff("a\nb", "a\nb")).toEqual([
      { kind: "same", text: "a" },
      { kind: "same", text: "b" },
    ]);
  });

  it("lists a replaced line as removed, then added, between unchanged ones", () => {
    const d = lineDiff("name: x\nmode: audit\nrules:", "name: x\nmode: enforce\nrules:");
    expect(d).toEqual([
      { kind: "same", text: "name: x" },
      { kind: "del", text: "mode: audit" },
      { kind: "add", text: "mode: enforce" },
      { kind: "same", text: "rules:" },
    ]);
    expect(diffStat(d!)).toEqual({ added: 1, removed: 1 });
  });

  it("treats an empty side as no lines: a first version is all added, a delete all removed", () => {
    expect(lineDiff("", "a\nb")!.map((l) => l.kind)).toEqual(["add", "add"]);
    expect(lineDiff("a", "")!.map((l) => l.kind)).toEqual(["del"]);
    expect(lineDiff("", "")).toEqual([]);
  });

  it("finds an inserted rule without marking the lines around it", () => {
    const before = ["rules:", "  - when: a", "    message: x"].join("\n");
    const after = ["rules:", "  - when: a", "    message: x", "  - when: b", "    message: y"].join("\n");
    const d = lineDiff(before, after)!;
    expect(d.filter((l) => l.kind === "same").length).toBe(3);
    expect(d.filter((l) => l.kind === "add").map((l) => l.text)).toEqual(["  - when: b", "    message: y"]);
  });

  it("gives up on texts too long to compare, unless only their middle differs", () => {
    // A stored YAML of 64 KiB can be over 30,000 lines: two such versions
    // that differ throughout would need a table of a billion cells.
    const lines = (n: number, tag: string) => Array.from({ length: n }, (_, i) => `${tag}${i}`).join("\n");
    const side = Math.ceil(Math.sqrt(MAX_DIFF_CELLS)) + 1;
    expect(lineDiff(lines(side, "a"), lines(side, "b"))).toBeNull();
    // The same long text with one line changed compares: the lines both
    // start and end with are matched before the table.
    const long = lines(30_000, "x");
    const d = lineDiff(long, long.replace("x15000\n", "x15000 changed\n"));
    expect(d).not.toBeNull();
    expect(diffStat(d!)).toEqual({ added: 1, removed: 1 });
    expect(d).toHaveLength(30_001);
  });
});
