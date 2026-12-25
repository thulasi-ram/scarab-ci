// Settings › Groups and the approvers of an environment, in mock mode: a
// group made and filled there, named on an environment, and emptied again;
// and a team of the forge named as an approver.
import { test, expect } from "@playwright/test";

test("a group is created, named as an approver, and warns once it is empty", async ({ page }) => {
  const errors: string[] = [];
  page.on("pageerror", (err) => errors.push(`pageerror: ${err.message}`));
  page.on("console", (msg) => {
    if (msg.type() === "error") errors.push(`console.error: ${msg.text()}`);
  });
  // The mock keeps changes for the page load, so the test moves by links.
  await page.goto("/orgs/acme/settings/groups");
  const nav = page.getByRole("navigation", { name: "Settings" });
  const main = page.locator("section.page");
  await expect(page.getByRole("table", { name: "Groups" })).toContainText("release-managers");

  await page.getByRole("button", { name: "New group" }).click();
  const dialog = page.getByRole("dialog");
  await dialog.getByRole("textbox", { name: "Name" }).fill("db-admins");
  await dialog.getByRole("button", { name: "Create group" }).click();
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/groups\/~g_[0-9a-f]{32}\/manage$/);
  await expect(page.getByRole("heading", { level: 1 })).toHaveText(/Groups\s*db-admins$/);

  await main.getByRole("textbox", { name: "Find a user" }).fill("m.diaz");
  await main.getByRole("button", { name: /Morgan Diaz/ }).click();
  await main.getByRole("button", { name: "Add 1 person" }).click();
  await expect(main.getByRole("table", { name: "People" })).toContainText("m.diaz");

  // Renamed from the menu beside the title, and back.
  for (const [was, is] of [
    ["db-admins", "dba"],
    ["dba", "db-admins"],
  ] as const) {
    await main.getByRole("button", { name: `Actions for ${was}` }).click();
    await main.getByRole("menuitem", { name: "Rename" }).click();
    await dialog.getByRole("textbox", { name: "Name" }).fill(is);
    await dialog.getByRole("button", { name: "Rename" }).click();
    await expect(dialog).toHaveCount(0);
    await expect(page.getByRole("heading", { level: 1 })).toHaveText(new RegExp(`Groups\\s*${is}$`));
  }

  // Named on an environment, its people are who can approve.
  await nav.getByRole("link", { name: "Environments", exact: true }).click();
  const list = page.getByRole("list", { name: "Environments" });
  await list.getByRole("listitem").filter({ hasText: "Production" }).getByRole("link", { name: "Manage" }).click();
  await main.getByRole("textbox", { name: "Find a person or a group" }).fill("db-");
  await main.getByRole("button", { name: /db-admins/ }).click();
  await expect(main.getByRole("heading", { name: "2 people can approve now" })).toBeVisible();
  const who = main.getByRole("list", { name: "Who can approve" });
  await expect(who.getByRole("listitem").filter({ hasText: "m.diaz" })).toContainText("db-admins");
  await main.getByRole("button", { name: "Remove ops-lead" }).click();
  await expect(main.getByRole("heading", { name: "1 person can approve now" })).toBeVisible();
  await main.getByRole("button", { name: "Save", exact: true }).click();
  await expect(page.getByText("Production is saved.")).toBeVisible();

  // In use it cannot be deleted; emptied, both pages say that deploys wait.
  await nav.getByRole("link", { name: "Groups", exact: true }).click();
  await page.getByRole("link", { name: "db-admins" }).click();
  await main.getByRole("button", { name: "Actions for db-admins" }).click();
  const remove = main.getByRole("menuitem", { name: "Delete group" });
  await expect(remove).toBeDisabled();
  await expect(remove).toContainText("Approver for production. Take it off those lists first.");
  await page.keyboard.press("Escape");
  await main.getByRole("button", { name: "Remove", exact: true }).click();
  await dialog.getByRole("button", { name: "Remove", exact: true }).click();
  await expect(main.getByText(/Nobody can approve through db-admins, so deploys that need it wait/)).toBeVisible();
  await main.getByRole("link", { name: "production" }).first().click();
  await expect(main.getByRole("heading", { name: "Nobody can approve now" })).toBeVisible();
  await expect(main.getByText(/The gate never opens to everyone/)).toBeVisible();
  expect(errors).toEqual([]);
});

test("a team of the forge is named as an approver from the search", async ({ page }) => {
  await page.goto("/orgs/acme/settings/groups");
  const main = page.locator("section.page");
  const teams = page.getByRole("table", { name: "Forge teams" });
  await expect(teams.getByRole("row").filter({ hasText: "acme/qa" })).toContainText("cannot be read");
  await expect(teams).not.toContainText("acme/sre");

  const nav = page.getByRole("navigation", { name: "Settings" });
  await nav.getByRole("link", { name: "Environments", exact: true }).click();
  const list = page.getByRole("list", { name: "Environments" });
  await list.getByRole("listitem").filter({ hasText: "Production" }).getByRole("link", { name: "Manage" }).click();
  const search = main.getByRole("textbox", { name: "Find a person or a group" });
  // One nobody named here before, then one that was.
  await search.fill("acme/s");
  await main.getByRole("button", { name: /acme\/sre/ }).click();
  const entries = main.getByRole("list", { name: "Approvers" });
  await expect(entries.getByRole("listitem").filter({ hasText: "acme/sre" })).toContainText("Forge team · 1 person");
  await search.fill("acme/p");
  await main.getByRole("button", { name: /acme\/platform/ }).click();
  // ops-lead, and two people of whom one is in both teams.
  await expect(main.getByRole("heading", { name: "3 people can approve now" })).toBeVisible();
  await expect(main.getByText("zed-contractor in acme/platform has not signed in to Scarab.")).toBeVisible();
});
