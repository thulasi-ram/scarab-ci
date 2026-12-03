// A Policy as YAML text, as the editor and the Policies list reason about
// it. Pure: no DOM, no fetch.
//
// - Whether a draft changes the saved Policy, so Save is off until it does.
//   The server decides "unchanged" by the same rules (see `sameStoredText`).
// - The YAML a draft is shown and copied as: the text it came from while
//   the draft is still what that text says, so its comments stay.
// - Whether YAML may hold comments a form save would drop.
// - Every org Policy as one file, for Export YAML, and a file cut into its
//   documents the way the server cuts it.
// - What Import does with each document of a planned file.
import type { PolicyBody } from "./policies";
import { diagnosticText, policyBodyOf, policyFormOf, policyYaml, type Diagnostic, type PolicyForm } from "./policy-editor";

/** `v` as JSON with every object's keys sorted, so two bodies compare
 *  whatever order their keys came in. */
export function canonicalJson(v: unknown): string {
  if (Array.isArray(v)) return `[${v.map(canonicalJson).join(",")}]`;
  if (v && typeof v === "object") {
    const entries = Object.entries(v as Record<string, unknown>)
      .filter(([, x]) => x !== undefined)
      .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0));
    return `{${entries.map(([k, x]) => `${JSON.stringify(k)}:${canonicalJson(x)}`).join(",")}}`;
  }
  return JSON.stringify(v ?? null);
}

export const sameBody = (a: unknown, b: unknown) => canonicalJson(a) === canonicalJson(b);

/** Whether the form saves the same body as `stored`: both are read through
 *  the form, so a key the server writes and the form leaves out (an empty
 *  `match` list) is no change. */
export const formUnchanged = (form: PolicyForm, stored: PolicyBody) =>
  sameBody(policyBodyOf(form), policyBodyOf(policyFormOf(stored)));

/** `text` as the server compares it: CRLF line ends read as LF, and
 *  trailing newlines left out. */
export const normalizedText = (text: string) => text.replace(/\r\n/g, "\n").replace(/\n+$/, "");

/** Whether two YAML texts are the same text, whatever their line ends and
 *  trailing newlines. */
export const sameText = (a: string, b: string) => normalizedText(a) === normalizedText(b);

/** Whether `yaml` may hold a comment: it has a `#` anywhere. A `#` inside a
 *  quoted value counts too, which costs at most one extra save or note. */
export const hasYamlComments = (yaml: string | null | undefined) => !!yaml && yaml.includes("#");

/** Whether a document of an imported file adds nothing to the live Policy
 *  of the same body, as the server's import plan decides it. For one saved
 *  from YAML (`stored` set), the document is its stored text as a file
 *  gives it back (cut by `splitDocuments`, which drops a `---` line of its
 *  own), line ends and trailing newlines aside. For one saved as JSON
 *  (`stored` null), the document holds no `#`: any `#` may start a comment,
 *  which only a save keeps. */
export function sameStoredText(stored: string | null | undefined, doc: string): boolean {
  if (stored == null) return !hasYamlComments(doc);
  const read = splitDocuments(stored);
  return sameText(read.length === 1 ? read[0]!.text : stored, doc);
}

/** Whether saving `text` from the YAML view changes nothing. `parsed` is
 *  the body the server's check read from `text`, `null` before it has. A
 *  Policy saved from YAML is unchanged while the text is its stored text
 *  (line ends and trailing newlines aside). One saved as JSON is unchanged
 *  while the text is the one the YAML view renders for it, or reads as the
 *  same Policy and holds no `#`: a comment added to it can be saved. */
export function yamlUnchanged(
  text: string,
  parsed: PolicyBody | null,
  stored: { policy: PolicyBody; yaml?: string | null },
): boolean {
  if (stored.yaml != null) return sameText(text, stored.yaml) && (parsed === null || formUnchanged(policyFormOf(parsed), stored.policy));
  if (text === policyYaml(policyBodyOf(policyFormOf(stored.policy)))) return true;
  return parsed !== null && !parsed.setting && formUnchanged(policyFormOf(parsed), stored.policy) && !hasYamlComments(text);
}

