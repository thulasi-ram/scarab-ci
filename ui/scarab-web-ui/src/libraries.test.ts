import { describe, it, expect } from "vitest";
import {
  diffLines,
  libraryChips,
  repositoryLines,
  defaultLibraryName,
  isLibraryName,
  libraryId,
  libraryManageHref,
  libraryNameError,
  removedLibraryYanks,
  strayTrust,
  trustedSourceRows,
  versionLabel,
  askedOtherRef,
  fetchedAt,
  fetchedAtLabel,
  reviewAction,
  reviewActionLabel,
  yanksOfLibrary,
  shortHash,
  refError,
  sourceError,
  splitSource,
  toFetchBody,
  yankReasonError,
} from "./libraries";

const C = "0123456789abcdef0123456789abcdef01234567";

describe("sourceError", () => {
  it("reads the file, with or without a ref after @", () => {
    expect(sourceError("github.com/acme/libs//deploy/helm.yaml")).toBeNull();
    expect(sourceError(`https://github.com/acme/libs//x.yml@${C}`)).toBeNull();
    expect(sourceError("github.com/acme/libs//x.yaml@main")).toBeNull();
    expect(sourceError("")).toBeNull();
    expect(sourceError("github.com/acme/libs/x.yaml")).toMatch(/\/\//);
    expect(sourceError("github.com/acme//x.yaml")).toMatch(/<host>\/<owner>\/<repo>/);
    expect(sourceError("github.com/acme/libs//../x.yaml")).toMatch(/repo-relative/);
    expect(sourceError("github.com/acme/libs//x.sh")).toMatch(/\.yaml/);
  });
});

describe("splitSource and refError", () => {
  it("splits at the first @, since a ref may hold one and a file may not", () => {
    expect(splitSource(` https://github.com/acme/libs//d.yaml@release@2 `)).toEqual({
      source: "github.com/acme/libs//d.yaml",
      ref: "release@2",
    });
    expect(splitSource("github.com/acme/libs//d.yaml")).toEqual({ source: "github.com/acme/libs//d.yaml", ref: "" });
  });
  it("refuses a ref with spaces", () => {
    expect(refError("feature/x")).toBeNull();
    expect(refError("")).toBeNull();
    expect(refError("my branch")).toMatch(/spaces/);
    expect(refError("..")).toMatch(/not a ref/);
    expect(refError("main\u202ex")).toMatch(/printable ASCII/);
  });
});

describe("toFetchBody", () => {
  const blank = { source: "", ref: "", connection: "", name: "" };
  it("pins a full commit in the source and sends a branch or tag as ref", () => {
    expect(toFetchBody({ ...blank, source: " github.com/acme/libs//d.yaml ", ref: C })).toEqual({
      body: { source: `github.com/acme/libs//d.yaml@${C}` },
    });
    expect(toFetchBody({ ...blank, source: "github.com/acme/libs//d.yaml", ref: "v1.2.0" })).toEqual({
      body: { source: "github.com/acme/libs//d.yaml", ref: "v1.2.0" },
    });
    // A review link from before the Ref field: the commit after @.
    expect(toFetchBody({ ...blank, source: `github.com/acme/libs//d.yaml@${C}` })).toEqual({
      body: { source: `github.com/acme/libs//d.yaml@${C}` },
    });
    expect(
      toFetchBody({ source: "github.com/acme/libs//d.yaml", ref: "main", connection: "gh", name: "platform::helm" }),
    ).toEqual({
      body: { source: "github.com/acme/libs//d.yaml", ref: "main", connection: "gh", name: "platform::helm" },
    });
  });
  it("refuses an empty source or ref, or a bad name", () => {
    expect(toFetchBody(blank).error).toMatch(/source is required/);
    expect(toFetchBody({ ...blank, source: "github.com/acme/libs//d.yaml" }).error).toMatch(/branch, tag or commit/);
    for (const name of ["-x", "a b", "x${y}", "a:b"]) {
      expect(toFetchBody({ ...blank, source: "github.com/acme/libs//d.yaml", ref: "main", name }).error).toMatch(
        /is not a library name: a library name is parts of letters/,
      );
    }
    expect(libraryNameError("")).toBeNull();
  });
});

describe("the library name rule", () => {
  it("takes parts joined by :: or /", () => {
    for (const good of [
      "scarab-ci::source::clone",
      "acme::scarab-libs::deploy-helm",
      "deploy",
      "acme::platform/helm",
      "_x.y-z",
      "x".repeat(255),
    ]) {
      expect(isLibraryName(good), good).toBe(true);
    }
  });
  it("refuses an empty part, a lone colon, a leading . or -, and punctuation", () => {
    for (const bad of [
      "",
      "acme:x",
      "::x",
      "x::",
      "x/",
      "/x",
      "a b",
      "-x",
      "a::.b",
      "a${x}",
      "a//b",
      "a::::b",
      ":",
      ":::",
      "a:::b",
      'a"b',
      "a'b",
      "a@b",
      "a#b",
      "a%b",
      "a?b",
      "a\\b",
      "a~b",
      "a,b",
      "a\tb",
      "caf\u00e9",
      "x".repeat(256),
    ]) {
      expect(isLibraryName(bad), JSON.stringify(bad)).toBe(false);
    }
  });
  it("defaults to <owner>::<repo>::<file name>", () => {
    expect(defaultLibraryName("github.com/acme/scarab-libs//deploy-helm.yaml")).toBe("acme::scarab-libs::deploy-helm");
    expect(defaultLibraryName(`https://github.com/acme/libs//ci/build.yml@${C}`)).toBe("acme::libs::build");
    expect(defaultLibraryName("github.com/acme/libs//x.yaml.yml")).toBe("acme::libs::x.yaml");
    expect(defaultLibraryName("github.com/acme/libs")).toBeNull();
    expect(defaultLibraryName("")).toBeNull();
  });
});

describe("diffLines", () => {
  it("reads the server's sign column", () => {
    expect(diffLines(" a\n-b\n+c\n")).toEqual([
      { sign: " ", text: "a" },
      { sign: "-", text: "b" },
      { sign: "+", text: "c" },
    ]);
    expect(diffLines("")).toEqual([]);
  });
});

describe("lines", () => {
  it("say what an admin needs to know", () => {
    expect(shortHash("a".repeat(64))).toBe("aaaaaaaaaaaa");
    expect(yankReasonError(" ")).toMatch(/reason/);
    expect(yankReasonError("CVE-2026-1")).toBeNull();
  });
});

describe("the list and manage pages", () => {
  it("names an installation in the URL by its id", () => {
    const l = { id: "b72d4f1e06", name: "acme::scarab-libs::deploy-helm.v2" };
    expect(libraryId(l)).toBe("lib:acme::scarab-libs::deploy-helm.v2");
    expect(libraryManageHref("ac me", l)).toBe("/orgs/ac%20me/settings/libraries/b72d4f1e06/manage");
  });
  it("tags a yanked version first, then whether its source is trusted", () => {
    const source = `github.com/acme/libs//x.yaml@${C}`;
    const trusted = [{ source: "github.com/acme/libs//x.yaml", trusted_by: "a.kim" }];
    expect(libraryChips({ source }, []).map((c) => c.label)).toEqual(["untrusted source"]);
    expect(libraryChips({ source }, trusted).map((c) => [c.label, c.tone])).toEqual([["trusted source", "ok"]]);
    const yanked = libraryChips({ source, yanked: { reason: "leaks a token", yanked_by: "j.lee" } }, trusted);
    expect(yanked.map((c) => c.label)).toEqual(["yanked", "trusted source"]);
    expect(yanked[0]!.title).toBe("Yanked by j.lee: leaks a token");
  });
  it("calls a source untrusted only when it holds no grant", () => {
    const source = `github.com/acme/libs//x.yaml@${C}`;
    const key = "github.com/acme/libs//x.yaml";
    const grants = [
      { source: key, trusted_by: "a.kim", grant: "build_sandbox" },
      { source: key, trusted_by: "a.kim", grant: "registry_credential" },
    ];
    expect(libraryChips({ source }, grants).map((c) => c.label)).toEqual(["build sandbox", "registry credential"]);
    // Another source's grant does not count.
    const other = [{ source: "github.com/acme/libs//y.yaml", trusted_by: "a.kim", grant: "build_sandbox" }];
    expect(libraryChips({ source }, other).map((c) => c.label)).toEqual(["untrusted source"]);
  });
  it("finds a grant only for the repository it was given to", () => {
    const source = "github.com/acme/libs//x.yaml";
    const grant = { source, repository_id: 100, trusted_by: "a.kim", grant: "build_sandbox" };
    const chips = (repository_id: number | null) => libraryChips({ source, repository_id }, [grant]).map((c) => c.label);
    expect(chips(100)).toEqual(["build sandbox"]);
    expect(chips(200)).toEqual(["untrusted source"]);
    expect(chips(null)).toEqual(["untrusted source"]);
  });
  it("says which repository a version is from, and when it is another one", () => {
    const read = {
      repository: { id: 100, owner: "acme", created_at: "2024-03-01T10:22:41Z" },
      repository_id: 100,
      repository_recorded: false,
      repository_changed: false,
    };
    expect(repositoryLines(read)).toEqual({ facts: "Repository id 100, owner acme, created 2024-03-01", notes: [] });
    expect(repositoryLines({ ...read, repository_recorded: true }).facts).toMatch(/^Recorded repository id 100,/);
    const changed = repositoryLines({ ...read, repository_changed: true });
    expect(changed.notes.map((n) => n.warn)).toEqual([true]);
    expect(repositoryLines({ ...read, repository_id: 90 }).notes[0]!.text).toContain("from repository id 90");
    const unrecorded = repositoryLines({ ...read, repository_id: null });
    expect(unrecorded.notes.map((n) => n.warn)).toEqual([true]);
    expect(unrecorded.notes[0]!.text).toContain("To record id 100,");
    const unread = repositoryLines({ ...read, repository: null, repository_id: null, repository_unread: "HTTP 403" });
    expect(unread.facts).toBe("The forge gave no repository id (HTTP 403).");
    expect(unread.notes).toHaveLength(1);
  });
  it("lists every yank of a library on its page, the installed version's marked", () => {
    const y = (content_hash: string, name: string, yanked_at: number) => ({ content_hash, name, yanked_at });
    const helm = { name: "acme::helm", content_hash: "cc" };
    const yanks = [
      y("aa", "acme::helm", 1),
      y("bb", "acme::probe", 2),
      // Installed as acme::helm, first fetched for another name.
      y("cc", "acme::helm-old", 3),
    ];
    expect(yanksOfLibrary(yanks, helm).map((x) => [x.content_hash, x.installed])).toEqual([
      ["cc", true],
      ["aa", false],
    ]);
    expect(yanksOfLibrary(yanks, { ...helm, content_hash: "dd" }).map((x) => x.installed)).toEqual([false]);
  });
  it("keeps on the list only the yanks and trust no installation holds", () => {
    const installed = [
      { name: "acme::x", content_hash: "aa", source: `github.com/acme/libs//x.yaml@${C}` },
    ];
    const yank = (content_hash: string, name: string) => ({ content_hash, name: `acme::${name}`, yanked_at: 0 });
    // An earlier version of an installed library is on its manage page, not here.
    expect(
      removedLibraryYanks([yank("aa", "x"), yank("a0", "x"), yank("bb", "gone")], installed).map((y) => y.content_hash),
    ).toEqual(["bb"]);
    expect(
      strayTrust([{ source: "github.com/acme/libs//x.yaml" }, { source: "github.com/acme/libs//y.yaml" }], installed),
    ).toEqual([{ source: "github.com/acme/libs//y.yaml" }]);
  });
  it("names a fetch by its ref and the commit it resolved to", () => {
    expect(fetchedAtLabel({ requested_ref: "v1.2.0", resolved_commit: C })).toBe("v1.2.0 → 0123456");
    expect(fetchedAt({ requested_ref: "main", resolved_commit: C })).toEqual({ ref: "main", commit: C, short: "0123456" });
    // Fetched pinned to a commit, or with the commit as the ref: the commit alone.
    expect(fetchedAtLabel({ requested_ref: null, resolved_commit: C })).toBe("0123456");
    expect(fetchedAtLabel({ resolved_commit: C })).toBe("0123456");
    expect(fetchedAtLabel({ requested_ref: C, resolved_commit: C })).toBe("0123456");
    expect(fetchedAt({ requested_ref: " ", resolved_commit: C }).ref).toBeNull();
    // A short commit as the ref reads as the commit; a 6-character one does not.
    expect(fetchedAtLabel({ requested_ref: "0123456789", resolved_commit: C })).toBe("0123456");
    expect(fetchedAtLabel({ requested_ref: "012345", resolved_commit: C })).toBe("012345 → 0123456");
  });
  it("says when the fetch answered another ref than the one asked for", () => {
    expect(askedOtherRef("v1.4.0", { requested_ref: "v1.4.0", resolved_commit: C })).toBe(false);
    expect(askedOtherRef(C, { requested_ref: null, resolved_commit: C })).toBe(false);
    expect(askedOtherRef("v1.4.0", { requested_ref: "main", resolved_commit: C })).toBe(true);
    expect(askedOtherRef("", { requested_ref: "main", resolved_commit: C })).toBe(false);
  });
  it("moves the installed file to a new commit when only the commit changed", () => {
    const D = "f".repeat(40);
    const installed = { content_hash: "h1", requested_ref: "v1.1.0", resolved_commit: C };
    const at = (requested_ref: string | null, resolved_commit: string, content_unchanged = true) => ({
      content_hash: "h1",
      requested_ref,
      resolved_commit,
      content_unchanged,
      current: installed,
    });
    expect(reviewAction({ ...at("v1.1.0", C), current: null, content_unchanged: false })).toBe("install");
    expect(reviewAction(at("v1.2.0", D, false))).toBe("upgrade");
    // The same file: at a new commit, under a new ref, or pinned, it moves.
    expect(reviewAction(at("v1.2.0", D))).toBe("move");
    expect(reviewAction(at("v1.2.0", C))).toBe("move");
    expect(reviewAction(at(null, C))).toBe("move");
    // At the ref and commit installed, nothing would change.
    expect(reviewAction(at("v1.1.0", C))).toBe("installed");
    expect(reviewAction({ ...at(null, C), current: { ...installed, requested_ref: undefined } })).toBe("installed");
    expect(reviewActionLabel("move")).toBe("Move to this commit");
    expect(reviewActionLabel("upgrade")).toBe("Upgrade");
    expect(reviewActionLabel("install")).toBe("Install");
  });
  it("names a version by its source and a short commit", () => {
    expect(versionLabel(`github.com/acme/libs//x.yaml@${C}`)).toBe("github.com/acme/libs//x.yaml@0123456");
    expect(versionLabel("github.com/acme/libs//x.yaml")).toBe("github.com/acme/libs//x.yaml");
  });
  it("matches each trusted source to the installations that come from it", () => {
    const installed = [
      { id: "1", source: `github.com/acme/libs//x.yaml@${C}` },
      { id: "2", source: `github.com/acme/libs//x.yaml@${"f".repeat(40)}` },
      { id: "3", source: `github.com/acme/libs//x.yaml.bak@${C}` },
    ];
    const rows = trustedSourceRows(
      [{ source: "github.com/acme/libs//x.yaml" }, { source: "github.com/acme/libs//y.yaml" }],
      installed,
    );
    expect(rows.map((r) => r.libraries.map((l) => l.id))).toEqual([["1", "2"], []]);
  });
});
