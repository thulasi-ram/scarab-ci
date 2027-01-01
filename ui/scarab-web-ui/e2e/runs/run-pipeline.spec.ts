// The Run pipeline page over a repository with many pipelines and branches
// (/acme/inventory-svc in the mock, src/mock/pipelines.ts). What the form
// sends is in run-dialog.spec.ts.
import { test, expect, type Page } from "@playwright/test";
import { collectErrors } from "../page-helpers";

const dispatches = (page: Page) =>
  page.evaluate(() => (window as unknown as { __scarabMockDispatches?: unknown[] }).__scarabMockDispatches ?? []);
const form = (page: Page) => page.getByRole("region", { name: "Run", exact: true });
const refButton = (page: Page) => page.getByRole("button", { name: /^Start from/ });
const pressed = (page: Page) => page.locator('.rp-row[aria-pressed="true"]');

test("a pipeline is found, its branch picked, filled in and started without the mouse", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/acme/inventory-svc/run");
  // Opens on the pipeline the viewer ran last; it is in its category too, and
  // marked in one place.
  await expect(form(page).getByRole("heading", { name: "deploy", exact: true })).toBeVisible();
  await expect(pressed(page)).toHaveCount(1);

  await page.keyboard.press("/");
  await page.keyboard.type("relea");
  await expect(page.getByText("1 match")).toBeVisible();
  await page.keyboard.press("Enter");
  await expect(form(page).getByRole("heading", { name: "release", exact: true })).toBeVisible();

  await refButton(page).focus();
  await page.keyboard.press("Enter");
  const box = page.getByRole("combobox", { name: /^Find a branch or tag/ });
  await expect(box).toBeFocused();
  await expect(page.getByText("137 more. Type to find one.")).toBeVisible();
  await page.keyboard.type("checkout-timeouts");
  // The viewer's own branch is first, then the others that match.
  await expect(page.getByRole("option").first()).toHaveAccessibleName(/^fix\/checkout-timeouts/);
  await page.keyboard.press("ArrowDown");
  await page.keyboard.press("ArrowDown");
  await page.keyboard.press("Enter");
  await expect(refButton(page)).toBeFocused();
  await expect(refButton(page)).toHaveAccessibleName("Start from branch feat/checkout-timeouts");

  // A name that is not in the list is taken as typed.
  await page.keyboard.press("Enter");
  await box.fill("pushed-just-now");
  await expect(page.getByText("No branch matches “pushed-just-now”.")).toBeVisible();
  await expect(page.getByRole("option")).toHaveAccessibleName("Use “pushed-just-now”");
  await box.press("Escape");

  // A needed input with nothing in it: said, and focused.
  await expect(form(page).getByRole("button", { name: "Run release" })).toBeEnabled();
  await page.keyboard.press("Control+Enter");
  await expect(form(page).getByText("Needed to start the run. Without the leading v.")).toBeVisible();
  await expect(form(page).getByRole("textbox", { name: "version" })).toBeFocused();
  expect(await dispatches(page)).toEqual([]);
  await page.keyboard.type("2.60.0");
  await form(page).getByRole("radio", { name: "beta" }).focus();
  await page.keyboard.press("Space");
  await page.keyboard.press("Control+Enter");
  await expect(page).toHaveURL(/\/acme\/inventory-svc\/runs\//);
  expect(await dispatches(page)).toMatchObject([
    { ref: "refs/heads/feat/checkout-timeouts", pipeline: "release", params: { version: "2.60.0", channel: "beta" } },
  ]);
  expect(errors).toEqual([]);
});

// Losing what was typed on a look at another pipeline or branch is the
// failure this guards.
test("what was typed is kept when another pipeline or branch is picked", async ({ page }) => {
  await page.goto("/acme/inventory-svc/run");
  const tag = form(page).getByRole("textbox", { name: "image_tag" });
  await tag.fill("v9");
  await page.getByRole("group", { name: "Data" }).getByRole("button", { name: "db-migrate" }).click();
  await expect(form(page)).toContainText("This pipeline takes no inputs.");
  await page.getByRole("group", { name: "Deploy", exact: true }).getByRole("button", { name: "deploy", exact: true }).click();
  await expect(tag).toHaveValue("v9");
  await expect(pressed(page)).toHaveCount(1);
  await refButton(page).click();
  await page.getByRole("option", { name: /^fix\/checkout-timeouts/ }).click();
  await expect(refButton(page)).toHaveAccessibleName("Start from branch fix/checkout-timeouts");
  await expect(tag).toHaveValue("v9");

  // And a run's inputs replace them.
  await form(page).getByRole("button", { name: "Fill in from run #141" }).click();
  await expect(tag).toHaveValue("v2.58.0");
  await expect(form(page).getByRole("radio", { name: "staging" })).toBeChecked();
  await expect(form(page).getByRole("switch", { name: "canary" })).toBeChecked();
});

test("a closed category stays closed on the next visit, and a search looks inside it", async ({ page }) => {
  await page.goto("/acme/inventory-svc/run");
  const infra = page.getByRole("button", { name: "Infrastructure 4" });
  await infra.click();
  await page.reload();
  await expect(infra).toHaveAttribute("aria-expanded", "false");
  await expect(page.getByRole("button", { name: "purge-cdn" })).toHaveCount(0);
  await page.getByRole("textbox", { name: "Find a pipeline" }).fill("purge");
  await expect(page.getByRole("button", { name: "purge-cdn" })).toBeVisible();
});

test("a branch can be named when the list cannot be read, and a commit says what it costs", async ({ page }) => {
  await page.addInitScript(() => {
    (window as unknown as { __scarabMockRefsFail: boolean }).__scarabMockRefsFail = true;
  });
  await page.goto("/acme/scarab/run");
  await refButton(page).click();
  await expect(page.getByRole("alert")).toContainText("Could not list branches and tags: the forge did not answer in time");
  await page.keyboard.type("feat/shared-postgres");
  await page.keyboard.press("Enter");
  await expect(refButton(page)).toHaveAccessibleName("Start from branch feat/shared-postgres");
  await refButton(page).click();
  await page.keyboard.type("7c2e91d4b0a1f6e3c58d92a7b4e0f1c3d2a9b8e7");
  await expect(page.getByText("A run started at a commit gets no secrets and no cloud identities.")).toBeVisible();
  await page.keyboard.press("Enter");
  await expect(form(page)).toContainText("treated as code from a fork");
});

// The graph, the list and the picker each scroll or wrap inside themselves.
test("on a phone nothing is wider than the window", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto("/acme/inventory-svc/run");
  await refButton(page).click();
  await expect(page.getByRole("dialog", { name: "Start from" })).toBeInViewport({ ratio: 0.9 });
  expect(await page.evaluate(() => document.documentElement.scrollWidth - innerWidth)).toBe(0);
});
