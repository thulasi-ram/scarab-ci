import { describe, expect, it } from "vitest";
import {
  asPinnedFile,
  canRunForm,
  initialValues,
  paramInitialValue,
  paramValueText,
  priorParamsAsWritten,
  reconcilePrefill,
  toRequestParams,
  validateField,
  type ParamSpec,
} from "./params";

describe("reconcilePrefill", () => {
  const specs: ParamSpec[] = [
    { name: "version", type: "string", required: true },
    { name: "channel", type: "choice", required: true, options: ["stable", "beta"] },
    { name: "parallelism", type: "number", required: false, default: 4 },
    { name: "dry_run", type: "boolean", required: false, default: false },
  ];

  it("carries values that still pass, and starts the rest from their defaults", () => {
    const r = reconcilePrefill(specs, {
      version: "0.8.1",
      channel: "nightly", // an option since removed
      parallelism: "lots", // no longer a number
      dry_run: "yes", // not a boolean
      region: "eu", // no longer declared
    });
    expect(r.values).toEqual({ version: "0.8.1", channel: "", parallelism: "4", dry_run: false });
    expect(r.reset).toEqual(["channel", "parallelism", "dry_run"]);
    expect(r.dropped).toEqual(["region"]);
  });
});

// A boolean default written as a string reads as the server reads it: the
// strings "true"/"yes" and "false"/"no", any case, around whitespace. An
// older server, or a library interface, can still serve the string
// (flow audit A2, bc5bfbb).
describe("a boolean input's default", () => {
  const flag = (d: unknown): ParamSpec => ({ name: "skip_tests", type: "boolean", required: false, default: d });
  it("starts unchecked and dispatches false when it is the string false or no", () => {
    for (const d of ["false", "no", " NO ", false]) {
      expect(paramInitialValue(flag(d))).toBe(false);
      expect(toRequestParams([flag(d)], initialValues([flag(d)]))).toEqual({ skip_tests: false });
    }
  });
  it("starts checked when it is the string true or yes", () => {
    for (const d of ["true", "Yes", true]) expect(paramInitialValue(flag(d))).toBe(true);
  });
});

// Numbers go to the server as typed: it parses the string (an integer, else
// a float), so a large integer keeps its digits and `1.0` stays `1.0`. The
// client refuses what the server would: hex, `Infinity`, blank-padded junk
// (flow audit C3).
describe("a number input", () => {
  const n: ParamSpec = { name: "n", type: "number", required: true };
  it("is sent as the string typed", () => {
    expect(toRequestParams([n], { n: "9007199254740993" })).toEqual({ n: "9007199254740993" });
    expect(toRequestParams([n], { n: " 1.0 " })).toEqual({ n: "1.0" });
    expect(toRequestParams([n], { n: "-2.5e3" })).toEqual({ n: "-2.5e3" });
  });
  it("must be a decimal number", () => {
    for (const ok of ["0", "+7", "-3", "1.", ".5", "1e5", "2.5E-3"]) expect(validateField(n, ok)).toBeNull();
    for (const bad of ["0x10", "0b1", "Infinity", "1_000", "1,5", "NaN", "1e"]) {
      expect(validateField(n, bad)).toBe("must be a decimal number");
    }
  });
});

// The server keeps a supplied "" apart from an absent input, which takes the
// default: an optional string emptied in the form is sent as "" (flow audit
// C4). An empty number or choice still means the default.
describe("an emptied optional input", () => {
  const specs: ParamSpec[] = [
    { name: "note", type: "string", required: false, default: "hello" },
    { name: "n", type: "number", required: false, default: 4 },
    { name: "channel", type: "choice", required: false, default: "stable", options: ["stable", "beta"] },
  ];
  it("sends an empty string, and leaves a number or choice to its default", () => {
    expect(toRequestParams(specs, { note: "", n: "", channel: "" })).toEqual({ note: "" });
  });
});

