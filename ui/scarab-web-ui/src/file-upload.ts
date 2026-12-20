// The upload field of a file input in the Run dialog, without the DOM: its
// state, what each button does to it, and its text. The component
// (components/FileParamField) draws it; the no-DOM vitest suite drives it.
//
// Picking a file opens a confirm card with the download warning, and nothing
// is sent until Upload is pressed. Cancel stops an upload and goes back to
// the Choose file button; a failed upload keeps the card, and Try again sends
// the file again from its first byte. Replace sets an uploaded or reused file
// aside, and Keep puts it back.
//
// The dialog sends its files one at a time (`uploadQueue`): the server takes
// one upload per person at once. A file whose Upload was pressed while
// another is sending waits its turn, and a busy answer that names a wait
// (`Retry-After`) is sent again after it, as the CLI does.
import { formatDeclaredSize } from "./format";
import { relTime } from "./fmt";
import type { FileValue, PrefillFrom } from "./params";
import type { UploadOutcome } from "./api/runs";

/** The file the person picked, as the browser describes it. */
export type Picked = { name: string; size: number; modified?: number };

/** One file input's field. `value` is what the form sends. */
export type FieldState = {
  value: FileValue;
  /** The file in the confirm card, until it is uploaded or the card closes. */
  picked: Picked | null;
  uploading: boolean;
  /** Bytes of `picked` sent so far. */
  sent: number;
  /** Why the last upload failed; cleared when Try again starts. */
  error: string | null;
  /** The last upload stopped because the connection was lost. */
  stopped: boolean;
  /** While `uploading`: sending, waiting for the dialog's other uploads, or
   * waiting the seconds a busy server asked for (`wait`). */
  phase: UploadPhase;
  wait: number;
  /** The uploaded or reused file Replace set aside; Keep puts it back. */
  kept: FileValue | null;
};

/** The field for a value the form already holds. */
export function initialState(value: FileValue): FieldState {
  return {
    value,
    picked: null,
    uploading: false,
    sent: 0,
    error: null,
    stopped: false,
    phase: "sending",
    wait: 0,
    kept: null,
  };
}

/** What the field shows: the Choose file button, the confirm card (before
 * or during the upload), or the folded line of an uploaded, reused or
 * expired file. */
export type Stage = "idle" | "confirm" | "uploading" | "uploaded" | "reuse" | "expired";

export function stageOf(s: FieldState): Stage {
  if (s.picked) return s.uploading ? "uploading" : "confirm";
  if (s.value.kind === "uploaded") return "uploaded";
  if (s.value.kind === "reuse") return s.value.expired ? "expired" : "reuse";
  return "idle";
}

/** The picked file is larger than the input takes. */
export function tooLarge(s: FieldState, maxSize: number): boolean {
  return !!s.picked && s.picked.size > maxSize;
}

/** Where a running upload is: sending, queued behind the dialog's other
 * uploads, or waiting the seconds a busy server asked for. */
export type UploadPhase = "sending" | "queued" | "waiting";

/** Sends a file; the component passes the dialog's `uploadQueue`. `onPhase`
 * reports a wait (with its seconds) and each send. */
export type Uploader = (
  file: Blob,
  opts: {
    filename: string;
    onProgress: (sent: number) => void;
    onPhase?: (phase: UploadPhase, seconds?: number) => void;
    signal: AbortSignal;
  },
) => Promise<UploadOutcome>;

/** One try of an upload: `uploadFile` bound to the repository. */
export type Send = (
  file: Blob,
  opts: { filename: string; maxSize?: number; onProgress: (sent: number) => void; signal: AbortSignal },
) => Promise<UploadOutcome>;

/** The most tries of one upload a busy server's `Retry-After` is followed
 * for, and the most waiting between them in all (ms): the CLI's limits. */
const MAX_ATTEMPTS = 5;
const MAX_WAIT_MS = 30_000;

/** How long (ms) to wait before sending again, after the server answered
 * `status` with `retryAfter` (the header) to try number `attempt` (from 1),
 * after `waited` ms so far; null when not to send again. Only a 429 or a
 * 503 that names a wait in seconds is sent again: the server names one when
 * it is busy with other files, not when the person holds too many Uploads.
 * The wait is clamped to 1 to 10 s. */
