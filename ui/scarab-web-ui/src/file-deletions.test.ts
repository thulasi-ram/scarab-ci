// Which files of a run a deletion covers, and what the Run page says of it.
import { describe, expect, it } from "vitest";
import type { FileDeletion, FileDeletionPreview } from "./api/runs";
import { consequences, deletedText, deletionOf, deletionTitle, needingLabel, progressOf, reasonProblem, shownKinds } from "./file-deletions";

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
  uploaded_files: 0,
  secret_inputs: 0,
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
  // Kills: "deleted" said of files that are still stored.
  it("names who, what and when, and says deleted only of what is", () => {
    const kinds = [kind("logs"), kind("artifacts", { state: "finished", objects: 1 }), kind("outputs")];
    const d = deletion({ kinds });
    expect(deletionTitle(d)).toMatch(/^Ada is deleting this run's logs, artifacts and stored outputs, asked on /);
    expect(deletionTitle({ ...d, finished_at: 5 })).toMatch(/^Ada deleted this run's logs, artifacts and /);
    expect(deletedText(d, "outputs")).toMatch(/^Ada asked on .* to delete these stored outputs\. Nobody can read them/);
    expect(deletedText(d, "artifacts")).toMatch(/^Ada deleted these artifacts on .*before their retention ended\.$/);
    const none = kind("outputs", { state: "finished" });
    expect(shownKinds(deletion({ kinds: [...kinds, none] }))).toEqual(kinds);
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

  // Kills: a date for a run that can never be rerun, or although nobody can tell one;
  // a note about a kind that is not selected.
  it("tells what happens with what is selected, and nothing of the rest", () => {
    const all = { logs: true, artifacts: true, outputs: true };
    const text = (more: Partial<FileDeletionPreview>, chosen = all) =>
      consequences(preview(more), chosen)
        .map((l) => l.text)
        .join("\n");
    expect(consequences(preview(), { logs: false, artifacts: false, outputs: false })).toEqual([]);
    expect(text({})).toMatch(/kept until about /);
    expect(text({ needed_by_more: true })).toMatch(/at the latest, unless one of those runs is pinned/);
    expect(text({ outputs_finished_about: undefined })).toMatch(/for as long as another run needs/);
    expect(text({ uploaded_files: 1 })).toMatch(/This run can never be rerun.*started with 1 uploaded file\./);
    expect(text({ uploaded_files: 1 })).not.toMatch(/until about/);
    expect(text({ secret_inputs: 2 })).toMatch(/until about .*\nA step that needs a secret .* can never be rerun/);
    expect(text({ outputs_needed: 2, uploaded_files_needed: 1 })).toMatch(/^2 stored outputs and 1 uploaded file are kept until /);
    const artifacts = { logs: false, artifacts: true, outputs: false };
    const busy = { outputs_needed: 2, caches: 1, uploaded_files: 1, outputs_from_others: 1 };
    expect(text(busy, artifacts)).toMatch(/^A copy of each artifact stays/);
    expect(text(busy, artifacts)).not.toMatch(/cache|never|earlier run|need/);
  });

  it("refuses a reason the server refuses for its length, by character", () => {
    expect(reasonProblem("é".repeat(200))).toBeNull();
    expect(reasonProblem("😀".repeat(201))).toMatch(/201 characters/);
  });
});
