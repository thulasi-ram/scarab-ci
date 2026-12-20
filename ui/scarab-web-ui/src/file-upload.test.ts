// A file input's upload field (file-upload.ts), driven without the DOM: the
// buttons of the confirm card and the folded line, over a fake upload (the
// server is the external).
import { describe, expect, it } from "vitest";
import {
  busyLabel,
  cardTitle,
  expiredText,
  fileField,
  initialState,
  retryWait,
  stageOf,
  uploadErrorText,
  uploadQueue,
  waitText,
  type FieldState,
  type Send,
} from "./file-upload";
import type { UploadOutcome } from "./api/runs";
import type { FileValue, RunFileParam } from "./params";

const SHA = "3f0c6d2b9a8e7f1c4d5b6a7e8f9c0d1b2a3e4f5c6d7b8a9e0f1c2d3b4a5e6f7c";

/** One upload the fake holds until the test answers it. */
type Pending = {
  file: Blob;
  signal: AbortSignal;
  progress: (sent: number) => void;
  answer: (o: UploadOutcome) => void;
};

function world(value: FileValue = { kind: "none" }, maxSize = 1024) {
  let state: FieldState = initialState(value);
  const calls: Pending[] = [];
  const field = fileField({
    maxSize,
    upload: (file, o) =>
      new Promise<UploadOutcome>((answer) => {
        calls.push({ file, signal: o.signal, progress: o.onProgress, answer });
        // An abort ends the request, as XMLHttpRequest does.
        o.signal.addEventListener("abort", () => answer({ ok: false, status: 0, message: "", aborted: true }));
      }),
    get: () => state,
    set: (s) => {
      state = s;
    },
  });
  return { field, calls, state: () => state };
}

const blob = (n: number) => new Blob([new Uint8Array(n)]);
const tick = () => new Promise((r) => setTimeout(r, 0));

describe("the upload field", () => {
  it("sends nothing until Upload is pressed", () => {
    const w = world();
    w.field.pick(blob(5), { name: "notes.md", size: 5 });
    expect(stageOf(w.state())).toBe("confirm");
    expect(cardTitle(w.state(), 1024)).toBe("Upload this file?");
    expect(w.calls).toHaveLength(0);
    expect(w.state().value).toEqual({ kind: "none" });
  });

  it("uploads, shows progress, and folds to the uploaded file", async () => {
    const w = world();
    w.field.pick(blob(5), { name: "notes.md", size: 5 });
    const done = w.field.upload();
    expect(stageOf(w.state())).toBe("uploading");
    expect(w.state().value).toEqual({ kind: "uploading", filename: "notes.md" });
    w.calls[0]!.progress(3);
    expect(w.state().sent).toBe(3);
    w.calls[0]!.answer({ ok: true, upload: { id: "u1", filename: "notes.md", size: 5, sha256: SHA } });
    await done;
    expect(stageOf(w.state())).toBe("uploaded");
    expect(w.state().value).toEqual({ kind: "uploaded", id: "u1", filename: "notes.md", size: 5, sha256: SHA });
  });

  it("Cancel while uploading stops the request and goes back to Choose file", async () => {
    const w = world();
    w.field.pick(blob(5), { name: "notes.md", size: 5 });
    const done = w.field.upload();
    w.field.cancel();
    await done;
    expect(w.calls[0]!.signal.aborted).toBe(true);
    expect(stageOf(w.state())).toBe("idle");
    // Not left waiting for an upload that will never finish.
    expect(w.state().value).toEqual({ kind: "none" });
  });

  it("keeps the card on a failure, and Try again sends the file from its first byte", async () => {
    const w = world();
    const file = blob(5);
    w.field.pick(file, { name: "notes.md", size: 5 });
    const first = w.field.upload();
    w.calls[0]!.progress(4);
    w.calls[0]!.answer({ ok: false, status: 0, message: "", network: true });
    await first;
    expect(stageOf(w.state())).toBe("confirm");
    expect(cardTitle(w.state(), 1024)).toBe("Upload stopped");
    expect(w.state().error).toBe(
      "The connection to the server was lost. Try again starts the upload from the beginning.",
    );
    const again = w.field.upload();
    expect(cardTitle(w.state(), 1024)).toBe("Uploading notes.md");
    expect(w.calls).toHaveLength(2);
    expect(w.calls[1]!.file).toBe(file);
    expect(w.state().sent).toBe(0);
    w.calls[1]!.answer({ ok: true, upload: { id: "u2", filename: "notes.md", size: 5, sha256: SHA } });
    await again;
    expect(w.state().error).toBeNull();
    expect(w.state().value).toMatchObject({ kind: "uploaded", id: "u2" });
  });

  it("refuses a file larger than the input takes before sending it", async () => {
    const w = world({ kind: "none" }, 4);
    w.field.pick(blob(5), { name: "big.md", size: 5 });
    await w.field.upload();
    expect(w.calls).toHaveLength(0);
    expect(cardTitle(w.state(), 4)).toBe("This file is too large");
  });

  it("Replace on a reused file, then Keep, gives back the same file from the same run", () => {
    const file: RunFileParam = { name: "notes", filename: "release.md", size: 5, sha256: SHA, path: "notes/release.md" };
    const reuse: FileValue = { kind: "reuse", run: "r1", runNumber: 418, file, expired: false };
    const w = world(reuse);
    w.field.replace();
    expect(stageOf(w.state())).toBe("idle");
    expect(w.state().value).toEqual({ kind: "none" });
    w.field.pick(blob(3), { name: "other.md", size: 3 });
    w.field.cancel();
    w.field.keep();
    expect(w.state().value).toBe(reuse);
    expect(stageOf(w.state())).toBe("reuse");
  });

  it("an answer that comes after another file was picked is dropped", async () => {
    const w = world();
    w.field.pick(blob(5), { name: "a.md", size: 5 });
    const first = w.field.upload();
    w.field.pick(blob(3), { name: "b.md", size: 3 });
    await tick();
    await first;
    expect(w.state().picked?.name).toBe("b.md");
    expect(w.state().value).toEqual({ kind: "none" });
  });
});

