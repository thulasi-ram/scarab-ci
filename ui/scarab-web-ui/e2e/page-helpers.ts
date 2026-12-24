// What the settings and repository specs both use: the errors a page logs, and
// the app's dropdown.
import type { Locator, Page } from "@playwright/test";

/** The errors `page` throws or logs from here on; a spec expects none. */
export function collectErrors(page: Page): string[] {
  const errors: string[] = [];
  page.on("pageerror", (err) => errors.push(`pageerror: ${err.message}`));
  page.on("console", (msg) => {
    if (msg.type() === "error") errors.push(`console.error: ${msg.text()}`);
  });
  return errors;
}

/** The options of an open dropdown (the app's one dropdown, not a native
 *  select): open `combobox` first. */
export function listOptions(page: Page) {
  return page.getByRole("listbox").getByRole("option");
}

/** Open the dropdown `combobox` and pick the option named `name`. */
export async function choose(page: Page, combobox: Locator, name: string) {
  await combobox.click();
  await listOptions(page).getByText(name, { exact: true }).click();
}
