// The Runs list's status word card (ticket c5f82a1): a click pins it, so its
// text can be selected and copied. The card sits in a portal; a click in it
// must not reach the row, which opens the Run.
import { test, expect } from "@playwright/test";

const LIST = "/acme/scarab?status=refused";

test("a click pins the status card; a selection in it keeps it open and does not open the Run", async ({ page }) => {
  await page.goto(LIST);
  const word = page.locator(".rr-word.has-card", { hasText: "Refused" }).first();
  await expect(word).toBeVisible();

  await word.click();
  const card = page.getByRole("dialog", { name: "Refused: details" });
  await expect(card).toBeVisible();
  await expect(card).toContainText("rate-limited");
  await expect(word).toHaveAttribute("aria-expanded", "true");

  // Drag across the card's text, as a person selecting it to copy.
  const box = (await card.boundingBox())!;
  await page.mouse.move(box.x + 8, box.y + 10);
  await page.mouse.down();
  await page.mouse.move(box.x + box.width - 8, box.y + 10, { steps: 5 });
  await page.mouse.up();
  await expect(card).toBeVisible();
  await expect(page).toHaveURL(LIST);
  expect(await page.evaluate(() => window.getSelection()?.toString() ?? "")).not.toBe("");

  // Escape closes it and leaves the focus on the word.
  await page.keyboard.press("Escape");
  await expect(card).toBeHidden();
  await expect(word).toBeFocused();

  // Enter on the focused word pins it again; a press elsewhere closes it.
  await page.keyboard.press("Enter");
  await expect(card).toBeVisible();
  await page.locator("body").dispatchEvent("pointerdown");
  await expect(card).toBeHidden();
  await expect(page).toHaveURL(LIST);
});
