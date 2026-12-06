// The requests behind adding a Forgejo connection, enabling a repository,
// registering its webhook, disabling it and removing the connection, against
// the fixture the server's suite also sends (flow audit L31). Each call goes
// through the real API client; only `fetch` is replaced.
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
  globalThis.fetch = (async (input: Request) => {
    const url = new URL(input.url);
    const text = await input.clone().text();
    state.seen.push({
      method: input.method,
      path: url.pathname + url.search,
      body: text ? JSON.parse(text) : null,
      contentType: input.headers.get("content-type"),
    });
    const body = input.method === "DELETE" ? null : JSON.stringify(input.method === "GET" ? [] : {});
    return new Response(body, {
      status: input.method === "DELETE" ? 204 : 200,
      headers: body ? { "content-type": "application/json" } : {},
    });
  }) as typeof fetch;
  return state;
});

import {
  bindRepo,
  createConnection,
  deleteConnection,
  listConnections,
  listOrgRepos,
  registerRepoWebhook,
  unbindRepo,
} from "./api/connections";
import contract from "./fixtures/forge-requests.json";

const CONNECTION = "forgejo-1a2b3c4d";
const FORGEJO = "https://git.acme.test";

const sends: Record<string, () => Promise<unknown>> = {
  "create connection": () =>
    createConnection({ kind: "forgejo", org: "acme", base_url: FORGEJO, credential: "tok" }),
  "list connections": () => listConnections("acme"),
  "list repositories": () => listOrgRepos("acme", { page: 1, perPage: 25, q: " app ", connection: CONNECTION }),
  enable: () => bindRepo(CONNECTION, { owner: "acme", name: "app" }),
  "register webhook": () => registerRepoWebhook(CONNECTION, "acme", "app"),
  disable: () => unbindRepo(CONNECTION, "acme", "app"),
  "remove connection": () => deleteConnection(CONNECTION, false),
};

const fill = (v: unknown): unknown =>
  JSON.parse(JSON.stringify(v).replaceAll("{connection}", CONNECTION).replaceAll("{forgejo}", FORGEJO));

beforeEach(() => {
  net.seen.length = 0;
});

describe("forge requests", () => {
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
