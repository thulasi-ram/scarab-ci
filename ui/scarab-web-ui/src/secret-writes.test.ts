// A refused secret write shows the server's own text. The UI used to replace
// every refusal with "failed to save secret", losing "environment `prod` does
// not exist in `acme`: create it before setting its secrets" (flow audit C22).
// Each call goes through the real API client; only `fetch` is replaced.
import { beforeEach, describe, expect, it, vi } from "vitest";

// The client keeps the `fetch` and `Request` it finds when it is created, so
// they are replaced before it loads. Node's `Request` refuses a path alone.
const net = vi.hoisted(() => {
  const refusal =
    "environment `prod` does not exist in `acme`: create it before setting its secrets";
  const state = { answer: () => new Response(refusal, { status: 409 }), refusal };
  (globalThis as { document?: unknown }).document = { cookie: "" };
  const Base = globalThis.Request;
  globalThis.Request = class extends Base {
    constructor(input: RequestInfo | URL, init?: RequestInit) {
      super(typeof input === "string" && input.startsWith("/") ? `http://scarab.test${input}` : input, init);
    }
  } as typeof Request;
  globalThis.fetch = (async () => state.answer()) as typeof fetch;
  return state;
});
const REFUSAL = net.refusal;

import { deleteSecret, listSecrets, putSecret } from "./api/client";

beforeEach(() => {
  net.answer = () => new Response(REFUSAL, { status: 409 });
});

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

// A proxy in front of the server (a tunnel, a load balancer) can answer 502
// with no body (`Content-Length: 0`); the client then reports no error, and
// the dialog closed as if the secret were saved.
describe("a secret write refused with no text", () => {
  it("is a refusal, with the status", async () => {
    net.answer = () => new Response(null, { status: 502, headers: { "content-length": "0" } });
    await expect(putSecret({ org: "acme", name: "DB_URL", value: "v" })).rejects.toThrow(
      "could not save the secret (502)",
    );
    await expect(deleteSecret({ org: "acme" }, "DB_URL")).rejects.toThrow("could not delete the secret (502)");
  });
});
