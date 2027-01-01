import { describe, expect, it } from "vitest";
import {
  secretGoesTo,
  asPinnedFile,
  asRunFileParams,
  canRunForm,
  fileFooterNote,
  formValuesToKeep,
  initialValues,
  mapServerError,
  paramInitialValue,
  paramValueText,
  priorParamsAsWritten,
  reconcilePrefill,
  SECRET_MAX_BYTES,
  toRequestParams,
  validateField,
  type ParamSpec,
  type PrefillFrom,
  type RunFileParam,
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
// digest; `file_params` lists the files with their uploader and source).
describe("a file input", () => {
  const sha = "3f0c6d2b9a8e7f1c4d5b6a7e8f9c0d1b2a3e4f5c6d7b8a9e0f1c2d3b4a5e6f7c";
  const notes: ParamSpec = { name: "notes", type: "file", required: true, path: "notes/release.md" };
  const version: ParamSpec = { name: "version", type: "string", required: true };
  const run = `{"id":"r1","params":{"notes":{"filename":"release.md","size":1234,"sha256":"${sha}","from_run":"r0"},"version":"1.0"},"steps":[]}`;
  const file: RunFileParam = {
    name: "notes",
    filename: "release.md",
    size: 1234,
    sha256: sha,
    path: "notes/release.md",
    uploader: "a.kim",
    uploaded_at: 1_766_000_000_000,
    from_run: { id: "r0", number: 412 },
  };
  // The run whose page "New run with these inputs" was opened on.
  const from: PrefillFrom = { run: "r1", number: 418, files: [file], expired: false };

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
    // A run id is shown by its first eight characters, or the run by its
    // number when it is known.
    expect(
      paramValueText({ filename: "release.md", size: 1234, sha256: sha, from_run: "0190f8a2000071fb8c00f11e5a7c9d41" }),
    ).toBe("release.md (1.2 KiB), from Run 0190f8a2");
    expect(paramValueText(priorParamsAsWritten(run).notes, 412)).toBe("release.md (1.2 KiB), from Run #412");
    expect(paramValueText("1.0")).toBe("1.0");
    expect(paramValueText({ a: 1 })).toBe('{"a":1}');
  });

  it("is read from a run's file_params, leaving out an entry of the wrong shape", () => {
    const good = { ...file, from_run: { id: "r0", number: 412 } };
    const bare = { name: "data", filename: "d.csv", size: 0, sha256: sha, path: "d.csv" };
    expect(
      asRunFileParams([
        good,
        bare,
        { ...bare, name: undefined },
        { ...bare, name: "" },
        { ...bare, sha256: "abc" },
        { ...bare, size: -1 },
        { ...bare, size: "12" },
        { ...bare, size: 1.5 },
        { ...bare, from_run: { number: 4 } },
        "d.csv",
        null,
      ]),
    ).toEqual([good, bare]);
    expect(asRunFileParams(undefined)).toEqual([]);
    expect(asRunFileParams({ notes: good })).toEqual([]);
  });

  it("starts with no file, and the form can run once it has one", () => {
    expect(paramInitialValue(notes)).toEqual({ kind: "none" });
    expect(canRunForm({ manual: true, inputs: [version, notes] })).toBe(true);
    expect(canRunForm({ manual: false, inputs: [version] })).toBe(false);
    expect(canRunForm(undefined)).toBe(false);
    expect(validateField(notes, { kind: "none" })).toBe("choose a file");
    expect(validateField(notes, { kind: "uploading", filename: "release.md" })).toBe("wait for the upload to finish");
    expect(validateField(notes, { kind: "uploaded", id: "u1", filename: "release.md", size: 1234, sha256: sha })).toBeNull();
    expect(validateField(notes, { kind: "reuse", run: "r1", file, expired: false })).toBeNull();
    expect(validateField(notes, { kind: "reuse", run: "r1", file, expired: true })).toBe(
      "this file has expired; choose the file again",
    );
  });

  it("sends an upload by its id and a reused file by its run and input", () => {
    const specs = [notes, version];
    expect(
      toRequestParams(specs, {
        notes: { kind: "uploaded", id: "u1", filename: "release.md", size: 1234, sha256: sha },
        version: "1.0",
      }),
    ).toEqual({ notes: { upload: "u1" }, version: "1.0" });
    expect(toRequestParams(specs, { notes: { kind: "reuse", run: "r1", file, expired: false }, version: "1.0" })).toEqual({
      notes: { from_run: "r1", param: "notes" },
      version: "1.0",
    });
    // No file yet: nothing is sent for it, never "" or "[object Object]".
    expect(toRequestParams(specs, { notes: { kind: "none" }, version: "1.0" })).toEqual({ version: "1.0" });
  });

  it("is filled in from the run the form was opened on, not the run the file came from", () => {
    const r = reconcilePrefill([notes, version], priorParamsAsWritten(run), from);
    expect(r.values.notes).toEqual({ kind: "reuse", run: "r1", runNumber: 418, file, expired: false });
    expect(r.notCarried).toEqual([]);
    expect(r.reset).toEqual([]);
    // The file came from r0 (#412), and r0 may expire first: the request
    // names r1, the run whose page this was.
    expect(toRequestParams([notes, version], r.values)).toEqual({
      notes: { from_run: "r1", param: "notes" },
      version: "1.0",
    });
  });

  it("is not filled in when the input is gone, its type changed, or the run had no file", () => {
    // The input was removed: dropped, and no reuse.
    const removed = reconcilePrefill([version], priorParamsAsWritten(run), from);
    expect(removed.dropped).toEqual(["notes"]);
    expect(removed.values).toEqual({ version: "1.0" });
    // file -> string: started from its default, never "[object Object]".
    const toText = reconcilePrefill([{ name: "notes", type: "string", required: true }, version], priorParamsAsWritten(run), from);
    expect(toText.reset).toEqual(["notes"]);
    expect(toText.values.notes).toBe("");
    expect(JSON.stringify(toText)).not.toContain("[object Object]");
    // string -> file: the text is not a file to reuse.
    const toFile = reconcilePrefill([notes], { notes: "release.md" }, from);
    expect(toFile.notCarried).toEqual(["notes"]);
    expect(toFile.values.notes).toEqual({ kind: "none" });
    // No file_params from the server: not carried over.
    const unknown = reconcilePrefill([notes, version], priorParamsAsWritten(run), { ...from, files: [] });
    expect(unknown.notCarried).toEqual(["notes"]);
  });

  it("from an expired run asks for the file again", () => {
    const r = reconcilePrefill([notes, version], priorParamsAsWritten(run), { ...from, expired: true });
    expect(r.values.notes).toMatchObject({ kind: "reuse", run: "r1", expired: true });
    expect(validateField(notes, r.values.notes!)).toBe("this file has expired; choose the file again");
    expect(fileFooterNote([notes, version], r.values)).toEqual({ kind: "upload", names: ["notes"] });
  });

  it("larger than the input now takes is refused before the dispatch", () => {
    // The input's limit dropped below the earlier run's file: the form
    // refuses it rather than sending a reuse the server refuses.
    const small: ParamSpec = { ...notes, max_size: 1024 };
    const r = reconcilePrefill([small, version], priorParamsAsWritten(run), from);
    expect(validateField(small, r.values.notes!)).toBe("this file is larger than the 1 KiB this input takes");
  });

  it("keeps its file when the form is read again", () => {
    const uploaded = { kind: "uploaded" as const, id: "u1", filename: "release.md", size: 1234, sha256: sha };
    const kept = formValuesToKeep([notes, version], { notes: uploaded, version: "1.0" });
    expect(reconcilePrefill([notes, version], kept).values).toEqual({ notes: uploaded, version: "1.0" });
  });

  it("holds the run back while uploading, and names the inputs with no file", () => {
    const two: ParamSpec[] = [notes, { ...notes, name: "data", path: "data.csv" }, version];
    expect(fileFooterNote(two, { notes: { kind: "none" }, data: { kind: "none" }, version: "1" })).toEqual({
      kind: "upload",
      names: ["notes", "data"],
    });
    expect(
      fileFooterNote(two, { notes: { kind: "uploading", filename: "release.md" }, data: { kind: "none" }, version: "1" }),
    ).toEqual({ kind: "waiting", filename: "release.md" });
    expect(fileFooterNote([version], { version: "1" })).toBeNull();
  });
});

