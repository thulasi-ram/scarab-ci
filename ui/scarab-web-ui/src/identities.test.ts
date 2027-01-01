import { describe, it, expect } from "vitest";
import {
  MAX_NEXT_LEN,
  confirmMerge,
  mergedNotice,
  pendingMergeId,
  canUnlink,
  isLinkOnly,
  linkNotice,
  linkable,
  loginChoices,
  signInRefusal,
  memberHref,
  memberRepoRoles,
  memberRows,
  orgMemberRows,
  pickerHits,
  repoAccessHref,
  repoCountLabel,
  providerName,
  repoAccessRows,
  resyncDiff,
  withoutForgeAccount,
  hasForgeAccounts,
  grantableRoles,
  roleName,
} from "./identities";

const github = { id: "default", name: "GitHub", default: true };
const okta = { id: "okta", name: "Okta", default: false };
// Link-only: accounts on it are linked, nobody signs in with it.
const forgejo = { id: "forgejo", name: "Forgejo", default: false, login: false };

describe("roleName", () => {
  it("names each stored role, in any case, and leaves an unknown one", () => {
    expect(["viewer", "member", "admin", "owner"].map(roleName)).toEqual(["Reader", "Writer", "Admin", "Owner"]);
    expect(roleName("Viewer")).toBe("Reader");
    expect(roleName("auditor")).toBe("auditor");
  });
});

describe("grantableRoles", () => {
  it("goes up to the highest role held, on the whole server or in the org", () => {
    expect(grantableRoles(["admin"])).toEqual(["viewer", "member", "admin"]);
    expect(grantableRoles(["admin", "owner"])).toEqual(["viewer", "member", "admin", "owner"]);
    // `/v1/me` spells the roles held on the whole server with a capital.
    expect(grantableRoles(["Owner", null])).toContain("owner");
  });

  it("leaves out owner while the viewer's own role is not known", () => {
    expect(grantableRoles([undefined])).toEqual(["viewer", "member", "admin"]);
  });
});

// Kills: a removed person sent round the login again with no word why.
it("a sign-in refused because the person was removed says so, and nothing else does", () => {
  expect(signInRefusal("?sign_in=access_removed")).toContain("removed");
  expect(signInRefusal("?sign_in=x")).toBeNull();
  expect(signInRefusal("")).toBeNull();
});

describe("loginChoices", () => {
  it("keeps the single provider-agnostic button for one provider or none", () => {
    expect(loginChoices([])).toEqual([
      { href: "/v1/auth/login", label: "Sign in", primary: true },
    ]);
    expect(loginChoices([github])).toEqual([
      { href: "/v1/auth/login?provider=default", label: "Sign in", primary: true },
    ]);
  });

  it("offers one button per provider, the default first and primary", () => {
    expect(loginChoices([okta, github])).toEqual([
      { href: "/v1/auth/login?provider=default", label: "Sign in with GitHub", primary: true },
      { href: "/v1/auth/login?provider=okta", label: "Sign in with Okta", primary: false },
    ]);
  });

  it("never offers a link-only provider", () => {
    expect(loginChoices([okta, forgejo])).toEqual([
      { href: "/v1/auth/login?provider=okta", label: "Sign in", primary: true },
    ]);
    expect(loginChoices([okta, github, forgejo]).map((c) => c.label)).toEqual([
      "Sign in with GitHub",
      "Sign in with Okta",
    ]);
  });

  it("carries the page that needed the sign-in back as `next`", () => {
    // A step-up confirmation link opened signed-out must land on itself after
    // the login, not on the dashboard with the link lost.
    expect(loginChoices([github], "/security/confirm/abc")[0]!.href).toBe(
      "/v1/auth/login?provider=default&next=%2Fsecurity%2Fconfirm%2Fabc",
    );
    expect(loginChoices([], "/")[0]!.href).toBe("/v1/auth/login");
    // Never an absolute or protocol-relative target: the server would 400 it.
    expect(loginChoices([], "//evil.example/x")[0]!.href).toBe("/v1/auth/login");
    // What the server's `safe_next` refuses (400) is dropped, not sent: the
    // sign-in must still work.
    expect(loginChoices([], `/${"a".repeat(MAX_NEXT_LEN)}`)[0]!.href).toBe("/v1/auth/login");
    // One byte under the cap is still carried.
    expect(loginChoices([], `/${"a".repeat(MAX_NEXT_LEN - 1)}`)[0]!.href).toBe(
      `/v1/auth/login?next=%2F${"a".repeat(MAX_NEXT_LEN - 1)}`,
    );
    expect(loginChoices([], "/a\\b")[0]!.href).toBe("/v1/auth/login");
    expect(loginChoices([], "/a\nb")[0]!.href).toBe("/v1/auth/login");
  });
});

