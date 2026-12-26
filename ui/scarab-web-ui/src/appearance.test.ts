import { describe, it, expect } from "vitest";
import { PALETTES, parsePalette } from "./appearance";

describe("stored palette", () => {
  it("reads back emerald", () => {
    expect(parsePalette("emerald")).toBe("emerald");
  });

  it("falls back to mono for a missing, empty or unknown value", () => {
    expect(parsePalette(null)).toBe("mono");
    expect(parsePalette(undefined)).toBe("mono");
    expect(parsePalette("")).toBe("mono");
    // Exact match only: the pre-paint guard in index.html compares the same way.
    expect(parsePalette("Emerald")).toBe("mono");
    expect(parsePalette("emerald ")).toBe("mono");
    expect(parsePalette("dark")).toBe("mono");
  });

  it("offers every palette it can read back, mono first", () => {
    expect(PALETTES.map((p) => p.id)).toEqual(["mono", "emerald"]);
    for (const p of PALETTES) expect(parsePalette(p.id)).toBe(p.id);
  });
});
