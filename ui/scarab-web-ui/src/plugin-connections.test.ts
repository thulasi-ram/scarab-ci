import { describe, expect, it } from "vitest";
import {
  connectionNameError,
  hostChanged,
  initialBaseUrl,
  journalConnectionHref,
  linkCell,
  MAX_CONNECTIONS_PER_SLOT,
  parseJournalConnectionKey,
  perConnectionLinks,
  pluginTab,
  pluginTabHref,
  removeRefusedLine,
  slotView,
  templateSetting,
  waitsChoosing,
} from "./plugin-connections";
import { journalEmptyText, journalParams } from "./plugins";

const slot = (o: Partial<Parameters<typeof slotView>[0]> = {}) => ({
  slot: "argocd",
  multiple: true,
  auth_schemes: ["bearer"],
  read_rules: [],
  connections: [{ name: "default" }, { name: "qa" }, { name: "staging" }],
  ...o,
});

describe("slotView", () => {
  it("counts a multiple slot against the cap and offers Add below it", () => {
    expect(slotView(slot())).toMatchObject({
      summary: "holds several connections · 3 of 32 · bearer",
      count: 3,
      full: false,
      canAdd: true,
    });
    const names = Array.from({ length: MAX_CONNECTIONS_PER_SLOT }, (_, i) => ({ name: `c${i}` }));
    expect(slotView(slot({ connections: names }))).toMatchObject({ full: true, canAdd: false });
  });
  it("offers a slot without multiple only its default, while it has none", () => {
    expect(slotView(slot({ multiple: false, connections: [{ name: "default" }] }))).toMatchObject({
      summary: "holds one connection, default · bearer",
      full: false,
      canAdd: false,
    });
    expect(slotView(slot({ multiple: false, connections: [] })).canAdd).toBe(true);
    expect(slotView(slot({ auth_schemes: ["none"] })).passthrough).toBe(true);
  });
});

describe("connectionNameError", () => {
  it("refuses a name that is not a DNS-1123 label at the field, and a taken one in the footer", () => {
    expect(connectionNameError("", "argocd", [])).toEqual({ field: null, taken: null });
    expect(connectionNameError("Dev_EU", "argocd", []).field).toBe(
      "Dev_EU is not a valid name: use lowercase letters, digits and -.",
    );
    expect(connectionNameError("-dev", "argocd", []).field).not.toBeNull();
    expect(connectionNameError("a".repeat(64), "argocd", []).field).not.toBeNull();
    expect(connectionNameError("staging", "argocd", ["default", "staging"])).toEqual({
      field: null,
      taken: "staging already exists in argocd. To change its destination or credential, rebind it.",
    });
    expect(connectionNameError("dev", "argocd", ["default", "staging"])).toEqual({ field: null, taken: null });
  });
});

describe("waitsChoosing", () => {
  it("groups open waits by the connection they chose in the slot; naming none is default", () => {
    const waits = [
      { id: 1, connections: { argocd: "default" } },
      { id: 2, connections: { argocd: "staging" } },
      { id: 3, connections: {} as Record<string, string> },
      { id: 4, connections: { grafana: "staging" } },
    ];
    expect(waitsChoosing(waits, "argocd", "staging").map((w) => w.id)).toEqual([2]);
    expect(waitsChoosing(waits, "argocd", "default").map((w) => w.id)).toEqual([1, 3, 4]);
    expect(removeRefusedLine("staging", 2)).toBe(
      "Refused: 2 waits chose staging. Remove it when they close, or reject them from their Runs. To stop its calls now, suspend it.",
    );
  });
});

describe("the journal filtered by connection", () => {
  it("sends the slot and the connection together, and only when one is picked", () => {
    expect(journalParams({ phase: "", deniedOnly: false, connection: "argocd/qa" })).toEqual({
      limit: 100,
      slot: "argocd",
      connection: "qa",
    });
    expect(journalParams({ phase: "", deniedOnly: false, connection: "" })).toEqual({ limit: 100 });
    expect(parseJournalConnectionKey("argocd")).toBeNull();
    expect(parseJournalConnectionKey("argocd/")).toBeNull();
    expect(journalEmptyText({ phase: "", deniedOnly: false, connection: "argocd/qa" })).toMatch(/match these filters/);
  });
  it("links a connection's Last call to its calls", () => {
    expect(journalConnectionHref("/orgs/acme/settings/plugins/4f2a/manage", "argocd", "qa")).toBe(
      "/orgs/acme/settings/plugins/4f2a/manage?tab=journal&calls=argocd%2Fqa",
    );
  });
});

