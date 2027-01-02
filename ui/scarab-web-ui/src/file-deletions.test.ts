// Which files of a run a deletion covers, and what the Run page says of it.
import { describe, expect, it } from "vitest";
import type { FileDeletion, FileDeletionPreview } from "./api/runs";
import { blockedText, deletedText, deletionOf, deletionTitle, keptText, needingLabel, progressOf, reasonProblem } from "./file-deletions";

const kind = (k: string, more: object = {}) => ({ kind: k, state: "waiting", objects: 0, bytes: 0, kept: 0, needed_by: [], ...more });

const deletion = (more: Partial<FileDeletion> = {}): FileDeletion => ({
  id: "d",
  requested_by: { id: "u1", handle: "ada", display_name: "Ada" },
  requested_at: Date.UTC(2027, 0, 2, 12),
  reason: "a token was printed",
  run_status: "succeeded",
  run_ended_at: 0,
  approved_gate: false,
  deploy_run: false,
  late_artifacts: 0,
  attempts: { build: ["a1"] },
  last_version: 1,
  kinds: [kind("logs")],
  ...more,
});

const preview = (more: Partial<FileDeletionPreview> = {}): FileDeletionPreview => ({
  outputs_needed: 0,
  uploaded_files_needed: 0,
  needed_by: [],
  needed_by_more: false,
  outputs_finished_about: Date.UTC(2027, 0, 5, 12),
  caches: 0,
  run_status: "succeeded",
  approved_gate: false,
  deploy_run: false,
  ...more,
});

describe("deletionOf", () => {
  const a1 = { step: "build", attempt: "a1" };
  const a2 = { step: "build", attempt: "a2" };

  // Kills: the log of a try of a later rerun hidden for good.
  it("covers every try until it is finished, and then those the run had", () => {
    const open = [deletion()];
    const done = [deletion({ finished_at: 5 })];
    expect(deletionOf(open, "logs", a2)).toBe(open[0]);
    expect(deletionOf(done, "logs", a1)).toBe(done[0]);
    expect(deletionOf(done, "logs", a2)).toBeNull();
    expect(deletionOf(done, "logs", { version: 1 })).toBe(done[0]);
    expect(deletionOf(done, "logs", { version: 2 })).toBeNull();
    expect(deletionOf(done, "logs", "run")).toBe(done[0]);
  });

  it("covers only the kinds that were asked for", () => {
    expect(deletionOf([deletion()], "artifacts", a1)).toBeNull();
  });
});

describe("what the page says", () => {
  it("names who, what and when", () => {
    const d = deletion({ kinds: [kind("logs"), kind("artifacts"), kind("outputs")] });
    expect(deletionTitle(d)).toMatch(/^Ada deleted this run's logs, artifacts and stored outputs on /);
    expect(deletedText(d, "outputs")).toMatch(/^Ada deleted these stored outputs on .*before their retention ended\.$/);
  });

  // Kills: an output that is kept shown as deleted.
  it("says kept for now while another run needs a file", () => {
    expect(progressOf(kind("outputs", { state: "deleting", kept: 2, objects: 5 })).state).toBe("2 kept for now");
    expect(progressOf(kind("logs", { state: "finished", objects: 1, bytes: 10 }))).toEqual({
      kind: "Logs",
      state: "deleted",
      detail: "1 object, 10 B",
    });
    expect(progressOf(kind("artifacts", { note: "nobody can read them; their bytes go within minutes" })).detail).toBe(
      "their bytes go within minutes",
    );
  });

  it("names a needing run by its number, with its repository when that is another", () => {
    expect(needingLabel({ id: "x", repository: "web", number: 7 }, "web")).toBe("#7");
    expect(needingLabel({ id: "x", repository: "api", number: 7 }, "web")).toBe("api #7");
  });

  // Kills: a date although a run that has not ended needs an output.
  it("tells what stays and for how long the run is blocked", () => {
    expect(keptText(preview())).toBeNull();
    expect(keptText(preview({ outputs_needed: 1 }))).toMatch(/^1 stored output is kept for now/);
    expect(keptText(preview({ outputs_needed: 2, uploaded_files_needed: 1 }))).toMatch(
      /^2 stored outputs and 1 uploaded file are kept/,
    );
    expect(blockedText(preview())).toMatch(/kept until about .*2?5/);
    expect(blockedText(preview({ outputs_finished_about: undefined }))).toMatch(/as long as another run needs/);
    expect(blockedText(preview({ needed_by_more: true }))).toMatch(/, or longer\.$/);
  });

  it("refuses a reason the server refuses for its length, by character", () => {
    expect(reasonProblem("é".repeat(200))).toBeNull();
    expect(reasonProblem("😀".repeat(201))).toMatch(/201 characters/);
  });
});