// The server's refusals of a dispatch put each launch-parameter problem on
// its own `  - ` line starting with the input's name, so each lands on its
// field: the exact texts the server sends for a file input.
describe("mapServerError", () => {
  const names = ["notes", "version"];
  const at = (line: string) => `invalid launch parameters:\n  - ${line}`;
  for (const line of [
    "`notes`: Run `0190f8a2000071fb8c00f11e5a7c9d41` has no file `notes` in this Project that this Run can reuse",
    "`notes`: the file of Run #4 has expired; upload the file again",
    "`notes`: the file of Run #4 is 5 bytes, more than the 4 this input takes",
    "`notes`: the file of Run #4 does not match its record; upload the file again",
    // The server's whole text: `FILE_INPUT_HINT` in scarab-pipeline params.rs.
    '`notes`: a file input takes `{"upload": "<id>"}` or `{"from_run": "<run id>", "param": "<input>"}`: ' +
      'upload the file with `POST /v1/repos/{org}/{repo}/uploads`, then pass `{"upload": "<id>"}`, ' +
      'or reuse a Run\'s file with `{"from_run": "<run id>", "param": "<input>"}`',
  ]) {
    it(`attaches \`${line.slice(10, 50)}…\` to the field`, () => {
      const m = mapServerError(at(line), names);
      expect(m.fieldErrors).toEqual({ notes: line.slice("`notes`: ".length) });
      expect(m.formError).toBeNull();
    });
  }

  it("keeps a message that names no input as the form's error", () => {
    expect(mapServerError("could not read the file of Run #4 now; try again later", names)).toEqual({
      fieldErrors: {},
      formError: "could not read the file of Run #4 now; try again later",
    });
  });
});