/** Whether a server answer is its refusal of a save that changes nothing. */
export const isNothingChanged = (message: string) => message.startsWith("nothing changed");

/** What the page says when Save would change nothing. */
export const NOTHING_TO_SAVE = "Nothing to save: this is the saved version.";

/** YAML text and the body it parsed to. */
export type YamlSource = { text: string; body: PolicyBody };

/** The YAML for the form's draft: `source`'s text while the draft is still
 *  the body that text parsed to, so its comments and layout stay; else the
 *  draft rendered by `policyYaml`. */
export function draftYaml(form: PolicyForm, source: YamlSource | null): string {
  if (source && formUnchanged(form, source.body)) return source.text;
  return policyYaml(policyBodyOf(form));
}

/** A finding with the path it is at, for the YAML view, which has no field
 *  to show it under. */
export const diagnosticWithPath = (d: Diagnostic) => (d.at ? `${d.at}: ${diagnosticText(d)}` : diagnosticText(d));

/** For each line of a YAML text, whether it starts at the top level: not
 *  inside a quoted scalar or a flow collection carried over from a line
 *  before, nor a line of a block scalar (`|`, `>`). A reading of the text,
 *  not a parse: it is what `withMode` needs to tell the Policy's own
 *  `mode:` key from a line of text that looks like one. */
function topLevelLines(lines: readonly string[]): boolean[] {
  let quote: '"' | "'" | null = null;
  let flow = 0;
  // A block scalar's lines are indented deeper than this column.
  let block: number | null = null;
  return lines.map((raw) => {
    const line = raw.endsWith("\r") ? raw.slice(0, -1) : raw;
    const indent = line.length - line.trimStart().length;
    if (block !== null) {
      if (line.trim() === "" || indent > block) return false;
      block = null;
    }
    const top = quote === null && flow === 0;
    // Whether the next character starts a node, where a quote opens a
    // quoted scalar and `|` or `>` a block scalar.
    let atStart = true;
    // The column of the innermost key or sequence entry on this line.
    let parent = indent;
    for (let i = 0; i < line.length; i++) {
      const c = line[i]!;
      if (quote === '"') {
        if (c === "\\") i++;
        else if (c === '"') [quote, atStart] = [null, false];
        continue;
      }
      if (quote === "'") {
        if (c === "'" && line[i + 1] === "'") i++;
        else if (c === "'") [quote, atStart] = [null, false];
        continue;
      }
      if (c === " " || c === "\t") continue;
      if (c === "#" && (i === 0 || /\s/.test(line[i - 1]!))) break;
      const spaceAfter = i + 1 >= line.length || /\s/.test(line[i + 1]!);
      if (atStart && (c === '"' || c === "'")) {
        quote = c;
      } else if ((atStart || flow > 0) && (c === "[" || c === "{")) {
        flow++;
        atStart = true;
      } else if (flow > 0 && (c === "]" || c === "}")) {
        flow--;
        atStart = false;
      } else if (flow > 0 && (c === "," || c === ":")) {
        atStart = true;
      } else if (c === "-" && atStart && spaceAfter) {
        parent = i;
      } else if ((c === ":" || c === "?") && spaceAfter) {
        atStart = true;
      } else if (atStart && flow === 0 && (c === "|" || c === ">") && /^[0-9+-]*\s*(#.*)?$/.test(line.slice(i + 1))) {
        block = parent;
        break;
      } else {
        if (atStart && flow === 0) parent = i;
        atStart = false;
      }
    }
    return top;
  });
}

/** `yaml` with its top-level `mode:` set to `mode`, the rest of the text
 *  (comments included) as it was; `null` when the text has no single
 *  top-level `mode: <value>` line to change. A line inside a quoted or
 *  block scalar is text, not the key, and a key written quoted is left
 *  alone (`null`). The caller checks the saved Policy's mode: this reads
 *  the text, the server parses it. */
export function withMode(yaml: string, mode: "audit" | "enforce"): string | null {
  const lines = yaml.split("\n");
  const top = topLevelLines(lines);
  const at = lines.flatMap((l, i) => (top[i] && /^(?:mode|"mode"|'mode')\s*:/.test(l) ? [i] : []));
  if (at.length !== 1) return null;
  const line = lines[at[0]!]!;
  const m = /^mode\s*:\s*(?:"[^"]*"|'[^']*'|[^\s#]+)(\s+#.*?)?\s*$/.exec(line);
  if (!m) return null;
  // A CRLF file keeps its line end.
  lines[at[0]!] = `mode: ${mode}${m[1] ?? ""}${line.endsWith("\r") ? "\r" : ""}`;
  return lines.join("\n");
}

/** Every Policy as one YAML file, by name: each the YAML it was saved from
 *  when there is one, as a file gives it back (`splitDocuments`: a `---`
 *  line of its own is dropped, and a comment above one stays with the
 *  Policy), else its body rendered (with its `mode`, which a reader would
 *  otherwise take as enforce). Each document ends with a newline, and a
 *  `---` line separates them. */
export function exportYaml(
  policies: readonly { name: string; policy: PolicyBody; yaml?: string | null }[],
): string {
  return [...policies]
    .sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0))
    .map((p) => {
      const read = p.yaml == null ? [] : splitDocuments(p.yaml);
      const text =
        read.length === 1
          ? read[0]!.text
          : (p.yaml ?? policyYaml({ ...p.policy, mode: p.policy.mode ?? "enforce" }));
      return text.endsWith("\n") ? text : `${text}\n`;
    })
    .join("---\n");
}

