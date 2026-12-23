import { describe, expect, it } from "vitest";
import {
  cannotBeMet,
  counted,
  headCount,
  entryFacts,
  knownApprovers,
  notSignedInText,
  resolveEntries,
  roster,
  rosterHeading,
  type ApproverDetail,
  type GroupLike,
  type TeamLike,
} from "./approvers";
import { rulesToForm, toProtectionBody } from "./environment-overlays";

const RM = "~g_0123456789abcdef0123456789abcdef";
const GONE = "~x_ffffffffffffffffffffffffffffffff";

const person = (handle: string, display_name: string | null = null) => ({ id: `p_${handle}`, handle, display_name });
const group = (id: string, name: string, ...members: [string, boolean?][]): GroupLike => ({
  id,
  name,
  members: members.map(([h, left_org = false]) => ({ person: person(h, `Name of ${h}`), left_org })),
});
const detail = (d: Partial<ApproverDetail> & { id: string }): ApproverDetail => ({
  kind: "person",
  name: d.id,
  size: 1,
  ...d,
});

describe("an approver list that names groups", () => {
  it("is sent back as it was read, an entry this page cannot name included", () => {
    const stored = {
      approvers: ["alice", RM, GONE],
      allowed_refs: [],
      wait_timer_s: 0,
      require_reason: false,
    };
    expect(toProtectionBody(rulesToForm(stored)).body?.approvers).toEqual(stored.approvers);
    const shown = resolveEntries(stored.approvers, new Map(), { groups: [group(RM, "release-managers", ["bob"])] });
    expect(shown.map((e) => [e.ref, e.name, e.size])).toEqual([
      ["alice", "alice", 1],
      [RM, "release-managers", 1],
      [GONE, GONE, 0],
    ]);
    expect(shown[2]!.problem).toMatch(/not in the org any more/);
  });
});

describe("who can approve", () => {
  const named = { groups: [group(RM, "release-managers", ["alice"], ["bob"], ["carol", true])] };

  it("lists a person once, with every way they count, and leaves out who left the org", () => {
    const entries = resolveEntries(["alice", RM], new Map(), named);
    expect(roster(entries)).toEqual([
      { person: person("alice", "Name of alice"), via: ["listed", "release-managers"] },
      { person: person("bob", "Name of bob"), via: ["release-managers"] },
    ]);
    expect(rosterHeading(entries)).toBe("2 people can approve now");
    expect(rosterHeading(resolveEntries(["alice"], new Map()))).toBe("1 person can approve now");
    expect(rosterHeading([])).toBe("Deploys here need no approval");
    // Settings › Groups counts the same people.
    expect(counted(named.groups[0]!)).toHaveLength(2);
  });

  it("says at most how many when a group's members are hidden from the reader", () => {
    const known = knownApprovers(
      ["alice", RM],
      [detail({ id: "p_alice", name: "alice" }), detail({ id: RM, kind: "group", name: "release-managers", size: 4 })],
    );
    const entries = resolveEntries(["alice", RM], known);
    expect(headCount(entries)).toEqual({ people: 5, exact: false });
    expect(rosterHeading(entries)).toBe("Up to 5 people can approve now");
  });

  it("says when no deploy can get enough approvals", () => {
    const empty = { groups: [group(RM, "release-managers")] };
    const only = resolveEntries([RM], new Map(), empty);
    expect(rosterHeading(only)).toBe("Nobody can approve now");
    expect(cannotBeMet(1, only)).toMatch(/through release-managers, so deploys wait.*add another approver/);
    // Every entry must be met: alice alone is not enough.
    const both = resolveEntries(["alice", RM], new Map(), empty);
    expect(cannotBeMet(null, both)).toMatch(/through release-managers/);
    // One of them is enough: alice can.
    expect(cannotBeMet(1, both)).toBeNull();
    expect(cannotBeMet(2, both)).toMatch(/2 people must approve and only 1 can/);
    expect(cannotBeMet(2, resolveEntries(["alice", RM], new Map(), named))).toBeNull();
    expect(cannotBeMet(null, [])).toBeNull();
  });
});

describe("a forge team among the approvers", () => {
  const PLATFORM = "~t_0123456789abcdef0123456789abcdef";
  const team = (over: Partial<TeamLike> = {}): TeamLike => ({
    id: PLATFORM,
    name: "acme/platform",
    members: [{ login: "bob-gh", person: person("bob") }, { login: "zed" }],
    read_at: 1_000,
    ...over,
  });
  const ago = (ms: number) => `t${ms}`;

  it("counts who signed in, names who did not, and says when it was read", () => {
    const [e] = resolveEntries([PLATFORM], new Map(), { teams: [team()] });
    expect(entryFacts(e!, ago)).toBe("Forge team · 1 person · read t1000");
    expect(notSignedInText(e!)).toBe(
      "zed in acme/platform has not signed in to Scarab. They can approve after signing in.",
    );
    expect(rosterHeading([e!])).toBe("1 person can approve now");
    expect(cannotBeMet(null, [e!])).toBeNull();
  });

  it("lets nobody approve through it while it cannot be read", () => {
    const problem = "GitHub did not answer. Approvals through this team are refused until it can be read.";
    const entries = resolveEntries(["alice", PLATFORM], new Map(), { teams: [team({ problem })] });
    expect(roster(entries).map((r) => r.person.handle)).toEqual(["alice"]);
    // The advice leaves the team alone: its members are the forge's.
    expect(cannotBeMet(null, entries)).toMatch(/through acme\/platform.*everyone\. Take it off the list\.$/);
    expect(cannotBeMet(1, entries)).toBeNull();
    // The same from what came with the list, for a reader without the teams.
    const known = knownApprovers(
      [PLATFORM],
      [detail({ id: PLATFORM, kind: "forge_group", name: "acme/platform", size: 3, problem })],
    );
    expect(rosterHeading(resolveEntries([PLATFORM], known))).toBe("Nobody can approve now");
  });
});

describe("an approver the Helm chart names who was not found", () => {
  it("lets nobody approve, and is kept as it is stored", () => {
    const ref = "~person:github:amy";
    const known = knownApprovers(
      ["alice", ref],
      [
        detail({ id: "p_alice", kind: "person", name: "alice", size: 1 }),
        detail({ id: ref, kind: "person", name: "github:amy", size: 0, problem: "not found" }),
      ],
    );
    const entries = resolveEntries(["alice", ref], known);
    expect(entries.map((e) => e.ref)).toEqual(["alice", ref]);
    expect(rosterHeading(entries)).toBe("1 person can approve now");
    expect(cannotBeMet(null, entries)).toMatch(/through github:amy, so deploys wait/);
  });
});
