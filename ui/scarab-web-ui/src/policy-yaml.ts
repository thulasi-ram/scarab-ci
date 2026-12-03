// A Policy as YAML text, as the editor and the Policies list reason about
// it. Pure: no DOM, no fetch.
//
// - Whether a draft changes the saved Policy, so Save is off until it does.
// - The YAML a draft is shown and copied as: the text it came from while
//   the draft is still what that text says, so its comments stay.
// - Whether stored YAML holds comments a form save would drop.
// - Every org Policy as one file, for Export YAML.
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

/** Whether saving `text` from the YAML view changes nothing. The server
 *  keeps the text a Policy was saved from, so the text is compared, not
 *  what it parses to: a comment is a change. A Policy saved from YAML is
 *  unchanged while the text is its stored text, character for character.
 *  One saved as JSON has no stored text: it is unchanged while the text is
 *  the one the YAML view renders for it, so adding a comment to it can be
 *  saved. */
export function yamlUnchanged(text: string, stored: { policy: PolicyBody; yaml?: string | null }): boolean {
  if (stored.yaml != null) return text === stored.yaml;
  return text === policyYaml(policyBodyOf(policyFormOf(stored.policy)));
}

/** Whether `yaml` holds a comment line: one whose first non-space
 *  character is `#`. */
export const hasYamlComments = (yaml: string | null | undefined) =>
  !!yaml && yaml.split("\n").some((l) => l.trimStart().startsWith("#"));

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

/** `yaml` with its top-level `mode:` set to `mode`, the rest of the text
 *  (comments included) as it was; `null` when the text has no single
 *  top-level `mode: <value>` line to change. */
export function withMode(yaml: string, mode: "audit" | "enforce"): string | null {
  const lines = yaml.split("\n");
  const at = lines.flatMap((l, i) => (/^mode\s*:/.test(l) ? [i] : []));
  if (at.length !== 1) return null;
  const m = /^mode\s*:\s*(?:"[^"]*"|'[^']*'|[^\s#]+)(\s+#.*)?\s*$/.exec(lines[at[0]!]!);
  if (!m) return null;
  lines[at[0]!] = `mode: ${mode}${m[1] ?? ""}`;
  return lines.join("\n");
}

/** Every Policy as one YAML file, by name: each the YAML it was saved from
 *  when there is one, else its body rendered (with its `mode`, which a
 *  reader would otherwise take as enforce). Each document ends with a
 *  newline, and a `---` line separates them. */
export function exportYaml(
  policies: readonly { name: string; policy: PolicyBody; yaml?: string | null }[],
): string {
  return [...policies]
    .sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0))
    .map((p) => {
      const text = p.yaml ?? policyYaml({ ...p.policy, mode: p.policy.mode ?? "enforce" });
      return text.endsWith("\n") ? text : `${text}\n`;
    })
    .join("---\n");
}

/** What Import does with one document of the plan. */
export type ImportAction =
  /** No live Policy has its name: add it from its YAML. */
  | { kind: "create" }
  /** It changes an audit-mode Policy: save its YAML over that one. */
  | { kind: "update"; id: string; version: number }
  /** It changes an enforced Policy, which needs a passkey and a look at
   *  the change: it is not applied, and opens in that Policy's editor. */
  | { kind: "open"; id: string }
  /** The live Policy is the same, text included. */
  | { kind: "skip" }
  /** It cannot be saved as it is. */
  | { kind: "error" };

export function importAction(row: {
  status: string;
  existing?: { id: string; version: number; mode: string } | null;
}): ImportAction {
  switch (row.status) {
    case "new":
      return { kind: "create" };
    case "unchanged":
      return { kind: "skip" };
    case "changed":
      if (!row.existing) return { kind: "error" };
      return row.existing.mode === "audit"
        ? { kind: "update", id: row.existing.id, version: row.existing.version }
        : { kind: "open", id: row.existing.id };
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
      return "changes an audit-mode policy";
    case "open":
      return "changes an enforced policy: review it in the editor";
    case "skip":
      return "unchanged";
    case "error":
      return "cannot be imported";
  }
}
