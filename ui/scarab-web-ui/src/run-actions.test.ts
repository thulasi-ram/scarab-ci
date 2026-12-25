// The Run page's actions show the server's words when it refuses one, and a
// dispatch that never reached the server says so. Each call goes through the
// real API client; only `fetch` is replaced (flow audit B3, B7, B8, C7).
import { beforeEach, describe, expect, it, vi } from "vitest";

// The client keeps the `fetch` and `Request` it finds when it is created, so
// they are replaced before it loads. Node's `Request` refuses a path alone.
const net = vi.hoisted(() => {
  const state = {
    seen: [] as { method: string; url: string; body: string; contentType: string | null }[],
    answer: (_r: Request): Promise<Response> | Response => new Response(null, { status: 500 }),
  };
  (globalThis as { document?: unknown }).document = { cookie: "" };
  const Base = globalThis.Request;
  globalThis.Request = class extends Base {
    constructor(input: RequestInfo | URL, init?: RequestInit) {
      super(typeof input === "string" && input.startsWith("/") ? `http://scarab.test${input}` : input, init);
    }
  } as typeof Request;
  globalThis.fetch = (async (input: Request) => {
    state.seen.push({
      method: input.method,
      url: new URL(input.url).pathname,
      body: await input.clone().text(),
      contentType: input.headers.get("content-type"),
    });
    return state.answer(input);
  }) as typeof fetch;
  return state;
});

import { approveGate, askAnyway, cancelRun, dispatchRun, getRun, listRefs, rejectGate, relaunchParams, rerunStep, retryStep } from "./api/client";
import contract from "./fixtures/run-action-requests.json";
import { isRunChanged } from "./rerun-confirm";

const text = (status: number, body: string) => () => new Response(body, { status });

beforeEach(() => {
  net.seen.length = 0;
});

describe("a refused run action shows the server's text", () => {
  it("rerun", async () => {
    net.answer = text(409, "the run is still running; cancel it or wait");
    await expect(rerunStep("r1", "build")).rejects.toThrow("the run is still running; cancel it or wait");
    expect(net.seen).toEqual([{ method: "POST", url: "/v1/runs/r1/steps/build/rerun", body: "", contentType: null }]);
  });

  it("retry", async () => {
    net.answer = text(409, "the services of `build` were torn down; rerun it to start them again");
    await expect(retryStep("r1", "build")).rejects.toThrow(
      "the services of `build` were torn down; rerun it to start them again",
    );
    expect(net.seen).toEqual([{ method: "POST", url: "/v1/runs/r1/steps/build/retry", body: "", contentType: null }]);
  });

  it("cancel", async () => {
    net.answer = text(409, "run already finished");
    await expect(cancelRun("r1")).rejects.toThrow("run already finished");
    expect(net.seen).toEqual([{ method: "POST", url: "/v1/runs/r1/cancel", body: "", contentType: null }]);
  });

  it("approve, where the approval was recorded but the gate holds", async () => {
    net.answer = text(403, "approval recorded, but the gate does not release: policy `cab` denies");
    await expect(approveGate("r1", "approve-prod", "a1")).rejects.toThrow(
      "approval recorded, but the gate does not release: policy `cab` denies",
    );
    expect(net.seen).toEqual([
      { method: "POST", url: "/v1/runs/r1/gates/approve-prod/approve", body: '{"attempt":"a1"}', contentType: "application/json" },
    ]);
  });

  it("approve, refused while a forge team cannot be read", async () => {
    const message = "GitHub did not answer, so Scarab cannot check who is in `acme/platform`. Nothing was recorded.";
    net.answer = () =>
      Promise.resolve(
        new Response(JSON.stringify({ code: "approver_group_unread", message }), {
          status: 409,
          headers: { "content-type": "application/json" },
        }),
      );
    await expect(approveGate("r1", "approve-prod", "a1")).rejects.toThrow(message);
  });

  it("reject", async () => {
    net.answer = text(409, "the gate is not pending");
    await expect(rejectGate("r1", "approve-prod", "a1", "no")).rejects.toThrow("the gate is not pending");
  });

  it("says what failed, with the status, when the server gives no text", async () => {
    net.answer = text(502, "");
    await expect(rerunStep("r1", "build")).rejects.toThrow("Could not rerun build (502).");
    await expect(retryStep("r1", "build")).rejects.toThrow("Could not retry build (502).");
    await expect(cancelRun("r1")).rejects.toThrow("Could not cancel the run (502).");
    await expect(approveGate("r1", "g", "a1")).rejects.toThrow("Could not approve g (502).");
  });
});

