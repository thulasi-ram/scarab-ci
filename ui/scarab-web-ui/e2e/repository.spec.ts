// A repository's page, in mock mode: its Settings (the menu, each section and
// the old addresses, who may see Access, Secrets and Cloud identities,
// Disable), and its Environments and Schedules tabs.
import { test, expect, type Page } from "@playwright/test";
import { choose, collectErrors } from "./page-helpers";

/** The menu of a repository's Settings tab. */
const repoMenu = (page: Page) => page.getByRole("navigation", { name: "Repository settings" });

test("a repository's Settings has a menu, and each section opens at its own address", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/acme/scarab");
  await expect(page.locator(".tabs.repo-tabs").getByRole("button")).toHaveText([
    "Runs",
    "Schedules",
    "Environments",
    "Settings",
  ]);
  await page.locator(".tabs.repo-tabs").getByRole("button", { name: "Settings" }).click();
  await expect(page).toHaveURL(/\/acme\/scarab\?tab=settings$/);
  const menu = repoMenu(page);
  await expect(menu.getByRole("link")).toHaveText(["General", "Access", "Secrets", "Cloud identities", "Policies"]);
  await expect(menu.locator('[aria-current="page"]')).toHaveText("General");
  await expect(page.getByRole("button", { name: "Disable repository" })).toBeVisible();

  const access = page.getByRole("table", { name: "Access to scarab" });
  const newSecret = page.getByRole("button", { name: "New secret" });
  const newIdentity = page.getByRole("button", { name: "New cloud identity" });
  const policies = page.locator("#library-policies");
  for (const [label, section, content] of [
    ["Access", "access", access],
    ["Secrets", "secrets", newSecret],
    ["Cloud identities", "cloud-identities", newIdentity],
    ["Policies", "policies", policies],
  ] as const) {
    await menu.getByRole("link", { name: label, exact: true }).click();
    await expect(page).toHaveURL(new RegExp(`/acme/scarab\\?tab=settings&section=${section}$`));
    await expect(content).toBeVisible();
    await expect(menu.locator('[aria-current="page"]')).toHaveText(label);
    // One section at a time.
    for (const other of [access, newSecret, newIdentity, policies]) {
      if (other !== content) await expect(other).toHaveCount(0);
    }
    // The same address, opened.
    await page.reload();
    await expect(content).toBeVisible();
  }

  // Each section is a step in the history.
  await menu.getByRole("link", { name: "General", exact: true }).click();
  await menu.getByRole("link", { name: "Access", exact: true }).click();
  await expect(access).toBeVisible();
  await page.goBack();
  await expect(page).toHaveURL(/\/acme\/scarab\?tab=settings$/);
  await expect(page.getByRole("button", { name: "Disable repository" })).toBeVisible();
  await expect(access).toHaveCount(0);
  expect(errors).toEqual([]);
});

// Kills: a link sent before the menu existed that opens another section, and
// its anchor kept, so Settings opens at Policies for the rest of the visit.
test("the old addresses of a repository's settings open the section they named", async ({ page }) => {
  const errors = collectErrors(page);
  const here = repoMenu(page).locator('[aria-current="page"]');
  await page.goto("/acme/scarab?tab=secrets&secret_env=production");
  await expect(here).toHaveText("Secrets");
  await expect(page.locator(".skey-bar").getByRole("combobox")).toContainText("production");
  await page.goto("/acme/scarab/secrets");
  await expect(here).toHaveText("Secrets");
  for (const [anchor, panel] of [
    ["library-policies", "#library-policies"],
    ["project-lists", "#library-policies"],
    ["plugin-policies", "#plugin-policies"],
  ] as const) {
    // From another page: from this one only the anchor would change.
    await page.goto("/");
    await page.goto(`/acme/scarab?tab=settings#${anchor}`);
    await expect(here).toHaveText("Policies");
    await expect(page.locator(panel)).toBeInViewport();
  }
  await page.locator(".tabs.repo-tabs").getByRole("button", { name: "Runs" }).click();
  await expect(page).toHaveURL(/\/acme\/scarab$/);
  await page.locator(".tabs.repo-tabs").getByRole("button", { name: "Settings" }).click();
  await expect(here).toHaveText("General");
  await page.goto("/acme/scarab?tab=settings&section=nope");
  await expect(here).toHaveText("General");
  expect(errors).toEqual([]);
});

test("on a narrow screen a repository's Settings menu is a dropdown", async ({ page }) => {
  await page.setViewportSize({ width: 600, height: 900 });
  await page.goto("/acme/scarab?tab=settings");
  const section = page.getByRole("combobox", { name: "Repository settings section" });
  await expect(section).toHaveText("General");
  await expect(repoMenu(page).getByRole("link", { name: "Access" })).toBeHidden();
  await choose(page, section, "Access");
  await expect(page).toHaveURL(/\/acme\/scarab\?tab=settings&section=access$/);
  await expect(section).toHaveText("Access");
  await expect(page.getByRole("table", { name: "Access to scarab" })).toBeVisible();
});

