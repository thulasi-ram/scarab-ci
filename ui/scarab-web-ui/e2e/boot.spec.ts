// Boot smoke: the app loads at `/` and renders real content, with ZERO page
// errors. This is the guard for the escape class the vitest tier can't see —
// a change that breaks the bundle at boot (e.g. top-level await under Vite's
// default target built fine but produced a blank page in the browser).
import { test, expect } from "@playwright/test";

test("app boots at / and renders the dashboard with no console errors", async ({ page }) => {
  const errors: string[] = [];
  page.on("pageerror", (err) => errors.push(`pageerror: ${err.message}`));
  page.on("console", (msg) => {
    if (msg.type() === "error") errors.push(`console.error: ${msg.text()}`);
  });

  await page.goto("/");

  // The dashboard heading — the app actually mounted.
  await expect(page.getByRole("heading", { name: "Dashboard" })).toBeVisible();

  // The action inbox rendered from the fixture's waiting gates (src/mock/gates.ts).
  await expect(page.getByText(/Waiting on you/)).toBeVisible();

  // The repo list renders real fixture content (cards + rows both count —
  // `.first()` because a repo can appear in "Most active" AND the full list).
  await expect(page.getByRole("link", { name: /orders-api/ }).first()).toBeVisible();
  await expect(page.getByRole("link", { name: /edge-gateway/ }).first()).toBeVisible();
  await expect(page.getByText(/Repos · 7/)).toBeVisible();

  // No degraded-mode copy leaked through.
  await expect(page.getByText(/Could not load/)).toHaveCount(0);

  // The whole page rendered without a single page error / console error —
  // fails the test on the boot-breakage escape class.
  expect(errors).toEqual([]);
});

test("a guessed repository tab address moves to the tab; any other unmatched address says not found", async ({
  page,
}) => {
  const errors: string[] = [];
  page.on("pageerror", (err) => errors.push(`pageerror: ${err.message}`));

  // The repository's tabs live in the query.
  await page.goto("/acme/scarab/settings");
  await expect(page).toHaveURL(/\/acme\/scarab\?tab=settings$/);
  // Secrets, once a tab, is a section of Settings.
  await page.goto("/acme/scarab/secrets");
  await expect(page).toHaveURL(/\/acme\/scarab\?tab=settings&section=secrets$/);

  // Not a tab, and deeper than any route: a page that says so, never blank.
  for (const path of ["/acme/scarab/nope", "/acme/scarab/runs/x/extra", "/a/b/c/d/e"]) {
    await page.goto(path);
    await expect(page.getByRole("heading", { name: /Page not found/ })).toBeVisible();
  }
  expect(errors).toEqual([]);
});
