// "New run with these inputs": from a run's recorded trigger and inputs to
// the dispatch body the Run dialog sends. The server suite posts the same
// bodies (relaunch_contract.rs): a change to either side fails one of them.
import { describe, expect, it } from "vitest";
import contract from "./fixtures/relaunch-requests.json";
import { dispatchRequest, relaunchAt, relaunchPipeline } from "./dispatch-request";
import { reconcilePrefill, toRequestParams, type ParamSpec } from "./params";

const inputs = contract.inputs as ParamSpec[];

describe("the body a new run with a run's inputs sends", () => {
  for (const c of contract.cases) {
    it(`for a ${c.name}`, () => {
      const start = relaunchAt(c.trigger);
      expect(start).not.toBeNull();
      const filled = reconcilePrefill(inputs, c.prior);
      expect(filled.dropped).toEqual([]);
      expect(filled.reset).toEqual([]);
      const body = dispatchRequest(start!.at, {
        sha: contract.sha,
        pipeline: relaunchPipeline(contract.run.pipeline, { recorded: true, path: contract.run.path })!,
        params: toRequestParams(inputs, filled.values),
      });
      expect(body).toStrictEqual(c.body);
    });
  }
});

// The run's `pipeline` is the file's `name:` when it has one, which the
// server cannot find a file by (flow audit 0.14.0 M2).
describe("the pipeline a new run with a run's inputs names", () => {
  it("is the file the run's manifest recorded, not its `name:`", () => {
    expect(relaunchPipeline("Deploy to prod", { recorded: true, path: ".scarab/deploy.yaml" })).toBe(
      ".scarab/deploy.yaml",
    );
  });
  it("is the run's pipeline when no file was recorded", () => {
    expect(relaunchPipeline("deploy", { recorded: false })).toBe("deploy");
    expect(relaunchPipeline("deploy", null)).toBe("deploy");
  });
  it("is nothing for an inline run", () => {
    expect(relaunchPipeline(undefined, { recorded: false })).toBeNull();
  });
});
