import { describe, expect, it } from "vitest";
import {
  clampPage,
  enableNote,
  orgPageHref,
  orgRunStats,
  pageCount,
  pageSpan,
  paginate,
  sharedEndpoint,
  webhookNote,
} from "./org-page";

const HOUR = 60 * 60 * 1000;
const NOW = 1_000 * HOUR;

describe("org page address", () => {
  it("sits under /orgs/ and encodes the org", () => {
    expect(orgPageHref("acme")).toBe("/orgs/acme");
    expect(orgPageHref("a b")).toBe("/orgs/a%20b");
  });
  it("narrows to one connection with ?connection=", () => {
    expect(orgPageHref("acme", "gh acme")).toBe("/orgs/acme?connection=gh%20acme");
  });
});

describe("org run stats", () => {
  const run = (org: string, hoursAgo: number, status: string, gated = false) => ({
    org,
    status,
    created_at: NOW - hoursAgo * HOUR,
    waiting_gates: gated ? [{ step: "approve", kind: "manual", since: 0 }] : [],
  });

  it("counts only the org's runs, by window", () => {
    const runs = [
      run("acme", 1, "succeeded"),
      run("acme", 2, "failed"),
      run("acme", 30, "failed"),
      run("acme", 200, "succeeded"),
      run("globex", 1, "failed"),
    ];
    expect(orgRunStats(runs, "acme", NOW, 50)).toEqual({
      lastDay: 2,
      lastWeek: 3,
      failedLastDay: 1,
      waiting: 0,
      partial: false,
    });
  });

  it("counts runs waiting on a gate whatever their age, suspended ones too", () => {
    const runs = [
      run("acme", 1, "running", true),
      run("acme", 300, "suspended"),
      run("globex", 1, "suspended"),
    ];
    expect(orgRunStats(runs, "acme", NOW, 50).waiting).toBe(2);
  });

  it("is partial when a full list does not reach back a week", () => {
    const runs = [run("acme", 1, "succeeded"), run("globex", 3, "succeeded")];
    expect(orgRunStats(runs, "acme", NOW, 2).partial).toBe(true);
    expect(orgRunStats(runs, "acme", NOW, 3).partial).toBe(false);
    const old = [run("acme", 1, "succeeded"), run("globex", 200, "succeeded")];
    expect(orgRunStats(old, "acme", NOW, 2).partial).toBe(false);
  });
});

describe("paging", () => {
  it("has at least one page", () => {
    expect(pageCount(0, 25)).toBe(1);
    expect(pageCount(25, 25)).toBe(1);
    expect(pageCount(26, 25)).toBe(2);
  });

  it("keeps a page inside the list", () => {
    expect(clampPage(0, 30, 10)).toBe(1);
    expect(clampPage(4, 30, 10)).toBe(3);
    expect(clampPage(2, 30, 10)).toBe(2);
  });

  it("names the positions a page shows", () => {
    expect(pageSpan(1, 10, 32)).toEqual({ from: 1, to: 10 });
    expect(pageSpan(4, 10, 32)).toEqual({ from: 31, to: 32 });
    expect(pageSpan(9, 10, 32)).toEqual({ from: 31, to: 32 });
    expect(pageSpan(1, 10, 0)).toEqual({ from: 0, to: 0 });
  });

  it("slices one page, and nothing past the last", () => {
    const items = Array.from({ length: 7 }, (_, i) => i);
    expect(paginate(items, 1, 3)).toEqual([0, 1, 2]);
    expect(paginate(items, 3, 3)).toEqual([6]);
    expect(paginate(items, 4, 3)).toEqual([]);
  });
});

describe("webhook note", () => {
  const row = (webhook: "own" | "shared" | "missing" | null, managed_by_config = false) => ({
    webhook,
    managed_by_config,
  });
  const fmt = (ms: number) => `day ${ms}`;
  const open = sharedEndpoint(true, 500, 100, fmt);
  const closed = sharedEndpoint(false, 50, 100, fmt);
  const unset = sharedEndpoint(false, 500, 100, fmt);

  it("reads the endpoint's state from the list", () => {
    expect(open).toEqual({ open: true, closed: false, closesOn: "day 500" });
    expect(closed.closed).toBe(true);
    expect(sharedEndpoint(true, null, 100, fmt).closesOn).toBeNull();
  });

  it("says nothing of a moved webhook, a GitHub repository or one not enabled", () => {
    expect(webhookNote(row("own"), open)).toBeNull();
    expect(webhookNote(row(null), open)).toBeNull();
  });

  it("names a shared webhook a security exposure while the endpoint is open, with its closing date", () => {
    const n = webhookNote(row("shared"), open)!;
    expect(n.exposure).toBe(true);
    expect(n.tag).toBe("security exposure");
    expect(n.note).toContain("can start runs here");
    expect(n.note).toContain("closes on day 500");
    expect(n.note).toContain("Register webhook");
    expect(n.note).toContain("unsets SCARAB_FORGEJO_WEBHOOK_SECRET");
  });

  it("says a shared webhook starts nothing once the endpoint closed or the secret is unset", () => {
    const c = webhookNote(row("shared"), closed)!;
    expect(c.exposure).toBe(false);
    expect(c.note).toContain("closed on day 50");
    expect(c.note).toContain("start no runs");
    const u = webhookNote(row("shared"), unset)!;
    expect(u.note).toContain("server-wide secret is unset");
    expect(u.note).not.toContain("Security exposure");
  });

  it("marks an enabled repository with no webhook recorded, without saying none exists", () => {
    const n = webhookNote(row("missing"), unset)!;
    expect(n.tag).toBe("no webhook recorded");
    expect(n.note).toContain("No webhook is recorded");
    expect(n.note).toContain("Unless one exists on Forgejo");
    expect(n.note).toContain("registers and records one");
  });

  it("does not offer Register webhook for a connection managed by configuration", () => {
    for (const w of ["shared", "missing"] as const) {
      const n = webhookNote(row(w, true), open)!;
      expect(n.note).not.toContain("Register webhook");
      expect(n.note).toContain("managed by configuration");
    }
  });
});

describe("enable note", () => {
  const res = { org: "acme", project: "app" };

  it("says Enabled alone when the webhook is known and the schedules were read", () => {
    for (const webhook of ["registered", "github_app", "not_requested"]) {
      expect(enableNote({ ...res, webhook })).toBe("Enabled acme/app.");
    }
  });

  it("says what is known of a webhook that is not known to deliver", () => {
    expect(enableNote({ ...res, webhook: "failed", webhook_error: "forge down" })).toContain(
      "could not be registered: forge down",
    );
    const unrecorded = enableNote({ ...res, webhook: "not_recorded", webhook_error: "db down" });
    expect(unrecorded).toContain("No webhook is recorded");
    expect(unrecorded).not.toContain("start no runs");
    expect(enableNote({ ...res, webhook: "github_app_unconfirmed" })).toContain("No delivery");
    expect(enableNote({ ...res, webhook: "github_token" })).toContain("/webhooks/github");
  });

  it("reads an older server's answer, which has no webhook field", () => {
    expect(enableNote({ ...res, webhook_error: "forge down" })).toContain("could not be registered");
    expect(enableNote(res)).toBe("Enabled acme/app.");
  });

  it("says when the cron schedules could not be read", () => {
    const n = enableNote({ ...res, webhook: "registered", schedules_error: "rate limited" });
    expect(n).toContain("cron schedules could not be read (rate limited)");
    expect(n).toContain("next push to the default branch");
  });
});
