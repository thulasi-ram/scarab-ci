// What the browser sends for a file input, and what it reads back: the
// upload (`uploadFile`, over XMLHttpRequest) and the `file_expired` refusal
// of a Rerun, a Retry, Ask anyway and the rerun preview. The server is the
// external: a fake XMLHttpRequest and a fake `fetch` stand in for it.
import { afterEach, describe, expect, it, vi } from "vitest";

// The API client takes `fetch` and `Request` when its module loads, so the
// stand-in for the server is in place before the import below runs. Node's
// `Request` refuses the page-relative URLs a browser resolves.
const server = vi.hoisted(() => {
  const state = { status: 409, body: JSON.stringify({ code: "file_expired", message: "the file has expired; start a new Run" }) };
  const NodeRequest = globalThis.Request;
  class PageRequest extends NodeRequest {
    constructor(input: RequestInfo | URL, init?: RequestInit) {
      super(typeof input === "string" ? new URL(input, "https://ci.example.com").href : input, init);
    }
  }
  vi.stubGlobal("Request", PageRequest);
  vi.stubGlobal("document", { cookie: "theme=dark; scarab_csrf=tok-123" });
  vi.stubGlobal(
    "fetch",
    async () => new Response(state.body, { status: state.status, headers: { "content-type": "application/json" } }),
  );
  return state;
});

import { askAnyway, fetchRerunPlan, filePrefill, rerunStep, retryStep, uploadFile, type RunStatus } from "./api/runs";
import { fileExpiredText, isFileExpired } from "./rerun-confirm";

/** A stand-in XMLHttpRequest: records what was set and sent, and answers
 * as the test says. */
class FakeXhr {
  static last: FakeXhr | null = null;
  method = "";
  url = "";
  headers: Record<string, string> = {};
  withCredentials = false;
  sent: unknown = null;
  aborted = false;
  status = 0;
  responseText = "";
  responseHeaders: Record<string, string> = {};
  upload: { onprogress: ((e: { loaded: number }) => void) | null } = { onprogress: null };
  onload: (() => void) | null = null;
  onerror: (() => void) | null = null;
  onabort: (() => void) | null = null;
  constructor() {
    FakeXhr.last = this;
  }
  open(method: string, url: string) {
    this.method = method;
    this.url = url;
  }
  setRequestHeader(k: string, v: string) {
    this.headers[k.toLowerCase()] = v;
  }
  send(body: unknown) {
    this.sent = body;
  }
  abort() {
    this.aborted = true;
    this.onabort?.();
  }
  getResponseHeader(name: string): string | null {
    return this.responseHeaders[name.toLowerCase()] ?? null;
  }
  answer(status: number, body: string, headers: Record<string, string> = {}) {
    this.status = status;
    this.responseText = body;
    this.responseHeaders = Object.fromEntries(Object.entries(headers).map(([k, v]) => [k.toLowerCase(), v]));
    this.onload?.();
  }
}

afterEach(() => {
  FakeXhr.last = null;
});