// Review L2: "New run with these inputs" read the prior params through
// `JSON.parse`, so 9007199254740993 came back as 9007199254740992 and 1.0 as
// 1, and the new run ran with another number.
describe("a prior run's params as the server wrote them", () => {
  const specs: ParamSpec[] = [
    { name: "build_id", type: "number", required: true },
    { name: "ratio", type: "number", required: true },
    { name: "dry_run", type: "boolean", required: false },
    { name: "version", type: "string", required: true },
  ];
  const run = '{"id":"r1","params":{"build_id":9007199254740993,"ratio":1.0,"dry_run":true,"version":"1.0"},"steps":[]}';

  it("keeps each number's text, so the form is filled with it", () => {
    const prior = priorParamsAsWritten(run);
    expect(prior).toEqual({ build_id: "9007199254740993", ratio: "1.0", dry_run: true, version: "1.0" });
    const filled = reconcilePrefill(specs, prior);
    expect(filled.reset).toEqual([]);
    expect(toRequestParams(specs, filled.values)).toEqual({
      build_id: "9007199254740993",
      ratio: "1.0",
      dry_run: true,
      version: "1.0",
    });
  });

  it("is empty for a run with no params", () => {
    expect(priorParamsAsWritten('{"id":"r1","steps":[]}')).toEqual({});
  });
});

// A file input (a run's `params` holds the uploaded file's name, size and
// digest). The browser cannot upload one yet: the form shows it as text and
// cannot run, and a new run does not take the earlier run's file over.
describe("a file input", () => {
  const sha = "3f0c6d2b9a8e7f1c4d5b6a7e8f9c0d1b2a3e4f5c6d7b8a9e0f1c2d3b4a5e6f7c";
  const notes: ParamSpec = { name: "notes", type: "file", required: true, path: "notes/release.md" };
  const version: ParamSpec = { name: "version", type: "string", required: true };
  const run = `{"id":"r1","params":{"notes":{"filename":"release.md","size":1234,"sha256":"${sha}","from_run":"r0"},"version":"1.0"},"steps":[]}`;

  it("reads a run's file whether its size comes as a number or as text", () => {
    const want = { filename: "release.md", size: 1234, sha256: sha, from_run: "r0" };
    // priorParamsAsWritten gives every number as its text where the
    // runtime's JSON.parse passes the source to the reviver.
    expect(asPinnedFile(priorParamsAsWritten(run).notes)).toEqual(want);
    expect(asPinnedFile({ filename: "release.md", size: "1234", sha256: sha, from_run: "r0" })).toEqual(want);
    for (const bad of [
      { filename: "release.md", size: 1234, sha256: "abc" },
      { filename: "release.md", size: 1234, sha256: sha.toUpperCase() },
      { size: 1234, sha256: sha },
      { filename: "release.md", size: "12kb", sha256: sha },
      { filename: "release.md", size: -1, sha256: sha },
      "release.md",
      null,
      [sha],
    ]) {
      expect(asPinnedFile(bad)).toBeNull();
    }
  });

  it("shows as its name and size, and the run it came from", () => {
    expect(paramValueText({ filename: "release.md", size: 1234, sha256: sha })).toBe("release.md (1.2 KiB)");
    expect(paramValueText(priorParamsAsWritten(run).notes)).toBe("release.md (1.2 KiB), from Run r0");
    // A run id is shown by its first eight characters.
    expect(
      paramValueText({ filename: "release.md", size: 1234, sha256: sha, from_run: "0190f8a2000071fb8c00f11e5a7c9d41" }),
    ).toBe("release.md (1.2 KiB), from Run 0190f8a2");
    expect(paramValueText("1.0")).toBe("1.0");
    expect(paramValueText({ a: 1 })).toBe('{"a":1}');
  });

  it("is not carried over to a new run, and is not called reset", () => {
    const r = reconcilePrefill([notes, version], priorParamsAsWritten(run));
    expect(r.notCarried).toEqual(["notes"]);
    expect(r.reset).toEqual([]);
    expect(r.dropped).toEqual([]);
    expect(r.values).toEqual({ notes: "", version: "1.0" });
    expect(JSON.stringify(r)).not.toContain("[object Object]");
  });

  it("is left out of the request and gives no field error", () => {
    expect(validateField(notes, "")).toBeNull();
    expect(toRequestParams([notes, version], { notes: "release.md", version: "1.0" })).toEqual({ version: "1.0" });
  });

  it("keeps the form from running", () => {
    expect(canRunForm({ manual: true, inputs: [version] })).toBe(true);
    expect(canRunForm({ manual: true, inputs: [version, notes] })).toBe(false);
    expect(canRunForm({ manual: false, inputs: [version] })).toBe(false);
    expect(canRunForm(undefined)).toBe(false);
  });
});
