import { afterEach, expect, it, vi } from "vitest";
import { copyText } from "./clipboard";

afterEach(() => vi.unstubAllGlobals());

it("says a text was copied only when the browser took it", async () => {
  const taken: string[] = [];
  vi.stubGlobal("navigator", { clipboard: { writeText: async (t: string) => void taken.push(t) } });
  expect(await copyText("a")).toBe(true);
  expect(taken).toEqual(["a"]);
  // Refused, and a page on plain http, which has no clipboard.
  vi.stubGlobal("navigator", { clipboard: { writeText: () => Promise.reject(new Error("denied")) } });
  expect(await copyText("a")).toBe(false);
  vi.stubGlobal("navigator", {});
  expect(await copyText("a")).toBe(false);
});
