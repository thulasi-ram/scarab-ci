// A refused secret write shows the server's own text. The UI used to replace
// every refusal with "failed to save secret", losing "environment `prod` does
// not exist in `acme`: create it before setting its secrets" (flow audit C22).
// Each call goes through the real API client; only `fetch` is replaced.
import { describe, expect, it, vi } from "vitest";

// The client keeps the `fetch` and `Request` it finds when it is created, so
// they are replaced before it loads. Node's `Request` refuses a path alone.
const REFUSAL = vi.hoisted(() => {
  const refusal =
    "environment `prod` does not exist in `acme`: create it before setting its secrets";
  (globalThis as { document?: unknown }).document = { cookie: "" };
  const Base = globalThis.Request;
  globalThis.Request = class extends Base {
    constructor(input: RequestInfo | URL, init?: RequestInit) {
      super(typeof input === "string" && input.startsWith("/") ? `http://scarab.test${input}` : input, init);
    }
  } as typeof Request;
  globalThis.fetch = (async () => new Response(refusal, { status: 409 })) as typeof fetch;
  return refusal;
});

import { deleteSecret, listSecrets, putSecret } from "./api/client";

describe("secret writes show the server's refusal", () => {
  it("on save", async () => {
    await expect(
      putSecret({ org: "acme", environment: "prod", name: "DB_URL", value: "v" }),
    ).rejects.toThrow(REFUSAL);
  });

  it("on delete", async () => {
    await expect(deleteSecret({ org: "acme" }, "DB_URL")).rejects.toThrow(REFUSAL);
  });

  it("on list", async () => {
    await expect(listSecrets({ org: "acme" })).rejects.toThrow(REFUSAL);
  });
});
