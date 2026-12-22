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
  linkBase,
  linkTarget,
  LINK_OPEN_EVERY_MS,
  mayOpenLink,
  mintRefusal,
  openLinkBase,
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
      { type: "scarab:open-link", v: 1, url: "https://x.test/" },
      { type: "scarab:open-link", v: 1, link: "dashboard" },
      { type: "scarab:open-link", v: 1, link: "dashboard", path: ["/x"] },
      { type: "scarab:open-link", v: 1, link: 1, path: "/x" },
      { type: "scarab:open-link", v: 1, link: "dashboard", path: "/x", connection: 7 },
      { type: "scarab:open-link", v: 1, link: "dashboard", path: "/x", connection: null },
    ]) {
      expect(parseFrameMessage(data)).toBeNull();
    }
    expect(parseFrameMessage({ type: "scarab:resize", v: 1, height: 240 })).toEqual({ type: "scarab:resize", height: 240 });
    expect(parseFrameMessage({ type: "scarab:open-link", v: 1, link: "dashboard", path: "/apps/x" })).toEqual({
      type: "scarab:open-link",
      link: "dashboard",
      path: "/apps/x",
    });
    expect(parseFrameMessage({ type: "scarab:open-link", v: 1, link: "dashboard", path: "/apps/x", connection: "qa" })).toEqual({
      type: "scarab:open-link",
      link: "dashboard",
      path: "/apps/x",
      connection: "qa",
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
  const root = "https://argocd.example.com";
  const prefixed = "https://argocd.example.com/argo";

  it("opens a path under a bound slot's base URL", () => {
    expect(linkTarget(root, "/applications/payments")).toBe("https://argocd.example.com/applications/payments");
    expect(linkTarget(prefixed, "/applications/payments")).toBe(
      "https://argocd.example.com/argo/applications/payments",
    );
    expect(linkTarget("http://rollouts.internal:8080", "/rollouts/x")).toBe("http://rollouts.internal:8080/rollouts/x");
  });

  it("keeps a query and a fragment", () => {
    expect(linkTarget(root, "/applications/x?ns=a&view=tree#node")).toBe(
      "https://argocd.example.com/applications/x?ns=a&view=tree#node",
    );
    expect(linkTarget(prefixed, "/?x=1")).toBe("https://argocd.example.com/argo/?x=1");
  });

  it("never walks out of a base URL's path", () => {
    for (const path of ["/../x", "/%2e%2e/x", "/%2E%2E/x", "/.%2e/x", "/a/../../x"]) {
      expect(linkTarget(prefixed, path)).toBeNull();
    }
    // A base with no path: `..` lands on the same origin, which is still
    // under it.
    expect(linkTarget(root, "/../x")).toBe("https://argocd.example.com/x");
  });

  it("is ignored for a path that could leave the origin or reads two ways", () => {
    for (const path of [
      "//evil.example",
      "//evil.example/x",
      "/\\evil.example",
      "/\\/evil.example",
      "/\t/evil.example",
      "/x\n",
      "/x\r",
      "/x y",
      "/x\u00a0y",
      "/x\u0000",
      "/x\u007f",
      "applications/payments",
      "",
      "javascript:alert(1)",
      "https://evil.example/",
    ]) {
      expect(linkTarget(root, path), JSON.stringify(path)).toBeNull();
      expect(linkTarget(prefixed, path), JSON.stringify(path)).toBeNull();
    }
  });

  it("is ignored when the path is longer than 2048 characters", () => {
    expect(linkTarget(root, `/${"a".repeat(2047)}`)).toBe(`https://argocd.example.com/${"a".repeat(2047)}`);
    expect(linkTarget(root, `/${"a".repeat(2048)}`)).toBeNull();
  });

  it("stays on the base's host when the path looks like userinfo", () => {
    for (const base of [root, prefixed]) {
      const target = linkTarget(base, "/@evil.example");
      expect(target).not.toBeNull();
      const u = new URL(target!);
      expect(u.origin).toBe("https://argocd.example.com");
      expect(u.username).toBe("");
    }
  });

  it("is ignored when the path before its query holds an encoded separator, dot or percent, or a `;`", () => {
    for (const path of [
      "/a%2fb",
      "/a%2Fb",
      "/a%5cb",
      "/a%5Cb",
      "/%2e%2e/x",
      "/%2E./x",
      "/a%252e%252e/x",
      "/a%25",
      "/a;b",
      "/..;/x",
      "/x;jsessionid=1",
    ]) {
      expect(linkTarget(root, path), path).toBeNull();
      expect(linkTarget(prefixed, path), path).toBeNull();
    }
    // In the query or the fragment they are kept.
    expect(linkTarget(prefixed, "/apps?name=a%2Fb;c%2e#x%25")).toBe(
      "https://argocd.example.com/argo/apps?name=a%2Fb;c%2e#x%25",
    );
    expect(linkTarget(root, "/apps#a;b%2f")).toBe("https://argocd.example.com/apps#a;b%2f");
    // A percent-encoded character of another kind is kept.
    expect(linkTarget(prefixed, "/applications/a%20b")).toBe("https://argocd.example.com/argo/applications/a%20b");
  });

  it("is never opened under a base URL that is not http(s)", () => {
    expect(linkTarget("javascript:alert(1)", "/x")).toBeNull();
    expect(linkTarget("data:text/html,x", "/x")).toBeNull();
    expect(linkTarget("not a url", "/x")).toBeNull();
    expect(linkTarget("https://user:pw@argocd.example.com", "/x")).toBeNull();
  });

  it("is never opened under a base URL with a `?` or `#`, even an empty one", () => {
    for (const base of [
      "https://argocd.example.com?",
      "https://argocd.example.com#",
      "https://argocd.example.com/argo?",
      "https://argocd.example.com/argo/#",
      "https://argocd.example.com/?x=1",
    ]) {
      expect(linkTarget(base, "/x"), base).toBeNull();
    }
  });

  it("names a bound slot; an unknown slot, or a name of an object's own machinery, gets nothing", () => {
    const links = { dashboard: root };
    expect(linkBase(links, "dashboard")).toBe(root);
    for (const slot of ["docs", "__proto__", "constructor", "toString", "hasOwnProperty", ""]) {
      expect(linkBase(links, slot), slot).toBeNull();
    }
    expect(linkBase(null, "dashboard")).toBeNull();
    expect(linkBase(undefined, "dashboard")).toBeNull();
  });

  it("names a connection only for a slot bound per connection, and never falls back to the other binding", () => {
    const qa = "https://argocd-qa.example.com";
    const session = { links: { docs: root }, connection_links: { dashboard: { qa } } };
    expect(openLinkBase(session, { link: "dashboard", connection: "qa" })).toBe(qa);
    expect(openLinkBase(session, { link: "docs" })).toBe(root);
    // A connection the mint did not give, a plain slot named with a
    // connection, and a per-connection slot named without one open nothing.
    expect(openLinkBase(session, { link: "dashboard", connection: "staging" })).toBeNull();
    expect(openLinkBase(session, { link: "docs", connection: "qa" })).toBeNull();
    expect(openLinkBase(session, { link: "dashboard" })).toBeNull();
    for (const name of ["__proto__", "constructor", "toString"]) {
      expect(openLinkBase(session, { link: "dashboard", connection: name }), name).toBeNull();
      expect(openLinkBase(session, { link: name, connection: "qa" }), name).toBeNull();
    }
    expect(openLinkBase(null, { link: "dashboard", connection: "qa" })).toBeNull();
  });
});