describe("linking", () => {
  it("offers only providers with no account linked yet, link-only ones too", () => {
    expect(linkable([github, okta], [{ provider: "okta", handle: "ada@x" }])).toEqual([github]);
    expect(linkable([github, okta], [])).toEqual([github, okta]);
    expect(linkable([okta, forgejo], [{ provider: "okta", handle: "ada@x" }])).toEqual([forgejo]);
  });

  it("never lets the last way in be unlinked", () => {
    const both = [
      { provider: "okta", handle: "a" },
      { provider: "default", handle: "b" },
    ];
    expect(canUnlink([{ provider: "okta", handle: "a" }], [github, okta], "okta")).toBe(false);
    expect(canUnlink(both, [github, okta], "okta")).toBe(true);
    // Providers not loaded: any other account counts; the server decides.
    expect(canUnlink(both, [], "okta")).toBe(true);
  });

  it("does not count a link-only or unconfigured account as a way in", () => {
    const ada = [
      { provider: "okta", handle: "a" },
      { provider: "forgejo", handle: "a" },
      { provider: "retired", handle: "a" },
    ];
    expect(canUnlink(ada, [okta, forgejo], "okta")).toBe(false);
    expect(canUnlink(ada, [okta, forgejo], "forgejo")).toBe(true);
    expect(canUnlink(ada, [okta, forgejo], "retired")).toBe(true);
    expect(isLinkOnly([okta, forgejo], "forgejo")).toBe(true);
    expect(isLinkOnly([okta, forgejo], "okta")).toBe(false);
    expect(isLinkOnly([okta, forgejo], "retired")).toBe(false);
  });

  it("names a provider that is no longer configured by its id", () => {
    expect(providerName([github], "gitlab")).toBe("gitlab");
    expect(providerName([github], "default")).toBe("GitHub");
  });
});

describe("linkNotice", () => {
  it("reads the callback's outcome from the query string", () => {
    expect(linkNotice("", [github])).toBeNull();
    expect(linkNotice("?identity_linked=default", [github])).toEqual({
      kind: "ok",
      text: "Linked your GitHub account. You can now sign in with it.",
    });
    // A link-only account links; it is not a way to sign in.
    expect(linkNotice("?identity_linked=forgejo", [okta, forgejo])).toEqual({
      kind: "ok",
      text: "Linked your Forgejo account.",
    });
    const merged = linkNotice("?identity_linked=default&merged=1", [github]);
    expect(merged?.kind).toBe("ok");
    expect(merged?.text).toContain("signed in here before as another account");
  });

  it("an error wins and carries the server's own words", () => {
    const n = linkNotice(
      "?identity_linked=default&identity_link_error=that%20account%20belongs%20to%20%60x%60",
      [github],
    );
    expect(n).toEqual({ kind: "error", text: "that account belongs to `x`" });
  });
});