/** One document of a file, as `splitDocuments` cuts it. */
export type YamlDocument = {
  /** 1-based line of the file where the document's text starts. */
  line: number;
  /** The document's own lines, comments included, without the `---`
   *  lines around it. */
  text: string;
};

/** `text` without one byte order mark at its start. */
const withoutBom = (text: string) => text.replace(/^\uFEFF/, "");

/** What follows `---` on a line that starts a document, without the blanks
 *  between and one byte order mark; `null` for any other line. Blanks are
 *  spaces and tabs only, as in YAML and as the server reads them: other
 *  white space (U+00A0, U+FEFF) is text. */
function documentStart(line: string): string | null {
  if (!line.startsWith("---")) return null;
  const rest = line.slice(3);
  return rest === "" || /^[ \t\r\n]/.test(rest) ? withoutBom(rest.replace(/^[ \t]+/, "")) : null;
}

/** A line end or nothing, after blanks. */
const isBlank = (rest: string) =>
  rest.replace(/^[ \t]+|[ \t]+$/g, "").replace(/\n+$/, "").replace(/\r+$/, "") === "";

/** A document of only blank lines and comments. */
const isEmptyDocument = (text: string) =>
  text.split("\n").every((l) => {
    const t = l.replace(/\r$/, "").replace(/^[ \t]+/, "");
    return t === "" || t.startsWith("#");
  });

/** A file cut into its documents, as the server's import plan cuts it: at
 *  each line that starts at column 0 with `---` followed by nothing, a
 *  space, a tab or a line end. The `---` belongs to no document; anything
 *  after it on its line (`--- # web`, `--- {name: a}`) starts the next one.
 *  Text before the first `---` that holds only comments and blank lines
 *  belongs to the first document; any other document that holds only those
 *  is left out. One byte order mark where a document starts (the file's
 *  start, or the first line after a `---`) is dropped, as a save drops it.
 *  The mock server plans with it. */
export function splitDocuments(file: string): YamlDocument[] {
  const segments: YamlDocument[] = [];
  let current: YamlDocument = { line: 1, text: "" };
  // Each line with its newline, as Rust's `split_inclusive('\n')` gives it.
  (file.match(/[^\n]*\n|[^\n]+$/g) ?? []).forEach((line, i) => {
    const rest = documentStart(line);
    if (rest === null) {
      // The first line of a document: one byte order mark dropped.
      current.text += current.text === "" ? withoutBom(line) : line;
      return;
    }
    segments.push(current);
    current = isBlank(rest) ? { line: i + 2, text: "" } : { line: i + 1, text: rest };
  });
  segments.push(current);

  const out: YamlDocument[] = [];
  let head: YamlDocument | null = null;
  segments.forEach((doc, n) => {
    if (isEmptyDocument(doc.text)) {
      if (n === 0 && doc.text !== "") head = doc;
      return;
    }
    if (head) {
      out.push({ line: head.line, text: head.text + doc.text });
      head = null;
    } else {
      out.push(doc);
    }
  });
  return out;
}

