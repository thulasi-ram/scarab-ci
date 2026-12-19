// The upload field of a file input in the Run dialog, without the DOM: its
// state, what each button does to it, and its text. The component
// (components/FileParamField) draws it; the no-DOM vitest suite drives it.
//
// Picking a file opens a confirm card with the download warning, and nothing
// is sent until Upload is pressed. Cancel stops an upload and goes back to
// the Choose file button; a failed upload keeps the card, and Try again sends
// the file again from its first byte. Replace sets an uploaded or reused file
// aside, and Keep puts it back.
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
  /** The uploaded or reused file Replace set aside; Keep puts it back. */
  kept: FileValue | null;
};

/** The field for a value the form already holds. */
export function initialState(value: FileValue): FieldState {
  return { value, picked: null, uploading: false, sent: 0, error: null, stopped: false, kept: null };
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

/** Sends a file; the component passes `uploadFile` bound to the repository. */
export type Uploader = (
  file: Blob,
  opts: { filename: string; onProgress: (sent: number) => void; signal: AbortSignal },
) => Promise<UploadOutcome>;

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
      patch({ uploading: true, sent: 0, error: null, stopped: false, value: { kind: "uploading", filename: picked.name } });
      const out = await o.upload(blob, {
        filename: picked.name,
        onProgress: (sent) => {
          if (running === mine) patch({ sent });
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
      patch({ uploading: false, value: { kind: "none" }, error: uploadErrorText(out), stopped: !!out.network });
    },
    /** Cancel: stop the upload, close the card, back to Choose file. */
    cancel() {
      stop();
      blob = null;
      patch({ picked: null, uploading: false, sent: 0, error: null, stopped: false, value: { kind: "none" } });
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

/** Why an upload failed, as the card says it. */
export function uploadErrorText(out: Extract<UploadOutcome, { ok: false }>): string {
  if (out.network) return "The connection to the server was lost. Try again starts the upload from the beginning.";
  if (out.status === 429) return "The server is taking too many uploads at once. Try again in a minute.";
  if (out.status === 503) return "The server can't take uploads right now (503 Service Unavailable).";
  return out.message || `The upload failed (${out.status}).`;
}

/** The confirm card's heading. */
export function cardTitle(s: FieldState, maxSize: number): string {
  if (tooLarge(s, maxSize)) return "This file is too large";
  if (s.error) return s.stopped ? "Upload stopped" : "Upload refused";
  if (s.uploading) return `Uploading ${s.picked?.name ?? ""}`;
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
