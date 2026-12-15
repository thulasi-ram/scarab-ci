import { describe, expect, it } from "vitest";
import { iconNode } from "./icons";
import {
  authorSlot,
  cutName,
  dayGroups,
  dayLabel,
  refusalDetail,
  daySummary,
  phraseText,
  placeReplaced,
  pullNumber,
  runHeadline,
  statusGlyph,
  rowStatus,
  arrivedLabel,
  deployTag,
  lineTwoParts,
  kindFirst,
  kindText,
  listEntries,
  replacedLabel,
  replacedNoun,
  replacedNumbers,
  replacedSpan,
  splitArrived,
  arrivedView,
  replacedBy,
  runBranch,
  cardNext,
  CLOSED_CARD,
  type CardEvent,
  type CardState,
  type RunRowFields,
} from "./run-row";

const line = (o: Parameters<typeof kindFirst>[0]) => {
  const { kind, where } = kindFirst(o);
  return [kindText(kind), phraseText(where)];
};

describe("line 2, kind first", () => {
  it("a push names its branch", () => {
    expect(line({ kind: "push", ref: "refs/heads/main" })).toEqual(["push", "main"]);
  });

  it("a pull request reads its number and head branch, without the base", () => {
    const o = { kind: "pull_request", ref: "refs/pull/213/head", pr: 213, head: "feat/org-page", base: "main" };
    expect(line(o)).toEqual(["pr #213", "feat/org-page"]);
    expect(kindFirst(o).tight).toBe(false);
    expect(kindFirst({ kind: "pull_request", pr: 212 }).kind.token).toEqual({ t: "pr", n: 212 });
  });

  it("without the head branch, → base follows the trigger with no column gap", () => {
    const o = { kind: "pull_request", ref: "refs/pull/212/head", pr: 212, base: "main" };
    expect(line(o)).toEqual(["pr #212", "→ main"]);
    expect(kindFirst(o).tight).toBe(true);
    // A ref that names a branch stands in for the head.
    expect(line({ kind: "pull_request", ref: "refs/heads/feat/x", pr: 212, base: "main" })).toEqual(["pr #212", "feat/x"]);
    expect(kindFirst({ kind: "push", ref: "refs/heads/main" }).tight).toBe(false);
  });

  it("a refused pull request takes its number from the ref", () => {
    expect(pullNumber("refs/pull/205/head")).toBe(205);
    expect(line({ kind: "pull_request", ref: "refs/pull/205/head" })).toEqual(["pr #205", ""]);
  });

  it("a tag names itself in the first column and nothing after", () => {
    expect(line({ kind: "tag", ref: "refs/tags/v0.7.2" })).toEqual(["tag v0.7.2", ""]);
  });

  it("manual and API say where they ran; a schedule shows its expression", () => {
    expect(line({ kind: "manual", ref: "refs/heads/feat/x" })).toEqual(["manual", "feat/x"]);
    expect(line({ kind: "api", ref: "refs/heads/main" })).toEqual(["api", "main"]);
    expect(line({ kind: "cron", ref: "refs/heads/main", title: "0 2 * * *" })).toEqual(["schedule", "0 2 * * *"]);
    expect(line({ kind: "upstream_run", ref: "refs/heads/main" })).toEqual(["upstream run", "main"]);
  });

  it("every trigger word is lowercase, so they read at one size", () => {
    const kinds = ["push", "pull_request", "tag", "release", "cron", "manual", "api", "upstream_run"];
    const words = kinds.map((kind) => kindFirst({ kind, pr: 7, ref: "refs/tags/v1" }).kind.word);
    expect(words).toEqual(["push", "pr", "tag", "release", "schedule", "manual", "api", "upstream run"]);
  });

  it("a Run with no trigger says so, muted", () => {
    expect(kindFirst({}).kind).toEqual({ word: "no trigger recorded", token: null, muted: true });
  });
});