/** A fake server for the queue: each try waits until the test answers it. */
function server() {
  const tries: { name: string; signal: AbortSignal; answer: (o: UploadOutcome) => void }[] = [];
  const send: Send = (file, o) =>
    new Promise<UploadOutcome>((answer) => {
      tries.push({ name: o.filename, signal: o.signal, answer });
      o.signal.addEventListener("abort", () => answer({ ok: false, status: 0, message: "", aborted: true }));
    });
  return { send, tries };
}
const uploaded = (id: string): UploadOutcome => ({ ok: true, upload: { id, filename: id, size: 5, sha256: SHA } });
const slotBusy: UploadOutcome = {
  ok: false,
  status: 429,
  message: "you have 1 files in progress on this server; wait for one to finish",
  retryAfter: "2",
};

/** Two fields of one dialog over one queue. */
function dialog(send: Send, sleep?: (ms: number, signal: AbortSignal) => Promise<void>) {
  const queue = uploadQueue(send, sleep);
  const make = () => {
    let state: FieldState = initialState({ kind: "none" });
    const field = fileField({ maxSize: 1024, upload: queue, get: () => state, set: (s) => (state = s) });
    return { field, state: () => state };
  };
  return { a: make(), b: make() };
}

describe("the dialog's upload queue", () => {
  it("sends a second file only once the first one ends, and says it waits", async () => {
    const srv = server();
    const { a, b } = dialog(srv.send);
    a.field.pick(blob(5), { name: "a.md", size: 5 });
    b.field.pick(blob(5), { name: "b.md", size: 5 });
    const da = a.field.upload();
    const db = b.field.upload();
    await tick();
    expect(srv.tries.map((t) => t.name)).toEqual(["a.md"]);
    expect(b.state().phase).toBe("queued");
    expect(cardTitle(b.state(), 1024)).toBe("Waiting to upload b.md");
    expect(waitText(b.state())).toBe("Starts when the other upload ends.");
    expect(busyLabel(b.state(), 0)).toBe("Queued");
    srv.tries[0]!.answer(uploaded("u1"));
    await da;
    await tick();
    expect(srv.tries.map((t) => t.name)).toEqual(["a.md", "b.md"]);
    expect(b.state().phase).toBe("sending");
    srv.tries[1]!.answer(uploaded("u2"));
    await db;
    expect(a.state().value).toMatchObject({ kind: "uploaded", id: "u1" });
    expect(b.state().value).toMatchObject({ kind: "uploaded", id: "u2" });
  });

  it("waits the seconds a busy server names and sends again, without a refusal", async () => {
    const srv = server();
    const waits: number[] = [];
    const { a } = dialog(srv.send, async (ms) => {
      waits.push(ms);
    });
    a.field.pick(blob(5), { name: "a.md", size: 5 });
    const done = a.field.upload();
    await tick();
    srv.tries[0]!.answer(slotBusy);
    await tick();
    expect(waits).toEqual([2000]);
    expect(srv.tries).toHaveLength(2);
    expect(a.state().error).toBeNull();
    srv.tries[1]!.answer(uploaded("u1"));
    await done;
    expect(a.state().value).toMatchObject({ kind: "uploaded", id: "u1" });
  });

  it("shows the wait while it lasts", async () => {
    const srv = server();
    let release = () => {};
    const { a } = dialog(srv.send, () => new Promise<void>((r) => (release = r)));
    a.field.pick(blob(5), { name: "a.md", size: 5 });
    const done = a.field.upload();
    await tick();
    srv.tries[0]!.answer(slotBusy);
    await tick();
    expect(a.state().phase).toBe("waiting");
    expect(waitText(a.state())).toBe(
      "The server is busy with another file of yours. Sending again in 2 seconds.",
    );
    expect(busyLabel(a.state(), 0)).toBe("Waiting…");
    release();
    await tick();
    srv.tries[1]!.answer(uploaded("u1"));
    await done;
  });

  it("stops after five tries and shows the server's text", async () => {
    const srv = server();
    const { a } = dialog(srv.send, async () => {});
    a.field.pick(blob(5), { name: "a.md", size: 5 });
    const done = a.field.upload();
    for (let i = 0; i < 5; i++) {
      await tick();
      srv.tries[i]!.answer(slotBusy);
    }
    await done;
    expect(srv.tries).toHaveLength(5);
    expect(a.state().error).toBe(
      "You have 1 files in progress on this server; wait for one to finish. Try again in 2 seconds.",
    );
  });

  it("does not send again a refusal that names no wait", async () => {
    const srv = server();
    const { a } = dialog(srv.send, async () => {});
    a.field.pick(blob(5), { name: "a.md", size: 5 });
    const done = a.field.upload();
    await tick();
    srv.tries[0]!.answer({ ok: false, status: 429, message: "you hold as many files no Run has taken as allowed" });
    await done;
    expect(srv.tries).toHaveLength(1);
    expect(a.state().error).toBe("You hold as many files no Run has taken as allowed.");
  });

  it("closing the dialog stops the upload and never sends the queued one", async () => {
    const srv = server();
    const { a, b } = dialog(srv.send);
    a.field.pick(blob(5), { name: "a.md", size: 5 });
    b.field.pick(blob(5), { name: "b.md", size: 5 });
    const da = a.field.upload();
    const db = b.field.upload();
    await tick();
    a.field.dispose();
    b.field.dispose();
    await da;
    await db;
    expect(srv.tries[0]!.signal.aborted).toBe(true);
    expect(srv.tries.map((t) => t.name)).toEqual(["a.md"]);
  });
});

