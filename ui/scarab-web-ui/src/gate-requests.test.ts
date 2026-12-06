// The Run page's approve and reject requests against the server (flow audit,
// git-bug a58dadf). The bodies live in one fixture both sides read: this
// suite checks approveGate and rejectGate send exactly them, and the server
// suite (runs/gates/contract.rs) posts them to real gates.
import { describe, expect, it, vi } from "vitest";
import contract from "./fixtures/gate-requests.json";

// The API client takes `fetch` and `Request` when its module loads, so the
// stand-in for the server is in place before the import below runs. Node's
// `Request` refuses the page-relative URLs a browser resolves.
const sent = vi.hoisted(() => {
  const sent: { method: string; url: string; body: string; contentType: string | null }[] = [];
  const NodeRequest = globalThis.Request;
  class PageRequest extends NodeRequest {
    constructor(input: RequestInfo | URL, init?: RequestInit) {
      super(typeof input === "string" ? new URL(input, "https://ci.example.com").href : input, init);
    }
  }
  vi.stubGlobal("Request", PageRequest);
  vi.stubGlobal("document", { cookie: "" });
  vi.stubGlobal("fetch", async (req: Request) => {
    sent.push({ method: req.method, url: req.url, body: await req.text(), contentType: req.headers.get("content-type") });
    const answer = req.url.endsWith("/approve") ? { released: true } : { rejected: true };
    return new Response(JSON.stringify(answer), {
      status: 202,
      headers: { "content-type": "application/json" },
    });
  });
  return sent;
});

import { approveGate, rejectGate } from "./api/runs";
import { rememberStepKeys } from "./api/client";

// The page names a gate by its step key once the Run is read.
const KEY = "abcdefghjkmn";
rememberStepKeys("r-1", [{ id: "approve", key: KEY }]);

const request = (name: string) => {
  const r = contract.requests.find((c) => c.name === name);
  if (!r) throw new Error(`the fixture has no \`${name}\` request`);
  return r;
};

describe("the Run page's gate requests", () => {
  it("approve sends the fixture's request, to the gate's key, naming its open wait", async () => {
    sent.length = 0;
    const r = request("approve");
    await approveGate("r-1", "approve", contract.wait);
    expect(sent).toHaveLength(1);
    expect(sent[0]!.method).toBe("POST");
    expect(new URL(sent[0]!.url).pathname).toBe(`/v1/runs/r-1/gates/${KEY}/${r.action}`);
    expect(JSON.parse(sent[0]!.body)).toStrictEqual(r.body);
    expect(sent[0]!.contentType).toBe(r.content_type);
  });

  it("reject sends the fixture's request, to the gate's key, naming its open wait", async () => {
    sent.length = 0;
    const r = request("reject");
    await rejectGate("r-1", "approve", contract.wait, r.reason!);
    expect(sent).toHaveLength(1);
    expect(sent[0]!.method).toBe("POST");
    expect(new URL(sent[0]!.url).pathname).toBe(`/v1/runs/r-1/gates/${KEY}/${r.action}`);
    expect(JSON.parse(sent[0]!.body)).toStrictEqual(r.body);
    expect(sent[0]!.contentType).toBe(r.content_type);
  });

  it("covers every request in the fixture", () => {
    expect(contract.requests.map((r) => r.name).sort()).toEqual(["approve", "reject"]);
  });
});