describe("memberRows", () => {
  it("lists one row per person with their org role and the repositories they also hold a role in", () => {
    const rows = memberRows([
      { id: "pgithub:zed", handle: "github:zed", role: "viewer", project: "web", display_name: "Zed" },
      { id: "palice", handle: "alice", role: "admin", project: "", display_name: "Alice" },
      { id: "palice", handle: "alice", role: "member", project: "web", display_name: "Alice" },
      { id: "palice", handle: "alice", role: "viewer", project: "api", display_name: "Alice" },
      { id: "pcarol", handle: "carol", role: "admin", project: "web", claimed: false },
    ]);
    expect(rows.map((r) => r.handle)).toEqual(["alice", "carol", "github:zed"]);
    expect(rows[0]).toEqual({
      id: "palice", handle: "alice",
      display: "Alice",
      pending: false,
      orgRole: "admin",
      repos: ["api", "web"],
    });
    // Repository roles only: still a member, with no org role.
    expect(rows[1]).toEqual({
      id: "pcarol", handle: "carol",
      display: "carol",
      pending: true,
      orgRole: null,
      repos: ["web"],
    });
  });
});

describe("repoAccessRows", () => {
  const bindings = [
    { id: "pa.kim", handle: "a.kim", role: "owner", project: "", display_name: "Avery", origin: "native" },
    { id: "pj.lee", handle: "j.lee", role: "member", project: "", display_name: "Jordan", origin: "native" },
    { id: "pj.lee", handle: "j.lee", role: "admin", project: "web", display_name: "Jordan", origin: "native" },
    { id: "pr.ok", handle: "r.ok", role: "viewer", project: "web", claimed: false, origin: "import" },
    { id: "ps.p", handle: "s.p", role: "member", project: "api", display_name: "Sam", origin: "import" },
    { id: "pold", handle: "old", role: "viewer", project: "web" },
  ];

  it("splits the people bound to the repository from those its org role reaches", () => {
    const { direct, viaOrg } = repoAccessRows(bindings, "web");
    expect(direct).toEqual([
      { id: "pj.lee", handle: "j.lee", display: "Jordan", pending: false, role: "admin", source: "scarab", orgRole: "member" },
      { id: "pold", handle: "old", display: "old", pending: false, role: "viewer", source: null, orgRole: null },
      { id: "pr.ok", handle: "r.ok", display: "r.ok", pending: true, role: "viewer", source: "forge", orgRole: null },
    ]);
    // j.lee is bound here, so is not listed again under the org; s.p's role
    // is on another repository and reaches nothing here.
    expect(viaOrg).toEqual([{ id: "pa.kim", handle: "a.kim", display: "Avery", pending: false, orgRole: "owner" }]);
  });
});

describe("resyncDiff", () => {
  it("reports the forge's rows added, changed and removed, never a role granted in Scarab", () => {
    const before = [
      { id: "pamy", handle: "amy", role: "member", project: "web", origin: "native" },
      { id: "pbo", handle: "bo", role: "viewer", project: "web", origin: "import" },
      { id: "pcy", handle: "cy", role: "member", project: "web", origin: "import" },
      { id: "pdi", handle: "di", role: "viewer", project: "api", origin: "import" },
    ];
    const after = [
      { id: "pamy", handle: "amy", role: "member", project: "web", origin: "native" },
      { id: "pbo", handle: "bo", role: "admin", project: "web", origin: "import" },
      { id: "ped", handle: "ed", role: "viewer", project: "web", origin: "import", display_name: "Ed" },
      { id: "pdi", handle: "di", role: "viewer", project: "api", origin: "import" },
    ];
    expect(resyncDiff(before, after, "web")).toEqual({
      added: [{ id: "ped", handle: "ed", display: "Ed", role: "viewer" }],
      changed: [{ id: "pbo", handle: "bo", display: "bo", role: "admin", was: "viewer" }],
      removed: [{ id: "pcy", handle: "cy", display: "cy", role: "member" }],
    });
    expect(resyncDiff(before, before, "web")).toEqual({ added: [], changed: [], removed: [] });
  });
});