describe("line 2's parts", () => {
  const parts = (o: Parameters<typeof kindFirst>[0], sha: string | null, actor: string | null, deploy: boolean, env: string | null) =>
    lineTwoParts({ ...kindFirst(o), sha, author: authorSlot(o.kind, actor), deploy: deployTag(deploy, env) });

  it("a deploy Run's Environment comes last, after the author", () => {
    expect(parts({ kind: "push", ref: "refs/heads/main" }, "3f9c2ab9e0", "a.kim", true, "production")).toEqual([
      "push",
      "main",
      "3f9c2ab",
      "a.kim",
      "production",
    ]);
  });

  it("a deploy Run with no Environment reads deploy; other Runs have no tag", () => {
    expect(parts({ kind: "tag", ref: "refs/tags/v0.7.2" }, "3f9c2ab", "a.kim", true, null)).toEqual(["tag v0.7.2", "3f9c2ab", "a.kim", "deploy"]);
    expect(parts({ kind: "cron", ref: "refs/heads/main", title: "0 2 * * *" }, null, null, false, "production")).toEqual([
      "schedule",
      "0 2 * * *",
      "—",
      "—",
    ]);
  });

  it("an Environment is cut at 18 characters; the title names it whole", () => {
    expect(deployTag(true, "preview-org-page-repo-enable")).toEqual({
      text: "preview-org-page-…",
      title: "deploy run into preview-org-page-repo-enable",
    });
    expect(deployTag(true, null)).toEqual({ text: "deploy", title: "deploy run" });
  });
});

describe("Runs that arrive between polls", () => {
  const key = (r: { id: string }) => r.id;

  it("holds back the rows not on screen and keeps the order of both parts", () => {
    const latest = [{ id: "r9" }, { id: "r8" }, { id: "r7" }, { id: "r6" }];
    const { shown, arrived } = splitArrived(latest, key, new Set(["r7", "r6"]));
    expect(shown.map(key)).toEqual(["r7", "r6"]);
    expect(arrived.map(key)).toEqual(["r9", "r8"]);
    expect(arrivedLabel(arrived.length)).toBe("2 new Runs");
    expect(arrivedLabel(1)).toBe("1 new Run");
  });
});

describe("authorSlot", () => {
  it("a Run with no author, a schedule included, gets a muted dash", () => {
    expect(authorSlot("cron", null)).toEqual({ text: "—", muted: true });
    expect(authorSlot("api", null)).toEqual({ text: "—", muted: true });
    expect(authorSlot("push", "a.kim")).toEqual({ text: "a.kim", muted: false });
  });
});

describe("cutName", () => {
  it("cuts a long name to 24 characters with the ellipsis inside the count", () => {
    const cut = cutName("integration-tests-against-postgres-and-minio-on-kind");
    expect(cut).toBe("integration-tests-again…");
    expect([...cut]).toHaveLength(24);
    expect(cutName("ci")).toBe("ci");
    expect(cutName("x".repeat(24))).toBe("x".repeat(24));
  });
});

describe("runHeadline", () => {
  it("a cron Run reads Scheduled run, not its expression", () => {
    expect(runHeadline("cron", "0 2 * * *")).toEqual({ text: "Scheduled run", muted: false });
  });
  it("a Run with no headline gets a muted stand-in", () => {
    expect(runHeadline("api", null)).toEqual({ text: "Started from the API", muted: true });
    expect(runHeadline("push", "")).toEqual({ text: "No headline", muted: true });
  });
});

describe("statusGlyph", () => {
  it("running and pending draw a ring with no glyph", () => {
    expect(statusGlyph("running")).toBeNull();
    expect(statusGlyph("pending")).toBeNull();
    expect(statusGlyph("dead_lettered")).toBe("exclamation");
  });

  it("every glyph a status draws is a registered icon", () => {
    const statuses = ["succeeded", "failed", "rejected", "dead_lettered", "cancelled", "suspended", "refused"];
    for (const s of statuses) {
      const g = statusGlyph(s);
      expect(g, s).not.toBeNull();
      expect(iconNode(g!), `${s}: ${g}`).toBeDefined();
    }
  });
});

