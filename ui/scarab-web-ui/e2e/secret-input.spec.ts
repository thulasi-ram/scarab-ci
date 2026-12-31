// The box a secret value is typed into, in the dialogs that use it.
import { expect, test } from "@playwright/test";
import { collectErrors } from "./page-helpers";

const KEY = "-----BEGIN KEY-----\nabc\n-----END KEY-----\n";

test("a secret value keeps its line breaks, and the eye works in the box and in the folded line", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/acme/scarab?tab=settings&section=secrets");
  await page.getByRole("button", { name: "New secret" }).first().click();
  const dialog = page.getByRole("dialog");
  const name = dialog.getByRole("textbox", { name: "Name" });
  const value = dialog.getByLabel("Value", { exact: true });
  const eye = dialog.getByRole("button", { name: "Show value" });

  await name.fill("DEPLOY_KEY");
  await expect(eye).toBeDisabled();
  await value.fill(KEY);
  await expect(value).toHaveValue(KEY);
  await expect(value).toHaveCSS("-webkit-text-security", "disc");

  // Pressing the eye while the box is open shows the value and folds nothing.
  await eye.click();
  await expect(eye).toHaveAttribute("aria-pressed", "true");
  await expect(value).toBeFocused();
  await expect(value).toHaveCSS("-webkit-text-security", "none");
  await page.evaluate(() => window.dispatchEvent(new Event("blur")));
  await expect(eye).toHaveAttribute("aria-pressed", "false");

  // Going on to another box folds it, hidden; the eye works there too.
  await name.click();
  await expect(value).toHaveCount(0);
  await expect(dialog).toContainText(`${KEY.length} characters · 3 lines`);
  await expect(dialog).not.toContainText("BEGIN KEY");
  await eye.click();
  await expect(dialog).toContainText("BEGIN KEY");
  await dialog.getByRole("button", { name: "Edit value" }).click();
  await expect(value).toBeFocused();
  await expect(value).toHaveValue(KEY);

  // Save is one click from the open box: nothing moves from under the pointer.
  await dialog.getByRole("button", { name: "Save" }).click();
  await expect(dialog).toHaveCount(0);
  expect(errors).toEqual([]);
});
