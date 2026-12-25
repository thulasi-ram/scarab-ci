// A button whose click starts a request shows that the request runs until it
// ends (git-bug bbd68df; the rule is in styles.css under "Buttons"). Checked
// on the org page's Enable, with the mock holding back the bind request.
import { test, expect } from "@playwright/test";

const DELAY_MS = 1500;

test("Enable shows a spinner, sends one request, and shows its result in the row", async ({ page }) => {
  await page.addInitScript((delayMs) => {
    (window as unknown as { __scarabMockSlow: unknown }).__scarabMockSlow = {
      method: "POST",
      path: "^/v1/connections/[^/]+/repos$",
      delayMs,
    };
  }, DELAY_MS);
  await page.goto("/orgs/acme");
  await page.getByRole("textbox", { name: "Filter repositories by name" }).fill("r");

  const row = page.locator(".org-repo-row").filter({ hasText: "runbooks" });
  const other = page.locator(".org-repo-row").filter({ hasText: "terraform-modules" });
  const enable = row.getByRole("button", { name: "Enable" });
  await expect(enable).toBeEnabled();
  // Measured in the page's font: the fallback's label is under 1px narrower.
  await page.evaluate(() => document.fonts.ready.then(() => undefined));
  const idle = (await enable.boundingBox())!;

  // Started from the keyboard: the button keeps focus while it runs.
  await enable.focus();
  await page.keyboard.press("Enter");
  // The locator is by position in the row: the button's name is now its
  // "-ing" label.
  const button = row.locator("button.btn-act");
  await expect(button).toHaveAttribute("aria-busy", "true");
  await expect(button).toHaveAttribute("aria-disabled", "true");
  await expect(button).toBeFocused();
  await expect(button).toHaveAccessibleName("Enabling…");
  // The page's live region reads the busy label out.
  await expect(page.locator("[data-busy-announcer]")).toHaveText("Enabling…");
  await expect(button.locator(".btn-spin")).toBeVisible();
  // Its width does not change, so the row does not move.
  const busy = (await button.boundingBox())!;
  expect(busy.width).toBe(idle.width);
  // Another row's button stays usable.
  await expect(other.getByRole("button", { name: "Enable" })).toBeEnabled();

  // A second click, or Enter again, sends nothing.
  await button.click({ force: true });
  await page.keyboard.press("Enter");
  expect(await page.evaluate(() => (window as unknown as { __scarabMockSlow: { seen: number } }).__scarabMockSlow.seen)).toBe(1);

  // The result shows in the row, and the row now offers Disable.
  await expect(row.getByRole("status")).toHaveText("Enabled acme/runbooks.", { timeout: DELAY_MS * 4 });
  await expect(row.getByRole("button", { name: "Disable" })).toBeEnabled();
  await expect(row.locator("[aria-busy=true]")).toHaveCount(0);
});