describe("rowStatus", () => {
  it("a failed Run is one word; its card names the first failed step, in Mono, and how many more failed", () => {
    expect(rowStatus({ status: "failed", failed_step: "test[os=macos]", failed_steps_count: 2 }, null)).toEqual({
      word: "Failed",
      tone: "failed",
      detail: {
        parts: [
          { t: "text", text: "failed at " },
          { t: "mono", text: "test · macos +1" },
        ],
        text: "failed at test · macos +1",
        tone: "failed",
      },
    });
    const dead = rowStatus({ status: "dead_lettered", failed_step: "migrate", failed_steps_count: 1 }, null);
    expect([dead.word, dead.detail?.text]).toEqual(["Dead lettered", "failed at migrate"]);
  });

  it("a failed Run a gate stopped reads Rejected only when every failed step is a rejected gate", () => {
    const via = { token_kind: "oauth", token_id: "tok-1", plugin_installation: "inst_8f3a91c2", plugin_name: "deploy-guard" };
    const gone = { token_kind: "oauth", token_id: "tok-1", plugin_installation: "inst_8f3a91c2" };
    const expiry = "not released within 1800s of its needs finishing";
    const cases: [string, NonNullable<RunRowFields["failed_gate"]>, string, string][] = [
      ["a person", { step: "approve", outcome: "rejected", by: "a.kim", reason: "not today" }, "Rejected", "rejected by a.kim: not today"],
      ["no reason", { step: "approve", outcome: "rejected", by: "a.kim", reason: "  " }, "Rejected", "rejected by a.kim"],
      [
        "an agent",
        { step: "approve", outcome: "rejected", by: "a.kim", via, reason: "window closed" },
        "Rejected",
        "rejected by an agent for a.kim through deploy-guard: window closed",
      ],
      [
        "a removed plugin",
        { step: "approve", outcome: "rejected", by: "a.kim", via: gone },
        "Rejected",
        "rejected by an agent for a.kim through a plugin since removed (inst_8f3a91c2)",
      ],
      [
        "an external gate",
        { step: "live", outcome: "rejected", by: "external:live", reason: "CHG-42 rejected" },
        "Rejected",
        "rejected by an external check: CHG-42 rejected",
      ],
      [
        "a rejection beside a failure",
        { step: "approve", outcome: "rejected", by: "a.kim", reason: "not today", other_failed_step: "build" },
        "Failed",
        "failed at build · rejected by a.kim",
      ],
      ["an expiry", { step: "approve", outcome: "expired", reason: expiry }, "Failed", "approval expired after 30m"],
      ["an unreadable expiry", { step: "approve", outcome: "expired", reason: null }, "Failed", "approval expired"],
      [
        "an expiry beside a failure",
        { step: "approve", outcome: "expired", reason: expiry, other_failed_step: "build" },
        "Failed",
        "failed at build · approval expired after 30m",
      ],
    ];
    for (const [name, failed_gate, word, text] of cases) {
      const v = rowStatus({ status: "failed", failed_step: "approve", failed_steps_count: 1, failed_gate }, null);
      expect([v.word, v.tone, v.detail?.text], name).toEqual([word, word === "Rejected" ? "rejected" : "failed", text]);
    }
    // A third failed step is counted, as on a plain failed Run.
    const third = rowStatus({ status: "failed", failed_step: "approve", failed_steps_count: 3, failed_gate: cases[5]![1] }, null);
    expect(third.detail?.text).toBe("failed at build +1 · rejected by a.kim");
    // Step names and the plugin's name are set in Mono.
    const mixed = rowStatus({ status: "failed", failed_gate: cases[5]![1] }, null);
    expect(mixed.detail?.parts[1]).toEqual({ t: "mono", text: "build" });
    const agent = rowStatus({ status: "failed", failed_gate: cases[2]![1] }, null);
    expect(agent.detail?.parts).toContainEqual({ t: "mono", text: "deploy-guard" });
  });

  it("a gate stop on a Run that is not failed changes nothing", () => {
    const failed_gate = { step: "approve", outcome: "rejected" as const, by: "a.kim" };
    expect(rowStatus({ status: "cancelled", failed_gate }, null).word).toBe("Cancelled");
    const dead = rowStatus({ status: "dead_lettered", failed_step: "migrate", failed_gate }, null);
    expect([dead.word, dead.detail?.text]).toEqual(["Dead lettered", "failed at migrate"]);
  });

  it("a suspended Run reads Waiting; its card says what it waits for", () => {
    const approval = rowStatus({ status: "suspended", waiting_for: { step: "approve", kind: "environment_approval" } }, null);
    expect([approval.word, approval.detail?.text, approval.detail?.tone]).toEqual(["Waiting", "waiting for approval", "waiting"]);
    expect(rowStatus({ status: "suspended", waiting_for: { step: "soak", kind: "timer" } }, null).detail?.text).toBe("waiting for a timer");
  });

  it("a replaced Run reads Replaced; its card names the replacer, in Mono, when it is on the page", () => {
    const r = rowStatus({ status: "cancelled" }, { number: 130 });
    expect([r.word, r.tone, r.detail?.text]).toEqual(["Replaced", "cancelled", "replaced by #130"]);
    expect(r.detail?.parts.filter((p) => p.t === "mono").map((p) => p.text)).toEqual(["#130"]);
    expect(rowStatus({ status: "cancelled" }, { number: null }).detail?.text).toBe("replaced by a newer Run");
    expect(rowStatus({ status: "cancelled", replaced_while: "awaiting_approval" }, { number: 130 }).detail?.text).toBe(
      "replaced by #130 while waiting for approval",
    );
  });

  it("only a cancelled Run is replaced: any other status reads as itself", () => {
    expect(rowStatus({ status: "succeeded" }, { number: 130 })).toEqual({ word: "Passed", tone: "succeeded", detail: null });
    expect(rowStatus({ status: "failed" }, { number: 130 }).word).toBe("Failed");
    expect(replacedBy({ status: "succeeded", replaced_by: "r2" })).toBeNull();
    expect(replacedBy({ status: "cancelled", replaced_by: "r2" })).toBe("r2");
    expect(replacedBy({ status: "cancelled" })).toBeNull();
  });

  it("other Runs, and an older server's rows without the new fields, have no card", () => {
    expect(rowStatus({ status: "failed" }, null)).toEqual({ word: "Failed", tone: "failed", detail: null });
    expect(rowStatus({ status: "suspended" }, null)).toEqual({ word: "Waiting", tone: "suspended", detail: null });
    expect(rowStatus({ status: "running" }, null).word).toBe("Running");
    expect(rowStatus({ status: "pending" }, null).word).toBe("Pending");
    expect(rowStatus({ status: "cancelled" }, null).word).toBe("Cancelled");
    expect(rowStatus({ status: "succeeded" }, null)).toEqual({ word: "Passed", tone: "succeeded", detail: null });
  });
});

