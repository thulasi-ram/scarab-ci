// Pure launch-parameter helpers. No I/O, no framework — just
// the form model, static client validation, request mapping, server-error
// mapping, and re-run reconciliation. Kept pure so the no-DOM vitest suite
// (params.test.ts) covers them. The `validate:` CEL predicate is DELIBERATELY
// not evaluated here: static constraints only (required / type / options), CEL
// is server-only.
import { formatDeclaredSize, formatSize } from "./format";
import { nameList } from "./snapshot-retention";

/** The closed parameter vocabulary — each maps to one bounded widget. A
 * `file` input is a file picker that uploads the file before the run starts
 * (components/FileParamField). */
export type ParamType = "string" | "boolean" | "number" | "choice" | "file";

/** A compiled launch-parameter spec, as served by the interface endpoint. The
 * generated schema types `inputs` as an opaque object (the pure crate can't
 * derive `ToSchema`), so this is the hand-authored mirror of
 * `scarab_pipeline::ParamSpec`. */
export type ParamSpec = {
  name: string;
  type: ParamType;
  required: boolean;
  default?: unknown;
  options?: string[];
  validate?: string;
  description?: string;
  /** For a `file` input: where the file lands in the Workspace. */
  path?: string;
  /** For a `file` input: the largest file it takes, in bytes. */
  max_size?: number;
  /** For a `string` input: what its value must be. */
  format?: "json";
  /** The value is a secret, which no answer of the server has: a `string` or
   * a `number` is a masked box (components/SecretInput), and a `file` is read
   * here and sent with the request, never uploaded
   * (components/SecretFileInput). */
  secret?: boolean;
};

/** The most bytes a secret input takes, as the server caps it. */
export const SECRET_MAX_BYTES = 32 * 1024;

/** A file a run was started with, as the run's `params` holds it: the
 * uploaded file's name, size and digest, and the run it was taken from when
 * reused. The name is what the uploader sent: show it as text only. */
export type PinnedFile = { filename: string; size: number; sha256: string; from_run?: string };

const SHA256 = /^[0-9a-f]{64}$/;

/** A run param read as a file, or null when it is not one. `size` may be a
 * number or its text, as `priorParamsAsWritten` gives every number. */
export function asPinnedFile(v: unknown): PinnedFile | null {
  if (!v || typeof v !== "object" || Array.isArray(v)) return null;
  const o = v as Record<string, unknown>;
  if (typeof o.filename !== "string" || typeof o.sha256 !== "string" || !SHA256.test(o.sha256)) return null;
  const size =
    typeof o.size === "number" ? o.size : typeof o.size === "string" && /^\d+$/.test(o.size) ? Number(o.size) : NaN;
  if (!Number.isSafeInteger(size) || size < 0) return null;
  const out: PinnedFile = { filename: o.filename, size, sha256: o.sha256 };
  if (typeof o.from_run === "string") out.from_run = o.from_run;
  return out;
}

/** A run param's value as text: a file as its name and size (and the run it
 * came from, when reused: by its number when `fromNumber` is known, else by
 * the first eight characters of its id), a string as it is, anything else as
 * JSON. */
export function paramValueText(v: unknown, fromNumber?: number): string {
  const file = asPinnedFile(v);
  if (file) {
    const what = `${file.filename} (${formatSize(file.size)})`;
    if (!file.from_run) return what;
    return `${what}, from Run ${fromNumber !== undefined ? `#${fromNumber}` : file.from_run.slice(0, 8)}`;
  }
  return typeof v === "string" ? v : JSON.stringify(v);
}

/** A file input of a run, as `GET /v1/runs/{id}` lists it in `file_params`:
 * the file, where it was placed, who uploaded it and when, and the run it was
 * reused from. `uploader`, `uploaded_at` and `from_run` are absent when not
 * known. The file name is what the uploader sent: show it as text only. */
export type RunFileParam = {
  name: string;
  filename: string;
  size: number;
  sha256: string;
  path: string;
  uploader?: string;
  uploaded_at?: number;
  from_run?: { id: string; number?: number };
};

/** A run's `file_params`, read by hand (the field is newer than some
 * servers). An entry that does not have the shape is left out, so one bad
 * entry never breaks the Run page. */
