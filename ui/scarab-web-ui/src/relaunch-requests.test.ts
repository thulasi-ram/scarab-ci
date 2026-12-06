// "New run with these inputs": from a run's recorded trigger and inputs to
// the dispatch body the Run dialog sends. The server suite posts the same
// bodies (relaunch_contract.rs): a change to either side fails one of them.
import { describe, expect, it } from "vitest";
import contract from "./fixtures/relaunch-requests.json";
import { dispatchRequest, relaunchAt } from "./dispatch-request";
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
        pipeline: "deploy",
        params: toRequestParams(inputs, filled.values),
      });
      expect(body).toStrictEqual(c.body);
    });
  }
});