describe("the wait before sending again", () => {
  it("follows the CLI: 429 or 503 with seconds, clamped to 1-10 s, five tries, 30 s in all", () => {
    expect(retryWait(429, "2", 1, 0)).toBe(2000);
    expect(retryWait(503, " 3 ", 1, 0)).toBe(3000);
    expect(retryWait(429, undefined, 1, 0)).toBeNull();
    expect(retryWait(429, "Wed, 21 Oct 2026 07:28:00 GMT", 1, 0)).toBeNull();
    expect(retryWait(413, "2", 1, 0)).toBeNull();
    expect(retryWait(429, "0", 1, 0)).toBe(1000);
    expect(retryWait(429, "120", 1, 0)).toBe(10_000);
    expect(retryWait(429, "1", 4, 0)).toBe(1000);
    expect(retryWait(429, "1", 5, 0)).toBeNull();
    expect(retryWait(429, "10", 2, 25_000)).toBeNull();
    expect(retryWait(429, "5", 2, 25_000)).toBe(5000);
  });
});

describe("the field's text", () => {
  it("says why an upload was refused", () => {
    // The server's text, and "try again" only when it named a wait.
    expect(
      uploadErrorText({
        ok: false,
        status: 429,
        message:
          "you hold as many files no Run has taken as allowed (16 files, 67108864 bytes together); they are deleted 24 hours after upload",
      }),
    ).toBe(
      "You hold as many files no Run has taken as allowed (16 files, 67108864 bytes together); they are deleted 24 hours after upload.",
    );
    expect(
      uploadErrorText({
        ok: false,
        status: 503,
        message: "this server is handling as many files as it allows; try again shortly",
        retryAfter: "2",
      }),
    ).toBe("This server is handling as many files as it allows; try again shortly.");
    expect(
      uploadErrorText({ ok: false, status: 503, message: "this server has no object storage, so it cannot store a file" }),
    ).toBe("This server has no object storage, so it cannot store a file.");
    expect(uploadErrorText({ ok: false, status: 503, message: "" })).toBe("The server refused the upload (503).");
    expect(uploadErrorText({ ok: false, status: 413, message: "the file is larger than 4 bytes" })).toBe(
      "the file is larger than 4 bytes",
    );
  });

  it("says when and after how long an earlier run's file expired", () => {
    const text = expiredText({ run: "r1", number: 388, expiresAt: Date.now() - 2 * 86_400_000, retentionDays: 14 });
    expect(text).toBe("This file expired 2d ago, 14 days after Run #388 ended. Choose the file again to upload it.");
    expect(expiredText({ run: "0190f8a2000071fb" })).toBe("This file expired. Choose the file again to upload it.");
  });
});
