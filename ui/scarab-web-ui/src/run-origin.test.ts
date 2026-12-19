import { describe, it, expect } from "vitest";
import {
  clock,
  clockLow,
  expiryPercent,
  gateConnections,
  isYankRefusal,
  originParts,
  pluginGateState,
  rerunScope,
  rerunYank,
  yankNote,
} from "./run-origin";

const lib = (name: string, hash: string, yanked = false) => ({ kind: "library", name, content_hash: hash.repeat(64 / hash.length), yanked });

describe("origin line", () => {
  it("walks from the Pipeline file through each invocation to the Step", () => {
    const parts = originParts("deploy", {
      id: "ship/smoke/probe",
      origin: [lib("acme/deploy-helm", "5d"), lib("acme/http-probe", "2c", true)],
    });
    expect(parts.map((p) => p.text)).toEqual([
      ".scarab/deploy.yaml",
      "ship",
      "lib:acme/deploy-helm",
      "smoke",
      "lib:acme/http-probe",
      "probe",
    ]);
    expect(parts[2]).toMatchObject({ hash: "5d5d5d5d5d5d", yanked: false });
    expect(parts[4]).toMatchObject({ yanked: true });
    expect(originParts("deploy", { id: "test" })).toEqual([]);
    expect(
      originParts("deploy", { id: "live", origin: [{ kind: "plugin", name: "argocd-prod/wait-live", content_hash: "e4".repeat(32) }] }).map((p) => p.text),
    ).toEqual([".scarab/deploy.yaml", "live", "plugin:argocd-prod/wait-live"]);
  });
});

describe("plugin gate", () => {
  it("reads the server's state of the latest wait", () => {
    const g = (gate_state: string | null, plugin_state = "enabled") => ({ gate_state, plugin_gate: { plugin_state } });
    expect(pluginGateState(g("open"))).toBe("waiting");
    expect(pluginGateState(g("not_reached"))).toBe("waiting");
    expect(pluginGateState(g("open", "killed"))).toBe("killed");
    expect(pluginGateState(g("passed"))).toBe("released");
    expect(pluginGateState(g("failed"))).toBe("rejected");
    expect(pluginGateState(g("expired"))).toBe("expired");
    expect(pluginGateState(g("cancelled"))).toBe("cancelled");
    expect(pluginGateState(g("skipped"))).toBe("skipped");
  });
  it("shows a state it does not know, or none, as unknown", () => {
    expect(pluginGateState({ gate_state: "paused", plugin_gate: { plugin_state: "enabled" } })).toBe("unknown");
    expect(pluginGateState({ plugin_gate: { plugin_state: "enabled" } })).toBe("unknown");
    expect(pluginGateState({})).toBe("unknown");
    // A killed plugin does not make a decided gate look open again.
    expect(pluginGateState({ gate_state: "passed", plugin_gate: { plugin_state: "killed" } })).toBe("released");
  });
  it("counts down and fills its bar", () => {
    expect(clock(23 * 60_000 + 41_000)).toBe("23:41");
    expect(clock(3_600_000 + 5_000)).toBe("1:00:05");
    expect(clock(-5)).toBe("0:00");
    expect(expiryPercent(0, 1000, 250)).toBe(25);
    expect(expiryPercent(0, 1000, 5000)).toBe(100);
    expect(expiryPercent(10, 10, 5)).toBe(100);
    expect(clockLow(4 * 60_000)).toBe(true);
    expect(clockLow(6 * 60_000)).toBe(false);
  });
});

describe("yanked versions on the Run page", () => {
  const steps = [
    { id: "checkout/git", needs: [], status: "succeeded" },
    { id: "test", needs: ["checkout/git"], status: "succeeded" },
    { id: "charts/git", needs: ["test"], status: "failed" },
    { id: "ship/helm", needs: ["charts/git"], status: "not_run" },
  ];
  const y = { name: "scarab-ci::source::clone", content_hash: "a3c9e1f7b5d2".repeat(5) + "abcd", reason: "writes the token to the log", yanked_at: 0, steps: ["checkout/git", "charts/git"] };

  it("finds a Rerun that would launch a Step from a yanked version", () => {
    expect([...rerunScope("test", steps)]).toEqual(["test", "charts/git", "ship/helm"]);
    expect(rerunYank("test", steps, [y])).toBe(y);
    expect(rerunYank("ship/helm", steps, [y])).toBeNull();
    expect(rerunYank("test", steps, [])).toBeNull();
    expect(rerunYank(null, steps, [y])).toBeNull();
  });

  it("says what ran, what was refused and what to do", () => {
    const n = yankNote([y], steps, () => "14:05:02")!;
    expect(n).toMatch(/^lib:scarab-ci::source::clone a3c9e1f7b5d2 was yanked at 14:05:02: writes the token to the log\./);
    expect(n).toMatch(/checkout\/git had run\./);
    expect(n).toMatch(/charts\/git was refused at launch\./);
    expect(n).toMatch(/Start a new run/);
    expect(yankNote([], steps, String)).toBeNull();
    expect(isYankRefusal("step `charts/git` uses … which an org admin yanked")).toBe(true);
    expect(isYankRefusal("exit 1")).toBe(false);
  });
});

describe("plugin gate connection", () => {
  it("names one slot's connection without the slot, default included", () => {
    expect(gateConnections({ argocd: "qa" })).toEqual({ label: "connection", items: [{ slot: null, name: "qa" }] });
    expect(gateConnections({ argocd: "default" })).toEqual({ label: "connection", items: [{ slot: null, name: "default" }] });
  });
  it("names several by slot, in slot order", () => {
    expect(gateConnections({ vault: "default", argocd: "qa" })).toEqual({
      label: "connections",
      items: [
        { slot: "argocd", name: "qa" },
        { slot: "vault", name: "default" },
      ],
    });
  });
  it("shows nothing for an installation with no connection slot", () => {
    expect(gateConnections({})).toBeNull();
    expect(gateConnections(null)).toBeNull();
    expect(gateConnections(undefined)).toBeNull();
  });
});