// A list row as RepoView builds it: a Run or a refused trigger, newest first.
type Row = { kind: string; at: number; run?: { id: string; run_number: number; status: string; replaced_by?: string } };
const run = (n: number, at: number, replacedBy?: number, status = "cancelled"): Row => ({
  kind: "run",
  at,
  run: { id: `r${n}`, run_number: n, status, replaced_by: replacedBy ? `r${replacedBy}` : undefined },
});
const refused = (at: number): Row => ({ kind: "refused", at });
const place = (rows: Row[]) => placeReplaced(rows, (r) => r.run ?? null);
const num = (r: Row) => r.run?.run_number ?? "refused";
const shape = (rows: Row[]) =>
  place(rows).map((p) => ({
    n: num(p.row),
    replaced: p.replaced?.number,
    kids: p.group?.kids.map((k) => ({ n: num(k.row), replaced: k.replaced.number })) ?? [],
  }));
const key = (r: Row) => (r.run ? `r:${r.run.id}` : `x:${r.at}`);

describe("placeReplaced", () => {
  it("a chain of two replaced Runs goes with the newest, each naming its own replacer", () => {
    // #12 replaced #11, which replaced #10; #9 came between them in time.
    const rows = [run(12, 500, undefined, "failed"), run(11, 400, 12), run(9, 300, undefined, "succeeded"), run(10, 200, 11)];
    expect(shape(rows)).toEqual([
      {
        n: 12,
        replaced: undefined,
        kids: [
          { n: 11, replaced: 12 },
          { n: 10, replaced: 11 },
        ],
      },
      { n: 9, replaced: undefined, kids: [] },
    ]);
  });

  it("a Run whose replacer is filtered out keeps its place and reads Replaced", () => {
    // #12 is hidden by a filter: #11 stays in time order, and #10 still goes with #11.
    const rows = [run(11, 400, 12), refused(350), run(10, 200, 11)];
    expect(shape(rows)).toEqual([
      { n: 11, replaced: null, kids: [{ n: 10, replaced: 11 }] },
      { n: "refused", replaced: undefined, kids: [] },
    ]);
  });
});