export function retryWait(status: number, retryAfter: string | undefined, attempt: number, waited: number): number | null {
  if (status !== 429 && status !== 503) return null;
  const raw = retryAfter?.trim();
  if (!raw || !/^\d+$/.test(raw)) return null;
  const wait = Math.min(10, Math.max(1, Number(raw))) * 1000;
  if (attempt >= MAX_ATTEMPTS || waited + wait > MAX_WAIT_MS) return null;
  return wait;
}

/** A wait that ends early when `signal` aborts. */
function pause(ms: number, signal: AbortSignal): Promise<void> {
  return new Promise((done) => {
    if (signal.aborted) return done();
    const t = setTimeout(finish, ms);
    function finish() {
      clearTimeout(t);
      signal.removeEventListener("abort", finish);
      done();
    }
    signal.addEventListener("abort", finish);
  });
}

const ABORTED: UploadOutcome = { ok: false, status: 0, message: "", aborted: true };

/** The Run dialog's uploads, sent one at a time in the order Upload was
 * pressed, across all its file inputs; each is sent again after the wait a
 * busy server names (`retryWait`). An upload aborted before its turn is
 * never sent. `sleep` is for tests. */
export function uploadQueue(
  send: Send,
  sleep: (ms: number, signal: AbortSignal) => Promise<void> = pause,
): (file: Blob, opts: Parameters<Uploader>[1] & { maxSize?: number }) => Promise<UploadOutcome> {
  let tail: Promise<unknown> = Promise.resolve();
  let pending = 0;
  return (file, o) => {
    if (pending > 0) o.onPhase?.("queued");
    pending += 1;
    const run = async (): Promise<UploadOutcome> => {
      let waited = 0;
      for (let attempt = 1; ; attempt++) {
        if (o.signal.aborted) return ABORTED;
        o.onPhase?.("sending");
        const out = await send(file, o);
        if (out.ok || o.signal.aborted) return out;
        const wait = retryWait(out.status, out.retryAfter, attempt, waited);
        if (wait === null) return out;
        o.onPhase?.("waiting", wait / 1000);
        await sleep(wait, o.signal);
        waited += wait;
      }
    };
    const job = tail.then(run).finally(() => {
      pending -= 1;
    });
    tail = job.catch(() => undefined);
    return job;
  };
}

/** The buttons of one field, over its state (`get`/`set`). The picked file's
 * bytes and the running upload stay in here, out of the state. */
export function fileField(o: {
  maxSize: number;
  upload: Uploader;
  get: () => FieldState;
  set: (s: FieldState) => void;
}) {
  let blob: Blob | null = null;
  let running: AbortController | null = null;
  const patch = (p: Partial<FieldState>) => o.set({ ...o.get(), ...p });
  const stop = () => {
    running?.abort();
    running = null;
  };
  return {
    /** A file was picked (Choose file, Choose another): the confirm card. */
    pick(file: Blob, picked: Picked) {
      stop();
      blob = file;
      patch({ picked, uploading: false, sent: 0, error: null, stopped: false, value: { kind: "none" } });
    },
    /** Upload, or Try again: send the picked file from its first byte. */
    async upload() {
      const s = o.get();
      if (!s.picked || !blob || s.uploading || tooLarge(s, o.maxSize)) return;
      const mine = new AbortController();
      running = mine;
      const picked = s.picked;
      patch({
        uploading: true,
        sent: 0,
        error: null,
        stopped: false,
        phase: "sending",
        wait: 0,
        value: { kind: "uploading", filename: picked.name },
      });
      const out = await o.upload(blob, {
        filename: picked.name,
        onProgress: (sent) => {
          if (running === mine) patch({ sent });
        },
        onPhase: (phase, seconds) => {
          if (running === mine) patch({ phase, wait: seconds ?? 0, sent: 0 });
        },
        signal: mine.signal,
      });
      // Cancelled, or another file was picked meanwhile.
      if (running !== mine) return;
      running = null;
      if (out.ok) {
        blob = null;
        const u = out.upload;
        patch({
          picked: null,
          uploading: false,
          error: null,
          stopped: false,
          kept: null,
          value: { kind: "uploaded", id: u.id, filename: u.filename, size: u.size, sha256: u.sha256 },
        });
        return;
      }
      patch({
        uploading: false,
        phase: "sending",
        value: { kind: "none" },
        error: uploadErrorText(out),
        stopped: !!out.network,
      });
    },
    /** Cancel: stop the upload, close the card, back to Choose file. */
    cancel() {
      stop();
      blob = null;
      patch({ picked: null, uploading: false, sent: 0, error: null, stopped: false, value: { kind: "none" } });
    },
    /** The dialog closed: stop the upload, or drop it from the queue, and
     * leave the state alone. */
    dispose() {
      stop();
      blob = null;
    },
    /** Replace: set the uploaded or reused file aside for another one. */
    replace() {
      const v = o.get().value;
      if (v.kind === "uploaded" || (v.kind === "reuse" && !v.expired)) patch({ kept: v, value: { kind: "none" } });
    },
    /** Keep: put back the file Replace set aside. */
    keep() {
      const s = o.get();
      if (!s.kept) return;
      stop();
      blob = null;
      patch({ value: s.kept, kept: null, picked: null, uploading: false, error: null, stopped: false, sent: 0 });
    },
  };
}

