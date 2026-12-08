import { describe, expect, it } from "vitest";
import { clockTime, clockTitle } from "./fmt";

const at = (iso: string) => Date.parse(iso);
const L = "en-US";

describe("clockTime", () => {
  const t = at("2026-12-08T08:33:12Z");
  it("shows only the time on the current day", () => {
    expect(clockTime(t, { now: t + 60_000, timeZone: "UTC", locale: L })).toBe("08:33:12 UTC");
    expect(clockTime(t, { now: t + 60_000, timeZone: "Asia/Kolkata", locale: "en-IN" })).toBe("14:03:12 IST");
    expect(clockTime(t, { now: t + 60_000, timeZone: "America/Los_Angeles", locale: L })).toBe("00:33:12 PST");
  });
  it("accepts the offset form where a locale has no abbreviation", () => {
    expect(clockTime(t, { now: t, timeZone: "Asia/Kolkata", locale: L })).toBe("14:03:12 GMT+5:30");
  });
  it("adds the date for an earlier day in the zone, not in UTC", () => {
    const late = at("2026-12-07T18:28:01Z"); // 23:58:01 IST on 7 Dec
    const now = at("2026-12-08T08:00:00Z");
    expect(clockTime(late, { now, timeZone: "Asia/Kolkata", locale: "en-IN" })).toBe("7 Dec 23:58:01 IST");
    expect(clockTime(late, { now, timeZone: "UTC", locale: L })).toBe("7 Dec 18:28:01 UTC");
  });
  it("tracks a day boundary by zone", () => {
    const now = at("2026-12-08T02:00:00Z"); // 18:00 on 7 Dec in Los Angeles
    expect(clockTime(at("2026-12-08T01:00:00Z"), { now, timeZone: "America/Los_Angeles", locale: L })).toBe("17:00:00 PST");
    expect(clockTime(at("2026-12-07T07:00:00Z"), { now, timeZone: "America/Los_Angeles", locale: L })).toBe("6 Dec 23:00:00 PST");
  });
  it("gives the date once now passes midnight", () => {
    const t = at("2026-12-08T18:00:00Z");
    const o = { timeZone: "UTC", locale: L };
    expect(clockTime(t, { ...o, now: at("2026-12-08T23:59:59Z") })).toBe("18:00:00 UTC");
    expect(clockTime(t, { ...o, now: at("2026-12-09T00:00:01Z") })).toBe("8 Dec 18:00:00 UTC");
  });
  it("names daylight time on each side of a DST change", () => {
    const before = at("2026-03-08T09:59:59Z"); // 01:59:59 PST
    const after = at("2026-03-08T10:00:00Z"); // 03:00:00 PDT
    const o = { now: after, timeZone: "America/Los_Angeles", locale: L };
    expect(clockTime(before, o)).toBe("01:59:59 PST");
    expect(clockTime(after, o)).toBe("03:00:00 PDT");
  });
});

describe("clockTitle", () => {
  it("gives the UTC instant and the full date", () => {
    expect(clockTitle(at("2026-12-07T18:28:01Z"), { timeZone: "Asia/Kolkata", locale: L })).toBe(
      "2026-12-07T18:28:01.000Z (UTC) · Monday, December 7, 2026",
    );
  });
});