// A secret input. Kills: a value in the text that says it is not
// JSON; a trimmed or missing value sent; a value offered from an earlier run.
describe("a secret input", () => {
  const pw: ParamSpec = { name: "pw", type: "string", secret: true, required: true };
  const creds: ParamSpec = { ...pw, name: "creds", format: "json" };

  it("is checked without a word of the value", () => {
    expect(validateField(pw, "")).toBe("required");
    expect(validateField(pw, " p w\n")).toBeNull();
    expect(validateField(pw, " ")).toBeNull();
    expect(validateField(pw, "é".repeat(SECRET_MAX_BYTES / 2 + 1))).toContain("32 KiB");
    expect(validateField(creds, '{"a": "b"}')).toBeNull();
    for (const bad of ['{"a": hunter2}', '{"a": "hunter2"', "hunter2"]) {
      const why = validateField(creds, bad);
      expect(why).toContain("not valid JSON");
      expect(why).not.toContain("hunter");
    }
  });

  it("is sent exactly, and never comes from an earlier run", () => {
    expect(toRequestParams([pw], { pw: " x\n" })).toEqual({ pw: { secret: " x\n" } });
    expect(reconcilePrefill([pw], { pw: "28 characters" })).toMatchObject({ values: { pw: "" }, reset: [] });
    expect(reconcilePrefill([pw], { pw: { secret: "typed" } })).toMatchObject({ values: { pw: "typed" } });
  });

  // Kills: a secret number sent as an ordinary one, or without its zeros; a
  // secret file sent as an upload, or asked for by the upload footer.
  it("is a number or a file too", () => {
    const pin: ParamSpec = { name: "pin", type: "number", secret: true, required: true };
    expect(validateField(pin, "hunter2")).toBe("must be a decimal number");
    expect(toRequestParams([pin], { pin: "0042" })).toEqual({ pin: { secret: "0042" } });

    const cert: ParamSpec = { name: "cert", type: "file", secret: true, required: true };
    const file = { kind: "secret" as const, filename: "a.pem", size: 2, base64: "/wA=" };
    expect(validateField(cert, paramInitialValue(cert))).toBe("choose a file");
    expect(validateField(cert, { ...file, size: SECRET_MAX_BYTES + 1 })).toContain("32 KiB");
    expect(toRequestParams([cert], { cert: file })).toEqual({ cert: { secret_base64: "/wA=" } });
    expect(fileFooterNote([cert], { cert: "" })).toBeNull();
    const kept = formValuesToKeep([cert], { cert: file });
    expect(reconcilePrefill([cert], kept).values).toEqual({ cert: file });
  });

  it("says which steps get it, and whose they are", () => {
    expect(secretGoesTo([])).toBe("No step uses it.");
    expect(secretGoesTo([{ step: "a" }, { step: "b/c", library: "acme::x" }, { step: "d", plugin: "argo/wait" }])).toBe(
      "Goes to steps a, b/c (library acme::x) and d (plugin argo/wait) only.",
    );
  });
});
