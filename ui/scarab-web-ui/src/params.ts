// Pure launch-parameter helpers. No I/O, no framework — just
// the form model, static client validation, request mapping, server-error
// mapping, and re-run reconciliation. Kept pure so the no-DOM vitest suite
// (params.test.ts) covers them. The `validate:` CEL predicate is DELIBERATELY
// not evaluated here: static constraints only (required / type / options), CEL
// is server-only.
import { formatSize } from "./format";

/** The closed parameter vocabulary — each maps to one bounded widget. A
 * `file` input has no widget yet: the browser cannot start a run that has
 * one. */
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
};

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
 * came from, when reused), a string as it is, anything else as JSON. */
export function paramValueText(v: unknown): string {
  const file = asPinnedFile(v);
  if (file) {
    const what = `${file.filename} (${formatSize(file.size)})`;
    return file.from_run ? `${what}, from Run ${file.from_run.slice(0, 8)}` : what;
  }
  return typeof v === "string" ? v : JSON.stringify(v);
}

/** Whether the form can start a run: the pipeline declares `on: manual`, and
 * it has no file input, which the browser cannot supply yet. */
export function canRunForm(iface: { manual: boolean; inputs: ParamSpec[] } | null | undefined): boolean {
  return !!iface?.manual && !iface.inputs.some((s) => s.type === "file");
}

/** A single field's live value. Booleans are real bools (checkbox); everything
 * else is authored as a string in its widget and coerced at request time. */
export type FieldValue = string | boolean;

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
  if (spec.type === "file") return null; // no value in the form; the form cannot run (canRunForm)
  const s = typeof value === "string" ? value : String(value ?? "");
  const empty = s.trim() === "";
  if (empty) return spec.required ? "required" : null;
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
 * boolean, everything else as the string typed. The server parses a number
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
    if (spec.type === "file") continue; // no value the form can send
    const v = values[spec.name];
    if (spec.type === "boolean") {
      out[spec.name] = booleanOf(v) ?? false;
      continue;
    }
    const s = typeof v === "string" ? v : String(v ?? "");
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
 * since changed) from its default instead. `dropped` and `reset` name those,
 * and `notCarried` names file inputs the prior run had, which a new run does
 * not take over, so the UI can say what it did not carry over. */
export function reconcilePrefill(
  specs: ParamSpec[],
  prior: Record<string, unknown>,
): { values: Record<string, FieldValue>; dropped: string[]; reset: string[]; notCarried: string[] } {
  const values: Record<string, FieldValue> = {};
  const reset: string[] = [];
  const notCarried: string[] = [];
  for (const spec of specs) {
    if (!Object.prototype.hasOwnProperty.call(prior, spec.name)) {
      values[spec.name] = paramInitialValue(spec);
      continue;
    }
    if (spec.type === "file") {
      values[spec.name] = paramInitialValue(spec);
      notCarried.push(spec.name);
      continue;
    }
    const raw = prior[spec.name];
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