describe("the tabs of a plugin's page", () => {
  it("opens the tab the address names, and the Journal for a link sent before there were tabs", () => {
    expect(pluginTab("", "")).toBe("overview");
    expect(pluginTab("?tab=connections", "")).toBe("connections");
    expect(pluginTab("?tab=nope", "")).toBe("overview");
    expect(pluginTab("?calls=argocd%2Fqa", "#broker-journal")).toBe("journal");
    expect(pluginTab("", "#broker-journal")).toBe("journal");
    expect(pluginTab("?tab=overview&calls=argocd%2Fqa", "")).toBe("overview");
  });
  it("leaves the journal's filter behind and keeps the rest of the address", () => {
    const at = "/orgs/acme/settings/plugins/4f2a/manage";
    expect(pluginTabHref(at, "?tab=journal&calls=argocd%2Fqa", "overview")).toBe(at);
    expect(pluginTabHref(at, "?palette=mono&tab=journal&calls=argocd%2Fqa", "connections")).toBe(
      `${at}?palette=mono&tab=connections`,
    );
  });
});

describe("per-connection links", () => {
  it("puts a link slot set per connection in its connection slot's table, one cell per connection", () => {
    const links = [
      {
        slot: "argocd-ui",
        per_connection_of: "argocd",
        connections: [
          { connection: "default", binding: { base_url: "https://argocd.acme.example:8443/ui" } },
          { connection: "qa", binding: null, last_base_url: "https://argocd-qa.old.example" },
        ],
      },
      { slot: "dashboard", per_connection_of: null, connections: [] },
    ];
    expect(perConnectionLinks(links, "argocd").map((l) => l.slot)).toEqual(["argocd-ui"]);
    expect(linkCell(links[0]!, "default")).toEqual({
      url: "https://argocd.acme.example:8443/ui",
      host: "argocd.acme.example:8443",
      last: null,
    });
    expect(linkCell(links[0]!, "qa")).toEqual({ url: null, host: null, last: "https://argocd-qa.old.example" });
    expect(linkCell(links[0]!, "staging")).toEqual({ url: null, host: null, last: null });
  });
});

// Kills: a form that sends the template bound before an upgrade, which the
// server refuses; a fixed host replaced by the template; a slot shown as
// bound while the broker refuses its requests.
describe("a passthrough slot's host", () => {
  const TEMPLATE = "https://sessions.{region}.vendor.example";
  const OLD = "https://old.{region}.vendor.example";
  const FIXED = "https://proxy.example";
  const declares = (template: string | null, scheme = "none") => ({
    auth_schemes: [scheme],
    base_url_template: template,
  });

  it.each([
    ["the template declared now", declares(TEMPLATE), TEMPLATE, false, TEMPLATE],
    ["a fixed host", declares(TEMPLATE), FIXED, false, FIXED],
    ["a template no longer declared", declares(TEMPLATE), OLD, true, TEMPLATE],
    ["a template, and none declared", declares(null), OLD, true, ""],
    ["nothing", declares(TEMPLATE), undefined, false, TEMPLATE],
    ["nothing, and none declared", declares(null), undefined, false, ""],
    ["a brace in a bearer slot's path", declares(null, "bearer"), `${FIXED}/{x}`, false, `${FIXED}/{x}`],
  ])("bound to %s", (_, slot, bound, changed, starts) => {
    expect(bound !== undefined && hostChanged(slot, bound)).toBe(changed);
    expect(initialBaseUrl(slot, bound)).toBe(starts);
  });

  it("names the setting that fills in the template", () => {
    expect(templateSetting(TEMPLATE)).toBe("region");
    expect(templateSetting(FIXED)).toBe("");
  });
});
