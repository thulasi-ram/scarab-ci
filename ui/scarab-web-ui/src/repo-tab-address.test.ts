import { describe, expect, it } from "vitest";
import { repoTabHref } from "./repo-tab-address";

describe("repoTabHref", () => {
  it("moves a tab into the query", () => {
    expect(repoTabHref("acme", "web", "settings", "")).toBe("/acme/web?tab=settings");
  });

  it("keeps the query of a Runs address", () => {
    expect(repoTabHref("acme", "web", "runs", "?branch=x&author=bob")).toBe("/acme/web?branch=x&author=bob");
    expect(repoTabHref("acme", "web", "runs", "")).toBe("/acme/web");
  });

  it("puts the path's tab in place of the query's", () => {
    expect(repoTabHref("acme", "web", "secrets", "?tab=settings&env=prod")).toBe("/acme/web?tab=secrets&env=prod");
    expect(repoTabHref("acme", "web", "runs", "?tab=settings&pr=7")).toBe("/acme/web?pr=7");
  });

  it("encodes the org and repository", () => {
    expect(repoTabHref("my org", "a/b", "schedules", "")).toBe("/my%20org/a%2Fb?tab=schedules");
  });
});
