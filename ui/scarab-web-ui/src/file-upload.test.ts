// A file input's upload field (file-upload.ts), driven without the DOM: the
// buttons of the confirm card and the folded line, over a fake upload (the
// server is the external).
import { describe, expect, it } from "vitest";
import { cardTitle, expiredText, fileField, initialState, stageOf, uploadErrorText, type FieldState } from "./file-upload";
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

describe("the field's text", () => {
  it("says why an upload was refused", () => {
    expect(uploadErrorText({ ok: false, status: 429, message: "slow down" })).toBe(
      "The server is taking too many uploads at once. Try again in a minute.",
    );
    expect(uploadErrorText({ ok: false, status: 503, message: "" })).toBe(
      "The server can't take uploads right now (503 Service Unavailable).",
    );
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