export function asRunFileParams(v: unknown): RunFileParam[] {
  if (!Array.isArray(v)) return [];
  const out: RunFileParam[] = [];
  for (const e of v) {
    if (!e || typeof e !== "object" || Array.isArray(e)) continue;
    const o = e as Record<string, unknown>;
    if (typeof o.name !== "string" || !o.name || typeof o.filename !== "string" || typeof o.path !== "string") continue;
    if (typeof o.sha256 !== "string" || !SHA256.test(o.sha256)) continue;
    if (typeof o.size !== "number" || !Number.isSafeInteger(o.size) || o.size < 0) continue;
    const f: RunFileParam = { name: o.name, filename: o.filename, size: o.size, sha256: o.sha256, path: o.path };
    if (typeof o.uploader === "string" && o.uploader) f.uploader = o.uploader;
    if (typeof o.uploaded_at === "number" && Number.isFinite(o.uploaded_at)) f.uploaded_at = o.uploaded_at;
    const from = o.from_run as Record<string, unknown> | null | undefined;
    if (from !== undefined && from !== null) {
      if (typeof from !== "object" || typeof from.id !== "string" || !from.id) continue;
      f.from_run = typeof from.number === "number" ? { id: from.id, number: from.number } : { id: from.id };
    }
    out.push(f);
  }
  return out;
}

/** A secret a run was started with, as `GET /v1/runs/{id}` lists it in
 * `secret_params`: what the server shows in place of the value, and whether
 * the value was deleted since. */
export type RunSecretParam = { name: string; shown: string; expired: boolean };

/** A run's `secret_params`, read by hand as `asRunFileParams` reads its
 * files. */
export function asRunSecretParams(v: unknown): RunSecretParam[] {
  if (!Array.isArray(v)) return [];
  return v.flatMap((e) => {
    const o = (e ?? {}) as Record<string, unknown>;
    if (typeof o.name !== "string" || !o.name || typeof o.shown !== "string") return [];
    return [{ name: o.name, shown: o.shown, expired: o.expired === true }];
  });
}

/** A step that gets a secret input's value (`secret_steps`): with the library
 * it comes from, or the plugin whose gate it is. */
export type SecretStep = { step: string; library?: string; plugin?: string };

/** What the form says under a secret input: which steps get the value. */
export function secretGoesTo(steps: readonly SecretStep[] | undefined): string {
  if (!steps || steps.length === 0) return "No step uses it.";
  const names = steps.map((s) => {
    const from = s.plugin ? `plugin ${s.plugin}` : s.library ? `library ${s.library}` : null;
    return from ? `${s.step} (${from})` : s.step;
  });
  return `Goes to ${steps.length === 1 ? "step" : "steps"} ${nameList(names)} only.`;
}

/** Why `text` is not valid JSON, with the place where it breaks when the
 * browser says, or null when it is. The browser's own message quotes the
 * value, so it is never shown. */
export function jsonProblem(text: string): string | null {
  try {
    JSON.parse(text);
    return null;
  } catch (e) {
    const said = e instanceof Error ? e.message : "";
    const line = said.match(/line (\d+) column (\d+)/);
    if (line) return `not valid JSON at line ${line[1]}, column ${line[2]}`;
    const at = said.match(/at position (\d+)/);
    if (!at) return "not valid JSON";
    const before = text.slice(0, Number(at[1])).split("\n");
    return `not valid JSON at line ${before.length}, column ${before[before.length - 1]!.length + 1}`;
  }
}

/** Whether the form can start a run: the pipeline declares `on: manual`. */
export function canRunForm(iface: { manual: boolean; inputs: ParamSpec[] } | null | undefined): boolean {
  return !!iface?.manual;
}

/** A file input's value in the form: nothing chosen yet, a file being
 * uploaded, an Upload the server holds, or the file of an earlier run to
 * reuse (`run` is that run's id; `expired` when its files have passed their
 * retention, so a new file must be chosen). */
export type FileValue =
  | { kind: "none" }
  | { kind: "uploading"; filename: string }
  | { kind: "uploaded"; id: string; filename: string; size: number; sha256: string }
  | { kind: "reuse"; run: string; runNumber?: number; file: RunFileParam; expired: boolean };

/** A secret file input's value in the form: the file, read in the browser. */
export type SecretFileValue = { kind: "secret"; filename: string; size: number; base64: string };

/** A single field's live value. Booleans are real bools (checkbox); a file
 * input holds a `FileValue`, or a `SecretFileValue` when it is secret and a
 * file is chosen; everything else is authored as a string in its widget and
 * coerced at request time. */
export type FieldValue = string | boolean | FileValue | SecretFileValue;

