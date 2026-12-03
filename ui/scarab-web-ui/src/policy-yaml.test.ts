import { describe, expect, it } from "vitest";
import type { PolicyBody } from "./policies";
import { policyFormOf, policyYaml } from "./policy-editor";
import {
  canonicalJson,
  draftYaml,
  exportYaml,
  formUnchanged,
  hasYamlComments,
  importAction,
  importStatusLabel,
  isNothingChanged,
  sameStoredText,
  sameText,
  splitDocuments,
  withMode,
  yamlUnchanged,
} from "./policy-yaml";

// A body as the server returns it: every `match` list, keys in its order.
const stored: PolicyBody = {
  name: "no-fork-deploys",
  checkpoint: "run.create",
  match: { projects: [], except_projects: [], environments: ["production"], trigger_kinds: [] },
  mode: "enforce",
  rules: [{ when: "trigger.fork && pipeline.deploy", effect: "deny", message: "No fork deploys." }],
};

const commented = [
  "# Forks never deploy.",
  "kind: policy",
  "name: no-fork-deploys",
  "checkpoint: run.create",
  "mode: enforce  # since the audit week",
  "match:",
  '  environments: ["production"]',
  "rules:",
  "  - when: trigger.fork && pipeline.deploy",
  "    effect: deny",
  '    message: "No fork deploys."',
  "",
].join("\n");

