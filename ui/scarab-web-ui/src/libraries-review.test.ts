import { readFileSync } from "node:fs";
import { describe, it, expect } from "vitest";
import {
  carriedGrantBox,
  carryGrants,
  declaredInputs,
  diffLines,
  diffSides,
  foldDiff,
  impactRunLabel,
  inputsChange,
  numberDiff,
  reviewChecks,
  reviewHref,
  withoutComments,
  sideBySide,
  trustKey,
  trustNote,
  yankButtonLabel,
  yankImpactLine,
} from "./libraries";

const C = "0123456789abcdef0123456789abcdef01234567";

describe("trust", () => {
  it("keys a source without its commit and names why a version is trusted", () => {
    expect(trustKey(`github.com/acme/libs//x.yaml@${C}`)).toBe("github.com/acme/libs//x.yaml");
    const lib = { source: `github.com/acme/libs//x.yaml@${C}` };
    expect(trustNote(lib, [])).toBeNull();
    expect(trustNote(lib, [{ source: "github.com/acme/libs//x.yaml", trusted_by: "a.kim" }])).toMatch(/by a\.kim/);
  });
  it("matches a trust's host, owner and repository ignoring case, not its file path", () => {
    const lib = { source: `github.com/acme/libs//x.yaml@${C}` };
    expect(trustNote(lib, [{ source: "github.com/Acme/Libs//x.yaml", trusted_by: "a.kim" }])).toMatch(/by a\.kim/);
    expect(trustNote(lib, [{ source: "github.com/acme/libs//X.yaml", trusted_by: "a.kim" }])).toBeNull();
  });
  it("trusts no library by default, whoever publishes it", () => {
    const clone = { source: `github.com/scarab-ci/source//clone.yaml@${C}` };
    expect(trustNote(clone, [])).toBeNull();
    expect(trustNote(clone, [{ source: "github.com/acme/libs//x.yaml", trusted_by: "a.kim" }])).toBeNull();
    expect(
      trustNote(clone, [{ source: "github.com/scarab-ci/source//clone.yaml", trusted_by: "a.kim" }]),
    ).toMatch(/by a\.kim/);
  });
});

describe("yank dialog", () => {
  it("counts Runs and running Steps, and the button says when it cancels", () => {
    expect(yankImpactLine({ runs: [], running_steps: 0 })).toBe("No Run in progress uses this version.");
    expect(yankImpactLine({ runs: [1], running_steps: 0 })).toBe("1 Run in progress uses this version");
    expect(yankImpactLine({ runs: [1, 2, 3], running_steps: 1 })).toBe(
      "3 Runs in progress use this version · 1 Step running now",
    );
    expect(yankButtonLabel(false, 3)).toBe("Yank version");
    expect(yankButtonLabel(true, 0)).toBe("Yank version");
    expect(yankButtonLabel(true, 3)).toBe("Yank and cancel 3 Runs");
    expect(yankButtonLabel(true, 1)).toBe("Yank and cancel 1 Run");
    expect(impactRunLabel({ project: "web", run_number: 418, id: "x" })).toBe("web #418");
    expect(impactRunLabel({ project: "web", id: "0190f8a2deadbeef" })).toBe("web 0190f8a2");
  });
});

const OLD = `kind: library
interface:
  inputs:
    - { name: release, type: string }
    - { name: chart, type: string, required: false, default: ./chart }
steps:
  - id: helm
    image: alpine/helm:3.15.4@sha256:aaaa
    command: [helm, upgrade, x]
  - id: a
  - id: b
  - id: c
  - id: d
  - id: e`;
const NEW = OLD.replace("3.15.4@sha256:aaaa", "3.16.2@sha256:bbbb").replace(
  "    - { name: chart, type: string, required: false, default: ./chart }",
  "    - { name: chart, type: string, required: false, default: ./chart }\n    - name: timeout\n      type: number",
);

/** The server's diff format for OLD → NEW. */
const SERVER_DIFF = [
  " kind: library",
  " interface:",
  "   inputs:",
  "     - { name: release, type: string }",
  "     - { name: chart, type: string, required: false, default: ./chart }",
  "+    - name: timeout",
  "+      type: number",
  " steps:",
  "   - id: helm",
  "-    image: alpine/helm:3.15.4@sha256:aaaa",
  "+    image: alpine/helm:3.16.2@sha256:bbbb",
  "     command: [helm, upgrade, x]",
  "   - id: a",
  "   - id: b",
  "   - id: c",
  "   - id: d",
  "   - id: e",
  "",
].join("\n");