/** Whether a field value is a secret file. */
export function isSecretFile(v: unknown): v is SecretFileValue {
  return !!v && typeof v === "object" && (v as { kind?: unknown }).kind === "secret";
}

/** A file input whose file is uploaded and lands in the Workspace: the server
 * keeps a secret one apart. */
const isUploaded = (spec: ParamSpec) => spec.type === "file" && !spec.secret;

/** Whether a field value is a file input's value. */
export function isFileValue(v: unknown): v is FileValue {
  if (!v || typeof v !== "object") return false;
  const k = (v as { kind?: unknown }).kind;
  return k === "none" || k === "uploading" || k === "uploaded" || k === "reuse";
}

/** Where "New run with these inputs" takes its files from: the run whose
 * page it was opened on (never the run a file was first uploaded to, which
 * may expire first), that run's files, and whether its retention has passed.
 * `expiresAt` and `retentionDays` say when and after how long. */
export type PrefillFrom = {
  run: string;
  number?: number;
  files: RunFileParam[];
  expired: boolean;
  expiresAt?: number;
  retentionDays?: number;
};

/** A boolean as the server coerces one: a boolean, or the strings
 * `true`/`yes` and `false`/`no` in any case, around whitespace. Null for
 * anything else. A default written `"false"` is false, where `Boolean("false")`
 * is true. */
export function booleanOf(raw: unknown): boolean | null {
  if (typeof raw === "boolean") return raw;
  if (typeof raw !== "string") return null;
  const s = raw.trim().toLowerCase();
  if (s === "true" || s === "yes") return true;
  if (s === "false" || s === "no") return false;
  return null;
}

/** A number the server parses: an integer, else a decimal float, written in
 * decimal (no hex, no `Infinity`, no separators). */
const DECIMAL = /^[+-]?(\d+\.?\d*|\.\d+)([eE][+-]?\d+)?$/;

/** The initial value for one field: an optional param pre-fills its `default`
 * (an optional param must have a default); a required param starts empty. */
export function paramInitialValue(spec: ParamSpec): FieldValue {
  if (spec.secret) return "";
  if (spec.type === "file") return { kind: "none" };
  if (spec.type === "boolean") {
    return spec.required ? false : (booleanOf(spec.default) ?? false);
  }
  if (spec.required) return "";
  return spec.default === null || spec.default === undefined ? "" : String(spec.default);
}

/** Initial form state for a whole interface. */
export function initialValues(specs: ParamSpec[]): Record<string, FieldValue> {
  const out: Record<string, FieldValue> = {};
  for (const s of specs) out[s.name] = paramInitialValue(s);
  return out;
}

/** Static validation for one field — mirrors ONLY `required` / `type` /
 * `options`. Returns an error string, or null if statically OK.
 * Never evaluates `validate:` (server-only). */
export function validateField(spec: ParamSpec, value: FieldValue): string | null {
  if (spec.type === "boolean") return null; // a checkbox always has a value
  if (spec.secret && spec.type === "file") {
    if (!isSecretFile(value)) return "choose a file";
    if (value.size === 0) return "this file is empty";
    return value.size > SECRET_MAX_BYTES ? "larger than the 32 KiB a secret input takes" : null;
  }
  if (spec.type === "file") {
    const f = isFileValue(value) ? value : { kind: "none" as const };
    if (f.kind === "none") return "choose a file";
    if (f.kind === "uploading") return "wait for the upload to finish";
    if (f.kind === "reuse" && f.expired) return "this file has expired; choose the file again";
    // An earlier run's file can be larger than the input takes now.
    const size = f.kind === "reuse" ? f.file.size : f.kind === "uploaded" ? f.size : 0;
    if (spec.max_size !== undefined && size > spec.max_size) {
      return `this file is larger than the ${formatDeclaredSize(spec.max_size)} this input takes`;
    }
    return null;
  }
  const s = typeof value === "string" ? value : typeof value === "boolean" ? String(value) : "";
  // Spaces may be a secret, and are no other value.
  const empty = spec.secret ? s === "" : s.trim() === "";
  if (empty && spec.required) return "required";
  // An emptied string is sent empty, which is no JSON.
  if (spec.format === "json" && spec.type === "string") {
    const why = jsonProblem(s);
    if (why) return why;
  }
  if (empty) return null;
  if (spec.secret && new TextEncoder().encode(s).length > SECRET_MAX_BYTES) {
    return "longer than the 32 KiB a secret input takes";
  }
  if (spec.type === "number" && !DECIMAL.test(s.trim())) {
    return "must be a decimal number";
  }
  if (spec.type === "choice" && spec.options && !spec.options.includes(s)) {
    return "not one of the allowed options";
  }
  return null;
}

