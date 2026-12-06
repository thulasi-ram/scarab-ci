// The requests behind role bindings and API tokens, against the fixture the
// server's suite also sends (flow audit 0.14.0 L31). Each call goes through
// the real API client; only `fetch` is replaced.
import { beforeEach, describe, expect, it, vi } from "vitest";

const net = vi.hoisted(() => {
  const state = {
    seen: [] as { method: string; path: string; body: unknown; contentType: string | null }[],
  };
  (globalThis as { document?: unknown }).document = { cookie: "" };
  const Base = globalThis.Request;
  globalThis.Request = class extends Base {
    constructor(input: RequestInfo | URL, init?: RequestInit) {
      super(typeof input === "string" && input.startsWith("/") ? `http://scarab.test${input}` : input, init);
    }
  } as typeof Request;
  globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const req = input instanceof Request ? input : new Request(String(input), init);
    const url = new URL(req.url);
    const text = await req.clone().text();
    state.seen.push({
      method: req.method,
      path: url.pathname + url.search,
      body: text ? JSON.parse(text) : null,
      contentType: req.headers.get("content-type"),
    });
    const body = req.method === "DELETE" ? null : JSON.stringify(req.method === "GET" ? [] : {});
    return new Response(body, {
      status: req.method === "DELETE" ? 204 : 200,
      headers: body ? { "content-type": "application/json" } : {},
    });
  }) as typeof fetch;
  return state;
});

import {
  grantRole,
  importFromForge,
  listApiTokens,
  listBindings,
  listMyApiTokens,
  mintMyApiToken,
  revokeApiToken,
  revokeMyApiToken,
  revokeRole,
} from "./api/identity";
import contract from "./fixtures/identity-requests.json";

const TOKEN = "tok-1a2b3c";

const sends: Record<string, () => Promise<unknown>> = {
  "list role bindings": () => listBindings("acme"),
  "grant a project role": () => grantRole("acme", { subject: "amy", role: "member", project: "app" }),
  "grant an org role": () => grantRole("acme", { subject: "amy", role: "viewer" }),
  "revoke a project role": () => revokeRole("acme", "amy", "app"),
  "import from the forge": () => importFromForge("acme", "app"),
  "mint a token": () => mintMyApiToken({ org: "acme", name: "ci", role: "viewer", expires_in_days: 30 }),
  "list own tokens": () => listMyApiTokens(),
  "list org tokens": () => listApiTokens("acme", "use_count"),
  "revoke own token": () => revokeMyApiToken(TOKEN),
  "revoke a token as admin": () => revokeApiToken("acme", TOKEN),
};

const fill = (v: unknown): unknown => JSON.parse(JSON.stringify(v).replaceAll("{token}", TOKEN));

beforeEach(() => {
  net.seen.length = 0;
});

describe("identity requests", () => {
  it("the fixture names exactly the requests this suite sends", () => {
    expect(contract.cases.map((c) => c.name).sort()).toEqual(Object.keys(sends).sort());
  });

  for (const c of contract.cases) {
    it(c.name, async () => {
      await sends[c.name]();
      expect(net.seen).toEqual([
        {
          method: c.method,
          path: fill(c.path),
          body: fill(c.body),
          contentType: c.content_type,
        },
      ]);
    });
  }
});