// Kills: a second Rerun by a second click after a lost answer, and a refusal
// for a changed run shown like any other.
describe("a rerun, a retry and ask anyway carry the run's tag", () => {
  const send = { rerun: rerunStep, retry: retryStep, "ask anyway": askAnyway };
  const answer = (status: number, body: string) => {
    const tags: (string | null)[] = [];
    net.answer = (r) => {
      tags.push(r.headers.get("if-match"));
      return new Response(body, { status });
    };
    return tags;
  };
  for (const [name, act] of Object.entries(send)) {
    it(`${name} sends it as If-Match, and a 412 says the run was changed`, async () => {
      const tags = answer(412, "the Run was changed since it was read");
      const refused = await act("r1", "build", '"3"').catch((e: unknown) => e);
      expect(tags).toEqual(['"3"']);
      expect(isRunChanged(refused)).toBe(true);
      expect((refused as Error).message).toBe("the Run was changed since it was read");
    });
  }

  it("sends no header for a run read without a tag, and a 409 is not a changed run", async () => {
    const tags = answer(409, "the run is still running; cancel it or wait");
    const refused = await rerunStep("r1", "build").catch((e: unknown) => e);
    expect(tags).toEqual([null]);
    expect(isRunChanged(refused)).toBe(false);
  });
});

/** How a dispatch is sent to a server from before idempotency keys. */
const noKeys = { key: "k1", oneRun: false };

describe("a dispatch that does not reach the server", () => {
  it("says the run may have started, and where to look", async () => {
    net.answer = () => Promise.reject(new TypeError("Failed to fetch"));
    const res = await dispatchRun("acme", "web", {
      ref: "refs/heads/main",
      sha: "1234567890abcdef1234567890abcdef12345678",
      pipeline: "deploy",
      params: {},
      kind: "manual",
    }, noKeys);
    expect(res).toEqual({
      ok: false,
      status: 0,
      unreached: true,
      message:
        "Could not reach the server (Failed to fetch), so the run may or may not have started. " +
        "Check the repository's runs before you run it again.",
    });
  });
});

describe("a dispatch refused with no text", () => {
  const body = {
    ref: "refs/heads/main",
    sha: "1234567890abcdef1234567890abcdef12345678",
    pipeline: "deploy",
    params: {},
    kind: "manual" as const,
  };

  const empty = (status: number) => () =>
    new Response(null, { status, headers: { "content-length": "0" } });

  it("says what failed, with the status", async () => {
    net.answer = empty(403);
    const res = await dispatchRun("acme", "web", body, noKeys);
    expect(res).toEqual({ ok: false, status: 403, message: "Could not start the run (403)." });
  });

  // A gateway in front of the server answers 502 or 504 with no body, and it
  // may have passed the request on before it failed.
  it("from a gateway, says the run may have started", async () => {
    net.answer = empty(502);
    const res = await dispatchRun("acme", "web", body, noKeys);
    expect(res).toEqual({
      ok: false,
      status: 502,
      unreached: true,
      message:
        "Could not start the run (502), and the answer does not say whether it started. " +
        "Check the repository's runs before you run it again.",
    });
  });
});