/** Why an upload failed, as the card says it. A 429 or a 503 has several
 * causes (another upload in progress, too many files held, no object
 * storage, a full server), so the server's text is shown; "try again" only
 * when the answer named a wait (`Retry-After`). */
export function uploadErrorText(out: Extract<UploadOutcome, { ok: false }>): string {
  if (out.network) return "The connection to the server was lost. Try again starts the upload from the beginning.";
  const said = sentence(out.message);
  if (out.status === 429 || out.status === 503) {
    const why = said || `The server refused the upload (${out.status}).`;
    // The server's own text may say it already.
    if (out.retryAfter === undefined || /try again/i.test(why)) return why;
    const secs = out.retryAfter.trim();
    return /^\d+$/.test(secs)
      ? `${why} Try again in ${secs} second${secs === "1" ? "" : "s"}.`
      : `${why} Try again later.`;
  }
  return out.message || `The upload failed (${out.status}).`;
}

/** The server's text as a sentence: a capital first letter, a full stop. */
function sentence(text: string): string {
  const t = text.trim();
  if (!t) return "";
  const s = t[0]!.toUpperCase() + t.slice(1);
  return /[.!?]$/.test(s) ? s : `${s}.`;
}

/** The line in the card while an upload waits: for the dialog's other
 * uploads, or for the wait a busy server asked for. Null while sending. */
export function waitText(s: FieldState): string | null {
  if (!s.uploading) return null;
  if (s.phase === "queued") return "Starts when the other upload ends.";
  if (s.phase === "waiting") {
    return `The server is busy with another file of yours. Sending again in ${s.wait} second${s.wait === 1 ? "" : "s"}.`;
  }
  return null;
}

/** The Upload button's label while it runs. */
export function busyLabel(s: FieldState, pct: number): string {
  if (s.phase === "queued") return "Queued";
  if (s.phase === "waiting") return "Waiting…";
  return `Uploading… ${pct}%`;
}

/** The confirm card's heading. */
export function cardTitle(s: FieldState, maxSize: number): string {
  if (tooLarge(s, maxSize)) return "This file is too large";
  if (s.error) return s.stopped ? "Upload stopped" : "Upload refused";
  if (s.uploading) return s.phase === "sending" ? `Uploading ${s.picked?.name ?? ""}` : `Waiting to upload ${s.picked?.name ?? ""}`;
  return "Upload this file?";
}

/** The line under a too-large file. */
export function tooLargeText(maxSize: number): string {
  return `This input takes files up to ${formatDeclaredSize(maxSize)}.`;
}

/** How a run is named: `Run #412`, or by its id's first eight characters
 * when it has no number. */
export function runLabel(run: string, number?: number): string {
  return number !== undefined ? `Run #${number}` : `Run ${run.slice(0, 8)}`;
}

/** The note under an expired file from an earlier run. */
export function expiredText(from: Pick<PrefillFrom, "run" | "number" | "expiresAt" | "retentionDays">): string {
  const when = from.expiresAt !== undefined ? ` ${relTime(from.expiresAt)}` : "";
  const after =
    from.retentionDays !== undefined
      ? `, ${from.retentionDays} day${from.retentionDays === 1 ? "" : "s"} after ${runLabel(from.run, from.number)} ended`
      : "";
  return `This file expired${when}${after}. Choose the file again to upload it.`;
}