describe("day groups", () => {
  // Local times, so the test holds in any time zone.
  const at = (d: number, h: number, m = 0) => new Date(2026, 10, d, h, m).getTime();
  const now = at(24, 15);
  const status = (r: Row) => r.run?.status ?? "refused";

  it("names today, yesterday, then the weekday and date", () => {
    expect(dayLabel(at(24, 0, 1), now)).toBe("Today");
    expect(dayLabel(at(23, 23, 59), now)).toBe("Yesterday");
    expect(dayLabel(at(22, 9), now)).toBe("Sunday 22 Nov");
    expect(dayLabel(new Date(2025, 10, 22, 9).getTime(), now)).toBe("Saturday 22 Nov 2025");
  });

  it("counts the top rows per day, and keeps a replaced Run in its replacer's group", () => {
    // #5 (yesterday) was replaced by #6 (today): it goes in #6's group and
    // is not counted.
    const rows = [run(6, at(24, 9), undefined, "failed"), refused(at(24, 8)), run(5, at(23, 23), 6), run(4, at(23, 10), undefined, "succeeded")];
    const groups = dayGroups(place(rows), status);
    expect(groups.map((g) => [dayLabel(g.at, now), g.items.map((i) => num(i.row))])).toEqual([
      ["Today", [6, "refused"]],
      ["Yesterday", [4]],
    ]);
    expect(groups[0].items[0].group?.kids.map((k) => num(k.row))).toEqual([5]);
    expect(daySummary(groups[0])).toEqual({ runs: "2 runs", failed: "2 failed or refused" });
    expect(daySummary(groups[1])).toEqual({ runs: "1 run", failed: null });
  });

  it("a replaced Run from the day before opens no day of its own", () => {
    // #3 (yesterday) was replaced by #4 (today); #2 ran yesterday.
    const rows = [run(4, at(24, 9), undefined, "succeeded"), refused(at(24, 8)), run(3, at(23, 20), 4), run(2, at(23, 10), undefined, "succeeded")];
    const groups = dayGroups(place(rows), status);
    expect(groups.map((g) => [dayLabel(g.at, now), g.count])).toEqual([
      ["Today", 2],
      ["Yesterday", 1],
    ]);
  });
});

describe("listEntries", () => {
  const at = (d: number, h: number, m = 0) => new Date(2026, 10, d, h, m).getTime();
  // #6 replaced #5 and #3; #4 ran between them.
  const rows = [run(6, at(24, 9), undefined, "failed"), run(5, at(24, 8), 6), run(4, at(24, 7), undefined, "succeeded"), run(3, at(24, 6), 5)];
  const groups = dayGroups(place(rows), (r) => r.run?.status ?? "refused");

  it("closed, lists a strip after the replacer and none of the replaced Runs", () => {
    const { order, byKey } = listEntries(groups, new Set(), key);
    expect(order).toEqual([`d:${groups[0].key}`, "r:r6", "s:r:r6", "r:r4"]);
    expect(byKey.get("s:r:r6")).toMatchObject({ t: "strip", open: false });
  });

  it("open, lists the replaced Runs after the strip, the last one marked, and the day count stays", () => {
    const { order, byKey } = listEntries(groups, new Set(["r:r6"]), key);
    expect(order).toEqual([`d:${groups[0].key}`, "r:r6", "s:r:r6", "r:r5", "r:r3", "r:r4"]);
    const last = (k: string) => {
      const e = byKey.get(k);
      return e?.t === "kid" ? e.last : null;
    };
    expect([last("r:r5"), last("r:r3")]).toEqual([false, true]);
    expect(byKey.get(order[0])).toMatchObject({ t: "day", g: { count: 2 } });
    expect(byKey.get("s:r:r6")).toMatchObject({ t: "strip", open: true });
  });

  it("a Run that replaced none has no strip", () => {
    const { order } = listEntries(dayGroups(place([run(4, at(24, 7), undefined, "succeeded")]), () => "succeeded"), new Set(["r:r4"]), key);
    expect(order).toEqual([expect.stringMatching(/^d:/), "r:r4"]);
  });
});

