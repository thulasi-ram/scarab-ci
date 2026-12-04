// The Run page's side of a Plugin frame: what it takes from the frame, how
// tall it lets the frame be, which links it opens, and what it tells it.
import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import {
  THEME_TOKENS,
  acceptFrameMessage,
  clampHeight,
  frameContext,
  frameGateState,
  goneState,
  linkTarget,
  parseFrameMessage,
  probeVerdict,
  remintDelay,
  themeTokens,
  uiContributionLine,
} from "./plugin-frame";

describe("messages from a frame", () => {
  const frame = { name: "the iframe's window" };
  const other = { name: "another window" };

  it("are taken only from the frame's own window", () => {
    const data = { type: "scarab:ready", v: 1 };
    expect(acceptFrameMessage({ source: frame, data }, frame)).toEqual({ type: "scarab:ready" });
    expect(acceptFrameMessage({ source: other, data }, frame)).toBeNull();
    expect(acceptFrameMessage({ source: null, data }, frame)).toBeNull();
    // Before the iframe has a window, nothing is its message.
    expect(acceptFrameMessage({ source: null, data }, null)).toBeNull();
  });

  it("must carry bridge version 1", () => {
    expect(parseFrameMessage({ type: "scarab:ready" })).toBeNull();
    expect(parseFrameMessage({ type: "scarab:ready", v: 2 })).toBeNull();
    expect(parseFrameMessage({ type: "scarab:ready", v: "1" })).toBeNull();
  });

  it("are ignored when their type is unknown or a field has the wrong type", () => {
    for (const data of [
      null,
      "scarab:ready",
      [{ type: "scarab:ready", v: 1 }],
      { type: "scarab:context", v: 1 },
      { type: "scarab:navigate", v: 1, url: "https://x.test" },
      { type: "scarab:resize", v: 1, height: "300" },
      { type: "scarab:resize", v: 1, height: Number.NaN },
      { type: "scarab:resize", v: 1, height: Number.POSITIVE_INFINITY },
      { type: "scarab:open-link", v: 1, url: { href: "https://x.test" } },
    ]) {
      expect(parseFrameMessage(data)).toBeNull();
    }
    expect(parseFrameMessage({ type: "scarab:resize", v: 1, height: 240 })).toEqual({ type: "scarab:resize", height: 240 });
    expect(parseFrameMessage({ type: "scarab:open-link", v: 1, url: "https://a.test/" })).toEqual({
      type: "scarab:open-link",
      url: "https://a.test/",
    });
  });
});

describe("a frame's height", () => {
  it("is held to its point's range", () => {
    expect(clampHeight("step_panel", 10)).toBe(80);
    expect(clampHeight("step_panel", 300.4)).toBe(300);
    expect(clampHeight("step_panel", 99999)).toBe(1200);
    expect(clampHeight("run_panel", 0)).toBe(48);
    expect(clampHeight("run_panel", -500)).toBe(48);
    expect(clampHeight("run_panel", 2000)).toBe(480);
    expect(clampHeight("run_panel", 120)).toBe(120);
  });

  it("is not changed by something that is not a number", () => {
    expect(clampHeight("step_panel", "300")).toBeNull();
    expect(clampHeight("step_panel", Number.NaN)).toBeNull();
  });
});

describe("a link a frame asks to open", () => {
  const origins = ["https://argocd.example.com", "http://rollouts.internal:8080"];

  it("opens when its origin is exactly a connection host", () => {
    expect(linkTarget("https://argocd.example.com/applications/payments", origins)).toBe(
      "https://argocd.example.com/applications/payments",
    );
    expect(linkTarget("http://rollouts.internal:8080/rollouts/x?ns=a", origins)).toBe(
      "http://rollouts.internal:8080/rollouts/x?ns=a",
    );
  });

  it("is ignored for any other origin", () => {
    for (const url of [
      "https://argocd.example.com.evil.test/",
      "https://argocd.example.com@evil.test/",
      "https://evil.test/https://argocd.example.com",
      "http://argocd.example.com/",
      "https://argocd.example.com:8443/",
      "http://rollouts.internal/",
      "https://sub.argocd.example.com/",
    ]) {
      expect(linkTarget(url, origins)).toBeNull();
    }
  });

  it("is ignored when it is not an absolute http(s) URL", () => {
    for (const url of [
      "/v1/runs",
      "applications/payments",
      "//argocd.example.com/x",
      "javascript:alert(1)",
      "data:text/html,<script>alert(1)</script>",
      "blob:https://argocd.example.com/1234",
      "file:///etc/passwd",
      "",
    ]) {
      expect(linkTarget(url, origins)).toBeNull();
    }
  });

  it("is ignored when it carries credentials, even to a listed host", () => {
    expect(linkTarget("https://user:pw@argocd.example.com/", origins)).toBeNull();
  });

  it("is never opened when no origin is listed", () => {
    expect(linkTarget("https://argocd.example.com/", [])).toBeNull();
    expect(linkTarget("https://argocd.example.com/", ["not a url", "javascript:x"])).toBeNull();
  });
});

