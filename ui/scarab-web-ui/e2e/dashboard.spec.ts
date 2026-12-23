// The dashboard's "Waiting on you" inbox (git-bug ffedf7e), in mock mode: the
// gates waiting on the viewer's approval, one row per Run with its gates under it, three
// Runs then "N more Runs"; one line at the foot of the card for the gates
// rejected or expired in the last 7 days, naming the newest agent rejection;
// Show opens those rows (5, then "N more"), each with its outcome. `?gates=` picks the other states
// (src/mock/gates.ts). Ages are not asserted: the mock's clock is the page's.
import { test, expect, type Page } from "@playwright/test";

function collectErrors(page: Page): string[] {
  const errors: string[] = [];
  page.on("pageerror", (err) => errors.push(`pageerror: ${err.message}`));
  page.on("console", (msg) => {
    if (msg.type() === "error") errors.push(`console.error: ${msg.text()}`);
  });
  return errors;
}

const inbox = (page: Page) => page.locator(".inbox");

test("the inbox lists Runs with their waiting gates, then the rejected-or-expired line", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/");

  // Six waiting gates in five Runs; three Runs show.
  await expect(page.getByText("Waiting on you · 6 gates in 5 Runs")).toBeVisible();
  const runs = inbox(page).locator(".inbox-row");
  await expect(runs).toHaveCount(3);

  // The newest Run, a line per item: repository and number, pipeline,
  // headline, then its two gates, each with its kind chip, step (it waits on
  // two) and what it waits for.
  const first = runs.first();
  await expect(first.locator(".gi-repo")).toHaveText("acme / scarab#152");
  await expect(first.locator(".gi-pipe")).toHaveText("deploy");
  await expect(first.locator(".gi-title")).toHaveText("Deploy 7c1e2d4 to production");
  const gates = first.locator(".gi-gate");
  await expect(gates).toHaveCount(2);
  await expect(gates.nth(0)).toContainText("Environment approval");
  await expect(gates.nth(0)).toContainText("environment-approval");
  await expect(gates.nth(0).locator(".gi-what")).toHaveText(["production", "1 of 2 approvals"]);
  await expect(gates.nth(1)).toContainText("manual");
  await expect(gates.nth(1)).toContainText("qa");
  await expect(first.getByRole("button", { name: "Review" })).toBeVisible();

  // "2 more Runs" opens the rest in place: a fork approval and two
  // Environment approval gates. The list holds only gates the viewer may
  // approve, so every row asks for a review.
  await inbox(page).getByRole("button", { name: "2 more Runs" }).click();
  await expect(runs).toHaveCount(5);
  await expect(inbox(page).getByRole("button", { name: /more Runs/ })).toHaveCount(0);
  await expect(runs.nth(2)).toContainText("code from a fork, started by octo-contrib");
  await expect(runs.nth(3).locator(".gi-what")).toHaveText(["production", "1 of 3 approvals"]);
  await expect(runs.nth(4).locator(".gi-what")).toHaveText(["production", "0 of 2 approvals"]);
  for (let i = 0; i < 5; i++) {
    await expect(runs.nth(i).getByRole("button", { name: "Review" })).toBeVisible();
  }

  // The line names the newest agent rejection; the rows stay closed.
  const line = inbox(page).locator(".gi-sum");
  await expect(line).toContainText(
    "9 gates rejected or expired in the last 7 days, 4 of them by agents, the latest for j.lee through change-window",
  );
  await expect(inbox(page).locator(".gi-rj")).toHaveCount(0);

  // Show opens five rows in the card, each with its outcome on the gate's
  // line, then "4 more".
  await line.getByRole("button", { name: "Show" }).click();
  const failed = inbox(page).locator(".gi-rj");
  await expect(failed).toHaveCount(5);
  await expect(failed.first()).toContainText("Rejected by an agent for j.lee through change-window");
  await expect(failed.first().locator(".pill", { hasText: "agent" })).toBeVisible();
  await expect(failed.nth(1)).toContainText("Rejected by an agent for m.diaz through the app release-cli");
  // An expired gate: no rejector, no agent.
  await expect(failed.nth(2).locator(".gi-rj-by")).toHaveText("Expired");
  await expect(failed.nth(3)).toContainText("Rejected by a.kim");
  await expect(failed.nth(3).locator(".pill", { hasText: "agent" })).toHaveCount(0);
  await expect(failed.nth(4)).toContainText("Rejected by an agent for j.lee with the API token triage-bot");
  await inbox(page).getByRole("button", { name: "4 more" }).click();
  await expect(failed).toHaveCount(9);
  await expect(failed.nth(5)).toContainText("through a plugin since removed (inst_8f3a91c2)");
  await expect(failed.nth(7).locator(".gi-rj-by")).toHaveText("Expired");

  // A long reason is clamped, with "more" to read it whole.
  await expect(failed.nth(6).getByRole("button", { name: "more", exact: true })).toBeVisible();

  // Hide closes the rows again.
  await line.getByRole("button", { name: "Hide" }).click();
  await expect(failed).toHaveCount(0);
  expect(errors).toEqual([]);

  // A row opens its Run (the Run page then names the step it selects).
  await runs.first().click();
  await expect(page).toHaveURL(/\/acme\/scarab\/runs\/0190f8a2000071fb8c00e7a9b0c1d2e3(\?step=[^&]+)?$/);
});

