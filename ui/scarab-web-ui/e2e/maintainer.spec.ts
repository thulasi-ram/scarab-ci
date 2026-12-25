// Someone who maintains one environment of an org they do not administer, in
// mock mode: they reach it from Settings, change who approves, and find
// nothing else to change.
import { test, expect } from "@playwright/test";

test("a maintainer changes the approvers of their environment and nothing else", async ({ page }) => {
  const errors: string[] = [];
  page.on("pageerror", (err) => errors.push(`pageerror: ${err.message}`));
  page.on("console", (msg) => {
    if (msg.type() === "error") errors.push(`console.error: ${msg.text()}`);
  });
  await page.goto("/settings?maintains=acme/production");
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/environments/);
  const nav = page.getByRole("navigation", { name: "Settings" });
  await expect(nav.getByRole("link")).toHaveText(["Environments"]);
  const main = page.locator("section.page");
  const list = page.getByRole("table", { name: "Environments" });
  await expect(list.getByRole("row")).toHaveCount(2);
  await expect(main.getByRole("button", { name: "New environment" })).toHaveCount(0);

  await list.getByRole("link", { name: "Production" }).click();
  // Projects is shown and says who changes it.
  await expect(main.getByText("All projects in acme")).toBeVisible();
  await expect(main.getByText("Org admins only").first()).toBeVisible();
  await expect(main.getByText("An org admin manages this environment's cloud identities.")).toBeVisible();
  for (const name of [
    "Edit Projects",
    "More actions",
    "Grant privileges",
    "Add maintainer",
    "New cloud identity",
  ]) {
    await expect(main.getByRole("button", { name })).toHaveCount(0);
  }

  await main.getByRole("button", { name: "Edit Approvers" }).click();
  // A person is typed by handle: nobody is searched for.
  await main.getByRole("textbox", { name: "Find a person or a group" }).fill("j.lee");
  await main.getByRole("button", { name: "j.lee a person's full handle" }).click();
  await expect(main.getByRole("list", { name: "Approvers" })).toContainText("j.lee");
  await main.getByRole("button", { name: "Save", exact: true }).click();
  await expect(page.getByText("Production is saved.")).toBeVisible();
  expect(errors).toEqual([]);
});