describe("the theme a frame is sent", () => {
  it("names every custom property styles.css declares for a mode or palette", () => {
    const css = readFileSync(new URL("./styles.css", import.meta.url), "utf8").replace(/\/\*[\s\S]*?\*\//g, "");
    const declared = new Set<string>();
    for (const [, selector, body] of css.matchAll(/([^{}]+)\{([^{}]*)\}/g)) {
      if (!/:root|\[data-theme|\[data-palette/.test(selector!)) continue;
      for (const [, name] of body!.matchAll(/(--[a-z0-9-]+)\s*:/g)) declared.add(name!);
    }
    expect(declared.size).toBeGreaterThan(30);
    expect([...THEME_TOKENS].sort()).toEqual([...declared].sort());
  });

  it("leaves out a token that reads empty", () => {
    expect(themeTokens((n) => (n === "--emerald" ? " #137a52 " : ""))).toEqual({ "--emerald": "#137a52" });
  });
});

describe("the context a frame is sent", () => {
  const gate = (id: string, status: string, extra: Record<string, unknown> = {}) => ({
    id,
    status,
    plugin_gate: { releaser: "plugin:argocd-prod", plugin_state: "enabled", waiting_since: 1000 },
    ...extra,
  });
  const theme = { mode: "dark", palette: "emerald", tokens: { "--emerald": "#2ea77f" } };
  const session = { token: "tok-1", expires_at: 600_000 };

  it("says where a gate stands", () => {
    expect(frameGateState(gate("live", "pending"))).toBe("open");
    expect(frameGateState({ ...gate("live", "pending"), plugin_gate: { releaser: "plugin:argocd-prod", waiting_since: null } })).toBe(
      "not_reached",
    );
    expect(frameGateState(gate("live", "succeeded", { gate_resolution: { passed: true } }))).toBe("passed");
    expect(frameGateState(gate("live", "failed", { gate_resolution: { passed: false, reason: "rolled back" } }))).toBe("failed");
  });

  it("names the step for a step frame, and only the installation's gates for a run frame", () => {
    const steps = [
      gate("live", "pending"),
      { id: "build", status: "succeeded" },
      { ...gate("other", "pending"), plugin_gate: { releaser: "plugin:someone-else", waiting_since: 1 } },
    ];
    const run = { id: "r1", status: "suspended", steps };
    const step = frameContext({ point: "step_panel", name: "argocd-prod", run, step: steps[0]!, theme, session });
    expect(step).toEqual({
      point: "step_panel",
      run: { id: "r1", status: "suspended" },
      step: { id: "live", status: "pending", gate_state: "open" },
      theme,
      token: "tok-1",
      token_expires_at: 600_000,
    });
    const all = frameContext({ point: "run_panel", name: "argocd-prod", run, step: null, theme, session });
    expect(all.gates).toEqual([{ id: "live", status: "pending", gate_state: "open" }]);
    expect(all.step).toBeUndefined();
    // Nothing the page does not show: no inputs, no outputs, no notes.
    expect(JSON.stringify(step)).not.toContain("plugin_gate");
  });
});

describe("a frame's session", () => {
  it("is re-minted a minute before its token ends, never in the past", () => {
    expect(remintDelay(600_000, 0)).toBe(540_000);
    expect(remintDelay(30_000, 0)).toBe(0);
    expect(remintDelay(0, 10_000)).toBe(0);
  });

  it("reads a probe of a frame that never said it was ready", () => {
    expect(probeVerdict(404)).toBe("error");
    expect(probeVerdict(503)).toBe("off");
    expect(probeVerdict(200)).toBe("error");
    expect(probeVerdict(502)).toBe("error");
    expect(probeVerdict(0)).toBe("error");
  });

  it("is uninstalled once its gate names no installation state, else turned off", () => {
    expect(goneState(null, true)).toBe("uninstalled");
    expect(goneState("killed", true)).toBe("off");
    expect(goneState("enabled", true)).toBe("off");
    expect(goneState(null, false)).toBe("off");
  });
});

describe("the review line for a UI contribution", () => {
  it("says where it shows and what it cannot do", () => {
    expect(uiContributionLine("step_panel")).toBe(
      "Adds UI below the panel of its gate steps. It runs sandboxed: it cannot act as you or read Scarab.",
    );
    expect(uiContributionLine("run_panel")).toContain("below the step graph");
  });
});
