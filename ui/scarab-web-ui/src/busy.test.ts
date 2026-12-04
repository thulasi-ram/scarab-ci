import { describe, expect, it } from "vitest";
import { busyRunner, failureText, type BusyState } from "./busy";

/** A promise the test settles by hand. */
function gate() {
  let open!: () => void;
  let fail!: (e: unknown) => void;
  const p = new Promise<void>((res, rej) => {
    open = res;
    fail = rej;
  });
  return { p, open, fail };
}

function runner() {
  const seen: BusyState[] = [];
  const run = busyRunner((s) => seen.push(s));
  const now = () => seen[seen.length - 1]!;
  return { run, now };
}

describe("busyRunner", () => {
  it("holds a key busy from the start until the work ends", async () => {
    const { run, now } = runner();
    const g = gate();
    const done = run("a", () => g.p);
    expect(now().running.has("a")).toBe(true);
    g.open();
    expect(await done).toEqual({ kind: "done" });
    expect(now().running.size).toBe(0);
  });

  it("drops a second start of a running key before it does anything", async () => {
    const { run } = runner();
    const g = gate();
    let calls = 0;
    const work = () => {
      calls += 1;
      return g.p;
    };
    const first = run("a", work);
    expect(await run("a", work)).toEqual({ kind: "dropped" });
    expect(calls).toBe(1);
    g.open();
    await first;
    // Once it has ended, the key runs again.
    await run("a", work);
    expect(calls).toBe(2);
  });

  it("runs other keys beside a running one", async () => {
    const { run, now } = runner();
    const a = gate();
    const b = gate();
    const ra = run("a", () => a.p);
    const rb = run("b", () => b.p);
    expect([...now().running].sort()).toEqual(["a", "b"]);
    b.open();
    await rb;
    expect([...now().running]).toEqual(["a"]);
    a.open();
    await ra;
  });

  it("keeps a failure for its key until the key runs again, and is idle after it", async () => {
    const { run, now } = runner();
    const g = gate();
    const r = run("a", () => g.p);
    g.fail(new Error("repository not reachable"));
    const out = await r;
    expect(out.kind).toBe("failed");
    expect(now().running.size).toBe(0);
    expect(now().failures.get("a")).toBe("repository not reachable");
    const again = gate();
    const r2 = run("a", () => again.p);
    expect(now().failures.has("a")).toBe(false);
    again.open();
    await r2;
    expect(now().failures.has("a")).toBe(false);
  });
});

describe("failureText", () => {
  it("is the error's message, or the fallback", () => {
    expect(failureText(new Error("no"))).toBe("no");
    expect(failureText("x", "Could not save.")).toBe("Could not save.");
    expect(failureText(new Error(""))).toBe("The server refused it.");
  });
});
