// An org admin deletes the files of a run: what the dialog says before, the notice and
// the line in place of each file after. By keyboard and at phone width.
import { test, expect } from "@playwright/test";
import { collectErrors } from "../page-helpers";

// The run of the release notes: its output is needed by #121.
const RUN = "/acme/scarab/runs/0190f8a2000071fb8c00f11e5a7c9d42";

test("an admin deletes a run's files with the keyboard on a phone", async ({ page }) => {
  const errors = collectErrors(page);
  await page.setViewportSize({ width: 375, height: 740 });
  await page.goto(RUN);
  await page.getByRole("button", { name: "More run actions" }).focus();
  await page.keyboard.press("Enter");
  const item = page.getByRole("menuitem", { name: /Delete files/ });
  while (!(await item.evaluate((el) => el === document.activeElement))) await page.keyboard.press("ArrowDown");
  await page.keyboard.press("Enter");

  const dialog = page.getByRole("dialog", { name: "Delete files of run #126?" });
  const send = dialog.getByRole("button", { name: "Delete files" });
  await dialog.getByRole("checkbox", { name: "Logs" }).press("Space");
  await expect(send).toBeDisabled();
  await dialog.getByRole("checkbox", { name: "Stored outputs and inputs" }).press("Space");
  await expect(dialog).toContainText("1 stored output is kept until");
  await expect(dialog.getByRole("link", { name: "#121" })).toBeVisible();
  await expect(dialog).toContainText("can never be rerun after this, because it was started with 1 uploaded file");
  const box = (await dialog.boundingBox())!;
  expect(box.x).toBeGreaterThanOrEqual(0);
  expect(box.x + box.width).toBeLessThanOrEqual(375);
  expect(await dialog.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true);
  await dialog.getByRole("textbox", { name: /Reason/ }).fill("A token was printed");
  await page.keyboard.press("Enter");

  await expect(dialog).toBeHidden();
  const notice = page.getByRole("status").filter({ hasText: "Ada Kim is deleting this run's" });
  await expect(notice).toContainText("Reason: A token was printed");
  await expect(notice).toContainText("Stored outputs: 1 kept for now");
  await expect(page.getByRole("button", { name: "Rerun from here" })).toBeDisabled();
  await expect(page.getByRole("button", { name: "Debug pod" })).toBeDisabled();
  await expect(page.getByText(/^\s*Ada Kim asked on .* to delete these logs/)).toBeVisible();
  await page.getByRole("button", { name: "Workspace", exact: true }).click();
  await expect(page.getByText(/^\s*Ada Kim asked on .* to delete these stored outputs/)).toBeVisible();
  await page.getByRole("tab", { name: /^Inputs/ }).click();
  await expect(page.getByRole("link", { name: "Download" })).toHaveCount(0);
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(375);
  expect(errors).toEqual([]);
});
