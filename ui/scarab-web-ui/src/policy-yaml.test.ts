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
    expect(yamlUnchanged(commented, saved, stored)).toBe(true);
    expect(yamlUnchanged(commented.replace("Forks never", "Forks may not"), saved, stored)).toBe(false);
  });

  it("finds YAML unchanged for a Policy saved as JSON when it parses to the stored body", () => {
    const saved = { policy: stored };
    expect(yamlUnchanged(policyYaml(stored), saved, stored)).toBe(true);
    expect(yamlUnchanged(commented, saved, stored)).toBe(true);
    expect(yamlUnchanged(commented, saved, { ...stored, mode: "audit" })).toBe(false);
    // Not parsed yet: not known to be unchanged.
    expect(yamlUnchanged(commented, saved, null)).toBe(false);
  });
});

describe("comments", () => {
  it("counts a line whose first non-space character is #", () => {
    expect(hasYamlComments(commented)).toBe(true);
    expect(hasYamlComments("name: x\n  # indented\n")).toBe(true);
    expect(hasYamlComments("name: x  # trailing only\n")).toBe(false);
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

describe("importAction", () => {
  const existing = (mode: string) => ({ id: "pol-1", version: 3, mode });

  it("adds a new document, skips an unchanged one, and leaves an error out", () => {
    expect(importAction({ status: "new" })).toEqual({ kind: "create" });
    expect(importAction({ status: "unchanged", existing: existing("audit") })).toEqual({ kind: "skip" });
    expect(importAction({ status: "error", existing: existing("audit") })).toEqual({ kind: "error" });
  });

  it("saves a change over an audit-mode Policy at its version, and opens one to an enforced Policy", () => {
    expect(importAction({ status: "changed", existing: existing("audit") })).toEqual({
      kind: "update",
      id: "pol-1",
      version: 3,
    });
    expect(importAction({ status: "changed", existing: existing("enforce") })).toEqual({ kind: "open", id: "pol-1" });
    expect(importAction({ status: "changed" })).toEqual({ kind: "error" });
  });
});
