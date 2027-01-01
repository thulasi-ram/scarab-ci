// Org settings › Repository differences in mock mode, and the secrets a
// repository admin may not replace.
import { test, expect, type Page } from "@playwright/test";
import { choose, collectErrors } from "./page-helpers";

const PAGE = "/orgs/acme/settings/differences";
const table = (page: Page) => page.getByRole("table", { name: "Differences" });
/** Its rows without the header and the opened details. */
const rows = (page: Page) => table(page).locator("tbody > tr.envt-row");

test("an admin reads the weakest first, filters, and opens a row", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto(PAGE);
  await expect(page.getByText("3 of 4 repositories differ")).toBeVisible();
  await expect(rows(page)).toHaveCount(7);
  await expect(rows(page).first()).toContainText(/infra\s*weaker\s*Privilege grant production/);
  await expect(rows(page).last()).toContainText("stricter");
  // Nobody is named where the log has no record.
  await expect(rows(page).filter({ hasText: "SENTRY_DSN" })).toContainText("Not recorded");

  const weaker = page.getByRole("button", { name: /^Weaker/ });
  await weaker.click();
  await expect(weaker).toHaveAttribute("aria-pressed", "true");
  await expect(rows(page)).toHaveCount(3);
  await choose(page, page.getByRole("combobox", { name: "Repository" }), "infra");
  await expect(rows(page)).toHaveCount(2);
  // The filters are in the address, so a link keeps them.
  await expect(page).toHaveURL(/verdict=weaker/);
  await page.reload();
  await expect(rows(page)).toHaveCount(2);

  const grant = rows(page).first();
  await grant.focus();
  await page.keyboard.press("Enter");
  await expect(grant).toHaveAttribute("aria-expanded", "true");
  await expect(table(page).getByText("An org admin gave this to the repository alone.")).toBeVisible();
  await table(page).getByRole("link", { name: "History" }).click();
  await expect(page).toHaveURL(/settings\/security\?events=all&target=acme%2Fproduction%2Finfra/);
  expect(errors).toEqual([]);
});

test("the CSV is saved, and what a repository left is shown on demand", async ({ page }) => {
  await page.goto(PAGE);
  const saved = page.waitForEvent("download");
  await page.getByRole("button", { name: "Download CSV" }).click();
  expect((await saved).suggestedFilename()).toMatch(/^scarab-differences-acme-.*\.csv$/);

  await page.getByRole("button", { name: "Show the settings of mobile-app" }).click();
  const left = page.getByRole("table", { name: "Settings of mobile-app" });
  await expect(left.locator("tbody > tr")).toHaveCount(2);
  await left.getByText("APP_STORE_KEY").click();
  // It has no pages while it is not enabled.
  await expect(left.getByRole("link", { name: "Open secrets" })).toHaveCount(0);
  // An empty part of the list is not taken for the whole: what it does not compare is said.
  await expect(page.getByText("A rule of the org can name a repository in its condition.")).toBeVisible();
});

test("a Reader gets no names of secrets and identities and no link for admins", async ({ page }) => {
  await page.goto(`${PAGE}?admin_orgs=globex`);
  await expect(
    page.getByText("Secrets and cloud identities are not in this list. Only an admin of acme can read their names."),
  ).toBeVisible();
  await expect(rows(page)).toHaveCount(4);
  await expect(page.getByText("STRIPE_API_KEY")).toHaveCount(0);
  await rows(page).first().click();
  await expect(table(page).getByRole("link")).toHaveCount(0);
  await expect(page.getByRole("link", { name: "Open members" })).toHaveCount(0);
});

test("none, a failed read, a part that failed, and no role each say so", async ({ page }) => {
  await page.goto(`${PAGE}?differences=none`);
  await expect(page.getByText("Every repository of acme uses the org's settings as they are.")).toBeVisible();
  await page.goto(`${PAGE}?differences=error`);
  await expect(page.getByRole("alert")).toContainText("the database did not answer");
  await expect(page.getByRole("button", { name: "Try again" })).toBeVisible();
  await page.goto(`${PAGE}?differences=failed-part`);
  await expect(page.getByText(/^Secrets could not be read/)).toBeVisible();
  await page.goto(`${PAGE}?differences=refused`);
  await expect(page.getByText("This page needs a role on the org")).toBeVisible();
});

test("the org's pages count what repositories differ in, and lead there", async ({ page }) => {
  await page.goto("/orgs/acme/settings/environments");
  await page.getByRole("link", { name: "1 privilege grant" }).click();
  await expect(page).toHaveURL(/settings\/differences\?kind=privilege_grant/);
  await expect(rows(page)).toHaveCount(1);
});

test("an org's secret that a repository has its own of says so when it is saved", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/secrets");
  await page.getByRole("button", { name: /SENTRY_DSN/ }).click();
  await page.getByRole("button", { name: "Edit SENTRY_DSN in the Org default" }).click();
  const dialog = page.getByRole("dialog");
  await dialog.getByLabel("Value", { exact: true }).fill("x");
  await dialog.getByRole("button", { name: "Replace" }).click();
  const said = page.getByRole("status").filter({ hasText: "scarab sets its own, so its Runs do not get this one" });
  await expect(said).toBeVisible();
  await said.getByRole("link", { name: "Repository differences" }).click();
  await expect(page).toHaveURL(/settings\/differences\?kind=secret/);
  expect(errors).toEqual([]);
});

test("a repository admin cannot replace the org's secret for an Environment", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/acme/scarab?tab=settings&section=secrets&repo_admin=scarab");
  await page.getByRole("button", { name: /AWS_DEPLOY_ROLE/ }).click();
  const key = page.locator('li.skey[data-key="AWS_DEPLOY_ROLE"]');
  const production = key.locator(".skey-line", { hasText: "production" });
  await expect(production).toContainText("Org admins only");
  await expect(production.getByRole("button")).toHaveCount(0);
  // The repository's own default stays theirs.
  await expect(key.getByRole("button", { name: "Set AWS_DEPLOY_ROLE in the Repository default" })).toBeVisible();

  await page.getByRole("button", { name: "New secret" }).click();
  const dialog = page.getByRole("dialog");
  await dialog.getByRole("textbox", { name: "Name" }).fill("AWS_DEPLOY_ROLE");
  await dialog.getByLabel("Value", { exact: true }).fill("x");
  await expect(dialog.getByRole("button", { name: "Save" })).toBeEnabled();
  await choose(page, dialog.getByLabel("Scope"), "qa");
  await expect(dialog.getByRole("alert")).toContainText("Only an org admin");
  await expect(dialog.getByRole("button", { name: "Save" })).toBeDisabled();
  expect(errors).toEqual([]);
});