describe("unchanged drafts", () => {
  it("compares bodies whatever order their keys are in", () => {
    expect(canonicalJson({ b: 1, a: [{ d: 2, c: 3 }] })).toBe(canonicalJson({ a: [{ c: 3, d: 2 }], b: 1 }));
  });

  it("finds the form unchanged until a field differs, and again once the edit is undone", () => {
    const form = policyFormOf(stored);
    expect(formUnchanged(form, stored)).toBe(true);
    const edited = { ...form, environments: "production, staging" };
    expect(formUnchanged(edited, stored)).toBe(false);
    expect(formUnchanged({ ...edited, environments: "production" }, stored)).toBe(true);
  });

  it("reads a body without match lists or mode as the server stores it", () => {
    // The server writes every match list; a pasted body has none, and no
    // mode means enforce.
    const pasted: PolicyBody = { name: stored.name, checkpoint: "run.create", match: { environments: ["production"] }, rules: stored.rules };
    expect(formUnchanged(policyFormOf(pasted), stored)).toBe(true);
  });

  it("finds YAML unchanged only as the stored text, a comment edit included", () => {
    const saved = { policy: stored, yaml: commented };
    expect(yamlUnchanged(commented, null, saved)).toBe(true);
    expect(yamlUnchanged(commented, stored, saved)).toBe(true);
    expect(yamlUnchanged(commented.replace("Forks never", "Forks may not"), stored, saved)).toBe(false);
    // Line ends and trailing newlines are not a change; a trailing space is.
    expect(yamlUnchanged(`${commented.replace(/\n/g, "\r\n")}\r\n`, stored, saved)).toBe(true);
    expect(yamlUnchanged(commented.trimEnd(), stored, saved)).toBe(true);
    expect(yamlUnchanged(`${commented.trimEnd()} \n`, stored, saved)).toBe(false);
  });

  it("finds YAML for a Policy saved as JSON unchanged as its rendering, or as the same Policy with no #", () => {
    const saved = { policy: stored };
    expect(yamlUnchanged(policyYaml(stored), null, saved)).toBe(true);
    // The same body with a comment is a change the server keeps, a
    // trailing comment as much as a comment line.
    expect(yamlUnchanged(`# why\n${policyYaml(stored)}`, stored, saved)).toBe(false);
    expect(yamlUnchanged(policyYaml(stored).replace("mode: enforce", "mode: enforce  # why"), stored, saved)).toBe(false);
    expect(yamlUnchanged(commented, stored, saved)).toBe(false);
    // Laid out another way, with no comment, it is the same Policy.
    const plain = commented.replace(/ *#.*\n/g, "\n");
    expect(hasYamlComments(plain)).toBe(false);
    expect(yamlUnchanged(plain, stored, saved)).toBe(true);
    // Until the server has read it, it counts as a change only once checked.
    expect(yamlUnchanged(plain, null, saved)).toBe(false);
    // A rendering with a # in a value is still the saved version.
    const hashed = { ...stored, rules: [{ ...stored.rules![0]!, message: "No #forks." }] };
    expect(yamlUnchanged(policyYaml(hashed), hashed, { policy: hashed })).toBe(true);
  });

  it("knows the server's refusal of a save that changes nothing", () => {
    expect(isNothingChanged("nothing changed: the Policy and its YAML are the stored ones")).toBe(true);
    expect(isNothingChanged("the policy is at version 3, not 2")).toBe(false);
  });
});

describe("the server's same-text rules", () => {
  it("compares texts with LF line ends and no trailing newlines", () => {
    expect(sameText("a\r\nb\r\n\r\n", "a\nb")).toBe(true);
    expect(sameText("a\nb ", "a\nb")).toBe(false);
    expect(sameText("\na", "a")).toBe(false);
  });

  it("reads a document as a Policy saved from YAML gives it back from a file", () => {
    expect(sameStoredText("name: a", "name: a\n")).toBe(true);
    // A stored text with its own `---` comes back from a file without it.
    expect(sameStoredText("---\nname: a\n", "name: a\n")).toBe(true);
    expect(sameStoredText("# note\nname: a\n", "name: a\n")).toBe(false);
  });

  it("reads a document as a Policy saved as JSON only while it has no # at all", () => {
    expect(sameStoredText(null, "name: a\n")).toBe(true);
    expect(sameStoredText(undefined, "name: a  # trailing\n")).toBe(false);
    expect(sameStoredText(null, 'message: "no #forks"\n')).toBe(false);
  });
});

describe("comments", () => {
  it("counts any # as a comment it may be", () => {
    expect(hasYamlComments(commented)).toBe(true);
    expect(hasYamlComments("name: x\n  # indented\n")).toBe(true);
    expect(hasYamlComments("name: x  # trailing only\n")).toBe(true);
    expect(hasYamlComments('message: "#1"\n')).toBe(true);
    expect(hasYamlComments("name: x\n")).toBe(false);
    expect(hasYamlComments(null)).toBe(false);
  });

  it("keeps the source text while the draft is what it parsed to, and renders an edited draft", () => {
    const form = policyFormOf(stored);
    const source = { text: commented, body: stored };
    expect(draftYaml(form, source)).toBe(commented);
    const edited = { ...form, mode: "audit" as const };
    expect(draftYaml(edited, source)).toContain("mode: audit");
    expect(draftYaml(edited, source)).not.toContain("#");
    expect(draftYaml(form, null)).toBe(policyYaml(stored));
  });

  it("changes the mode line and keeps its comment and the rest of the text", () => {
    const audit = commented.replace("mode: enforce", "mode: audit");
    expect(withMode(audit, "enforce")).toBe(commented);
    // A mode inside a rule's text or nested is not the Policy's.
    expect(withMode("name: x\nrules:\n  - mode: audit\n", "enforce")).toBeNull();
    expect(withMode("mode: audit\nmode: audit\n", "enforce")).toBeNull();
    expect(withMode("mode: audit\r\nname: x\r\n", "enforce")).toBe("mode: enforce\r\nname: x\r\n");
  });

  it("leaves a mode: line inside a quoted or block scalar alone", () => {
    // The key written quoted, and a line of a quoted message that reads
    // like the key: YAML continues the string on it.
    const decoy = ['"mode": audit', 'message: "a', 'mode: audit"', "name: x", ""].join("\n");
    expect(withMode(decoy, "enforce")).toBeNull();
    const single = ["name: x", "note: 'it''s", "mode: audit'", "mode: audit", ""].join("\n");
    expect(withMode(single, "enforce")).toBe(["name: x", "note: 'it''s", "mode: audit'", "mode: enforce", ""].join("\n"));
    const flow = ["match: {projects: [a,", "mode: audit]}", "mode: audit", ""].join("\n");
    expect(withMode(flow, "enforce")).toBe(["match: {projects: [a,", "mode: audit]}", "mode: enforce", ""].join("\n"));
    // A block scalar's quote does not open a string.
    const block = ["rules:", "  - when: |", '      x == "a', "    message: m", "mode: audit", ""].join("\n");
    expect(withMode(block, "enforce")).toContain("\nmode: enforce\n");
    // A quote inside a plain value opens nothing.
    expect(withMode("name: it's\nmode: audit\n", "enforce")).toBe("name: it's\nmode: enforce\n");
  });
});

describe("exportYaml", () => {
  it("writes each Policy's stored YAML or its rendered body, by name, separated by --- lines", () => {
    const noMode: PolicyBody = { name: "a-rule", checkpoint: "step.admit", rules: [{ when: "true", effect: "deny", message: "m" }] };
    const out = exportYaml([
      { name: "no-fork-deploys", policy: stored, yaml: commented.trimEnd() },
      { name: "a-rule", policy: noMode },
    ]);
    const docs = out.split("---\n");
    expect(docs).toHaveLength(2);
    // A body with no mode is written enforced, as the server reads it.
    expect(docs[0]).toContain("name: \"a-rule\"\ncheckpoint: \"step.admit\"\nmode: enforce\n");
    // Stored text verbatim, with the newline it lacked.
    expect(docs[1]).toBe(`${commented.trimEnd()}\n`);
    expect(out.endsWith("\n")).toBe(true);
  });

  it("is empty for no Policies", () => {
    expect(exportYaml([])).toBe("");
  });
});

describe("splitDocuments", () => {
  // The server's own cases (`split_documents` in the server's yaml.rs).
  it("cuts at column-0 document starts, keeps a comment head with the first, and drops empty ones", () => {
    const file =
      "# shared header\n---\nname: a\n---   # second\n\n---\n# b's note\nname: b\n  --- not a start\n---x: still b\n";
    const docs = splitDocuments(file);
    expect(docs).toEqual([
      { line: 1, text: "# shared header\nname: a\n" },
      { line: 7, text: "# b's note\nname: b\n  --- not a start\n---x: still b\n" },
    ]);
    expect(splitDocuments("name: a")).toEqual([{ line: 1, text: "name: a" }]);
    // What follows `---` on its line starts the next document.
    expect(splitDocuments("--- name: a\nmode: audit\n")).toEqual([{ line: 1, text: "name: a\nmode: audit\n" }]);
    // A document's text splits back to itself.
    const again = splitDocuments(`---\n${docs[0]!.text}---\n${docs[1]!.text}`);
    expect(again.map((d) => d.text)).toEqual(docs.map((d) => d.text));
  });

  it("drops a byte order mark and reads CRLF document starts", () => {
    expect(splitDocuments("\uFEFFname: a\r\n---\r\nname: b\r\n")).toEqual([
      { line: 1, text: "name: a\r\n" },
      { line: 3, text: "name: b\r\n" },
    ]);
  });

  // The same cases as the server's yaml.rs tests
  // `a_byte_order_mark_where_a_later_document_starts_is_dropped` and
  // `blanks_are_spaces_and_tabs_only`.
  it("drops a byte order mark where any document starts", () => {
    const texts = (file: string) => splitDocuments(file).map((d) => d.text);
    expect(texts("name: a\n---\n\uFEFFname: b\n--- \uFEFFname: c\n")).toEqual(["name: a\n", "name: b\n", "name: c\n"]);
    expect(texts("# head\n---\n\uFEFFname: b\n")).toEqual(["# head\nname: b\n"]);
    expect(texts("name: a\n\uFEFF---\nname: b\n")).toHaveLength(1);
  });

  it("counts only spaces and tabs as blanks, as YAML does", () => {
    expect(splitDocuments("name: a\n---\n\u00A0# x\n")).toHaveLength(2);
    expect(splitDocuments("name: a\n--- \uFEFF\nname: b\n")[1]).toEqual({ line: 3, text: "name: b\n" });
    expect(splitDocuments("name: a\n---\n\uFEFF# x\n")).toHaveLength(1);
  });

  it("splits an export back into each Policy's text", () => {
    const out = exportYaml([
      { name: "b", policy: stored, yaml: "# b\nname: b" },
      { name: "a", policy: stored, yaml: "name: a\n" },
    ]);
    const docs = splitDocuments(out);
    expect(sameStoredText("name: a\n", docs[0]!.text)).toBe(true);
    expect(sameStoredText("# b\nname: b", docs[1]!.text)).toBe(true);
    // A stored text with a `---` of its own, a comment above it, comes back
    // whole as a later document of the file.
    const marked = "# note\n---\nname: c\n";
    const both = splitDocuments(exportYaml([{ name: "a", policy: stored, yaml: "name: a\n" }, { name: "c", policy: stored, yaml: marked }]));
    expect(both).toHaveLength(2);
    expect(both[1]!.text).toBe("# note\nname: c\n");
    expect(sameStoredText(marked, both[1]!.text)).toBe(true);
  });
});

describe("importAction", () => {
  const existing = (mode: string, kind = "rules", entries?: string[]) => ({ id: "pol-1", version: 3, mode, kind, entries });
  const plugins = (installations: string[]) => ({ setting: { plugins_allowed: { installations } } });
  const rules = { rules: [{ when: "true", effect: "deny", message: "m" }] };

  it("adds a new document, skips an unchanged one, and leaves an error out", () => {
    expect(importAction({ status: "new" })).toEqual({ kind: "create" });
    expect(importAction({ status: "unchanged", existing: existing("audit") })).toEqual({ kind: "skip" });
    expect(importAction({ status: "error", existing: existing("audit") })).toEqual({ kind: "error" });
  });

  it("saves a change over an audit-mode Policy at its version, and opens one to an enforced CEL Policy", () => {
    expect(importAction({ status: "changed", policy: rules, existing: existing("audit") })).toEqual({
      kind: "update",
      id: "pol-1",
      version: 3,
      enforced: false,
    });
    expect(importAction({ status: "changed", policy: rules, existing: existing("enforce") })).toEqual({ kind: "open", id: "pol-1" });
    expect(importAction({ status: "changed" })).toEqual({ kind: "error" });
  });

  it("decides from the live Policy: a list document over an enforced CEL Policy opens in the editor", () => {
    expect(importAction({ status: "changed", policy: plugins(["argocd"]), existing: existing("enforce") })).toEqual({
      kind: "open",
      id: "pol-1",
    });
  });

  it("opens rules, or another kind of list, over an enforced list in the editor", () => {
    const list = existing("enforce", "plugins_allowed", ["argocd"]);
    expect(importAction({ status: "changed", policy: rules, existing: list })).toEqual({ kind: "open", id: "pol-1" });
    const blocked = { setting: { libraries_blocked: { sources: ["x"] } } };
    expect(importAction({ status: "changed", policy: blocked, existing: list })).toEqual({ kind: "open", id: "pol-1" });
  });

  it("saves an enforced list changed into the same kind of list, with what it adds and removes", () => {
    const action = importAction({
      status: "changed",
      policy: plugins(["argocd", "evil"]),
      existing: existing("enforce", "plugins_allowed", ["argocd", "old"]),
    });
    expect(action).toEqual({
      kind: "update",
      id: "pol-1",
      version: 3,
      enforced: true,
      change: { added: ["evil"], removed: ["old"] },
    });
    expect(importStatusLabel(action)).toBe("changes an enforced list: saving it needs a passkey, unless a step-up window is open");
  });
});
