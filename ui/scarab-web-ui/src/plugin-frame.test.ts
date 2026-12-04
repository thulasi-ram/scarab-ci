// The Run page's side of a Plugin frame: what it takes from the frame, how
// tall it lets the frame be, which links it opens, and what it tells it.
import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import { errorCode } from "./api/pluginFrames";
import {
  FrameSessionCache,
  REMINT_BACKOFF_CAP_MS,
  REMINT_FLOOR_MS,
  REMINT_MAX_FAILURES,
  THEME_TOKENS,
  acceptFrameMessage,
  clampHeight,
  frameContext,
  frameGateState,
  frameKey,
  goneState,
  linkTarget,
  mintRefusal,
  parseFrameMessage,
  refusedRemintDelay,
  remintDelay,
  remintRetryDelay,
  sessionUsable,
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
    expect(parseFrameMessage({ type: "scarab:token-refused", v: 1 })).toEqual({ type: "scarab:token-refused" });
    expect(parseFrameMessage({ type: "scarab:token-refused", v: 2 })).toBeNull();
  });

  it("a refused token is taken only from the frame's own window", () => {
    const data = { type: "scarab:token-refused", v: 1 };
    expect(acceptFrameMessage({ source: frame, data }, frame)).toEqual({ type: "scarab:token-refused" });
    expect(acceptFrameMessage({ source: other, data }, frame)).toBeNull();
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

  it("is not changed by something that is not a number, or at a point the page does not know", () => {
    expect(clampHeight("step_panel", "300")).toBeNull();
    expect(clampHeight("step_panel", Number.NaN)).toBeNull();
    expect(clampHeight("org_tab", 300)).toBeNull();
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
  const gate = (id: string, status: string, gate_state: string | null = "open") => ({
    id,
    status,
    gate_state,
    plugin_gate: { releaser: "plugin:argocd-prod", plugin_state: "enabled" },
  });
  const theme = { mode: "dark", palette: "emerald", tokens: { "--emerald": "#2ea77f" } };
  const session = { token: "tok-1", expires_at: 600_000 };

  it("says where a gate stands in the server's words, as sent", () => {
    for (const state of ["not_reached", "open", "passed", "failed", "expired", "cancelled", "skipped", "a-state-added-later"]) {
      expect(frameGateState(gate("live", "pending", state))).toBe(state);
    }
    expect(frameGateState(gate("live", "pending", null))).toBeNull();
    expect(frameGateState({ id: "live", status: "pending" })).toBeNull();
    // The step's own status does not change it: the server's value stands.
    expect(frameGateState(gate("live", "failed", "cancelled"))).toBe("cancelled");
  });

  it("names the step for a step frame, and only the installation's gates for a run frame", () => {
    const steps = [
      gate("live", "pending"),
      { id: "build", status: "succeeded" },
      { id: "other", status: "pending", gate_state: "open", plugin_gate: { releaser: "plugin:someone-else" } },
      gate("again", "failed", "expired"),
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
    expect(all.gates).toEqual([
      { id: "live", status: "pending", gate_state: "open" },
      { id: "again", status: "failed", gate_state: "expired" },
    ]);
    expect(all.step).toBeUndefined();
    // Nothing the page does not show: no inputs, no outputs, no notes.
    expect(JSON.stringify(step)).not.toContain("plugin_gate");
  });
});

describe("a frame's session", () => {
  it("is re-minted a minute before its token ends, never sooner than the floor", () => {
    expect(remintDelay(600_000, 0)).toBe(540_000);
    expect(remintDelay(30_000, 0)).toBe(REMINT_FLOOR_MS);
    expect(remintDelay(0, 10_000)).toBe(REMINT_FLOOR_MS);
    // A clock far ahead of the server's does not make it mint in a loop.
    expect(remintDelay(600_000, 10_000_000)).toBe(REMINT_FLOOR_MS);
  });

  it("is reused only while more than a minute is left", () => {
    expect(sessionUsable(600_000, 0)).toBe(true);
    expect(sessionUsable(60_000, 0)).toBe(false);
    expect(sessionUsable(30_000, 0)).toBe(false);
  });

  it("tries a failing re-mint again later each time, up to a cap, then stops", () => {
    const waits: (number | null)[] = [];
    for (let n = 1; n <= REMINT_MAX_FAILURES + 1; n++) waits.push(remintRetryDelay(n));
    expect(waits[0]).toBe(REMINT_FLOOR_MS);
    expect(waits[1]).toBe(2 * REMINT_FLOOR_MS);
    for (let i = 1; i < REMINT_MAX_FAILURES; i++) expect(waits[i]!).toBeGreaterThanOrEqual(waits[i - 1]!);
    for (const w of waits.slice(0, REMINT_MAX_FAILURES)) expect(w!).toBeLessThanOrEqual(REMINT_BACKOFF_CAP_MS);
    expect(waits[REMINT_MAX_FAILURES]).toBeNull();
  });

  it("re-mints for a refused token at once, then at most once every 10 seconds", () => {
    expect(refusedRemintDelay(null, 50_000)).toBe(0);
    expect(refusedRemintDelay(50_000, 50_000)).toBe(10_000);
    expect(refusedRemintDelay(50_000, 57_000)).toBe(3_000);
    expect(refusedRemintDelay(50_000, 70_000)).toBe(0);
  });

  it("reads a refused mint", () => {
    // No browser login session: dev-insecure auth, or a session that ended.
    expect(mintRefusal(401, null)).toBe("signin");
    // Signed in, but the viewer may not read the Run (any more).
    expect(mintRefusal(403, null)).toBe("forbidden");
    expect(mintRefusal(503, "plugin_held")).toBe("held");
    expect(mintRefusal(503, "plugin_killed")).toBe("off");
    // A 503 that names no reason, a limit, a server error or no answer may pass.
    expect(mintRefusal(503, null)).toBe("retry");
    expect(mintRefusal(429, null)).toBe("retry");
    expect(mintRefusal(500, null)).toBe("retry");
    expect(mintRefusal(0, null)).toBe("retry");
    expect(mintRefusal(404, null)).toBe("error");
    expect(mintRefusal(400, null)).toBe("error");
  });

  it("reads the code of a JSON refusal, and none from plain text", () => {
    expect(errorCode('{"code":"plugin_held","message":"held"}')).toBe("plugin_held");
    expect(errorCode("plugin installation is killed")).toBeNull();
    expect(errorCode('{"code":7}')).toBeNull();
    expect(errorCode("")).toBeNull();
  });

  it("is keyed by its Run, so the same frame of another Run is another key", () => {
    const f = { installation_id: "i1", point: "step_panel", step: "live" };
    expect(frameKey("r1", f)).toBe(frameKey("r1", { ...f }));
    expect(frameKey("r1", f)).not.toBe(frameKey("r2", f));
    expect(frameKey("r1", f)).not.toBe(frameKey("r1", { ...f, step: "other" }));
  });

  it("is uninstalled once its gate names no installation state, off when killed, held when still enabled", () => {
    expect(goneState(null, true)).toBe("uninstalled");
    expect(goneState("killed", true)).toBe("off");
    expect(goneState("enabled", true)).toBe("held");
    expect(goneState(null, false)).toBe("off");
  });
});

describe("the frame session cache", () => {
  it("hands a session back only to the viewer who minted it", () => {
    const c = new FrameSessionCache<string>();
    c.set("ann", "r1|f", "ann-session");
    expect(c.get("ann", "r1|f")).toBe("ann-session");
    expect(c.get("bob", "r1|f")).toBeUndefined();
    expect(c.get(null, "r1|f")).toBeUndefined();
  });

  it("forgets the last viewer's sessions when another viewer mints", () => {
    const c = new FrameSessionCache<string>();
    c.set("ann", "r1|f", "ann-session");
    c.set("bob", "r1|g", "bob-session");
    expect(c.get("ann", "r1|f")).toBeUndefined();
    expect(c.get("bob", "r1|f")).toBeUndefined();
    expect(c.size).toBe(1);
  });

  it("keeps nothing for a viewer who is not known, and forgets everything on clear", () => {
    const c = new FrameSessionCache<string>();
    c.set(null, "r1|f", "s");
    c.set("", "r1|f", "s");
    expect(c.size).toBe(0);
    c.set("ann", "r1|f", "s");
    c.clear();
    expect(c.size).toBe(0);
    expect(c.get("ann", "r1|f")).toBeUndefined();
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