describe("whether a frame's link opens", () => {
  const ok = { ready: true, activation: true, focused: true, lastOpenAt: null, now: 10_000 };

  it("opens right after a click in a ready frame", () => {
    expect(mayOpenLink(ok)).toBe(true);
  });

  it("is ignored before the frame is ready, without a click, or when another element has focus", () => {
    expect(mayOpenLink({ ...ok, ready: false })).toBe(false);
    expect(mayOpenLink({ ...ok, activation: false })).toBe(false);
    expect(mayOpenLink({ ...ok, focused: false })).toBe(false);
  });

  it("relies on focus alone where the browser reports no user activation", () => {
    expect(mayOpenLink({ ...ok, activation: undefined })).toBe(true);
    expect(mayOpenLink({ ...ok, activation: undefined, focused: false })).toBe(false);
  });

  it("opens at most one link a second per frame", () => {
    expect(mayOpenLink({ ...ok, lastOpenAt: 10_000 - LINK_OPEN_EVERY_MS + 1 })).toBe(false);
    expect(mayOpenLink({ ...ok, lastOpenAt: 10_000 - LINK_OPEN_EVERY_MS })).toBe(true);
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
      links: [],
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

  it("names the bound link slots, never their URLs", () => {
    const run = { id: "r1", status: "suspended", steps: [gate("live", "pending")] };
    const linked = { ...session, links: { docs: "https://docs.example.com", dashboard: "https://argocd.example.com/argo" } };
    const ctx = frameContext({ point: "step_panel", name: "argocd-prod", run, step: run.steps[0]!, theme, session: linked });
    expect(ctx.links).toEqual(["dashboard", "docs"]);
    expect(JSON.stringify(ctx)).not.toContain("example.com");
    expect(ctx.connection_links).toBeUndefined();
  });

  it("names each gate's chosen connections, and a run panel's per-connection link slots without their URLs", () => {
    const chose = (id: string, connections: Record<string, string>) => ({
      ...gate(id, "pending"),
      plugin_gate: { releaser: "plugin:argocd-prod", plugin_state: "enabled", connections },
    });
    const run = { id: "r1", status: "suspended", steps: [chose("live-qa", { argocd: "qa" }), chose("live-dev", { argocd: "dev" })] };
    const linked = {
      ...session,
      connection_links: {
        dashboard: { qa: "https://argocd-qa.example.com", dev: "https://argocd-dev.example.com" },
        empty: {},
      },
    };
    const ctx = frameContext({ point: "run_panel", name: "argocd-prod", run, step: null, theme, session: linked });
    expect(ctx.gates).toEqual([
      { id: "live-qa", status: "pending", gate_state: "open", connections: { argocd: "qa" } },
      { id: "live-dev", status: "pending", gate_state: "open", connections: { argocd: "dev" } },
    ]);
    expect(ctx.connection_links).toEqual({ dashboard: ["dev", "qa"] });
    expect(JSON.stringify(ctx)).not.toContain("example.com");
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
    expect(mintRefusal(503, "plugin_unreadable")).toBe("unreadable");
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
    expect(goneState("unreadable", true)).toBe("unreadable");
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
