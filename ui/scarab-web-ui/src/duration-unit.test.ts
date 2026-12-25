import { describe, expect, it } from "vitest";
import { DURATION_UNITS, joinDuration, splitDuration } from "./duration-unit";

describe("a duration as a number and a unit", () => {
  it("shows the largest unit that holds the value whole", () => {
    expect(splitDuration("86400", "minutes")).toEqual({ amount: "1", unit: "days" });
    expect(splitDuration("5400", "minutes")).toEqual({ amount: "90", unit: "minutes" });
    expect(splitDuration("90", "minutes")).toEqual({ amount: "90", unit: "seconds" });
  });

  it("keeps the offered unit for a blank or a zero", () => {
    expect(splitDuration("", "days")).toEqual({ amount: "", unit: "days" });
    expect(splitDuration("0", "minutes")).toEqual({ amount: "0", unit: "minutes" });
  });

  it("gives back the seconds it was given", () => {
    for (const s of ["1", "59", "60", "61", "3600", "7200", "86400", "90000", "604800"]) {
      const { amount, unit } = splitDuration(s, "minutes");
      expect(joinDuration(amount, unit)).toBe(s);
    }
    for (const u of DURATION_UNITS) expect(joinDuration("", u)).toBe("");
  });

  it("passes on what is not a whole number, for the form to refuse", () => {
    for (const bad of ["1.5", "-3", "+2", "1e2", "0x10", "soon"]) expect(joinDuration(bad, "hours")).toBe(bad);
  });
});
