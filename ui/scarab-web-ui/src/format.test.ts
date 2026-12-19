import { describe, expect, it } from "vitest";
import { formatDeclaredSize, formatSize } from "./format";

const MiB = 1024 * 1024;

describe("formatSize", () => {
  it("uses powers of 1024 with one decimal, named KiB, MiB and GiB", () => {
    expect(formatSize(512)).toBe("512 B");
    expect(formatSize(1536)).toBe("1.5 KiB");
    expect(formatSize(2 * MiB)).toBe("2.0 MiB");
    expect(formatSize(3 * 1024 * MiB)).toBe("3.0 GiB");
    // The reported log: 19,800,019 bytes stored.
    expect(formatSize(19_800_019)).toBe("18.9 MiB");
  });
});

// The run form names a file input's limit as the CLI's `--describe` does.
describe("formatDeclaredSize", () => {
  it("names whole MiB or KiB, and bytes otherwise", () => {
    const cases: [number, string][] = [
      [5 * MiB, "5 MiB"],
      [10 * MiB, "10 MiB"],
      [512 * 1024, "512 KiB"],
      [1536 * 1024, "1536 KiB"],
      [1000, "1000 B"],
      [1, "1 B"],
      [MiB + 1, "1048577 B"],
    ];
    for (const [bytes, text] of cases) expect(formatDeclaredSize(bytes)).toBe(text);
  });
});