/** All field errors for the form (only fields that fail appear). Empty ⇒ the
 * form passes static validation and may be submitted. */
export function validateForm(
  specs: ParamSpec[],
  values: Record<string, FieldValue>,
): Record<string, string> {
  const errors: Record<string, string> = {};
  for (const s of specs) {
    const e = validateField(s, values[s.name] ?? paramInitialValue(s));
    if (e) errors[s.name] = e;
  }
  return errors;
}

/** Map the validated form to a dispatch `params` body: a boolean as a JSON
 * boolean, an uploaded file as `{upload: id}`, a reused file as
 * `{from_run, param}` (the input's own name), a secret as `{secret: text}`
 * and a secret file as `{secret_base64: bytes}`, everything else as the string typed. The server parses a number
 * from its string, so a large integer keeps its digits and `1.0` stays a
 * float. A string is sent even when empty: the server keeps `""` apart from
 * an absent input. An empty number or choice is omitted, so the server
 * applies the declared default (a required-empty field is blocked by
 * validation first). */
export function toRequestParams(
  specs: ParamSpec[],
  values: Record<string, FieldValue>,
): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  for (const spec of specs) {
    const v = values[spec.name];
    if (spec.secret) {
      if (isSecretFile(v)) out[spec.name] = { secret_base64: v.base64 };
      else if (typeof v === "string" && v !== "") out[spec.name] = { secret: v };
      continue;
    }
    if (spec.type === "file") {
      if (!isFileValue(v)) continue;
      if (v.kind === "uploaded") out[spec.name] = { upload: v.id };
      if (v.kind === "reuse") out[spec.name] = { from_run: v.run, param: spec.name };
      continue;
    }
    if (spec.type === "boolean") {
      out[spec.name] = booleanOf(v) ?? false;
      continue;
    }
    const s = typeof v === "string" ? v : typeof v === "boolean" ? String(v) : "";
    if (spec.type === "string") {
      out[spec.name] = s;
      continue;
    }
    if (s.trim() === "") continue;
    out[spec.name] = spec.type === "number" ? s.trim() : s;
  }
  return out;
}

/** The server's structured launch-parameter error, mapped to the form. The
 * dispatch 4xx body is plain text — an aggregate of `` `name`: message `` lines
 * (`resolve_params`). We attribute each line to its field; if nothing maps to a
 * known field, the whole message becomes a single form-level error. */
