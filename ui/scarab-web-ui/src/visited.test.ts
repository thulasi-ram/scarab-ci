// The dashboard's rows kept in this browser: a card keeps its place when its
// repository is opened, and the list earlier versions stored still reads.
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { getPinned, getVisited, placeRecent, recordVisit, togglePin } from "./visited";

const repo = (project: string) => ({ org: "acme", project });
const names = (l: { project: string }[]) => l.map((r) => r.project).join(" ");

let stored: Record<string, string>;
beforeEach(() => {
  stored = {};
  vi.stubGlobal("localStorage", {
    getItem: (k: string) => stored[k] ?? null,
    setItem: (k: string, v: string) => void (stored[k] = v),
  });
});
afterEach(() => vi.unstubAllGlobals());

describe("Recently visited", () => {
  it("keeps each card's place, and gives a new repository the place visited longest ago", () => {
    // The list as earlier versions wrote it: newest first, no places.
    stored["scarab-visited-repos"] = JSON.stringify(["a", "b", "c", "d", "e"].map(repo));
    let places = placeRecent([], getVisited());
    expect(names(places)).toBe("a b c d");

    // A repository that is shown: nothing moves.
    recordVisit("acme", "c");
    places = placeRecent(places, getVisited());
    expect(names(places)).toBe("a b c d");

    // Another one takes the place of `d`, visited longest ago; the next, of `b`.
    recordVisit("acme", "x");
    places = placeRecent(places, getVisited());
    expect(names(places)).toBe("a b c x");
    recordVisit("acme", "y");
    places = placeRecent(places, getVisited());
    expect(names(places)).toBe("a y c x");
  });

  it("reads anything else in storage, or no storage, as empty", () => {
    for (const bad of ["{", "{}", "null", '[1, null, {"org": "acme"}]']) {
      stored["scarab-visited-repos"] = stored["scarab-pinned-repos"] = bad;
      expect([getVisited(), getPinned()]).toEqual([[], []]);
    }
    vi.stubGlobal("localStorage", undefined);
    expect(getVisited()).toEqual([]);
    // Not the same as no pins: the page then goes on from the pins it shows.
    expect(getPinned()).toBeNull();
    expect(() => recordVisit("acme", "a")).not.toThrow();
    // A pin still holds while the page is open.
    expect(names(togglePin([], repo("a")))).toBe("a");
  });
});

it("pins keep the order they were made in", () => {
  let pins = togglePin(getPinned() ?? [], repo("b"));
  pins = togglePin(pins, repo("a"));
  pins = togglePin(pins, repo("c"));
  pins = togglePin(pins, repo("a"));
  expect(names(pins)).toBe("b c");
  expect(getPinned()).toEqual(pins);
});
