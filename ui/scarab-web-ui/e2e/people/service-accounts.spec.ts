// Service accounts under Organization settings. The mock
// (src/mock/people/service-accounts.ts) answers in the page.
import { test, expect } from "@playwright/test";
import { collectErrors } from "../page-helpers";

// Kills: a service account that cannot be created, given a role or a token
// from the page, and a token value that is lost because the dialog closed.
test("an admin creates a service account, lets it read a repository and makes its token", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/service-accounts");
  const list = page.getByRole("table", { name: "Service accounts" });
  await expect(list.getByRole("row", { name: /claude-payments/ })).toContainText("orders-api");
  await expect(list.getByRole("row", { name: /grafana/ })).toContainText("no access");

  await page.locator(".page-head").getByRole("button", { name: "New service account" }).click();
  const dialog = page.getByRole("dialog");
  const create = dialog.getByRole("button", { name: "Create service account" });
  await dialog.getByRole("textbox", { name: "Name" }).fill("claude-search");
  await expect(create).toBeDisabled();
  await dialog.getByPlaceholder("Find a person or a group").fill("m.diaz");
  await dialog.getByRole("button", { name: /m\.diaz/ }).first().click();
  await create.click();

  await expect(page).toHaveURL(/\/settings\/service-accounts\/[^/]+\/manage$/);
  await page.getByRole("button", { name: "Give a role" }).click();
  await dialog.getByRole("combobox").click();
  await page.getByRole("option", { name: "acme/orders-api" }).click();
  await dialog.getByRole("button", { name: "Give Reader" }).click();
  await expect(page.locator(".drow").getByText("acme/orders-api", { exact: true })).toBeVisible();

  await page.getByRole("button", { name: "New token" }).click();
  await dialog.getByRole("textbox", { name: "Name" }).fill("search channel");
  const mint = dialog.getByRole("button", { name: "Create token" });
  await expect(mint).toBeDisabled();
  await dialog.getByRole("checkbox", { name: /^run\.read/ }).check();
  await mint.click();
  await expect(dialog.getByText(/^scarab_sat_/)).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(dialog.getByText(/^scarab_sat_/)).toBeVisible();
  await dialog.getByRole("button", { name: "I've copied it" }).click();
  await expect(page.getByRole("table", { name: "Tokens of claude-search" })).toContainText("search channel");

  await page.getByRole("button", { name: "Actions for claude-search" }).click();
  await page.getByRole("menuitem", { name: /^Disable/ }).click();
  await dialog.getByRole("button", { name: "Disable" }).click();
  await expect(page.getByText("its tokens are refused")).toBeVisible();
  expect(errors).toEqual([]);
});