export function mapServerError(
  message: string,
  names: string[],
): { fieldErrors: Record<string, string>; formError: string | null } {
  const known = new Set(names);
  const fieldErrors: Record<string, string> = {};
  for (const rawLine of message.split("\n")) {
    const line = rawLine.replace(/^[\s-]+/, "").trim();
    if (!line) continue;
    // `name`: msg   or   `name` (default): msg
    const m = line.match(/^`([^`]+)`(?:\s*\([^)]*\))?\s*:\s*(.*)$/);
    if (m && known.has(m[1])) {
      fieldErrors[m[1]] = m[2] || line;
    }
  }
  const mapped = Object.keys(fieldErrors).length > 0;
  return { fieldErrors, formError: mapped ? null : message.trim() };
}

/** A run's launch params (the `params` of `GET /v1/runs/{id}`) read from the
 * answer's text, each number as the text the server wrote: `JSON.parse`
 * rounds `9007199254740993` to `9007199254740992` and turns `1.0` into `1`,
 * and a new run filled in with those would run with another number. A
 * browser whose `JSON.parse` does not give a reviver each value's source
 * text gives the parsed number, which `reconcilePrefill` carries as before. */
export function priorParamsAsWritten(runJson: string): Record<string, unknown> {
  const parsed: unknown = JSON.parse(runJson, (_key, value: unknown, context?: { source?: unknown }) =>
    typeof value === "number" && typeof context?.source === "string" ? context.source : value,
  );
  const params = (parsed as { params?: unknown } | null)?.params;
  return params && typeof params === "object" && !Array.isArray(params) ? (params as Record<string, unknown>) : {};
}

/** Reconcile a prior run's frozen params against the CURRENT interface for a
 * new run with the same inputs: pre-fill values that still pass the static
 * checks, drop prior params the interface no longer declares, and start a
 * param whose prior value no longer passes (an option since removed, a type
 * since changed) from its default instead. `dropped` and `reset` name those.
 *
 * A file input takes the file `from` holds for it (the run the form was
 * opened from), as a file to reuse; a file value the form already held (a
 * form read again) is kept. So is a secret typed into the form; a run never
 * has one to give, so the field starts empty. `notCarried` names file inputs the prior run had
 * that neither gives, so the UI can say what it did not carry over. */
export function reconcilePrefill(
  specs: ParamSpec[],
  prior: Record<string, unknown>,
  from?: PrefillFrom,
): { values: Record<string, FieldValue>; dropped: string[]; reset: string[]; notCarried: string[] } {
  const values: Record<string, FieldValue> = {};
  const reset: string[] = [];
  const notCarried: string[] = [];
  for (const spec of specs) {
    if (!Object.prototype.hasOwnProperty.call(prior, spec.name)) {
      values[spec.name] = paramInitialValue(spec);
      continue;
    }
    const raw = prior[spec.name];
    if (spec.secret) {
      const typed = (raw as { secret?: unknown } | null)?.secret;
      const file = spec.type === "file";
      values[spec.name] = file && isSecretFile(raw) ? raw : !file && typeof typed === "string" ? typed : "";
      continue;
    }
    if (spec.type === "file") {
      const file = from?.files.find((f) => f.name === spec.name);
      if (isFileValue(raw) && (raw.kind === "uploaded" || raw.kind === "reuse")) {
        values[spec.name] = raw;
      } else if (from && file && asPinnedFile(raw)) {
        values[spec.name] = { kind: "reuse", run: from.run, runNumber: from.number, file, expired: from.expired };
      } else {
        values[spec.name] = paramInitialValue(spec);
        notCarried.push(spec.name);
      }
      continue;
    }
    const carried: FieldValue | null =
      spec.type === "boolean"
        ? typeof raw === "boolean"
          ? raw
          : null
        : raw === null || raw === undefined || typeof raw === "object"
          ? null
          : String(raw);
    if (carried === null || validateField(spec, carried) !== null) {
      values[spec.name] = paramInitialValue(spec);
      reset.push(spec.name);
    } else {
      values[spec.name] = carried;
    }
  }
  const declared = new Set(specs.map((s) => s.name));
  const dropped = Object.keys(prior).filter((k) => !declared.has(k));
  return { values, dropped, reset, notCarried };
}

/** The inputs to read a form again with: the request params, with each file
 * input's or secret file input's chosen file kept as it is, so an uploaded or reused file is not
 * lost when the form is read at another commit. */
export function formValuesToKeep(
  specs: ParamSpec[],
  values: Record<string, FieldValue>,
): Record<string, unknown> {
  const out = toRequestParams(specs, values);
  for (const spec of specs) {
    const v = values[spec.name];
    if (spec.type === "file" && isFileValue(v) && (v.kind === "uploaded" || v.kind === "reuse")) out[spec.name] = v;
    if (isSecretFile(v)) out[spec.name] = v;
  }
  return out;
}

/** `values` without the secrets typed into it, and their names: a secret was
 * typed for the steps one file sends it to, so a form for another pipeline or
 * another branch does not start with it. */
export function withoutSecrets(values: Record<string, unknown>): {
  values: Record<string, unknown>;
  secrets: string[];
} {
  const isSecret = (v: unknown) =>
    isSecretFile(v) || (typeof v === "object" && v !== null && ("secret" in v || "secret_base64" in v));
  const all = Object.entries(values);
  return {
    values: Object.fromEntries(all.filter(([, v]) => !isSecret(v))),
    secrets: all.filter(([, v]) => isSecret(v)).map(([name]) => name),
  };
}

/** What the Run dialog's footer says while a file input holds the run back:
 * the file still uploading, else the file inputs with no file. Null when
 * every file input has one. */
export function fileFooterNote(
  specs: ParamSpec[],
  values: Record<string, FieldValue>,
): { kind: "waiting"; filename: string } | { kind: "upload"; names: string[] } | null {
  const files = specs.filter(isUploaded);
  for (const s of files) {
    const v = values[s.name];
    if (isFileValue(v) && v.kind === "uploading") return { kind: "waiting", filename: v.filename };
  }
  const missing = files
    .filter((s) => {
      const v = values[s.name];
      return !isFileValue(v) || v.kind === "none" || (v.kind === "reuse" && v.expired);
    })
    .map((s) => s.name);
  return missing.length > 0 ? { kind: "upload", names: missing } : null;
}
