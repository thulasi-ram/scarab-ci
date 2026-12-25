// The event log on Organization settings → Security: how the URL becomes a
// request and the form a URL.
import { describe, expect, it } from "vitest";
import {
  emptyText,
  eventsQuery,
  filterKey,
  filterSearch,
  fromLocalInput,
  isFiltered,
  newestSearch,
  parseInstant,
  rangeProblem,
  readView,
  refusalsLastDay,
  REFUSAL_KIND,
  requestFor,
  toLocalInput,
  wholeLog,
} from "./event-log";

const none = { kind: "", actor: "", target: "", from: "", to: "" };

describe("readView", () => {
  it("reads every param, trimmed, taking the first of a repeated one", () => {
    expect(
      readView({
        kind: "step_up.refused",
        actor: [" j.lee ", "a.kim"],
        target: " orders-api ",
        from: "2026-11-01T09:30Z",
        to: undefined,
        cursor: "c2VxOjQy",
      }),
    ).toEqual({
      kind: "step_up.refused",
      actor: "j.lee",
      target: "orders-api",
      from: "2026-11-01T09:30Z",
      to: "",
      cursor: "c2VxOjQy",
    });
  });
});

describe("wholeLog", () => {
  it("opens the whole log for View all, and for a link that carries a filter or a page", () => {
    expect(wholeLog({})).toBe(false);
    expect(wholeLog({ events: "all" })).toBe(true);
    expect(wholeLog({ kind: "step_up.refused" })).toBe(true);
    expect(wholeLog({ cursor: "c2VxOjQy" })).toBe(true);
  });

  it("stays open when the last filter is cleared, and closes to the newest events", () => {
    expect(wholeLog(filterSearch(none))).toBe(true);
    expect(wholeLog(newestSearch())).toBe(false);
  });
});

describe("eventsQuery", () => {
  it("sends only what is set, with times as unix ms", () => {
    expect(eventsQuery({ ...none, cursor: "" })).toEqual({});
    expect(
      eventsQuery({
        kind: "op.completed",
        actor: "a.kim",
        target: "run-7f3a",
        from: "2026-11-01T09:30Z",
        to: "2026-11-02T00:00Z",
        cursor: "abc",
      }),
    ).toEqual({
      kind: "op.completed",
      actor: "a.kim",
      target: "run-7f3a",
      from: Date.UTC(2026, 10, 1, 9, 30),
      to: Date.UTC(2026, 10, 2),
      cursor: "abc",
    });
  });

  it("leaves out a time it cannot read rather than sending NaN", () => {
    const q = eventsQuery({ ...none, from: "yesterday-ish", to: "2026-11-02T00:00Z", cursor: "" });
    expect(q).toEqual({ to: Date.UTC(2026, 10, 2) });
    expect(parseInstant("not a date")).toBeUndefined();
    expect(parseInstant("")).toBeUndefined();
  });
});

describe("filterSearch", () => {
  it("drops the cursor whenever a filter changes, and clears unset params", () => {
    expect(filterSearch({ ...none, actor: " j.lee " })).toEqual({
      events: "all",
      kind: "",
      actor: "j.lee",
      target: "",
      from: "",
      to: "",
      cursor: "",
    });
  });
});

describe("rangeProblem", () => {
  it("accepts an open or an ordered range", () => {
    expect(rangeProblem(none)).toBeNull();
    expect(rangeProblem({ ...none, from: "2026-11-01T00:00Z" })).toBeNull();
    expect(rangeProblem({ ...none, from: "2026-11-01T00:00Z", to: "2026-11-02T00:00Z" })).toBeNull();
  });

  it("names an unreadable time and a reversed range", () => {
    expect(rangeProblem({ ...none, from: "soon" })).toBe("The From time is not a date.");
    expect(rangeProblem({ ...none, to: "later" })).toBe("The To time is not a date.");
    expect(rangeProblem({ ...none, from: "2026-11-02T00:00Z", to: "2026-11-01T00:00Z" })).toBe(
      "From must be before To.",
    );
    expect(rangeProblem({ ...none, from: "2026-11-01T00:00Z", to: "2026-11-01T00:00Z" })).toBe(
      "From must be before To.",
    );
  });
});

describe("requestFor", () => {
  it("sends nothing for a reversed or unreadable range", () => {
    const view = { ...none, cursor: "" };
    expect(requestFor({ ...view, from: "2026-11-02T00:00Z", to: "2026-11-01T00:00Z" })).toBeNull();
    expect(requestFor({ ...view, from: "soon" })).toBeNull();
  });

  it("sends the query for an ordered range", () => {
    const view = { ...none, kind: "secret.read", from: "2026-11-01T00:00Z", to: "2026-11-02T00:00Z", cursor: "c1" };
    expect(requestFor(view)).toEqual({
      kind: "secret.read",
      from: Date.parse("2026-11-01T00:00Z"),
      to: Date.parse("2026-11-02T00:00Z"),
      cursor: "c1",
    });
  });
});

describe("filterKey", () => {
  it("ignores the cursor, so paging does not reset the drafts", () => {
    const view = { ...none, actor: "j.lee", cursor: "" };
    expect(filterKey({ ...view, cursor: "c2" })).toBe(filterKey(view));
  });

  it("changes with every filter", () => {
    const base = filterKey({ ...none, cursor: "" });
    for (const k of ["kind", "actor", "target", "from", "to"] as const) {
      expect(filterKey({ ...none, cursor: "", [k]: "x" }), k).not.toBe(base);
    }
  });
});

describe("local time inputs", () => {
  it("round-trips a datetime-local value through the URL's UTC instant", () => {
    const local = "2026-11-01T09:30";
    const iso = fromLocalInput(local);
    expect(iso).toMatch(/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}Z$/);
    expect(toLocalInput(iso)).toBe(local);
    // The instant is the local wall-clock time, whatever the zone.
    expect(parseInstant(iso)).toBe(new Date(2026, 10, 1, 9, 30).getTime());
  });

  it("gives an empty value for an empty or unreadable one", () => {
    expect(fromLocalInput("")).toBe("");
    expect(fromLocalInput("09:30")).toBe("");
    expect(toLocalInput("")).toBe("");
    expect(toLocalInput("garbage")).toBe("");
  });
});

describe("isFiltered / emptyText", () => {
  it("says why the table is empty", () => {
    expect(isFiltered(none)).toBe(false);
    expect(isFiltered({ ...none, target: "orders-api" })).toBe(true);
    expect(emptyText(none, false)).toBe("No security events yet.");
    expect(emptyText({ ...none, kind: "passkey.reset" }, false)).toBe("No events match these filters.");
    expect(emptyText({ ...none, kind: "passkey.reset" }, true)).toBe("No older events.");
  });
});

describe("refusalsLastDay", () => {
  it("asks for refusals from 24 hours ago, to the minute, and nothing else", () => {
    const now = Date.UTC(2026, 10, 10, 14, 5, 42);
    const f = refusalsLastDay(now);
    expect(f).toEqual({ ...none, kind: "step_up.refused", from: "2026-11-09T14:05Z" });
    expect(REFUSAL_KIND).toBe("step_up.refused");
    // Through the same URL the form writes, and a request the server reads.
    const search = filterSearch(f);
    expect(search.cursor).toBe("");
    expect(requestFor(readView(search))).toEqual({
      kind: "step_up.refused",
      from: Date.UTC(2026, 10, 9, 14, 5),
    });
  });
});