// Each section names what an admin would find there first, so a section that
// never opened does not pass for one that hides it.
test("a repository's Access, Secrets and Cloud identities say who can see them", async ({ page }) => {
  const errors = collectErrors(page);
  const view = page.locator("section.page");
  await page.goto("/acme/scarab?tab=settings&section=access&admin_orgs=globex");
  await expect(view.getByText("Only an admin of acme can see and change who has access to scarab.")).toBeVisible();
  await expect(view.getByRole("button", { name: "Re-sync collaborators" })).toHaveCount(0);
  await expect(view.getByRole("button", { name: "Grant access" })).toHaveCount(0);

  await repoMenu(page).getByRole("link", { name: "Secrets", exact: true }).click();
  await expect(view.getByText("Only an admin of this repository can see and change its secrets.")).toBeVisible();
  await expect(view.getByRole("button", { name: "New secret" })).toHaveCount(0);
  await expect(view.getByText(/Could not load/)).toHaveCount(0);

  await repoMenu(page).getByRole("link", { name: "Cloud identities", exact: true }).click();
  await expect(
    view.getByText("Only an admin of this repository can see and change its cloud identities."),
  ).toBeVisible();
  await expect(view.getByRole("button", { name: "New cloud identity" })).toHaveCount(0);
  await expect(view.getByText(/Could not load/)).toHaveCount(0);

  await repoMenu(page).getByRole("link", { name: "General", exact: true }).click();
  await expect(view.locator(".panel-h", { hasText: "Repository" })).toBeVisible();
  await expect(view.getByRole("link", { name: /^https:\/\/github\.com\/acme\/scarab/ })).toBeVisible();
  await expect(view.getByRole("button", { name: "Disable repository" })).toHaveCount(0);
  expect(errors).toEqual([]);
});

// The Settings tab's Disable is the org page's: the same typed-name
// confirmation and unbind, then the repository has no page, so it lands on
// the org page with the repository not enabled.
test("an admin disables an unreachable repository from its Settings tab", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/acme/messaging?tab=settings");
  const repository = page.locator(".panel", {
    has: page.locator(".panel-h", { hasText: "Repository" }),
  });
  await expect(repository.locator(".drow", { hasText: "Connection" })).toContainText(
    "The GitHub App no longer covers this repository",
  );
  await repository.getByRole("button", { name: "Disable repository" }).click();

  const dialog = page.getByRole("dialog");
  await expect(dialog.getByRole("heading", { name: "Disable acme/messaging?" })).toBeVisible();
  await expect(dialog).toContainText("Its settings stay");
  const go = dialog.getByRole("button", { name: "Disable repository" });
  await expect(go).toBeDisabled();
  await dialog.getByRole("textbox").fill("acme/messaging");
  await go.click();

  await expect(page).toHaveURL(/\/orgs\/acme$/);
  await page.getByRole("textbox", { name: "Filter repositories by name" }).fill("messaging");
  const row = page.locator(".org-repo-row", { hasText: "messaging" });
  await expect(row).toContainText("Not enabled");
  await expect(row.getByRole("button", { name: "Enable" })).toBeVisible();
  expect(errors).toEqual([]);
});

test("a repository's Cloud identities are its own, in every Environment", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/acme/scarab?tab=settings&section=cloud-identities");
  const table = page.getByRole("table", { name: "Cloud identities" });
  await expect(table.getByRole("row").filter({ hasText: "vault-read" })).toContainText("Any, or none");
  await expect(table.getByRole("row").filter({ hasText: "deploy-eks" })).toContainText("production");
  await expect(table.getByRole("row")).toHaveCount(3);
  await expect(table).not.toContainText("only acme/scarab");
  expect(errors).toEqual([]);
});