// Kills: a lost answer that sends the person to press Run on a server that
// would start a second run, or away from it on one that would not; and a run an
// earlier request started, or one still being created, shown as a refusal.
describe("a dispatch with an idempotency key", () => {
  const body = {
    ref: "refs/heads/main",
    sha: "1234567890abcdef1234567890abcdef12345678",
    pipeline: "deploy",
    params: {},
    kind: "manual" as const,
  };
  const start = { key: "k1", oneRun: true };
  const json = (status: number, value: unknown) =>
    new Response(JSON.stringify(value), { status, headers: { "content-type": "application/json" } });

  it("sends the key, and opens the run an earlier request with it started", async () => {
    const keys: (string | null)[] = [];
    net.answer = (r) => {
      keys.push(r.headers.get("idempotency-key"));
      return json(200, { id: "r1", status: "failed", created_at: 1_792_845_296_000, already_started: true });
    };
    expect(await dispatchRun("acme", "web", body, start)).toEqual({ ok: true, id: "r1" });
    expect(keys).toEqual(["k1"]);
  });

  it("says after a lost answer that Run can be pressed again", async () => {
    const again = /Press Run again without changing the form: .* cannot start a second run\.$/;
    net.answer = () => Promise.reject(new TypeError("Failed to fetch"));
    const lost = await dispatchRun("acme", "web", body, start);
    expect(lost).toMatchObject({ ok: false, unreached: true, message: expect.stringMatching(again) });
    // A gateway's own page.
    net.answer = () => new Response("<html>504 Gateway Time-out</html>", { status: 504, headers: { "content-type": "text/html" } });
    const gateway = await dispatchRun("acme", "web", body, start);
    expect(gateway).toMatchObject({ ok: false, unreached: true, message: expect.stringMatching(again) });
  });

  it("says that the run is still being created", async () => {
    net.answer = () => json(409, { code: "idempotency_key_in_progress", message: "the server's words" });
    expect(await dispatchRun("acme", "web", body, start)).toEqual({
      ok: false,
      status: 409,
      code: "idempotency_key_in_progress",
      message: "The server is still creating this run. Press Run again in a few seconds to open it.",
    });
  });

  // The server's own 503 is not a gateway's: nothing was started.
  it("shows the server's words when it cannot keep a key to one run now", async () => {
    net.answer = () => json(503, { code: "idempotency_unavailable", message: "no run was started" });
    expect(await dispatchRun("acme", "web", body, start)).toEqual({
      ok: false,
      status: 503,
      code: "idempotency_unavailable",
      message: "no run was started",
    });
  });

  it("shows the server's words for a key of another request", async () => {
    net.answer = () => json(409, { code: "idempotency_key_reused", message: "the server's words", run: "r0" });
    expect(await dispatchRun("acme", "web", body, start)).toMatchObject({ ok: false, message: "the server's words" });
  });
});

// "New run with these inputs" fills the form from the run the page read,
// each number with the text the server wrote.
describe("a run's params for a new run", () => {
  it("keep each number's text from the answer", async () => {
    net.answer = text(200, '{"id":"r1","status":"succeeded","steps":[],"params":{"build_id":9007199254740993,"ratio":1.0}}');
    const run = await getRun("r1");
    expect(relaunchParams(run)).toEqual({ build_id: "9007199254740993", ratio: "1.0" });
  });
});

describe("the branch and tag list", () => {
  it("fails with the server's text, so a caller can say it could not check", async () => {
    net.answer = text(400, "no forge configured");
    await expect(listRefs("acme", "web")).rejects.toThrow("no forge configured");
  });
});

// The server suite sends these same requests, with the same content type
// (rerun/actions_contract.rs).
describe("the requests Retry, Rerun and Cancel send", () => {
  const send: Record<string, (run: string) => Promise<unknown>> = {
    retry: (run) => retryStep(run, "work"),
    rerun: (run) => rerunStep(run, "work"),
    cancel: (run) => cancelRun(run),
  };
  for (const c of contract.cases) {
    it(`${c.name} is the request the server is tested with`, async () => {
      net.answer = () => new Response("{}", { status: 202 });
      await send[c.name]!("r-contract");
      expect(net.seen).toEqual([
        {
          method: c.method,
          url: c.path.replace("{run}", "r-contract"),
          body: c.body === null ? "" : JSON.stringify(c.body),
          contentType: c.content_type,
        },
      ]);
    });
  }
});
