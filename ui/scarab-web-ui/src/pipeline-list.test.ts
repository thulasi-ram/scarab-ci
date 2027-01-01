import { afterEach, describe, expect, it, vi } from "vitest";
import type { CatalogEntry, PipelineRecentRuns } from "./api/runs";
import {
  firstPicked,
  groupOfPicked,
  lastRunText,
  pipelineGroups,
  pipelineRows,
  readClosed,
  roughTime,
  rowAge,
  writeClosed,
} from "./pipeline-list";

const entry = (name: string, more: Partial<CatalogEntry> = {}): CatalogEntry => ({ name, manual: true, api: false, ...more });
const recentOf = (o: Partial<PipelineRecentRuns>): PipelineRecentRuns => ({
  pipelines: [],
  more: false,
  your_pipelines: [],
  your_refs: [],
  ...o,
});
const names = (catalog: CatalogEntry[], recent: PipelineRecentRuns | null = null, query = "") =>
  pipelineGroups(pipelineRows(catalog, recent).rows, recent, query).map((g) => [
    g.title,
    ...g.rows.map((r) => r.entry.name),
  ]);

describe("the pipeline list", () => {
  /** Kills: "Other" sorted among the categories; two headings for `deploy`
   * and `Deploy`; a category called "Other" beside the pipelines with none. */
  it("puts pipelines under their categories A to Z, the rest last", () => {
    expect(
      names([
        entry("z"),
        entry("b", { display_category: "Deploy" }),
        entry("a", { display_category: "deploy" }),
        entry("t", { display_category: "Zoo" }),
        entry("o", { display_category: "Other" }),
      ]),
    ).toEqual([["deploy", "a", "b"], ["Zoo", "t"], ["Other", "o", "z"]]);
    expect(names([entry("b"), entry("a")])).toEqual([["All pipelines", "a", "b"]]);
  });

  /** A run carries the file's `name:`. Kills: matching runs by the file name,
   * which shows "never" for every pipeline that has one; and a pipeline this
   * branch does not have offered from the viewer's runs. */
  it("finds a pipeline's runs by the name they carry", () => {
    const recent = recentOf({
      pipelines: [
        {
          pipeline: "Ship it",
          runs: [{ id: "r", status: "succeeded", created_at: Date.now() - 7_200_000, duration_ms: 1 }],
          usual_duration_ms: 540_000,
        },
      ],
      your_pipelines: [{ pipeline: "gone", at: 2 }, { pipeline: "Ship it", at: 1 }],
    });
    const catalog = [entry("ci"), entry("deploy", { run_name: "Ship it" })];
    expect(names(catalog, recent)).toEqual([["Recently run by you", "deploy"], ["All pipelines", "ci", "deploy"]]);
    expect(names(catalog, recent, "SHIP")).toEqual([["1 match", "deploy"]]);
    const [ci, deploy] = pipelineRows(catalog, recent).rows;
    expect([rowAge(ci!), lastRunText(ci!)]).toEqual(["never", "Never run"]);
    expect([rowAge(deploy!), lastRunText(deploy!)]).toEqual(["2h", "Succeeded 2h ago, usually finishes in 9 min"]);
  });

  /** Kills: Enter on "dep" opening `bump-deps` instead of `deploy`. */
  it("finds names that start with the search first", () => {
    expect(names([entry("bump-deps"), entry("deploy")], null, "dep")).toEqual([["2 matches", "deploy", "bump-deps"]]);
  });

  /** Kills: "never" for a pipeline that the answer left out, or when the runs
   * could not be read. */
  it("does not say a pipeline never ran when it does not know", () => {
    for (const recent of [null, recentOf({ more: true })]) {
      const [row] = pipelineRows([entry("ci")], recent).rows;
      expect([rowAge(row!), lastRunText(row!)]).toEqual(["", ""]);
    }
  });

  /** Kills: a pipeline in two lists shown as picked in both, and in neither
   * once the search it was picked from is cleared. */
  it("marks the picked pipeline in one group", () => {
    const recent = recentOf({ your_pipelines: [{ pipeline: "a", at: 1 }] });
    const groups = pipelineGroups(pipelineRows([entry("a", { display_category: "X" })], recent).rows, recent, "");
    expect(groupOfPicked(groups, { name: "a", group: "you" })).toBe("you");
    expect(groupOfPicked(groups, { name: "a", group: "found" })).toBe("category:x");
    expect(firstPicked(groups)).toEqual({ name: "a", group: "you" });
  });

  it("rounds a usual duration", () => {
    expect([400, 45_000, 540_000, 3_600_000, 4_800_000].map(roughTime)).toEqual(["1 s", "45 s", "9 min", "1 h", "1 h 20 min"]);
  });
});

describe("closed categories", () => {
  afterEach(() => vi.unstubAllGlobals());

  /** Kills: a throw that takes the page down when storage is off or holds
   * something else. */
  it("are remembered by repository, and storage that refuses is no error", () => {
    const held = new Map<string, string>();
    vi.stubGlobal("localStorage", {
      getItem: (k: string) => held.get(k) ?? null,
      setItem: (k: string, v: string) => void held.set(k, v),
      removeItem: (k: string) => void held.delete(k),
    });
    writeClosed("acme/web", ["category:data"]);
    expect([readClosed("acme/web"), readClosed("acme/api")]).toEqual([["category:data"], []]);
    held.set("scarab-closed-categories:acme/api", "{nope");
    expect(readClosed("acme/api")).toEqual([]);
    vi.stubGlobal("localStorage", {
      getItem: () => {
        throw new Error("off");
      },
    });
    expect(readClosed("acme/web")).toEqual([]);
    writeClosed("acme/web", ["x"]);
  });
});