/** The live Policy a planned document has the name of, as the plan
 *  describes it. */
export type ImportExisting = {
  id: string;
  version: number;
  mode: string;
  /** `rules`, or the name of the live Policy's typed setting. */
  kind: string;
  /** The live list's entries, when it is a typed setting. */
  entries?: string[] | null;
};

/** What a change to a list does to its entries. */
export type ListChange = { added: string[]; removed: string[] };

/** What Import does with one document of the plan. */
export type ImportAction =
  /** No live Policy has its name: add it from its YAML. */
  | { kind: "create" }
  /** It changes an audit-mode Policy (`enforced` false), or an enforced
   *  list into the same kind of list (`enforced`, with what it adds and
   *  removes): save its YAML over it. */
  | { kind: "update"; id: string; version: number; enforced: false }
  | { kind: "update"; id: string; version: number; enforced: true; change: ListChange }
  /** It changes an enforced Policy any other way: CEL rules, or a list
   *  into rules or into another kind of list. It is not applied, and opens
   *  in that Policy's editor. */
  | { kind: "open"; id: string }
  /** The live Policy is the same, text included. */
  | { kind: "skip" }
  /** It cannot be saved as it is. */
  | { kind: "error" };

/** What a planned document is: `rules`, or the name of its typed setting. */
export function documentKind(row: { policy?: unknown }): string {
  const setting = (row.policy as { setting?: Record<string, unknown> } | null | undefined)?.setting;
  return (setting && Object.keys(setting)[0]) ?? "rules";
}

/** A list document's entries: its `sources`, or its `installations`. */
function documentEntries(row: { policy?: unknown }): string[] {
  const setting = (row.policy as { setting?: Record<string, Record<string, unknown>> } | null | undefined)?.setting;
  const list = setting ? Object.values(setting)[0] : undefined;
  const entries = list?.sources ?? list?.installations;
  return Array.isArray(entries) ? entries.filter((e): e is string => typeof e === "string") : [];
}

/** Whether a planned document is a library or plugin list, which has a form
 *  of its own and no editor on the Policy's page. */
export const isListRow = (row: { policy?: unknown }) => documentKind(row) !== "rules";

/** What Import does with a planned document. It reads the live Policy
 *  (`existing`), not the document, to tell what a change to an enforced
 *  Policy is: only an enforced list changed into the same kind of list is
 *  saved here; anything else opens in the editor. */
export function importAction(row: { status: string; policy?: unknown; existing?: ImportExisting | null }): ImportAction {
  switch (row.status) {
    case "new":
      return { kind: "create" };
    case "unchanged":
      return { kind: "skip" };
    case "changed": {
      const existing = row.existing;
      if (!existing) return { kind: "error" };
      if (existing.mode === "audit") return { kind: "update", id: existing.id, version: existing.version, enforced: false };
      if (existing.kind === "rules" || existing.kind !== documentKind(row)) return { kind: "open", id: existing.id };
      const before = existing.entries ?? [];
      const after = documentEntries(row);
      return {
        kind: "update",
        id: existing.id,
        version: existing.version,
        enforced: true,
        change: { added: after.filter((e) => !before.includes(e)), removed: before.filter((e) => !after.includes(e)) },
      };
    }
    default:
      return { kind: "error" };
  }
}

/** A plan row's status in words. */
export function importStatusLabel(action: ImportAction): string {
  switch (action.kind) {
    case "create":
      return "new";
    case "update":
      return action.enforced
        ? "changes an enforced list: saving it needs a passkey, unless a step-up window is open"
        : "changes an audit-mode policy";
    case "open":
      return "changes an enforced policy: review it in the editor";
    case "skip":
      return "unchanged";
    case "error":
      return "cannot be imported";
  }
}
