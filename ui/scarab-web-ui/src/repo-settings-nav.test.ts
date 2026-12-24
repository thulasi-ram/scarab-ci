import { describe, expect, it } from "vitest";
import {
  isRepoTab,
  REPO_SETTINGS_SECTIONS,
  repoPlace,
  repoPlaceQuery,
  repoSettingsHref,
} from "./repo-settings-nav";

/** The place an address's query and hash open, as the page reads them. */
const open = (address: string) => {
  const url = new URL(address, "http://x");
  const q = url.searchParams;
  const { tab, section } = repoPlace({ tab: q.get("tab") ?? "", section: q.get("section") ?? "" }, url.hash);
  return tab === "settings" ? `${tab}/${section}` : tab;
};

describe("a repository page's address", () => {
  it("opens each tab, and Runs for one it does not have", () => {
    expect(open("/acme/web")).toBe("runs");
    expect(open("/acme/web?tab=schedules")).toBe("schedules");
    expect(open("/acme/web?tab=nope")).toBe("runs");
  });

  it("opens each Settings section by its own link", () => {
    for (const { id } of REPO_SETTINGS_SECTIONS) {
      expect(open(repoSettingsHref("acme", "web", id)), id).toBe(`settings/${id}`);
    }
    expect(open("/acme/web?tab=settings&section=nope")).toBe("settings/general");
    expect(repoSettingsHref("acme", "web app", "access")).toBe("/acme/web%20app?tab=settings&section=access");
  });

  // Kills: a link sent before the menu existed that opens another section.
  it("opens the old addresses at the place they named", () => {
    expect(open("/acme/web?tab=settings")).toBe("settings/general");
    expect(open("/acme/web?tab=secrets")).toBe("settings/secrets");
    expect(open("/acme/web?tab=secrets&secret_env=qa")).toBe("settings/secrets");
    for (const anchor of ["library-policies", "project-lists", "plugin-policies"]) {
      expect(open(`/acme/web?tab=settings#${anchor}`), anchor).toBe("settings/policies");
    }
    expect(open("/acme/web?tab=settings#other")).toBe("settings/general");
    expect(isRepoTab("secrets")).toBe(true);
    expect(isRepoTab("nope")).toBe(false);
  });

  it("puts a section before an anchor", () => {
    expect(open("/acme/web?tab=settings&section=access#library-policies")).toBe("settings/access");
  });
});

describe("moving on the page", () => {
  // Kills: `section=access` left on the Runs tab, so Settings opens at Access.
  it("drops the section on another tab, and General names none", () => {
    expect(repoPlaceQuery("?tab=settings&section=access", { tab: "runs", section: "general" })).toBe("");
    expect(repoPlaceQuery("?tab=settings&section=access", { tab: "schedules", section: "general" })).toBe(
      "?tab=schedules",
    );
    expect(repoPlaceQuery("?tab=settings&section=access", { tab: "settings", section: "general" })).toBe(
      "?tab=settings",
    );
  });

  it("keeps the Runs filters and the picked Environment", () => {
    expect(repoPlaceQuery("?branch=x", { tab: "settings", section: "access" })).toBe(
      "?branch=x&tab=settings&section=access",
    );
    expect(repoPlaceQuery("?tab=secrets&secret_env=qa", { tab: "settings", section: "secrets" })).toBe(
      "?tab=settings&secret_env=qa&section=secrets",
    );
  });
});