describe("side-by-side diff", () => {
  const lines = diffLines(SERVER_DIFF);
  it("rebuilds both files from the diff", () => {
    expect(diffSides(lines)).toEqual({ old: OLD, new: NEW });
  });
  it("numbers each side, folds far unchanged lines, and pairs a removal with its addition", () => {
    const rows = numberDiff(lines);
    expect(rows[5]).toEqual({ sign: "+", text: "    - name: timeout", new: 6 });
    expect(rows[9]).toEqual({ sign: "-", text: "    image: alpine/helm:3.15.4@sha256:aaaa", old: 8 });
    const folded = foldDiff(rows, 2);
    expect(folded[0]).toEqual({ fold: 3 });
    expect(folded[folded.length - 1]).toEqual({ fold: 4 });
    const { left, right } = sideBySide(folded);
    expect(left.length).toBe(right.length);
    // The two added inputs face blanks; the image lines face each other.
    const at = left.findIndex((c) => "sign" in c && c.sign === "-");
    expect((right[at] as { text: string }).text).toContain("3.16.2");
    expect(left.filter((c) => "blank" in c).length).toBe(2);
  });
});

describe("review checks", () => {
  it("reads the inputs and what the version invokes and runs", () => {
    expect(declaredInputs(NEW)).toEqual(["release", "chart", "timeout"]);
    expect(inputsChange(OLD, NEW)).toBe("adds timeout; no input removed");
    expect(inputsChange(NEW, OLD)).toBe("removes timeout");
    expect(inputsChange(OLD, OLD)).toBe("no input added or removed");
    const content = `${NEW}\n  - id: smoke\n    invoke: lib:acme::scarab-libs::http-probe\n  - id: x\n    image: busybox\n    forge_token: true`;
    const checks = reviewChecks(content, [{ name: "acme::scarab-libs::http-probe", content_hash: "2c8f61d0a9e4ffff" }]);
    expect(checks.map((c) => c.tone)).toEqual(["ok", "ok", "warn", "warn"]);
    expect(checks[1]!.text).toBe("Invokes lib:acme::scarab-libs::http-probe, installed here at 2c8f61d0a9e4");
    expect(checks[2]!.text).toBe("Not pinned by digest: busybox");
    expect(checks.at(-1)!.text).toMatch(/only if this source is trusted/);
    const clean = reviewChecks(OLD, []);
    expect(clean.map((c) => c.tone)).toEqual(["ok", "ok", "info"]);
  });
  it("reads a library's Steps, not its comments", () => {
    // The build library's header shows invokes of itself in comments, and
    // it asks for no forge_token.
    const build = readFileSync(new URL("../../../crates/scarab-testkit/fixtures/libraries/build.yaml", import.meta.url), "utf8");
    const checks = reviewChecks(build, []);
    expect(checks.filter((c) => c.text.startsWith("Invokes"))).toEqual([]);
    expect(checks.at(-1)).toEqual({
      tone: "info",
      text: "No Step asks for forge_token, so trust with forge credentials does not apply",
    });
    expect(checks.find((c) => c.text.startsWith("Not pinned"))).toBeUndefined();

    const commented = "steps:\n  - id: a\n    image: busybox@sha256:abc\n    # forge_token: read\n";
    expect(reviewChecks(commented, []).at(-1)!.tone).toBe("info");
    const noted = "steps:\n  - { id: a, invoke: lib:x/y } # note: invoke: lib:not/this\n";
    expect(reviewChecks(noted, []).filter((c) => c.text.startsWith("Invokes")).map((c) => c.text)).toEqual([
      "Invokes lib:x/y, which is not installed here",
    ]);
    // A # inside a quoted string, or not after white space, is text.
    expect(withoutComments(`  env: [[A, "a # b"]] # c`)).toBe(`  env: [[A, "a # b"]] `);
    expect(withoutComments(`  - [B, 'x #y'] # z`)).toBe(`  - [B, 'x #y'] `);
    expect(withoutComments("  url: http://h/p#frag")).toBe("  url: http://h/p#frag");
    expect(withoutComments("# whole line\nsteps:")).toBe("\nsteps:");
  });

  it("links the review page with what is known", () => {
    expect(reviewHref("acme", {})).toBe("/orgs/acme/settings/libraries/review");
    expect(reviewHref("acme", { source: "s@c", name: "acme::x", ref: "", connection: undefined })).toBe(
      "/orgs/acme/settings/libraries/review?source=s%40c&name=acme%3A%3Ax",
    );
  });
});

describe("grants an install carries", () => {
  it("needs every carried grant ticked before it sends them", () => {
    const carried = ["forge_credentials", "registry_credential"] as const;
    expect(carryGrants(carried, new Set())).toBeNull();
    expect(carryGrants(carried, new Set(["registry_credential"]))).toBeNull();
    expect(carryGrants(carried, new Set(["registry_credential", "forge_credentials"]))).toEqual([
      "forge_credentials",
      "registry_credential",
    ]);
  });
  it("sends an empty list when the source holds no grant", () => {
    expect(carryGrants([], new Set())).toEqual([]);
  });
  it("names what each grant lets a Step do", () => {
    expect(carriedGrantBox("forge_credentials").label).toMatch(/forge credentials/);
    expect(carriedGrantBox("registry_credential").help).toMatch(/registry_auth/);
    expect(carriedGrantBox("build_sandbox").label).toMatch(/build sandbox/);
  });
});
