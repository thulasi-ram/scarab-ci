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
  const list = page.getByRole("list", { name: "Environments" });
  await expect(list.getByRole("listitem")).toHaveCount(1);
  await expect(main.getByRole("button", { name: "New environment" })).toHaveCount(0);

  await list.getByRole("link", { name: "Manage" }).click();
  await expect(main.getByText("You maintain this environment")).toBeVisible();
  await expect(main.getByRole("textbox", { name: "description" })).toBeDisabled();
  await expect(
    main.getByText("An org admin sees and defines the cloud identities of this environment."),
  ).toBeVisible();
  for (const name of [
    "Duplicate",
    "Delete environment",
    "Grant privileges",
    "Add a maintainer",
    "New cloud identity",
  ]) {
    await expect(main.getByRole("button", { name })).toHaveCount(0);
  }

  // A person is typed by handle: nobody is searched for.
  await main.getByRole("textbox", { name: "Find a person or a group" }).fill("j.lee");
  await main.getByRole("button", { name: "j.lee a person's full handle" }).click();
  await expect(main.getByRole("list", { name: "Approvers" })).toContainText("j.lee");
  await main.getByRole("button", { name: "Save", exact: true }).click();
  await expect(page.getByText("Production is saved.")).toBeVisible();
  expect(errors).toEqual([]);
});