test("with nothing waiting, All clear keeps its place and gains the rejected-or-expired line", async ({ page }) => {
  await page.goto("/?gates=failed");
  await expect(page.getByText("Nothing waits on you")).toBeVisible();
  await expect(page.getByText(/^Waiting on you/)).toHaveCount(0);
  await expect(inbox(page).locator(".gi-sum")).toContainText("9 gates rejected or expired in the last 7 days");
  await inbox(page).getByRole("button", { name: "Show" }).click();
  await expect(inbox(page).locator(".gi-rj")).toHaveCount(5);
});

test("with nothing waiting and nothing rejected or expired, the dashboard shows All clear alone", async ({ page }) => {
  await page.goto("/?gates=empty");
  await expect(page.getByText("Nothing waits on you")).toBeVisible();
  await expect(page.locator(".inbox")).toHaveCount(0);
  await expect(page.getByText(/rejected or expired/)).toHaveCount(0);
});

test("with nothing rejected or expired, the inbox has no line for them", async ({ page }) => {
  await page.goto("/?gates=waiting");
  await expect(page.getByText("Waiting on you · 6 gates in 5 Runs")).toBeVisible();
  await expect(inbox(page).locator(".gi-sum")).toHaveCount(0);
});

test("a list that fails to load says so in the card, with Retry", async ({ page }) => {
  await page.goto("/?gates=error");
  await expect(inbox(page)).toContainText("Could not load the gates waiting on you. 503 Service Unavailable");
  await expect(inbox(page).getByRole("button", { name: "Retry" })).toBeVisible();

  // The waiting list loads and the failed one does not: the rows, then the error.
  await page.goto("/?gates=error-failed");
  await expect(inbox(page).locator(".inbox-row")).toHaveCount(3);
  await expect(inbox(page)).toContainText("Could not load the gates rejected or expired in the last 7 days.");
});

test("a star pins a repository, and opening a card's repository moves no card", async ({ page }) => {
  await page.goto("/");
  const recent = page.getByRole("list", { name: "Recently visited" });
  const pinned = page.getByRole("list", { name: "Pinned" });
  const active = page.getByRole("list", { name: "Most active" });
  // A new browser: no visit and no pin.
  await expect(active.getByRole("listitem")).toHaveCount(4);
  await expect(pinned).toHaveCount(0);

  // The list as earlier versions stored it, newest first.
  await page.evaluate(() =>
    localStorage.setItem(
      "scarab-visited-repos",
      JSON.stringify(["scarab", "edge-gateway", "orders-api"].map((project) => ({ org: "acme", project }))),
    ),
  );
  await page.reload();
  const names = ["acme / scarab", "acme / edge-gateway", "acme / orders-api"];
  await expect(recent.locator(".repo-name")).toHaveText(names);
  await recent.getByRole("link", { name: /orders-api/ }).click();
  await expect(page).toHaveURL(/\/acme\/orders-api$/);
  await page.goBack();
  await expect(recent.locator(".repo-name")).toHaveText(names);

  // Pin with the keyboard: the card moves to the Pinned row and focus stays
  // on its star.
  await recent.getByRole("button", { name: "Pin acme/edge-gateway" }).focus();
  await page.keyboard.press("Enter");
  await expect(pinned.locator(".repo-name")).toHaveText(["acme / edge-gateway"]);
  await expect(recent.locator(".repo-name")).toHaveText(["acme / scarab", "acme / orders-api"]);
  const star = pinned.getByRole("button", { name: "Pin acme/edge-gateway" });
  await expect(star).toBeFocused();
  await expect(star).toHaveAttribute("aria-pressed", "true");
  await page.reload();
  await expect(pinned.locator(".repo-name")).toHaveText(["acme / edge-gateway"]);

  // The star in the repository list unpins it.
  await page.locator(".repo-list").getByRole("button", { name: "Pin acme/edge-gateway" }).click();
  await expect(pinned).toHaveCount(0);
});

// Regression: a tab that still showed the last pinned repository, unpinned in
// another tab, pinned it again with its own next pin.
test("a pin taken off in another tab stays off", async ({ page, context }) => {
  const star = (p: typeof page, repo: string) =>
    p.locator(".repo-list").getByRole("button", { name: `Pin acme/${repo}`, exact: true });
  await page.goto("/");
  await star(page, "edge-gateway").click();
  const other = await context.newPage();
  await other.goto("/");
  await star(other, "edge-gateway").click();
  await expect(star(other, "edge-gateway")).toHaveAttribute("aria-pressed", "false");

  await star(page, "orders-api").click();
  const pinned = page.getByRole("list", { name: "Pinned" });
  await expect(pinned.locator(".repo-name")).toHaveText(["acme / orders-api"]);
});