describe("uploadFile", () => {
  const xhr = () => {
    vi.stubGlobal("XMLHttpRequest", FakeXhr);
    return () => FakeXhr.last!;
  };

  it("sends the bytes with the session cookie and the CSRF token", async () => {
    const last = xhr();
    const file = new Blob(["hello"]);
    const progress: number[] = [];
    const out = uploadFile("acme", "web", file, {
      filename: "release notes.md",
      maxSize: 4096,
      onProgress: (n) => progress.push(n),
    });
    const x = last();
    expect(x.method).toBe("POST");
    expect(x.url).toBe("/v1/repos/acme/web/uploads?filename=release%20notes.md&max_size=4096");
    expect(x.withCredentials).toBe(true);
    expect(x.headers["x-csrf-token"]).toBe("tok-123");
    expect(x.headers["content-type"]).toBe("application/octet-stream");
    expect(x.sent).toBe(file);
    x.upload.onprogress!({ loaded: 3 });
    x.answer(201, JSON.stringify({ id: "u1", filename: "release notes.md", size: 5, sha256: "ab" }));
    expect(await out).toEqual({ ok: true, upload: { id: "u1", filename: "release notes.md", size: 5, sha256: "ab" } });
    expect(progress).toEqual([3]);
  });

  it("gives back the server's text and code when it refuses", async () => {
    const last = xhr();
    const out = uploadFile("acme", "web", new Blob(["hello"]), { filename: "a.md" });
    last().answer(413, JSON.stringify({ code: "upload_too_large", message: "the file is larger than 4 bytes" }));
    expect(await out).toEqual({
      ok: false,
      status: 413,
      message: "the file is larger than 4 bytes",
      code: "upload_too_large",
    });
    const plain = uploadFile("acme", "web", new Blob(["hello"]), { filename: "a.md" });
    last().answer(400, "`filename` is longer than 255 characters");
    expect(await plain).toMatchObject({ ok: false, status: 400, message: "`filename` is longer than 255 characters" });
    expect(await plain).not.toHaveProperty("retryAfter");
  });

  it("passes on the server's Retry-After with its text when it is busy", async () => {
    const last = xhr();
    const out = uploadFile("acme", "web", new Blob(["hello"]), { filename: "a.md" });
    last().answer(429, "you have 1 files in progress on this server; wait for one to finish", { "Retry-After": "3" });
    expect(await out).toEqual({
      ok: false,
      status: 429,
      message: "you have 1 files in progress on this server; wait for one to finish",
      code: undefined,
      retryAfter: "3",
    });
  });

  it("stops when its signal is aborted", async () => {
    const last = xhr();
    const stop = new AbortController();
    const out = uploadFile("acme", "web", new Blob(["hello"]), { filename: "a.md", signal: stop.signal });
    stop.abort();
    expect(last().aborted).toBe(true);
    expect(await out).toMatchObject({ ok: false, aborted: true });
  });

  it("says when the connection was lost", async () => {
    const last = xhr();
    const out = uploadFile("acme", "web", new Blob(["hello"]), { filename: "a.md" });
    last().onerror!();
    expect(await out).toMatchObject({ ok: false, network: true });
  });
});

// A Rerun never takes a new file, so a run whose file expired cannot be
// rerun: each of these answers 409 `file_expired`, and the dialog offers a
// new run instead of a Rerun that always fails.
describe("a rerun of a run whose file expired", () => {
  for (const [what, call] of [
    ["rerun", () => rerunStep("r1", "build")],
    ["retry", () => retryStep("r1", "build")],
    ["ask anyway", () => askAnyway("r1", "approve")],
    ["the preview", () => fetchRerunPlan("r1", "build")],
  ] as const) {
    it(`is refused with file_expired on ${what}`, async () => {
      const e = await call().then(
        () => null,
        (err: unknown) => err,
      );
      expect(isFileExpired(e)).toBe(true);
    });
  }

  it("is not taken for any other conflict", async () => {
    server.body = JSON.stringify({ code: "not_failed", message: "build is not failed" });
    const e = await retryStep("r1", "build").catch((err: unknown) => err);
    expect(isFileExpired(e)).toBe(false);
    expect((e as Error).message).toBe("build is not failed");
  });

  it("names the run's file", () => {
    expect(fileExpiredText([{ name: "dataset", filename: "dataset.csv" }])).toBe(
      "The file in dataset (dataset.csv) has expired, so this run can't be rerun. Start a new run and upload the file again.",
    );
    expect(fileExpiredText([])).toBe(
      "The run's file has expired, so this run can't be rerun. Start a new run and upload the file again.",
    );
  });
});

// "New run with these inputs" reuses the file of the run whose page it was
// opened on: that run's id and number, never those of the run the file was
// first uploaded to, which may expire first.
describe("filePrefill", () => {
  it("names the viewed run, not the run the file came from", () => {
    const sha = "3f0c6d2b9a8e7f1c4d5b6a7e8f9c0d1b2a3e4f5c6d7b8a9e0f1c2d3b4a5e6f7c";
    const file = {
      name: "notes",
      filename: "release.md",
      size: 1234,
      sha256: sha,
      path: "notes/release.md",
      from_run: { id: "r0", number: 6 },
    };
    const run = {
      id: "r1",
      status: "succeeded",
      run_number: 7,
      steps: [],
      file_params: [file],
      snapshot_retention: { expired: true, pinned: false, retention_days: 14, expires_at: 1_766_000_000_000 },
    } as unknown as RunStatus;
    expect(filePrefill(run)).toEqual({
      run: "r1",
      number: 7,
      files: [file],
      expired: true,
      expiresAt: 1_766_000_000_000,
      retentionDays: 14,
    });
  });
});