describe("the strip's words", () => {
  const at = (d: number, h: number, m = 0) => new Date(2026, 11, d, h, m).getTime();
  type NumRow = { kind: string; at: number; run: { id: string; run_number: number | null; status: string } };
  const kid = (n: number | null, t: number) => ({
    row: { kind: "run", at: t, run: { id: `r${n}`, run_number: n, status: "cancelled" } } as NumRow,
    replaced: { number: null },
  });

  it("counts and numbers the replaced Runs, skipping one with no number and capping at five", () => {
    expect(replacedLabel(1)).toBe("1 replaced Run");
    expect(replacedLabel(3)).toBe("3 replaced Runs");
    expect(replacedNoun(1)).toBe("replaced Run");
    const n = (r: NumRow) => r.run.run_number;
    expect(replacedNumbers([kid(148, 0), kid(null, 0), kid(146, 0)], n)).toBe("#148 #146");
    expect(replacedNumbers([9, 8, 7, 6, 5, 4, 3].map((x) => kid(x, 0)), n)).toBe("#9 #8 #7 #6 #5 +2 more");
  });

  it("gives one time for one Run, and the date of an end on another day", () => {
    const host = at(16, 14, 40);
    expect(replacedSpan({ kids: [kid(148, at(16, 14, 5))] }, host)).toBe("14:05");
    expect(replacedSpan({ kids: [kid(148, at(16, 14, 5)), kid(144, at(16, 9, 10))] }, host)).toBe("09:10 – 14:05");
    expect(replacedSpan({ kids: [kid(145, at(16, 9, 10)), kid(141, at(15, 17, 48))] }, host)).toBe("15 Dec 17:48 – 09:10");
  });
});

describe("the Branch filter's branch", () => {
  it("a pull request Run's branch is its head branch, never its refs/pull ref", () => {
    expect(runBranch({ kind: "pull_request", ref: "refs/pull/7/head", head: "feat/x" })).toBe("feat/x");
    expect(runBranch({ kind: "pull_request", ref: "refs/pull/7/head" })).toBeNull();
    expect(runBranch({ kind: "pull_request", ref: "refs/heads/feat/y" })).toBe("feat/y");
    expect(runBranch({ kind: "push", ref: "refs/heads/main" })).toBe("main");
    expect(runBranch({ kind: "tag", ref: "refs/tags/v0.7.2" })).toBe("v0.7.2");
    expect(runBranch({ kind: "manual", ref: "refs/pull/7/head" })).toBeNull();
    expect(runBranch({ kind: "api" })).toBeNull();
  });
});

describe("arrived Runs", () => {
  it("wait behind the pill while rows are on screen, and show at once when none are", () => {
    expect(arrivedView(5, 2)).toEqual({ showNow: false, pill: 2 });
    expect(arrivedView(0, 2)).toEqual({ showNow: true, pill: 0 });
    expect(arrivedView(0, 0)).toEqual({ showNow: false, pill: 0 });
    expect(arrivedView(5, 0)).toEqual({ showNow: false, pill: 0 });
  });
});

describe("refusalDetail", () => {
  it("puts the reason, each fix and the other errors on their own lines", () => {
    const d = refusalDetail("lint command[0] reads secrets.TOKEN", ["pass it through env:"], ["test command[1] reads secrets.KEY"]);
    expect(d.tone).toBe("failed");
    expect(d.text).toBe("lint command[0] reads secrets.TOKEN\npass it through env:\ntest command[1] reads secrets.KEY");
  });
});

// Ticket c5f82a1: the card closed as the pointer left the word, so its text
// could not be selected.
describe("cardNext", () => {
  const preview: CardState = { open: true, pinned: false };
  const pinned: CardState = { open: true, pinned: true };
  it("previews on hover or focus, and a click pins", () => {
    expect(cardNext(CLOSED_CARD, "preview")).toEqual(preview);
    expect(cardNext(pinned, "preview")).toEqual(pinned);
    expect(cardNext(CLOSED_CARD, "toggle")).toEqual(pinned);
    expect(cardNext(preview, "toggle")).toEqual(pinned);
    expect(cardNext(pinned, "toggle")).toEqual(CLOSED_CARD);
  });

  it("leaving the word or losing focus closes a preview, not a pinned card", () => {
    expect(cardNext(preview, "unpreview")).toEqual(CLOSED_CARD);
    expect(cardNext(pinned, "unpreview")).toEqual(pinned);
  });

  it("Escape, a press elsewhere, a scroll and a resize close either", () => {
    for (const e of ["escape", "outside", "scroll", "resize"] as CardEvent[]) {
      expect(cardNext(preview, e)).toEqual(CLOSED_CARD);
      expect(cardNext(pinned, e)).toEqual(CLOSED_CARD);
    }
  });
});