describe("the merge a link asks to confirm", () => {
  it("reads the merge id from the callback's redirect", () => {
    expect(pendingMergeId("")).toBeNull();
    expect(pendingMergeId("?identity_linked=default")).toBeNull();
    expect(pendingMergeId("?identity_merge=ch-1")).toBe("ch-1");
  });

  it("says the merged account's passkeys were deleted, not moved", () => {
    expect(mergedNotice("github:ada", 1).text).toContain("Its passkey was deleted");
    expect(mergedNotice("github:ada", 2).text).toContain("Its 2 passkeys were deleted");
    expect(mergedNotice("github:ada", 1).kind).toBe("ok");
  });
});

describe("confirming a merge", () => {
  const deps = (over: Partial<Parameters<typeof confirmMerge>[2]> = {}) => {
    const calls = { reload: 0 };
    return {
      calls,
      deps: {
        assert: async () => ({ id: "cred" }),
        confirm: async () => ({ merged: "github:ada", removed_passkeys: 1 }),
        reload: () => {
          calls.reload++;
        },
        webauthnError: () => "The passkey prompt was dismissed or timed out.",
        ...over,
      },
    };
  };

  it("a refused POST has spent the challenge, so the merge is loaded again", async () => {
    const { calls, deps: d } = deps({
      confirm: async () => {
        throw new Error("that passkey is not one of `github:ada`'s");
      },
    });
    const out = await confirmMerge("m1", {}, d);
    expect(out).toEqual({ error: "that passkey is not one of `github:ada`'s" });
    expect(calls.reload).toBe(1);
  });

  it("a dismissed prompt spends nothing: no reload, the same challenge can be tried again", async () => {
    const { calls, deps: d } = deps({
      assert: async () => {
        throw Object.assign(new Error("x"), { name: "NotAllowedError" });
      },
    });
    const out = await confirmMerge("m1", {}, d);
    expect(out).toEqual({ error: "The passkey prompt was dismissed or timed out." });
    expect(calls.reload).toBe(0);
  });

  it("a sign-in linked without a merge says so", async () => {
    const { deps: d } = deps({ confirm: async () => ({ merged: null, removed_passkeys: 0 }) });
    const out = await confirmMerge("m1", {}, d);
    expect("notice" in out && out.notice.text).toContain("nothing was merged");
  });
});

describe("a member's page", () => {
  it("keys it by the Principal's id, never the handle, one encoded segment before a static manage", () => {
    const id = "p_0123456789abcdef0123456789abcdef";
    expect(memberHref("acme", id)).toBe(`/orgs/acme/settings/members/${id}/manage`);
    // Encoded whatever it holds, so an odd value can never become a path.
    for (const odd of ["a/b c", "manage", "100%"]) {
      const parts = memberHref("a b", odd).split("/").filter(Boolean);
      expect(parts, odd).toHaveLength(6);
      expect(parts[5], odd).toBe("manage");
      expect(decodeURIComponent(parts[4]!), odd).toBe(odd);
    }
  });

  it("puts the id in a member row's link, and keeps the handle for reading", () => {
    const [row] = memberRows([
      { id: "p_1", handle: "okta:s.patel@acme.example", role: "viewer", project: "" },
    ]);
    expect(memberHref("acme", row!.id)).not.toContain("patel");
    expect(row!.handle).toBe("okta:s.patel@acme.example");
  });

  it("links each repository to its Access settings", () => {
    expect(repoAccessHref("acme", "web app")).toBe("/acme/web%20app?tab=settings&section=access");
    expect(repoCountLabel(1)).toBe("1 repository");
    expect(repoCountLabel(0)).toBe("0 repositories");
  });

  it("lists the member's repository roles only, by repository, with where each came from", () => {
    expect(
      memberRepoRoles(
        [
          { id: "palice", handle: "alice", role: "admin", project: "" },
          { id: "palice", handle: "alice", role: "member", project: "web", origin: "native" },
          { id: "palice", handle: "alice", role: "viewer", project: "api", origin: "import" },
          { id: "pbob", handle: "bob", role: "admin", project: "web" },
        ],
        "palice",
      ),
    ).toEqual([
      { repo: "api", role: "viewer", source: "forge" },
      { repo: "web", role: "member", source: "scarab" },
    ]);
  });
});