test("a repository's Environments tab is one table whose rows expand into the rules a deploy needs", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/acme/scarab?tab=environments");
  const table = page.locator("table.envt");
  const production = table.getByRole("row", { name: /Production/ });
  await expect(production).toContainText("+1 approver");
  await expect(production).toContainText("5 min");
  await expect(table.getByRole("row", { name: /qa/ })).toContainText("No rules");
  await expect(table.getByRole("row", { name: /Staging/ })).toContainText("Not eligible");

  // Expanding: the sentence, the org's rules beside the rules in force, and the actions.
  await expect(production).toHaveAttribute("aria-expanded", "false");
  // The name cell, not the row's centre: the row also holds the Runs link.
  await production.locator(".envt-name").click();
  await expect(production).toHaveAttribute("aria-expanded", "true");
  await expect(
    table.getByText("A deploy from main needs 2 approvals and a reason, then waits 5 minutes."),
  ).toBeVisible();
  // The name pipelines use is said once, in the detail, not beside the name.
  await expect(production.getByText("production", { exact: true })).toHaveCount(0);
  await expect(table.getByText("Pipelines name it")).toBeVisible();
  // Side by side: the org's value, then the value in force; a changed rule is marked.
  const diff = table.locator("table.envt-diff");
  const approvers = diff.getByRole("row", { name: /Approvers/ });
  await expect(approvers.getByRole("cell").nth(0)).toHaveText("ops-lead");
  await expect(approvers.getByRole("cell").nth(1)).toContainText("ops-lead, j.lee");
  await expect(approvers).toHaveClass(/changed/);
  await expect(diff.getByRole("row", { name: /Refs/ })).not.toHaveClass(/changed/);
  await expect(diff.getByRole("row", { name: /Privileges/ })).toContainText("1 privileged image");
  await expect(table.getByRole("button", { name: "Edit this repo's rules" })).toBeVisible();

  // The keyboard folds it again.
  await production.press("Enter");
  await expect(production).toHaveAttribute("aria-expanded", "false");
  await expect(diff).toHaveCount(0);

  // A withdrawn environment says so, and keeps the rules of its own until removed.
  await table.getByRole("row", { name: /Staging/ }).locator(".envt-name").click();
  await expect(table.getByText("An org admin withdrew this repo. Its own rules stay until removed.")).toBeVisible();
  await expect(table.getByRole("button", { name: "Remove" })).toBeVisible();

  // The Runs link opens the Runs tab filtered by that environment.
  await production.getByRole("link", { name: "Runs in Production" }).click();
  await expect(page).toHaveURL(/\/acme\/scarab\?env=production$/);
  expect(errors).toEqual([]);
});

// A repository's `on: cron:` schedules have a tab of their own, not a panel
// above the runs; a schedule's Runs link opens the Runs tab on the scheduled
// runs of its pipeline.
test("the Schedules tab lists the schedules and links to their scheduled runs", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/acme/scarab");
  const view = page.locator("section.page");
  await expect(view.locator(".runrow").first()).toBeVisible();
  await expect(view.locator(".panel-h", { hasText: "Schedules" })).toHaveCount(0);

  await view.locator(".tabs").getByRole("button", { name: "Schedules" }).click();
  await expect(page).toHaveURL(/\/acme\/scarab\?tab=schedules$/);
  const rows = view.getByRole("table", { name: "Schedules" }).locator("tbody tr");
  await expect(rows).toHaveCount(3);
  const nightly = rows.filter({ hasText: "nightly" });
  await expect(nightly.getByRole("cell").nth(1)).toHaveText("0 2 * * * UTC");
  await expect(nightly.getByRole("cell").nth(3).getByRole("link")).toHaveAttribute(
    "href",
    "/acme/scarab/runs/0190f8a2000071fb8c0011223344aabb",
  );
  await expect(nightly.getByRole("cell").nth(4)).toHaveText("ran");
  await expect(rows.filter({ hasText: "audit" }).getByRole("cell").nth(4)).toHaveText("missed");
  await expect(rows.filter({ hasText: "docs" }).getByRole("cell").nth(3)).toHaveText("not fired yet");

  await nightly.getByRole("link", { name: "Runs" }).click();
  await expect(page).toHaveURL(/\/acme\/scarab\?scheduled=1&pipeline=nightly$/);
  await expect(view.locator(".tabs .tab.on")).toHaveText("Runs");
  const chips = view.locator(".rl-chips");
  await expect(chips.locator(".rl-chip")).toHaveText(["pipelinenightly", "scheduled only"]);
  const runs = view.locator(".runrow");
  await expect(runs).toHaveCount(2);
  for (const run of await runs.all()) {
    await expect(run.locator(".rr-l1")).toContainText("nightly");
    await expect(run.locator(".rr-l2")).toContainText("0 2 * * *");
  }

  // Without the pipeline, the filter keeps only scheduled runs too.
  await chips.getByRole("button", { name: "Remove the pipeline filter" }).click();
  await expect(page).toHaveURL(/\/acme\/scarab\?scheduled=1$/);
  await expect(runs).toHaveCount(2);
  await chips.getByRole("button", { name: "Clear all" }).click();
  await expect(chips).toHaveCount(0);
  await view.getByRole("button", { name: "Filter" }).click();
  await view.getByRole("switch", { name: "Scheduled only" }).click();
  await expect(runs).toHaveCount(2);
  await page.keyboard.press("Escape");
  await expect(view.getByRole("dialog", { name: "Filter the Runs" })).toHaveCount(0);
  expect(errors).toEqual([]);
});
