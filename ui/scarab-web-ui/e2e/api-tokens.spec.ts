// API tokens: minting under Account settings, the org's list, and a mint whose
// answer was lost. The mock (src/mock/identity.ts) answers in the page.
import { test, expect } from "@playwright/test";
import { collectErrors } from "./page-helpers";

// Kills: a second token, or a "Failed to fetch", after the answer to a mint is
// lost.
test("a mint whose answer was lost is sent again with its key and leaves one token", async ({ page }) => {
  await page.addInitScript(() => {
    (window as unknown as { __scarabMockMintLost: number }).__scarabMockMintLost = 1;
  });
  await page.goto("/settings/tokens");
  await page.getByRole("button", { name: "New token" }).click();
  const dialog = page.getByRole("dialog");
  await dialog.getByRole("textbox", { name: "name" }).fill("lost laptop");
  await dialog.getByRole("radio", { name: /^Me/ }).check();
  await dialog.getByRole("button", { name: "Mint token" }).click();
  await expect(dialog.getByText(/No answer from the server.*list has one token\.$/)).toBeVisible();
  await dialog.getByRole("button", { name: "Mint token" }).click();
  await expect(dialog.getByText(/^scarab_pat_/)).toBeVisible();
  await dialog.getByRole("button", { name: "I've copied it" }).click();
  await expect(page.getByRole("row", { name: /lost laptop/ })).toHaveCount(1);
  const keys = await page.evaluate(() => (window as unknown as { __scarabMockMintKeys: string[] }).__scarabMockMintKeys);
  expect(keys).toHaveLength(2);
  expect(keys[0]).toMatch(/^[0-9a-f]{32}$/);
  expect(keys[1]).toBe(keys[0]);
});

test("a token minted under Account settings shows in the org's list", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/settings/tokens");
  await expect(page.getByRole("heading", { level: 1, name: "API tokens", exact: true })).toBeVisible();
  const page_ = page.locator("section.page");
  const mine = page_.getByRole("table", { name: "Your API tokens" });
  await expect(mine.getByText("release-bot", { exact: true })).toBeVisible();
  // Your own list has no owner column; each row carries its state tags.
  await expect(mine.getByRole("columnheader", { name: "Owner" })).toHaveCount(0);
  await expect(mine.getByRole("row", { name: /status poller/ })).toContainText("expires soon");
  await expect(mine.getByRole("row", { name: /amy's laptop/ })).toContainText("revoked");
  await expect(mine.getByRole("row", { name: /amy's laptop/ }).getByRole("button", { name: "Revoke" })).toHaveCount(0);

  // New token sits beside the page title.
  await page_.locator(".page-head").getByRole("button", { name: "New token" }).click();
  await page.getByRole("textbox", { name: "name" }).fill("e2e laptop");
  // Who uses it has no default, and nothing is minted without it.
  await expect(page.getByRole("button", { name: "Mint token" })).toBeDisabled();
  await page.getByRole("radio", { name: /^An agent or a service/ }).check();
  await page.getByRole("button", { name: "Mint token" }).click();
  await expect(page.getByText(/^scarab_pat_/)).toBeVisible();
  await page.getByRole("button", { name: "I've copied it" }).click();
  await expect(page_.getByText("e2e laptop", { exact: true })).toBeVisible();
  await expect(mine.getByRole("row", { name: /e2e laptop/ })).toContainText("never used");

  // The org's list: the new token with its owner, and no mint button there.
  // Organization settings is its own page, reached from the user menu.
  await page.locator("button.avatar").click();
  await page.getByRole("menu").getByRole("menuitem", { name: "Organization settings" }).click();
  const nav = page.getByRole("navigation", { name: "Settings" });
  await nav.getByRole("link", { name: "API tokens", exact: true }).click();
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/tokens$/);
  const row = page_.getByRole("row", { name: /e2e laptop/ });
  await expect(row).toBeVisible();
  await expect(row.getByText("a.kim", { exact: true })).toBeVisible();
  await expect(row).toContainText("active");
  await expect(row).toContainText("up to Reader");
  await expect(page_.getByRole("button", { name: "New token" })).toHaveCount(0);

  // The headers sort: by last use the most recently used token is first, by
  // creation the one just minted.
  const lastUsed = page_.getByRole("columnheader", { name: "Last used" });
  const created = page_.getByRole("columnheader", { name: "Created" });
  await expect(lastUsed).toHaveAttribute("aria-sort", "descending");
  const first = page_.getByRole("row").nth(1);
  await expect(first).toContainText("release-bot");
  await created.getByRole("button", { name: "Created" }).click();
  await expect(created).toHaveAttribute("aria-sort", "descending");
  await expect(lastUsed).not.toHaveAttribute("aria-sort");
  await expect(first).toContainText("e2e laptop");

  // A row opens on the rest of its record: its calls and its operations.
  await page_.getByRole("button", { name: "release-bot" }).click();
  await expect(page_.getByRole("button", { name: "release-bot" })).toHaveAttribute("aria-expanded", "true");
  await expect(page_.locator("tr.tok-more").getByText(/^18,412/)).toBeVisible();

  // Revoking asks for the token's name typed exactly.
  await row.getByRole("button", { name: "Revoke", exact: true }).click();
  const dialog = page.getByRole("dialog");
  const go = dialog.getByRole("button", { name: "Revoke token" });
  await expect(go).toBeDisabled();
  await dialog.getByRole("textbox", { name: "Type e2e laptop to confirm" }).fill("e2e laptop");
  await expect(go).toBeEnabled();
  expect(errors).toEqual([]);
});