describe("pickerHits", () => {
  const kofi = {
    id: "p_k",
    handle: "k.osei",
    display_name: "Kofi Osei",
    identities: [{ provider: "default", handle: "k.osei" }],
  };
  const lin = {
    id: "p_l",
    handle: "l.chen",
    display_name: null,
    identities: [{ provider: "okta", handle: "lin@acme.example" }],
  };
  const hit = (id: string, handle: string, display_name: string | null = null) => ({
    id,
    handle,
    display_name,
    claimed: true,
    identities: [{ provider: "default", handle }],
  });
  const rows = (listed: ReturnType<typeof pickerHits>) => listed.map((h) => [h.id, h.suggested]);

  it("lists every suggested person, in order, with their linked accounts, before anything is typed", () => {
    const listed = pickerHits("  ", [kofi, lin], [hit("p_x", "x")]);
    expect(rows(listed)).toEqual([
      ["p_k", true],
      ["p_l", true],
    ]);
    expect(listed[1]!.identities).toEqual([{ provider: "okta", handle: "lin@acme.example" }]);
  });

  it("puts the server's matches first, then suggested people that match only here", () => {
    const listed = pickerHits("osei", [kofi, lin], [hit("p_o", "osei2")]);
    expect(rows(listed)).toEqual([
      ["p_o", false],
      ["p_k", true],
    ]);
  });

  it("shows a suggested person the server found once, with the server's data and the tag", () => {
    const server = hit("p_k", "k.osei", "Kofi O. (server)");
    const listed = pickerHits("k.o", [kofi], [hit("p_z", "k.ozawa"), server]);
    expect(rows(listed)).toEqual([
      ["p_z", false],
      ["p_k", true],
    ]);
    expect(listed[1]!.display_name).toBe("Kofi O. (server)");
  });

  it("matches a suggested person by name or linked account, ignoring case", () => {
    expect(rows(pickerHits("KOFI", [kofi, lin], []))).toEqual([["p_k", true]]);
    expect(rows(pickerHits("okta:lin", [kofi, lin], []))).toEqual([["p_l", true]]);
    expect(pickerHits("nobody", [kofi, lin], [])).toEqual([]);
  });

  it("is the server's matches alone with no suggestions", () => {
    expect(rows(pickerHits("x", [], [hit("p_x", "x")]))).toEqual([["p_x", false]]);
  });
});

describe("the Forge account column and the No forge account switch", () => {
  const rows = orgMemberRows([
    {
      id: "p_1",
      handle: "ada",
      repositories: [],
      forge_accounts: [{ provider: "default", handle: "ada" }],
    },
    { id: "p_2", handle: "bob", repositories: [], forge_accounts: [] },
  ]);
  // No login provider is this org's forge: the server says nothing.
  const unknown = orgMemberRows([
    { id: "p_3", handle: "cy", repositories: [], forge_accounts: null },
    { id: "p_4", handle: "di", repositories: [] },
  ]);

  it("reads each member's forge accounts", () => {
    expect(rows.map((r) => r.forgeAccounts)).toEqual([[{ provider: "default", handle: "ada" }], []]);
    expect(unknown.map((r) => r.forgeAccounts)).toEqual([undefined, undefined]);
  });

  it("shows the column only when the server says who linked an account", () => {
    expect(hasForgeAccounts(rows)).toBe(true);
    expect(hasForgeAccounts(unknown)).toBe(false);
    expect(hasForgeAccounts([])).toBe(false);
  });

  it("keeps only the members known to have no forge account", () => {
    expect(withoutForgeAccount(rows).map((r) => r.handle)).toEqual(["bob"]);
    expect(withoutForgeAccount(unknown)).toEqual([]);
  });
});
