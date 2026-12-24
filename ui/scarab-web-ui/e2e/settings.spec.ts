// Settings shell (git-bug 734ffa1), in mock mode: account and org settings
// are separate pages, every section in a page's sidebar opens at its own URL
// under its own heading, the user menu reaches each page, a global admin makes
// a new org from the org dropdown, the old addresses redirect, and nothing
// errors on the way.
import { test, expect, type Locator, type Page } from "@playwright/test";

function collectErrors(page: Page): string[] {
  const errors: string[] = [];
  page.on("pageerror", (err) => errors.push(`pageerror: ${err.message}`));
  page.on("console", (msg) => {
    if (msg.type() === "error") errors.push(`console.error: ${msg.text()}`);
  });
  return errors;
}

/** The options of an open dropdown (the app's one dropdown, not a native
 *  select): open `combobox` first. */
function listOptions(page: Page) {
  return page.getByRole("listbox").getByRole("option");
}

/** Open the dropdown `combobox` and pick the option named `name`. */
async function choose(page: Page, combobox: Locator, name: string) {
  await combobox.click();
  await listOptions(page).getByText(name, { exact: true }).click();
}

test("an admin lands on their org's settings", async ({ page }) => {
  await page.goto("/settings");
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/connections$/);
});

// Account settings and an org's settings are separate pages: each sidebar
// lists its own sections and none of the other's.
for (const [start, heading, count] of [
  ["/settings/profile", "Account settings", 5],
  ["/orgs/acme/settings/connections", "Organization settings", 12],
] as const) {
  test(`${heading} lists only its own sections, each at its own URL`, async ({ page }) => {
    const errors = collectErrors(page);
    await page.goto(start);
    const nav = page.getByRole("navigation", { name: "Settings" });
    await expect(nav.getByText(heading, { exact: true })).toBeVisible();
    const links = nav.getByRole("link");
    await expect(links).toHaveCount(count);

    const seen = new Set<string>();
    for (let i = 0; i < count; i++) {
      const link = links.nth(i);
      const label = (await link.textContent())!.trim();
      const href = (await link.getAttribute("href"))!;
      expect(href.startsWith(start.slice(0, start.lastIndexOf("/") + 1)), href).toBe(true);
      await link.click();
      await expect(page).toHaveURL(new RegExp(`${href.replace(/[/]/g, "\\/")}$`));
      await expect(page.getByRole("heading", { level: 1, name: label, exact: true })).toBeVisible();
      await expect(link).toHaveAttribute("aria-current", "page");
      seen.add(href);
    }
    expect(seen.size).toBe(count);
    if (heading === "Organization settings") {
      // Repairs (a Project's repository created again on the forge) is an
      // org settings page of its own.
      expect(seen).toContain("/orgs/acme/settings/repairs");
    }
    await expect(page.getByText(/There is no such settings section/)).toHaveCount(0);
    expect(errors).toEqual([]);
  });
}

test("the user menu links each settings page, the org one to the org in view", async ({ page }) => {
  const errors = collectErrors(page);
  // In an org's context (here its settings; a repository page counts too),
  // Organization settings opens that org.
  await page.goto("/orgs/globex/settings/members");
  await page.locator("button.avatar").click();
  const menu = page.getByRole("menu");
  await expect(menu.getByRole("menuitem", { name: "Account settings" })).toHaveAttribute(
    "href",
    "/settings/profile",
  );
  // Two settings pages, so two entries.
  await expect(menu.getByRole("menuitem", { name: /settings$/ })).toHaveCount(2);
  await menu.getByRole("menuitem", { name: "Organization settings" }).click();
  await expect(page).toHaveURL(/\/orgs\/globex\/settings\/connections$/);
  await expect(page.getByRole("combobox", { name: "Organization" })).toHaveText("globex");

  // Outside an org, it opens the first org the caller administers.
  await page.locator("button.avatar").click();
  await page.getByRole("menu").getByRole("menuitem", { name: "Account settings" }).click();
  await expect(page).toHaveURL(/\/settings\/profile$/);
  await page.locator("button.avatar").click();
  await expect(
    page.getByRole("menu").getByRole("menuitem", { name: "Organization settings" }),
  ).toHaveAttribute("href", "/orgs/acme/settings/connections");
  expect(errors).toEqual([]);
});

test("About Scarab in the user menu opens the server's version, commit and links", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/");
  await page.locator("button.avatar").click();
  await page.getByRole("menu").getByRole("menuitem", { name: "About Scarab" }).click();
  await expect(page).toHaveURL(/\/about$/);
  await expect(page.getByRole("heading", { level: 1 })).toHaveText(/About Scarab$/);
  const server = page.getByRole("definition").filter({ hasText: "0.3.2" }).first();
  await expect(server).toBeVisible();
  // The commit links to GitHub, shortened to 12 characters.
  await expect(page.getByRole("link", { name: "720f3eec4b1d" })).toHaveAttribute(
    "href",
    "https://github.com/thulasi-ram/scarab-ci/commit/720f3eec4b1d9a6e2c5f8b7a0d3e6f9a1b4c7d0e",
  );
  await expect(page.getByRole("link", { name: "Scarab 0.3.2 on GitHub" })).toHaveAttribute(
    "href",
    "https://github.com/thulasi-ram/scarab-ci/releases/tag/v0.3.2",
  );
  await expect(page.getByText("Kubernetes: one Pod per step")).toBeVisible();
  // Not an Account settings section: the settings sidebar does not list it.
  await page.goto("/settings/profile");
  await expect(page.getByRole("link", { name: "About", exact: true })).toHaveCount(0);
  expect(errors).toEqual([]);
});

test("the org dropdown is there with one org, and on a narrow screen sits above the section list", async ({ page }) => {
  await page.goto("/orgs/acme/settings/members?admin_orgs=acme");
  const pick = page.getByRole("combobox", { name: "Organization" });
  await expect(pick).toBeVisible();
  // The mock caller is a global admin, so New organization… ends the list,
  // with the two connections that wait for an org.
  await pick.click();
  await expect(listOptions(page)).toHaveText(["acme", "New organization… (2 waiting)"]);
  await page.keyboard.press("Escape");
  await expect(page.getByRole("listbox")).toHaveCount(0);

  await page.setViewportSize({ width: 600, height: 900 });
  const section = page.getByRole("combobox", { name: "Settings section" });
  await expect(pick).toBeVisible();
  await expect(section).toBeVisible();
  const [a, b] = [await pick.boundingBox(), await section.boundingBox()];
  expect(a!.y).toBeLessThan(b!.y);
});

test("the old account addresses redirect and keep their query", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/account/security?enroll=1");
  await expect(page).toHaveURL(/\/settings\/security\?enroll=1$/);
  await expect(page.getByRole("heading", { level: 1, name: "Security", exact: true })).toBeVisible();

  await page.goto("/account?identity_linked=forgejo");
  await expect(page).toHaveURL(/\/settings\/profile\?identity_linked=forgejo$/);
  await expect(page.getByText(/Linked your Forgejo account/)).toBeVisible();
  expect(errors).toEqual([]);
});

test("Add passkey sits in the passkeys panel's header and asks for the name in a dialog", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/settings/security");
  const field = page.getByRole("textbox", { name: "Passkey name" });
  await expect(field).toHaveCount(0);
  await page.getByRole("button", { name: "Add passkey" }).click();
  const dialog = page.getByRole("dialog", { name: "Add a passkey" });
  await expect(dialog).toBeVisible();
  await expect(dialog.getByRole("textbox", { name: "Passkey name" })).toBeFocused();
  await dialog.getByRole("button", { name: "Cancel" }).click();
  await expect(dialog).toHaveCount(0);
  expect(errors).toEqual([]);
});

// The event log has no section of its own: it sits under the step-up
// settings in Security, and its old address keeps its filters.
test("the old Event log address opens Security with its filters, and the refusals preset filters the log", async ({
  page,
}) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/events?kind=passkey.enrolled");
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/security\?kind=passkey\.enrolled$/);
  await expect(page.getByRole("heading", { level: 1, name: "Security", exact: true })).toBeVisible();
  const nav = page.getByRole("navigation", { name: "Settings" });
  await expect(nav.getByRole("link", { name: "Security", exact: true })).toHaveAttribute("aria-current", "page");
  await expect(nav.getByRole("link", { name: "Event log" })).toHaveCount(0);
  // The step-up settings sit above the log.
  await expect(page.getByText(/Step-up is enforced/)).toBeVisible();
  const rows = page.locator(".sec-table tbody tr");
  await expect(rows).toHaveCount(1);
  await expect(rows.first()).toContainText("Passkey enrolled");

  // One click: the refusals of the last 24 hours, through the URL. The mock
  // holds two; its older refusals are four days old.
  await page.getByRole("button", { name: "Refusals, last 24h" }).click();
  await expect(page).toHaveURL(/[?&]kind=step_up\.refused(&|$)/);
  await expect(page).toHaveURL(/[?&]from=/);
  await expect(rows).toHaveCount(2);
  for (const r of await rows.all()) await expect(r).toContainText("Refused: step-up required");
  await expect(page.getByRole("button", { name: "Clear filters" })).toBeVisible();
  expect(errors).toEqual([]);
});

test("an owner resets a member's passkeys from a dialog: pick, type the name, see what was removed", async ({
  page,
}) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/security");
  const panel = page.locator(".panel", { hasText: "Security · step-up" });
  // No member list inline: one button in the header.
  await expect(panel.getByRole("radio")).toHaveCount(0);
  await expect(panel.getByRole("link", { name: "enroll a passkey" })).toHaveAttribute(
    "href",
    "/settings/security?enroll=1",
  );

  // An admin without a passkey opens the dialog with that admin picked.
  await panel.getByRole("list", { name: "Admins without a passkey" }).getByRole("button", { name: "j.lee" }).click();
  let dialog = page.getByRole("dialog");
  await expect(dialog.getByRole("radio", { name: /j\.lee/ })).toBeChecked();
  await expect(dialog.getByText("no passkey", { exact: true })).toHaveCount(1);
  await dialog.getByRole("button", { name: "Cancel" }).click();

  await panel.getByRole("button", { name: "Reset passkeys" }).click();
  dialog = page.getByRole("dialog");
  const next = dialog.getByRole("button", { name: "Continue" });
  await expect(next).toBeDisabled();
  await dialog.getByRole("radio", { name: /m\.diaz/ }).check();
  await next.click();

  // The typed confirm; Cancel goes back to the member list.
  dialog = page.getByRole("dialog");
  await expect(dialog).toContainText("Reset every passkey m.diaz holds?");
  await dialog.getByRole("button", { name: "Cancel" }).click();
  await expect(page.getByRole("dialog").getByRole("radio", { name: /m\.diaz/ })).toBeChecked();
  await page.getByRole("dialog").getByRole("button", { name: "Continue" }).click();
  dialog = page.getByRole("dialog");
  const go = dialog.getByRole("button", { name: "Reset passkeys" });
  await expect(go).toBeDisabled();
  await dialog.getByRole("textbox", { name: "Type m.diaz to confirm" }).fill("m.diaz");
  await go.click();
  await expect(page.getByRole("dialog")).toHaveCount(0);
  await expect(panel.locator(".notice-ok")).toHaveText("Reset m.diaz: 2 passkeys removed, 1 confirmation revoked.");
  // An admin left with no passkey joins the list.
  await expect(panel.getByRole("list", { name: "Admins without a passkey" })).toContainText("m.diaz");
  expect(errors).toEqual([]);
});

test("an org the caller does not administer shows no org sections", async ({ page }) => {
  await page.goto("/orgs/initech/settings/members");
  await expect(page.getByText(/You do not administer/)).toBeVisible();
  const nav = page.getByRole("navigation", { name: "Settings" });
  await expect(nav.getByRole("link", { name: "Members" })).toHaveCount(0);
});

// Review M2: Discard changes rebuilt the form from the read the page started
// with, and its tag, so after a part of a Save stored (or another admin's
// change) the next Save was refused 412. It reads the Environment again.
test("Discard changes reads the environment again", async ({ page }) => {
  await page.addInitScript(() => {
    (window as unknown as { __scarabMockSlow: unknown }).__scarabMockSlow = {
      method: "GET",
      path: "^/v1/orgs/acme/environments/production$",
      delayMs: 400,
    };
  });
  await page.goto("/orgs/acme/settings/environments/production/manage");
  const manage = page.locator("section.page");
  const description = manage.getByRole("textbox", { name: "description", exact: true });
  await expect(description).toHaveValue("customer-facing, eu-west-1 + us-east-1");
  const reads = () =>
    page.evaluate(() => (window as unknown as { __scarabMockSlow: { seen: number } }).__scarabMockSlow.seen);
  expect(await reads()).toBe(1);
  await description.fill("customer-facing, eu-west-1");
  const discard = manage.getByRole("button", { name: "Discard changes" });
  await discard.click();
  // The button says it is reading while the request runs.
  await expect(manage.getByRole("button", { name: "Reading…" })).toHaveAttribute("aria-busy", "true");
  await expect(description).toHaveValue("customer-facing, eu-west-1 + us-east-1");
  expect(await reads()).toBe(2);
  await expect(manage.getByRole("button", { name: "Save", exact: true })).toBeDisabled();
});

test("an environment is managed on one page, and its old addresses redirect there", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/environments");
  // The list shows the display name, with the name pipelines use beside it,
  // and New environment sits in the section header.
  const list = page.getByRole("list", { name: "Environments" });
  await expect(page.locator(".oenv-name", { hasText: "production" })).toBeVisible();
  await expect(page.locator(".panel-h").getByRole("button", { name: "New environment" })).toBeVisible();
  await list.getByRole("listitem").filter({ hasText: "Production" }).getByRole("link", { name: "Manage" }).click();
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/environments\/production\/manage$/);

  // It sits in the settings frame, with its section marked in the sidebar.
  const nav = page.getByRole("navigation", { name: "Settings" });
  await expect(nav.getByRole("link", { name: "Environments", exact: true })).toHaveAttribute(
    "aria-current",
    "page",
  );
  await expect(nav.locator('[aria-current="page"]')).toHaveCount(1);
  await expect(page.getByRole("heading", { level: 1 })).toHaveText(/Environments\s*Production$/);
  await expect(page.locator(".page-sub")).toContainText("production");

  // The details are the form, filled with what is stored.
  const manage = page.locator("section.page");
  await expect(manage.getByRole("textbox", { name: "description", exact: true })).toHaveValue(
    "customer-facing, eu-west-1 + us-east-1",
  );
  await expect(manage.getByRole("textbox", { name: "Display name", exact: true })).toHaveValue("Production");
  await expect(manage.getByRole("list", { name: "Approvers" })).toContainText("ops-lead");
  await expect(manage.getByRole("heading", { name: "1 person can approve now" })).toBeVisible();
  await expect(manage.getByRole("checkbox", { name: /every project in acme/i })).toBeChecked();
  await expect(manage.getByRole("heading", { name: /Projects that may use Production/ })).toBeVisible();
  await expect(manage.getByRole("list", { name: "Project overlays and grants" })).toBeVisible();
  await expect(manage.getByRole("button", { name: "Duplicate" })).toBeVisible();
  // Nothing changed yet, so there is nothing to save or discard.
  const save = manage.getByRole("button", { name: "Save", exact: true });
  const discard = manage.getByRole("button", { name: "Discard changes" });
  await expect(save).toBeDisabled();
  await expect(discard).toBeDisabled();
  await manage.getByRole("textbox", { name: "description", exact: true }).fill("customer-facing, eu-west-1");
  await expect(save).toBeEnabled();
  await discard.click();
  await expect(manage.getByRole("textbox", { name: "description", exact: true })).toHaveValue(
    "customer-facing, eu-west-1 + us-east-1",
  );
  await expect(save).toBeDisabled();

  // Delete asks, in a dialog, for the exact name before it is allowed.
  await manage.getByRole("button", { name: "Delete environment" }).click();
  const dialog = page.getByRole("dialog");
  const confirm = dialog.getByRole("textbox", { name: "Type production to confirm" });
  const go = dialog.getByRole("button", { name: "Delete environment" });
  await expect(go).toBeDisabled();
  await confirm.fill("Production");
  await expect(go).toBeDisabled();
  await confirm.fill("production");
  await expect(go).toBeEnabled();
  await page.keyboard.press("Escape");
  await expect(dialog).toHaveCount(0);

  // The former read-only page and edit screen land here, query kept.
  await page.goto("/orgs/acme/settings/environments/production?from=link");
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/environments\/production\/manage\?from=link$/);
  await page.goto("/orgs/acme/settings/environments/production/edit");
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/environments\/production\/manage$/);
  await expect(page.getByRole("heading", { level: 1 })).toHaveText(/Environments\s*Production$/);
  expect(errors).toEqual([]);
});

test("New environment opens its dialog from the section header and lands on the new one's page", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/environments");
  await page.getByRole("button", { name: "New environment" }).click();
  const dialog = page.getByRole("dialog");
  await expect(dialog.getByRole("heading", { name: "New environment" })).toBeVisible();
  await dialog.getByRole("textbox", { name: "Name", exact: true }).fill("canary");
  await dialog.getByRole("button", { name: "Create environment" }).click();
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/environments\/canary\/manage$/);
  await expect(page.getByRole("heading", { level: 1 })).toHaveText(/Environments\s*canary$/);
  expect(errors).toEqual([]);
});

test("an environment's approval gate settings save on its page", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/environments/production/manage");
  const manage = page.locator("section.page");
  const mode = manage.getByRole("combobox", { name: "When a pipeline has no approval gate" });
  await expect(mode).toHaveText("Add an approval gate");
  await expect(manage.getByRole("textbox", { name: "Added gate expiry" })).toHaveValue("86400");
  await expect(manage.getByRole("textbox", { name: "Maximum approval age" })).toHaveValue("86400");
  // One approver: a count above it cannot be saved.
  const required = manage.getByRole("textbox", { name: "Required approvals" });
  await required.fill("2");
  await expect(manage.getByRole("alert")).toContainText("With one approver, the only count is 1.");
  await expect(manage.getByRole("button", { name: "Save", exact: true })).toBeDisabled();
  await required.fill("1");
  await choose(page, mode, "Refuse the run");
  await manage.getByRole("button", { name: "Save", exact: true }).click();

  // It stays on the page, the form now holding what is stored.
  await expect(page.getByText("Production is saved.")).toBeVisible();
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/environments\/production\/manage$/);
  await expect(mode).toHaveText("Refuse the run");
  await expect(required).toHaveValue("1");
  await expect(manage.getByRole("button", { name: "Save", exact: true })).toBeDisabled();
  expect(errors).toEqual([]);
});

test("an item the Helm chart owns is read-only, and its approver can be confirmed", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/environments");
  await page.getByRole("list", { name: "Environments" }).getByRole("link", { name: "Sandbox" }).click();
  const manage = page.locator("section.page");
  await expect(manage.getByText("The Helm chart of this server sets this environment")).toBeVisible();
  await expect(manage.getByRole("textbox", { name: "Display name" })).toBeDisabled();
  await expect(manage.getByRole("textbox", { name: "Allowed refs" })).toBeDisabled();
  await expect(manage.getByRole("combobox", { name: "When a pipeline has no approval gate" })).toBeDisabled();
  for (const name of ["Save", "Grant privileges", "Delete environment", /^Remove /]) {
    await expect(manage.getByRole("button", { name })).toHaveCount(0);
  }

  const waiting = manage.getByRole("list", { name: "Approvers not found" });
  await expect(waiting.getByRole("listitem")).toHaveCount(3);
  await waiting.getByRole("button", { name: "Confirm this person" }).click();
  await expect(waiting.getByRole("listitem")).toHaveCount(2);
  await expect(manage.getByRole("list", { name: "Who can approve" })).toContainText("t.nguyen");

  await page.goto("/orgs/acme/settings/policies/pol-6");
  await expect(manage.getByText("The Helm chart of this server sets this policy")).toBeVisible();
  await expect(manage.getByRole("textbox", { name: "Name" })).toBeDisabled();
  for (const name of ["Save", "Delete policy"]) {
    await expect(manage.getByRole("button", { name, exact: true })).toHaveCount(0);
  }
  expect(errors).toEqual([]);
});

test("a wait timer with no approvers is disabled and its environment warns", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/environments/staging/manage");
  const manage = page.locator("section.page");
  await expect(manage.getByText(/The 10 minutes wait timer does nothing until this environment has approvers/)).toBeVisible();
  const wait = manage.getByRole("textbox", { name: "Wait timer" });
  await expect(wait).toBeDisabled();
  await expect(manage.getByText(/Needs approvers: the timer waits on the approval gate/)).toBeVisible();
  await expect(manage.getByRole("textbox", { name: "Required approvals" })).toBeDisabled();
  // An approver turns both on.
  await manage.getByRole("textbox", { name: "Find a person or a group" }).fill("m.diaz");
  await manage.getByRole("button", { name: /Morgan Diaz/ }).click();
  await expect(manage.getByRole("list", { name: "Approvers" })).toContainText("m.diaz");
  await expect(wait).toBeEnabled();
  await expect(manage.getByRole("textbox", { name: "Required approvals" })).toBeEnabled();
  expect(errors).toEqual([]);
});

test("a repository's Environments tab is one table whose rows expand into the rules a deploy needs", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/acme/scarab?tab=environments");
  const table = page.locator("table.envt");
  const production = table.getByRole("row", { name: /Production/ });
  await expect(production).toContainText("+1 approver");
  await expect(production).toContainText("5 min");
  await expect(table.getByRole("row", { name: /qa/ })).toContainText("no rules");
  await expect(table.getByRole("row", { name: /Staging/ })).toContainText("not eligible");

  // Expanding: the sentence, the org's rules beside the rules in force, and the actions.
  await expect(production).toHaveAttribute("aria-expanded", "false");
  // The name cell, not the row's centre: the row also holds the Runs link.
  await production.locator(".envt-name").click();
  await expect(production).toHaveAttribute("aria-expanded", "true");
  await expect(
    table.getByText("A deploy from main needs 2 approvals and a reason, then waits 5 minutes."),
  ).toBeVisible();
  // The name pipelines use is said once, in the detail, not beside the name.
  await expect(production.getByText("production", { exact: true })).toHaveCount(0);
  await expect(table.getByText("Pipelines name it")).toBeVisible();
  // Side by side: the org's value, then the value in force; a changed rule is marked.
  const diff = table.locator("table.envt-diff");
  const approvers = diff.getByRole("row", { name: /Approvers/ });
  await expect(approvers.getByRole("cell").nth(0)).toHaveText("ops-lead");
  await expect(approvers.getByRole("cell").nth(1)).toContainText("ops-lead, j.lee");
  await expect(approvers).toHaveClass(/changed/);
  await expect(diff.getByRole("row", { name: /Refs/ })).not.toHaveClass(/changed/);
  await expect(diff.getByRole("row", { name: /Privileges/ })).toContainText("1 privileged image");
  await expect(table.getByRole("button", { name: "Edit this repo's rules" })).toBeVisible();

  // The keyboard folds it again.
  await production.press("Enter");
  await expect(production).toHaveAttribute("aria-expanded", "false");
  await expect(diff).toHaveCount(0);

  // A withdrawn environment says so, and keeps its overlay until removed.
  await table.getByRole("row", { name: /Staging/ }).locator(".envt-name").click();
  await expect(table.getByText("An org admin withdrew this repo. Its overlay stays until removed.")).toBeVisible();
  await expect(table.getByRole("button", { name: "Remove" })).toBeVisible();

  // The Runs link opens the Runs tab filtered by that environment.
  await production.getByRole("link", { name: "Runs in Production" }).click();
  await expect(page).toHaveURL(/\/acme\/scarab\?env=production$/);
  expect(errors).toEqual([]);
});

test("a library list is added under Library policies, in audit mode", async ({ page }) => {
  const errors = collectErrors(page);
  // A link with the panel's old anchor still lands on it.
  await page.goto("/orgs/acme/settings/libraries#library-lists");
  const panel = page.locator("#library-policies");
  await expect(panel.getByText("Library policies", { exact: true })).toBeInViewport();
  await panel.getByRole("button", { name: "Libraries blocked" }).click();
  const dialog = page.getByRole("dialog");
  await expect(dialog.getByRole("combobox", { name: "Mode" })).toHaveText("audit");
  await dialog.getByRole("textbox", { name: "Sources" }).fill("github.com/*/libs");
  await dialog.getByRole("button", { name: "Add list" }).click();
  await expect(dialog).toContainText("a prefix ending in *");
  await dialog.getByRole("textbox", { name: "Sources" }).fill("github.com/evil/*");
  await dialog.getByRole("button", { name: "Add list" }).click();
  await expect(page.getByText("libraries-blocked is added in audit mode.")).toBeVisible();
  await expect(page.getByRole("list", { name: "Library policies" })).toContainText("github.com/evil/*");
  expect(errors).toEqual([]);
});

test("duplicating an environment shows what was copied and what is left to do", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/environments/production/manage");
  await page.getByRole("button", { name: "Duplicate" }).click();
  const dialog = page.getByRole("dialog");
  const go = dialog.getByRole("button", { name: "Duplicate", exact: true });
  const name = dialog.getByRole("textbox", { name: "New name" });
  // A taken name cannot be sent.
  await name.fill("qa");
  await expect(dialog.getByText(/qa is already registered/)).toBeVisible();
  await expect(go).toBeDisabled();
  await name.fill("production-eu");
  await expect(dialog.getByRole("textbox", { name: "Display name" })).toHaveAttribute(
    "placeholder",
    "Production (copy)",
  );
  await go.click();

  // The result: the new environment, what was copied, then the checklist.
  await expect(dialog.getByRole("heading", { name: "Created Production (copy) · production-eu" })).toBeVisible();
  await expect(dialog.getByText("2 secrets with their values (scarab)")).toBeVisible();
  await expect(dialog.getByText("Change the pipelines.")).toBeVisible();
  await expect(dialog.getByText("Review the policies.")).toBeVisible();
  await expect(dialog.getByText("Update cloud trust policies.")).toBeVisible();
  await expect(dialog.getByText(/must also trust en\S+, and the cloud identities you define for production-eu/)).toBeVisible();

  await dialog.getByRole("button", { name: "Open Production (copy)" }).click();
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/environments\/production-eu\/manage$/);
  await expect(page.getByRole("heading", { level: 1 })).toHaveText(/Environments\s*Production \(copy\)$/);
  expect(errors).toEqual([]);
});

test("the library review sits in the settings frame, with Libraries marked", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/libraries/review");
  const nav = page.getByRole("navigation", { name: "Settings" });
  await expect(nav.getByRole("link", { name: "Libraries", exact: true })).toHaveAttribute(
    "aria-current",
    "page",
  );
  await expect(page.locator("section.page section.page")).toHaveCount(0);
  expect(errors).toEqual([]);
});

test("Install library opens a dialog, and its source is reviewed on its own page", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/libraries");
  const table = page.getByRole("table", { name: "Installed libraries" });
  await expect(table.getByRole("row")).toHaveCount(6);
  await expect(table.getByRole("row").filter({ hasText: "lib:platform::scarab-libs::kaniko-build" })).toContainText("yanked");
  // Each row names the ref it was fetched at and the commit that resolved
  // to; the full commit is the short one's title. Fetched pinned: the
  // commit alone.
  const helm = table.getByRole("row").filter({ hasText: "lib:acme::scarab-libs::deploy-helm" });
  await expect(helm).toContainText("v1.1.0 → 8c2f4e1");
  await expect(helm.getByRole("button", { name: "Copy commit 8c2f4e1a9d7b3c5e0f6a2b8d4c1e7f9a3b5d2c6e" })).toHaveAttribute("title", /^8c2f4e1a9d7b3c5e0f6a2b8d4c1e7f9a3b5d2c6e/);
  const probe = table.getByRole("row").filter({ hasText: "lib:acme::scarab-libs::http-probe" });
  await expect(probe).toContainText("8c2f4e1");
  await expect(probe).not.toContainText("→");
  // A yank of a removed library and a trusted source that no installation
  // holds stay on the list.
  await expect(page.getByRole("list", { name: "Yanks of removed libraries" })).toContainText("lib:acme::scarab-libs::slack-notify");
  await expect(page.getByRole("list", { name: "Trusted sources no library comes from now" })).toContainText(
    "release-notes.yaml",
  );

  await page.getByRole("button", { name: "Install library" }).click();
  const dialog = page.getByRole("dialog");
  const go = dialog.getByRole("button", { name: "Fetch and review" });
  await expect(go).toBeDisabled();
  await dialog.getByRole("textbox", { name: "File" }).fill("github.com/acme/scarab-libs//deploy-helm.yaml");
  await expect(go).toBeDisabled();
  await dialog.getByRole("textbox", { name: "Ref" }).fill("v1.4.0");
  // The Name follows the file until someone types one.
  const name = dialog.getByRole("textbox", { name: "Name", exact: true });
  await expect(name).toHaveValue("acme::scarab-libs::deploy-helm");
  await expect(dialog.getByText("invoke: lib:acme::scarab-libs::deploy-helm")).toBeVisible();
  await go.click();
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/libraries\/review\?source=/);
  await expect(page).toHaveURL(/ref=v1\.4\.0/);
  // The mock answers every fetch with an upgrade of deploy-helm.
  await expect(page.getByRole("heading", { level: 1 })).toHaveText(/Libraries\s*lib:acme::scarab-libs::deploy-helm$/);
  await expect(page.getByText("5d1e0c7a9b3f → 0c4e7b2a91f5")).toBeVisible();
  // The ref and commit installed now, and the ones just fetched.
  await expect(page.getByTestId("review-ref")).toHaveText("from v1.1.0 → 8c2f4e1 to v1.4.0 → d41f07b");
  await expect(page.locator(".sbs-h").first()).toContainText("installed 5d1e0c7a9b3f · v1.1.0 → 8c2f4e1");
  await expect(page.locator(".sbs-h").last()).toContainText("fetched 0c4e7b2a91f5 · v1.4.0 → d41f07b");
  await page.getByRole("button", { name: "Upgrade", exact: true }).click();
  // The manage page's URL carries the installation's id.
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/libraries\/b72d4f1e06\/manage$/);
  expect(errors).toEqual([]);
});

test("an upgrade whose source holds trust grants asks to confirm each one", async ({ page }) => {
  const errors = collectErrors(page);
  // The mock's `grants=carry` variant: deploy-helm's source holds forge
  // credentials, the registry credential and the build sandbox, which the
  // new version gets.
  await page.goto(
    "/orgs/acme/settings/libraries/review?source=github.com%2Facme%2Fscarab-libs%2F%2Fdeploy-helm.yaml&ref=v1.4.0&grants=carry",
  );
  await expect(page.getByText("5d1e0c7a9b3f → 0c4e7b2a91f5")).toBeVisible();
  const boxes = page.getByRole("group", { name: "Trust this version gets" });
  await expect(boxes).toContainText("github.com/acme/scarab-libs//deploy-helm.yaml");
  const upgrade = page.getByRole("button", { name: "Upgrade", exact: true });
  await expect(upgrade).toBeDisabled();
  // Each box is named by its sentence, not by its value ("on").
  await expect(boxes.getByRole("checkbox", { name: "Give this version the build sandbox", exact: true })).toHaveAccessibleDescription(
    "A Step from it may run in a security.sandbox.",
  );
  await boxes.getByText("Give this version forge credentials").click();
  await expect(upgrade).toBeDisabled();
  await boxes.getByText("Give this version the registry credential").click();
  await expect(upgrade).toBeDisabled();
  await boxes.getByText("Give this version the build sandbox").click();
  await expect(upgrade).toBeEnabled();
  await upgrade.click();
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/libraries\/b72d4f1e06\/manage$/);
  expect(errors).toEqual([]);
});

// The upgrade page of a library with a permissions list, then its own page.
// Kills: an upgrade that can be installed with a new secret unread; a page
// that forgets the ticks when the install is refused; an identity chosen on
// the review that the library's page does not show; a count of the boxes left
// that stays at the first one shown.
test("an upgrade shows what is new, changed and gone, and gives what is ticked and chosen", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto(
    "/orgs/acme/settings/libraries/review?source=github.com%2Facme%2Fscarab-libs%2F%2Fdeploy-helm.yaml&ref=v1.4.0&perms=listed&refuse=once",
  );
  const rows = page.getByRole("table", { name: "Permissions", exact: true }).getByRole("row");
  await expect(rows.filter({ hasText: "helm_repo_token" })).toContainText("new");
  const identities = page.locator(".panel", { has: page.locator(".panel-h", { hasText: "Cloud identities" }) });
  await expect(identities).toContainText("The `helm` step's image is another one.");
  await expect(page.getByText("This version no longer asks for registry credential")).toBeVisible();
  await expect(page.getByText("Also installed as lib:old-helm")).toBeVisible();

  const upgrade = page.getByRole("button", { name: "Upgrade", exact: true });
  await expect(upgrade).toBeDisabled();
  await expect(page.getByText("Tick the 3 boxes left above to install it.")).toBeVisible();
  await page.getByText("Let it read helm_repo_token").click();
  await page.getByText("Keep deploy-aws for this version").click();
  await expect(upgrade).toBeDisabled();
  await expect(page.getByText("Tick the box left above to install it.")).toBeVisible();
  await page.getByText("Give this version the registry credential").click();
  await expect(upgrade).toBeEnabled();
  await identities.getByRole("combobox", { name: /Identity for charts/ }).click();
  await page.getByRole("option", { name: /^vault-read/ }).click();
  await expect(identities).toContainText("Any Pipeline in Project scarab can use vault-read too.");

  // A refusal, or a cancelled passkey, keeps every tick and choice.
  await upgrade.click();
  await expect(page.getByText("the source holds more now")).toBeVisible();
  await expect(page.getByRole("button", { name: "Fetch again" })).toBeVisible();
  await expect(page.getByRole("checkbox", { name: "Let it read helm_repo_token" })).toBeChecked();
  await expect(identities).toContainText("vault-read");
  await upgrade.click();
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/libraries\/b72d4f1e06\/manage$/);
  // The replaced version is offered for a yank.
  await page.getByRole("button", { name: "Yank the replaced version" }).click();
  await expect(page.getByRole("dialog")).toContainText("5d1e0c7a9b3f");
  await page.getByRole("dialog").getByRole("button", { name: "Cancel" }).click();
  await page.getByRole("button", { name: "Leave it" }).click();
  await expect(page.getByRole("button", { name: "Yank the replaced version" })).toHaveCount(0);
  expect(errors).toEqual([]);
});

test("a library's page gives and takes back a credential and a cloud identity", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/libraries/b72d4f1e06/manage?perms=listed");
  await page.getByRole("button", { name: "Allow forge credentials" }).click();
  await page.getByRole("dialog").getByRole("button", { name: "Allow", exact: true }).click();
  await expect(page.getByText(/is allowed forge credentials\./)).toBeVisible();
  await page.getByRole("button", { name: "Choose the identity for charts" }).click();
  const dialog = page.getByRole("dialog");
  await expect(dialog.getByRole("button", { name: "Choose", exact: true })).toBeDisabled();
  await dialog.getByRole("combobox", { name: /Identity for charts/ }).click();
  await page.getByRole("option", { name: /^vault-read/ }).click();
  await dialog.getByRole("button", { name: "Choose", exact: true }).click();
  await expect(page.getByText(/gets vault-read for charts\./)).toBeVisible();
  await page.getByRole("button", { name: "Clear the identity for charts" }).click();
  await page.getByRole("dialog").getByRole("button", { name: "Clear", exact: true }).click();
  await expect(page.getByRole("button", { name: "Choose the identity for charts" })).toBeVisible();
  expect(errors).toEqual([]);
});

test("a library's manage page holds its version, permissions, yank and remove", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/libraries");
  await page.getByRole("link", { name: "lib:acme::scarab-libs::http-probe" }).click();
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/libraries\/5c09e3a7d4\/manage$/);
  const nav = page.getByRole("navigation", { name: "Settings" });
  await expect(nav.getByRole("link", { name: "Libraries", exact: true })).toHaveAttribute("aria-current", "page");
  await expect(page.getByRole("heading", { level: 1 })).toHaveText(/Libraries\s*lib:acme::scarab-libs::http-probe$/);
  await expect(page.getByText("untrusted source", { exact: true })).toBeVisible();
  // Its Steps ask for nothing, so there is nothing to allow.
  await expect(page.getByText("No secret and no credential.")).toBeVisible();
  await expect(page.getByRole("button", { name: /^Allow/ })).toHaveCount(0);
  await expect(page.getByRole("button", { name: "Yank this version" })).toBeVisible();
  // Fetched pinned to a commit: the commit alone, no ref.
  await expect(page.getByRole("button", { name: "Copy commit 8c2f4e1a9d7b3c5e0f6a2b8d4c1e7f9a3b5d2c6e" })).toHaveText("8c2f4e1");

  // Upgrade opens the install dialog with the installed source in it.
  await page.getByRole("button", { name: "Upgrade" }).click();
  const upgrade = page.getByRole("dialog");
  await expect(upgrade.getByRole("textbox", { name: "File" })).toHaveValue(/http-probe\.yaml$/);
  await expect(upgrade.getByRole("textbox", { name: "Ref" })).toHaveValue(/^8c2f4e1a/);
  await upgrade.getByRole("button", { name: "Cancel" }).click();

  // Remove asks for the name to be typed, then goes back to the list.
  await page.getByRole("button", { name: "Remove library" }).click();
  const remove = page.getByRole("dialog");
  const confirm = remove.getByRole("button", { name: "Remove library" });
  await expect(confirm).toBeDisabled();
  await remove.getByRole("textbox").fill("lib:acme::scarab-libs::http-probe");
  await confirm.click();
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/libraries$/);
  expect(errors).toEqual([]);
});

test("a library's manage page names the ref it was fetched at, and Upgrade fetches that ref again", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/libraries/b72d4f1e06/manage");
  await expect(page.locator(".lib-at").first()).toHaveText("v1.1.0 → 8c2f4e1");
  await page.getByRole("button", { name: "Upgrade" }).click();
  const upgrade = page.getByRole("dialog");
  await expect(upgrade.getByRole("textbox", { name: "Ref" })).toHaveValue("v1.1.0");
  await upgrade.getByRole("button", { name: "Cancel" }).click();
  expect(errors).toEqual([]);
});

test("the review page says when the stored content answers another ref than the one asked for", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto(
    "/orgs/acme/settings/libraries/review?source=github.com%2Facme%2Fscarab-libs%2F%2Fdeploy-helm.yaml&ref=v1.4.0&stored=elsewhere",
  );
  await expect(page.getByTestId("review-ref")).toContainText("to main → d41f07b");
  await expect(page.getByTestId("review-ref-other")).toContainText("You asked for v1.4.0");
  expect(errors).toEqual([]);
});

test("the review page moves an installed library to a new commit when only the commit changed", async ({ page }) => {
  const errors = collectErrors(page);
  const review = "/orgs/acme/settings/libraries/review?source=github.com%2Facme%2Fscarab-libs%2F%2Fdeploy-helm.yaml&ref=v1.2.0&same=moved";
  await page.goto(review);
  await expect(page.getByTestId("review-move")).toHaveText(
    "The file is the same at this commit; installing moves lib:acme::scarab-libs::deploy-helm from v1.1.0 → 8c2f4e1 to v1.2.0 → 1a2b3c4.",
  );
  await expect(page.getByText(/lines added/)).toHaveCount(0);
  const move = page.getByRole("button", { name: "Move to this commit" });
  await expect(move).toBeEnabled();
  await move.click();
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/libraries\/b72d4f1e06\/manage$/);

  // The source's grants carry to the version at the new commit too: each
  // is ticked before the move.
  await page.goto(`${review}&grants=carry`);
  const boxes = page.getByRole("group", { name: "Trust this version gets" });
  await expect(page.getByRole("button", { name: "Move to this commit" })).toBeDisabled();
  await boxes.getByText("Give this version forge credentials").click();
  await boxes.getByText("Give this version the registry credential").click();
  await boxes.getByText("Give this version the build sandbox").click();
  await expect(page.getByRole("button", { name: "Move to this commit" })).toBeEnabled();

  // At the ref and commit installed, nothing would change.
  await page.goto(
    "/orgs/acme/settings/libraries/review?source=github.com%2Facme%2Fscarab-libs%2F%2Fdeploy-helm.yaml&ref=v1.1.0&same=installed",
  );
  await expect(page.getByTestId("review-installed")).toHaveText(
    "This version is installed already, at v1.1.0 → 8c2f4e1. Nothing would change.",
  );
  await expect(page.getByRole("button", { name: "Upgrade", exact: true })).toBeDisabled();
  expect(errors).toEqual([]);
});

test("a library's yanked versions are on its manage page; the list keeps a removed library's", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/libraries");
  // The list names only the removed library's yank: deploy-helm's earlier
  // version and kaniko-build's installed one are on their own pages.
  const removed = page.getByRole("list", { name: "Yanks of removed libraries" });
  await expect(removed.getByRole("listitem")).toHaveCount(1);
  await expect(removed).toContainText("lib:acme::scarab-libs::slack-notify");
  await expect(removed).toContainText("slack-notify.yaml@6e2a9c4");
  await expect(removed.getByRole("button", { name: "Lift yank" })).toBeVisible();

  // deploy-helm is installed, not yanked, and an earlier version is.
  await page.getByRole("link", { name: "lib:acme::scarab-libs::deploy-helm" }).click();
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/libraries\/b72d4f1e06\/manage$/);
  const yanked = page.getByRole("table", { name: "Yanked versions" });
  await expect(yanked.getByRole("row")).toHaveCount(2);
  const earlier = yanked.getByRole("row").filter({ hasText: "deploy-helm.yaml@3a9e5c1" });
  await expect(earlier).toContainText("ran helm without --atomic");
  await expect(earlier).toContainText("a.kim");
  await expect(earlier).not.toContainText("installed");
  await expect(page.getByRole("button", { name: "Yank this version" })).toBeVisible();
  await earlier.getByRole("button", { name: "Lift yank" }).click();
  await expect(page.getByText("Version 91f03ac2d7e5 can run again.")).toBeVisible();

  // kaniko-build's installed version is yanked: marked, and no second yank.
  await page.goto("/orgs/acme/settings/libraries/91d7f05b2c/manage");
  const own = page.getByRole("table", { name: "Yanked versions" }).getByRole("row").filter({ hasText: "kaniko-build.yaml@0d9e6c2" });
  await expect(own).toContainText("installed");
  await expect(page.getByRole("button", { name: "Yank this version" })).toHaveCount(0);
  expect(errors).toEqual([]);
});

test("Library policies list the sources trusted with the forge token, read-only", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/libraries");
  const table = page.locator("#library-policies").getByRole("table", { name: "Sources trusted with the forge token" });
  await expect(table.getByRole("row")).toHaveCount(4);
  const clone = table.getByRole("row").filter({ hasText: "source//clone.yaml" });
  await expect(clone).toContainText("a.kim");
  await expect(clone.getByRole("link", { name: "lib:scarab-ci::source::clone" })).toHaveAttribute(
    "href",
    "/orgs/acme/settings/libraries/3e81c0a9f2/manage",
  );
  const lone = table.getByRole("row").filter({ hasText: "release-notes.yaml" });
  await expect(lone).toContainText("no installed library");
  await expect(lone.getByRole("link")).toHaveCount(0);
  await expect(table.getByRole("button")).toHaveCount(0);
  await expect(page.getByText("Trust is given on a library's page and needs a passkey.")).toBeVisible();
  expect(errors).toEqual([]);
});

test("a library id that names no installation says so", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/libraries/0000000000/manage");
  await expect(page.getByText(/There is no library 0000000000 installed in acme/)).toBeVisible();
  expect(errors).toEqual([]);
});

test("a plugin installation's manage page holds its state, config, kill and uninstall", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/plugins");
  const table = page.getByRole("table", { name: "Installed plugins" });
  await expect(table.getByRole("row").filter({ hasText: "argocd-us" })).toContainText("killed");
  await expect(table.getByRole("row").filter({ hasText: "argocd-staging" })).toContainText("probe failed");
  await table.getByRole("row").filter({ hasText: "argocd-us" }).getByRole("link", { name: "Manage" }).click();
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/plugins\/9c0d33a1e5\/manage$/);
  const nav = page.getByRole("navigation", { name: "Settings" });
  await expect(nav.getByRole("link", { name: "Plugins", exact: true })).toHaveAttribute("aria-current", "page");
  await expect(page.getByRole("heading", { level: 1 })).toHaveText(/Plugins\s*argocd-us$/);
  await expect(page.getByRole("button", { name: "Enable" })).toBeVisible();
  await expect(page.getByText("OWNER_ANNOTATION", { exact: true })).toBeVisible();
  await expect(page.getByText("wait-live", { exact: true })).toBeVisible();

  await page.getByRole("button", { name: "Uninstall plugin" }).click();
  const dialog = page.getByRole("dialog");
  await dialog.getByRole("textbox").fill("argocd-us");
  await dialog.getByRole("button", { name: "Uninstall plugin" }).click();
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/plugins$/);

  // An id that names no installation of the org says so.
  await page.goto("/orgs/acme/settings/plugins/0000000000/manage");
  await expect(page.getByText(/There is no plugin installation 0000000000 in acme/)).toBeVisible();
  expect(errors).toEqual([]);
});

test("a plugin's link slot is set from its manage page, prefilled from a connection, with a passkey", async ({
  page,
}) => {
  const errors = collectErrors(page);
  // argocd-us: its `dashboard` slot is not set; its form starts from the
  // base URL of the `argocd` connection.
  await page.goto("/orgs/acme/settings/plugins/9c0d33a1e5/manage");
  const links = page.locator(".plg-link-row").filter({ hasText: "dashboard" });
  await expect(links).toContainText("The Application in Argo CD");
  await expect(links).toContainText("Not set — the page shows no link");
  await links.getByRole("button", { name: "set" }).click();
  const field = links.getByRole("textbox", { name: "Base URL" });
  await expect(field).toHaveValue("http://argocd-server.argocd.svc:80");
  await expect(links).toContainText("The form starts from the base URL of the argocd connection.");
  const visible = "Everyone who can view a Run of this org can see this address";
  await expect(links).toContainText(visible);
  await field.fill("https://u:p@argocd.acme.example");
  await expect(links.getByRole("button", { name: "Save" })).toBeDisabled();
  // Typed over the connection's value, the form still says who sees it.
  await field.fill("https://argocd.acme.example/");
  await expect(links).toContainText(visible);
  // A slot's first base URL asks for a passkey too, naming the URL and its
  // host. Cancelled, the slot stays unset.
  await expect(links).toContainText("Setting it asks you to confirm with your passkey.");
  await links.getByRole("button", { name: "Save" }).click();
  const dialog = page.getByRole("dialog");
  await expect(dialog).toContainText("Set a plugin link");
  for (const line of ["base_url = https://argocd.acme.example/", "base_url host = argocd.acme.example"]) {
    await expect(dialog.getByText(line, { exact: true })).toBeVisible();
  }
  await expect(dialog.getByText(/^was/)).toHaveCount(0);
  await dialog.getByRole("button", { name: "Cancel" }).click();
  await expect(dialog).toBeHidden();
  await expect(links).toContainText("Not set — the page shows no link");
  expect(errors).toEqual([]);
});

test("changing a link slot that is or was set asks for a passkey each time; the same URL does not", async ({
  page,
}) => {
  const errors = collectErrors(page);
  // argocd: its `dashboard` slot is set.
  await page.goto("/orgs/acme/settings/plugins/4f2a1c9e7b/manage");
  const row = page.locator(".plg-link-row").filter({ hasText: "dashboard" });
  const url = row.locator(".plg-link-text.mono");
  await expect(url).toHaveText("https://argocd.acme.example");
  await row.getByRole("button", { name: "change" }).click();
  await expect(row).toContainText("Changing it asks you to confirm with your passkey, each time.");
  const field = row.getByRole("textbox", { name: "Base URL" });
  await expect(field).toHaveValue("https://argocd.acme.example");

  // The same URL again needs no passkey, in any spelling the server stores
  // the same way: the case of the scheme and host, a default port, a
  // trailing `/`.
  await field.fill("HTTPS://Argocd.ACME.example:443/");
  await row.getByRole("button", { name: "Save" }).click();
  await expect(
    page.getByText(
      "dashboard now opens under https://argocd.acme.example. Run pages already open pick up the change within about 10 minutes.",
    ),
  ).toBeVisible();

  // Another URL opens the step-up dialog with the new URL and the one it
  // replaces, each with its host.
  await row.getByRole("button", { name: "change" }).click();
  await field.fill("https://argocd.evil.example");
  await row.getByRole("button", { name: "Save" }).click();
  const dialog = page.getByRole("dialog");
  await expect(dialog).toContainText("Set a plugin link");
  for (const line of [
    "base_url = https://argocd.evil.example/",
    "base_url host = argocd.evil.example",
    "was = https://argocd.acme.example/",
    "was host = argocd.acme.example",
  ]) {
    await expect(dialog.getByText(line, { exact: true })).toBeVisible();
  }
  await expect(dialog.getByRole("button", { name: "Confirm with passkey" })).toBeVisible();

  // Cancel: the page says why, and the slot keeps its base URL.
  await dialog.getByRole("button", { name: "Cancel" }).click();
  await expect(dialog).toBeHidden();
  await expect(page.getByText("This needs a step-up confirmation: confirm with your passkey.")).toBeVisible();
  await expect(url).toHaveText("https://argocd.acme.example");

  // Clear asks first and needs no passkey. Cleared, the slot keeps its
  // last URL: the form starts from it, and another URL asks for a passkey
  // as a change does.
  await row.getByRole("button", { name: "clear" }).click();
  const clear = page.getByRole("dialog");
  await expect(clear).toContainText("Run pages already open pick up the change within about 10 minutes.");
  await clear.getByRole("textbox").fill("dashboard");
  await clear.getByRole("button", { name: "Clear link" }).click();
  await expect(clear).toBeHidden();
  await expect(page.getByText(/^dashboard is cleared: the plugin's page shows no link there\./)).toBeVisible();
  await expect(row).toContainText("Not set — the page shows no link");
  await expect(url).toHaveCount(0);
  await expect(row).toContainText("Last set to https://argocd.acme.example");
  await row.getByRole("button", { name: "set" }).click();
  await expect(field).toHaveValue("https://argocd.acme.example");
  await expect(row).toContainText(
    "Setting a URL other than the last one asks you to confirm with your passkey, each time.",
  );
  await field.fill("https://argocd.evil.example");
  await row.getByRole("button", { name: "Save" }).click();
  await expect(dialog.getByText("was (cleared) = https://argocd.acme.example/", { exact: true })).toBeVisible();
  await dialog.getByRole("button", { name: "Cancel" }).click();
  await expect(dialog).toBeHidden();
  await expect(row).toContainText("Not set — the page shows no link");

  // The last URL again needs no passkey.
  await field.fill("https://argocd.acme.example");
  await row.getByRole("button", { name: "Save" }).click();
  await expect(url).toHaveText("https://argocd.acme.example");
  expect(errors).toEqual([]);
});

test("clearing a link slot someone else cleared first closes the dialog and reads the list again", async ({ page }) => {
  const errors = collectErrors(page);
  // argocd: its `dashboard` slot is set.
  await page.goto("/orgs/acme/settings/plugins/4f2a1c9e7b/manage");
  const row = page.locator(".plg-link-row").filter({ hasText: "dashboard" });
  await expect(row.locator(".plg-link-text.mono")).toHaveText("https://argocd.acme.example");
  // Another admin clears it; this page still shows it set.
  const status = await page.evaluate(async () => {
    const res = await fetch("/v1/orgs/acme/plugins/argocd/links/dashboard", { method: "DELETE" });
    return res.status;
  });
  expect(status).toBe(204);
  await row.getByRole("button", { name: "clear" }).click();
  const dialog = page.getByRole("dialog");
  await dialog.getByRole("textbox").fill("dashboard");
  await dialog.getByRole("button", { name: "Clear link" }).click();
  await expect(dialog).toBeHidden();
  await expect(page.getByText("dashboard was already cleared: the plugin's page shows no link there.")).toBeVisible();
  await expect(row).toContainText("Not set — the page shows no link");
  expect(errors).toEqual([]);
});

test("setting a link slot someone else set first says so and reads the list again", async ({ page }) => {
  const errors = collectErrors(page);
  // argocd-us: its `dashboard` slot is not set. The mock answers a save to
  // host lost-a-race.example as the server answers a save that lost a race:
  // another admin's base URL is kept, with a 409.
  await page.goto("/orgs/acme/settings/plugins/9c0d33a1e5/manage");
  const row = page.locator(".plg-link-row").filter({ hasText: "dashboard" });
  await expect(row).toContainText("Not set — the page shows no link");
  await row.getByRole("button", { name: "set" }).click();
  await row.getByRole("textbox", { name: "Base URL" }).fill("https://lost-a-race.example");
  await row.getByRole("button", { name: "Save" }).click();
  await expect(
    page.getByText(
      "the `dashboard` link of plugin installation `argocd-us` was set, changed or cleared by someone else " +
        "after this request read it; nothing was saved. Read the links again before you save",
    ),
  ).toBeVisible();
  // The list is read again: the row shows the other admin's base URL.
  await expect(row.locator(".plg-link-text.mono")).toHaveText("https://argocd.other-admin.example");
  await expect(row).not.toContainText("Not set");
  expect(errors).toEqual([]);
});

test("Install plugin opens its dialog from the section header", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/plugins");
  await page.getByRole("button", { name: "Install plugin" }).click();
  const dialog = page.getByRole("dialog");
  await dialog
    .getByRole("textbox", { name: "Source" })
    .fill("github.com/acme/scarab-plugin-argocd//plugin.json@6e1d0c9b8a7f6e5d4c3b2a1f0e9d8c7b6a5f4e3d");
  await dialog.getByRole("button", { name: "Read and review" }).click();
  await expect(dialog.getByText("Manifest SHA-256", { exact: true })).toBeVisible();
  await expect(dialog.getByTestId("review-image")).toHaveText(
    "runs only an image of ghcr.io/thulasi-ram/scarab-plugin-argocd",
  );
  await dialog.getByRole("textbox", { name: "Name" }).fill("argocd-dev");
  // An image of another repository than the manifest names cannot be sent.
  const image = dialog.getByRole("textbox", { name: "Image" });
  await image.fill(`ghcr.io/acme/argocd@sha256:${"a".repeat(64)}`);
  await expect(dialog.getByText(/runs only images of/)).toBeVisible();
  await expect(dialog.getByRole("button", { name: "Install", exact: true })).toBeDisabled();
  await image.fill(`ghcr.io/thulasi-ram/scarab-plugin-argocd@sha256:${"a".repeat(64)}`);
  await dialog.getByRole("button", { name: "Install", exact: true }).click();
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/plugins\/1d2e3f4a5b\/manage$/);
  await expect(page.getByRole("heading", { level: 1 })).toHaveText(/Plugins\s*argocd-dev$/);
  expect(errors).toEqual([]);
});

test("Upgrade reads a new manifest, shows what changes and whether it needs a passkey", async ({ page }) => {
  const errors = collectErrors(page);
  const repo = "ghcr.io/thulasi-ram/scarab-plugin-argocd";
  // argocd-us was installed before sources were recorded.
  await page.goto("/orgs/acme/settings/plugins/9c0d33a1e5/manage");
  await expect(page.getByText("source not recorded", { exact: true })).toBeVisible();

  // argocd-staging: the new manifest adds a rule and a gate, so it asks for a
  // passkey even on the installed image.
  await page.goto("/orgs/acme/settings/plugins/2b7e90f1c4/manage");
  await page.getByRole("button", { name: "Upgrade" }).click();
  let dialog = page.getByRole("dialog");
  await dialog.getByRole("textbox", { name: "Commit or source" }).fill("d".repeat(40));
  await dialog.getByRole("button", { name: "Read and compare" }).click();
  await expect(dialog.getByText("+ argocd: GET /api/v1/account")).toBeVisible();
  await expect(dialog.getByText("+ wait-synced")).toBeVisible();
  await expect(dialog.getByTestId("upgrade-step-up")).toContainText("confirm with your passkey");
  await dialog.getByRole("button", { name: "Cancel" }).click();

  // argocd: the new manifest drops a rule. On the installed image it needs
  // no passkey, and Upgrade applies it.
  const installed = `${repo}@sha256:${"4f2a1c9e7b3d".padEnd(64, "0")}`;
  await page.goto("/orgs/acme/settings/plugins/4f2a1c9e7b/manage");
  await expect(page.getByText(/^github\.com\/acme\/scarab-plugin-argocd\/\/manifest\.json@/)).toBeVisible();
  await page.getByRole("button", { name: "Upgrade" }).click();
  dialog = page.getByRole("dialog");
  await dialog.getByRole("textbox", { name: "Commit or source" }).fill("e".repeat(40));
  await dialog.getByRole("textbox", { name: "Image" }).fill(installed);
  const upgrade = dialog.getByRole("button", { name: "Upgrade", exact: true });
  await expect(upgrade).toBeDisabled();
  await dialog.getByRole("button", { name: "Read and compare" }).click();
  await expect(dialog.getByText("− argocd: GET /api/version")).toBeVisible();
  await expect(dialog.getByText("0 added · 1 removed", { exact: false })).toBeVisible();
  await expect(dialog.getByTestId("upgrade-step-up")).toContainText("needs no passkey");

  // A new digest is new code: it drops the answer, and read again it needs a passkey.
  const newDigest = `${repo}@sha256:${"9".repeat(64)}`;
  await dialog.getByRole("textbox", { name: "Image" }).fill(newDigest);
  await expect(upgrade).toBeDisabled();
  await dialog.getByRole("button", { name: "Read and compare" }).click();
  await expect(dialog.getByTestId("upgrade-step-up")).toContainText("confirm with your passkey");
  await expect(dialog.getByTestId("upgrade-step-up")).toContainText(`runs new code: image \`${newDigest}\``);

  // Back to the installed image: no passkey, and it applies.
  await dialog.getByRole("textbox", { name: "Image" }).fill(installed);
  await dialog.getByRole("button", { name: "Read and compare" }).click();
  await expect(dialog.getByTestId("upgrade-step-up")).toContainText("needs no passkey");
  await upgrade.click();
  await expect(page.getByText("argocd is upgraded to sha256:4f2a1c9e7b3d.")).toBeVisible();
  await expect(page.getByText(`github.com/acme/scarab-plugin-argocd//manifest.json@${"e".repeat(40)}`)).toBeVisible();
  expect(errors).toEqual([]);
});

test("switching org on a section shows the other org's settings, not the first's", async ({ page }) => {
  const errors = collectErrors(page);
  // The mock's caller administers acme and globex.
  await page.goto("/orgs/acme/settings/secrets");
  await expect(page.getByText("Org secrets · acme", { exact: true })).toBeVisible();

  await choose(page, page.getByRole("combobox", { name: "Organization" }), "globex");
  await expect(page).toHaveURL(/\/orgs\/globex\/settings\/secrets$/);
  await expect(page.getByText("Org secrets · globex", { exact: true })).toBeVisible();
  await expect(page.getByText("Org secrets · acme", { exact: true })).toHaveCount(0);
  expect(errors).toEqual([]);
});

test("the org dropdown works from the keyboard, keeps the section, and skips an org you do not administer", async ({
  page,
}) => {
  const errors = collectErrors(page);
  // The caller administers acme only, so globex, the org in the URL, shows
  // but cannot be picked.
  await page.goto("/orgs/globex/settings/secrets?admin_orgs=acme");
  const pick = page.getByRole("combobox", { name: "Organization" });
  await expect(pick).toHaveText("globex");
  await pick.focus();
  await page.keyboard.press("Enter");
  await expect(pick).toHaveAttribute("aria-expanded", "true");
  await expect(listOptions(page)).toHaveText(["globex", "acme", "New organization… (2 waiting)"]);
  await expect(listOptions(page).first()).toHaveAttribute("aria-disabled", "true");
  // The list opens on acme, the first org that can be picked; ArrowUp does
  // not move onto globex.
  await page.keyboard.press("ArrowUp");
  await page.keyboard.press("Enter");
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/secrets(\?|$)/);
  await expect(page.getByText("Org secrets · acme", { exact: true })).toBeVisible();
  await expect(pick).toBeFocused();

  // Type-ahead opens the list on the entry it matches; Enter takes it.
  await page.keyboard.press("n");
  await expect(listOptions(page).last()).toHaveClass(/\bon\b/);
  await page.keyboard.press("Enter");
  await expect(page).toHaveURL(/\/orgs\/_new$/);
  await expect(page.getByRole("heading", { level: 1, name: "New organization", exact: true })).toBeVisible();
  expect(errors).toEqual([]);
});

test("a dropdown in a dialog opens above it, and Escape closes the list, not the dialog", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/libraries");
  await page.locator("#library-policies").getByRole("button", { name: "Libraries blocked" }).click();
  const dialog = page.getByRole("dialog");
  const mode = dialog.getByRole("combobox", { name: "Mode" });
  await mode.click();
  // Two options: a plain list, no search box.
  await expect(listOptions(page)).toHaveText(["audit", "enforce"]);
  await expect(page.getByRole("textbox", { name: /^Search/ })).toHaveCount(0);
  await page.keyboard.press("Escape");
  await expect(page.getByRole("listbox")).toHaveCount(0);
  await expect(dialog).toBeVisible();
  await expect(mode).toBeFocused();
  // A click lands on the option, so the list is above the dialog.
  await choose(page, mode, "enforce");
  await expect(mode).toHaveText("enforce");
  await expect(dialog).toBeVisible();
  expect(errors).toEqual([]);
});

test("Appearance switches the palette and the mode, and the choice survives a reload", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/settings/appearance");
  await expect(page.getByRole("heading", { level: 1, name: "Appearance", exact: true })).toBeVisible();
  const html = page.locator("html");
  await expect(html).toHaveAttribute("data-palette", "emerald");

  await page.getByRole("radio", { name: /Mono/ }).click();
  await expect(html).toHaveAttribute("data-palette", "mono");
  await expect(page.getByRole("radio", { name: /Mono/ })).toBeChecked();

  await page.getByRole("radio", { name: /Dark/ }).click();
  await expect(html).toHaveAttribute("data-theme", "dark");

  await page.reload();
  await expect(html).toHaveAttribute("data-palette", "mono");
  await expect(html).toHaveAttribute("data-theme", "dark");

  await page.getByRole("radio", { name: /Emerald/ }).click();
  await expect(html).toHaveAttribute("data-palette", "emerald");
  expect(errors).toEqual([]);
});

test("Connections lists only the org's own connections", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/connections");
  const page_ = page.locator("section.page");
  const list = page_.getByRole("table", { name: "Forge connections" });
  await expect(list.getByText("forgejo-7f3a91c2", { exact: true })).toBeVisible();
  // The connections that serve no org wait on the New organization page,
  // even for a global admin.
  await expect(page_.getByText("Waiting for an organization")).toHaveCount(0);
  await expect(page_.getByText("Unassigned connections")).toHaveCount(0);
  await expect(page_.getByText(/github-install-/)).toHaveCount(0);

  // One row per connection: forge and host linking to its page, how many
  // repositories it has enabled, and none of them listed.
  const row = list.getByRole("row", { name: /forgejo-7f3a91c2/ });
  await expect(row.getByRole("link", { name: "Forgejo git.acme.dev" })).toHaveAttribute(
    "href",
    "/orgs/acme/settings/connections/forgejo-7f3a91c2",
  );
  await expect(row).toContainText("1 enabled repository");
  await expect(list.getByRole("row", { name: /gh-acme/ })).toContainText("7 enabled repositories");
  await expect(list.getByRole("link", { name: "acme/infra" })).toHaveCount(0);
  // Re-sync and Remove live on the connection's page, not on the list.
  await expect(list.getByRole("button", { name: /Re-sync|Remove/ })).toHaveCount(0);

  // Add forge connection sits in the panel header and opens a dialog that
  // asks which forge. GitHub shows the install steps with the App's install
  // page from the server; Forgejo shows the URL and token form.
  await page_.getByRole("button", { name: "Add forge connection" }).click();
  const dialog = page.getByRole("dialog");
  await dialog.getByRole("radio", { name: /GitHub/ }).check();
  await expect(dialog.getByRole("link", { name: "Install on GitHub →" })).toHaveAttribute(
    "href",
    "https://github.com/apps/scarab-ci/installations/new",
  );
  await expect(dialog).toContainText("Pick the account acme");
  await dialog.getByRole("radio", { name: /Forgejo or Codeberg/ }).check();
  await expect(dialog.getByRole("textbox", { name: "Instance URL" })).toBeVisible();
  await expect(dialog.getByRole("link", { name: "Install on GitHub →" })).toHaveCount(0);
  await dialog.getByRole("button", { name: "Cancel" }).click();
  expect(errors).toEqual([]);
});

test("a connection's page holds its credential, deliveries, app check, re-sync and remove", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/connections");
  await page.getByRole("row", { name: /gh-acme/ }).getByRole("link", { name: "Manage", exact: true }).click();
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/connections\/gh-acme$/);
  // Inside the settings frame, with Connections marked.
  const nav = page.getByRole("navigation", { name: "Settings" });
  await expect(nav.getByRole("link", { name: "Connections" })).toHaveAttribute("aria-current", "page");
  const page_ = page.locator("section.page");
  await expect(page_.getByRole("heading", { level: 1 })).toContainText("gh-acme");
  await expect(page_.locator(".panel", { hasText: "Credential" })).toContainText(/github-app\s*Status\s*Resolves\./);
  await expect(page_).toContainText("app configuration matches what Scarab needs");
  await expect(page_.getByRole("link", { name: "Manage on GitHub →" })).toHaveAttribute(
    "href",
    "https://github.com/settings/installations",
  );
  await expect(page_.getByRole("link", { name: "Manage repositories" })).toHaveAttribute(
    "href",
    "/orgs/acme?connection=gh-acme",
  );
  await page_.getByRole("button", { name: /Re-sync/ }).click();
  await expect(page_.locator(".notice-ok")).toContainText("enabled repositories confirmed");

  // Removing it asks for its id typed exactly.
  await page_.getByRole("button", { name: "Remove connection" }).click();
  const dialog = page.getByRole("dialog");
  await expect(dialog).toContainText("This also disables its 7 repositories");
  await expect(dialog).toContainText("are kept, not deleted");
  const go = dialog.getByRole("button", { name: "Remove connection" });
  await expect(go).toBeDisabled();
  await dialog.getByRole("textbox", { name: "Type gh-acme to confirm" }).fill("gh-acme");
  await expect(go).toBeEnabled();
  await dialog.getByRole("button", { name: "Cancel" }).click();

  // A connection the org does not have says so.
  await page.goto("/orgs/acme/settings/connections/nope");
  await expect(page.locator("section.page")).toContainText("nope is not a connection of acme");
  expect(errors).toEqual([]);
});

// Manage repositories opens the org page narrowed to the connection, where
// its repositories are enabled; a Forgejo repository's webhook is registered
// again from its Settings tab.
test("a connection's repositories are managed on the org page, and a Forgejo webhook on the repository", async ({
  page,
}) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/connections/forgejo-7f3a91c2");
  await page.getByRole("link", { name: "Manage repositories" }).click();
  await expect(page).toHaveURL(/\/orgs\/acme\?connection=forgejo-7f3a91c2$/);
  const rows = page.locator(".org-repo-row");
  await expect(rows).toHaveCount(3);
  await expect(rows).toContainText(["infra", "runbooks", "terraform-modules"]);

  const tf = rows.filter({ hasText: "terraform-modules" });
  await tf.getByRole("button", { name: "Enable" }).click();
  await expect(tf).toContainText("Enabled");
  await page.getByRole("button", { name: "Show all" }).click();
  await expect(page).toHaveURL(/\/orgs\/acme$/);
  await expect(page.getByText("1–25 of 33")).toBeVisible();

  // In the page, not a reload: the mock keeps the enable only until one.
  await page.getByRole("textbox", { name: "Filter repositories by name" }).fill("terraform");
  await page.getByRole("link", { name: "terraform-modules", exact: true }).click();
  await page.locator(".tabs").getByRole("button", { name: "Settings" }).click();
  await expect(page).toHaveURL(/\/acme\/terraform-modules\?tab=settings$/);
  const repository = page.locator(".panel", {
    has: page.locator(".panel-h", { hasText: "Repository" }),
  });
  await expect(repository.getByRole("link", { name: "forgejo-7f3a91c2" })).toBeVisible();
  await repository.getByRole("button", { name: "Register webhook" }).click();
  await expect(repository).toContainText("Webhook registered.");

  // GitHub delivers every repository's events to the App: no webhook here.
  await page.goto("/acme/scarab?tab=settings");
  await expect(page.getByRole("button", { name: "Disable repository" })).toBeVisible();
  await expect(page.getByRole("button", { name: "Register webhook" })).toHaveCount(0);
  expect(errors).toEqual([]);
});

test("a global admin makes a new org from the org dropdown and lands on its connections", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/members");
  const pick = page.getByRole("combobox", { name: "Organization" });
  await pick.click();
  await expect(listOptions(page).last()).toHaveText("New organization… (2 waiting)");
  await listOptions(page).last().click();
  await expect(page).toHaveURL(/\/orgs\/_new$/);
  await expect(page.getByRole("heading", { level: 1, name: "New organization", exact: true })).toBeVisible();
  // The org settings frame, with New organization… picked and no sections.
  await expect(pick).toHaveText("New organization… (2 waiting)");
  const nav = page.getByRole("navigation", { name: "Settings" });
  await expect(nav.getByText("Organization settings", { exact: true })).toBeVisible();
  await expect(nav.getByRole("link")).toHaveCount(0);
  // The page asks which forge. GitHub lists the install steps with the App's
  // install page; the org comes from the installation, so there is no form.
  await page.getByRole("radio", { name: /GitHub/ }).check();
  await expect(page.getByRole("link", { name: "Install on GitHub →" })).toHaveAttribute(
    "href",
    "https://github.com/apps/scarab-ci/installations/new",
  );
  await expect(page.getByText(/creates the organization in Scarab/)).toBeVisible();
  await expect(page.locator("#conn-org")).toHaveCount(0);
  // Nothing installed yet: checking says so and stays on the page.
  await page.getByRole("button", { name: "Check for the organization" }).click();
  await expect(page.getByText(/No new organization yet/)).toBeVisible();
  await expect(page).toHaveURL(/\/orgs\/_new$/);
  await page.getByRole("radio", { name: /Forgejo or Codeberg/ }).check();
  const add = page.getByRole("button", { name: "Add connection" });
  await expect(add).toBeDisabled();
  await page.locator("#conn-org").fill("initech");
  await page.locator("#conn-url").fill("https://git.initech.dev");
  await page.locator("#conn-token").fill("x".repeat(24));
  await add.click();
  await expect(page).toHaveURL(/\/orgs\/initech\/settings\/connections$/);
  // The page renders initech's connections, not the "You do not administer"
  // panel: the new org reached `admin_orgs` on the next `/v1/me`.
  const page_ = page.locator("section.page");
  await expect(page_.getByText("forgejo-5be0d4a1", { exact: true })).toBeVisible();
  await expect(page_.getByRole("link", { name: "Forgejo git.initech.dev" })).toBeVisible();
  await expect(page_.getByText(/You do not administer/)).toHaveCount(0);
  expect(errors).toEqual([]);
});

test("a global admin with no org lands on New organization, and the old server page sends them there", async ({ page }) => {
  const errors = collectErrors(page);
  // `?admin_orgs=,` makes the mock caller a global admin of no org.
  await page.goto("/settings?admin_orgs=,");
  await expect(page).toHaveURL(/\/orgs\/_new(\?|$)/);
  await expect(page.getByRole("heading", { level: 1, name: "New organization", exact: true })).toBeVisible();
  const pick = page.getByRole("combobox", { name: "Organization" });
  await pick.click();
  await expect(listOptions(page)).toHaveText(["New organization… (2 waiting)"]);
  await page.keyboard.press("Escape");
  await page.locator("button.avatar").click();
  await expect(
    page.getByRole("menu").getByRole("menuitem", { name: "Organization settings" }),
  ).toHaveAttribute("href", "/orgs/_new");

  await page.goto("/settings/server/connect-forge");
  await expect(page).toHaveURL(/\/orgs\/_new$/);
  await page.goto("/settings/server");
  await expect(page).toHaveURL(/\/orgs\/_new$/);
  expect(errors).toEqual([]);
});

test("the org dropdown and the palette count the connections waiting for an org", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/members");
  const pick = page.getByRole("combobox", { name: "Organization" });
  await pick.click();
  await expect(listOptions(page).last()).toHaveText("New organization… (2 waiting)");
  await page.keyboard.press("Escape");
  await page.keyboard.press("Control+k");
  const palette = page.getByRole("dialog", { name: "Command palette" });
  await palette.getByRole("textbox").fill("new organization");
  await expect(palette.getByText("New organization (2 waiting)", { exact: true })).toBeVisible();
  await page.keyboard.press("Escape");
  expect(errors).toEqual([]);
});

test("New organization lists the connections waiting for an org, and a global admin gives each one", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/_new");
  const page_ = page.locator("section.page");
  const waiting = page_.locator(".panel", { hasText: "Waiting for an organization" });
  // Above the new-org form.
  const form = page_.locator(".panel", { hasText: "First forge connection" });
  expect((await waiting.boundingBox())!.y).toBeLessThan((await form.boundingBox())!.y);
  await expect(
    waiting.getByText(
      "Scarab could not prove these accounts own organizations of the same names, so they serve none until you choose.",
    ),
  ).toBeVisible();
  const acmeRow = waiting.locator("li.conn", { hasText: "github-install-90211" });
  const otherRow = waiting.locator("li.conn", { hasText: "github-install-90377" });
  await expect(acmeRow.getByText("GitHub · github.com")).toBeVisible();
  await expect(acmeRow.getByText("90211", { exact: true })).toBeVisible();
  // Each names its account, so two waiting connections tell apart.
  await expect(acmeRow.getByText("acme (id 1029384)", { exact: true })).toBeVisible();
  await expect(otherRow.getByText("umbrella (id 5530911)", { exact: true })).toBeVisible();
  await expect(acmeRow.getByText("resolves")).toBeVisible();
  await expect(acmeRow.getByText(/none recorded yet/)).toBeVisible();
  await expect(acmeRow.getByRole("button", { name: "Remove", exact: true })).toBeVisible();
  // It binds nothing on a re-sync, so it offers none.
  await expect(acmeRow.getByRole("button", { name: /Re-sync/ })).toHaveCount(0);

  // acme is also served by a Forgejo connection, so the server refuses to
  // assign a GitHub connection to it, and the page shows its reason as is.
  await acmeRow.getByRole("button", { name: "Assign to an organization" }).click();
  await expect(acmeRow.getByRole("combobox", { name: "Organization to assign" })).toHaveText("acme");
  await acmeRow.getByRole("button", { name: "Assign", exact: true }).click();
  await expect(
    acmeRow.getByText(
      "connection `github-install-90211` cannot serve org `acme`: org `acme` has connection `forgejo-7f3a91c2` to https://git.acme.dev, another forge or host than https://api.github.com; an account of the same name there is not known to be the same account",
    ),
  ).toBeVisible();
  await acmeRow.getByRole("button", { name: "Cancel" }).click();

  // A new org from the other one, named from its account's login to start;
  // an existing org's name is refused here.
  await otherRow.getByRole("button", { name: "Create a new organization from it" }).click();
  const name = otherRow.getByRole("textbox", { name: "New organization name" });
  const create = otherRow.getByRole("button", { name: "Create organization" });
  await expect(name).toHaveValue("umbrella");
  await name.fill("acme");
  await expect(otherRow.getByText("acme is already an organization. Use Assign to an organization.")).toBeVisible();
  await expect(create).toBeDisabled();
  await name.fill("a/b");
  await expect(create).toBeDisabled();
  await name.fill("umbrella");
  await create.click();
  await expect(page).toHaveURL(/\/orgs\/umbrella\/settings\/connections$/);
  await expect(page_.getByText("github-install-90377", { exact: true })).toBeVisible();
  const pick = page.getByRole("combobox", { name: "Organization" });
  await pick.click();
  await expect(listOptions(page).last()).toHaveText("New organization… (1 waiting)");
  await page.keyboard.press("Escape");

  // The other one joins umbrella, which a GitHub connection now serves.
  await choose(page, pick, "New organization… (1 waiting)");
  await expect(page).toHaveURL(/\/orgs\/_new$/);
  await expect(
    waiting.getByText("Scarab could not prove this account owns an organization of the same name, so it serves none until you choose."),
  ).toBeVisible();
  await acmeRow.getByRole("button", { name: "Assign to an organization" }).click();
  await choose(page, acmeRow.getByRole("combobox", { name: "Organization to assign" }), "umbrella");
  await acmeRow.getByRole("button", { name: "Assign", exact: true }).click();
  await expect(page).toHaveURL(/\/orgs\/umbrella\/settings\/connections$/);
  await expect(page_.getByText("github-install-90211", { exact: true })).toBeVisible();
  await pick.click();
  await expect(listOptions(page).last()).toHaveText("New organization…");
  await page.keyboard.press("Escape");

  // None wait, so the panel is gone.
  await choose(page, pick, "New organization…");
  await expect(page).toHaveURL(/\/orgs\/_new$/);
  await expect(page_.locator(".panel", { hasText: "First forge connection" })).toBeVisible();
  await expect(waiting).toHaveCount(0);
  expect(errors).toEqual([]);
});

test("org secrets: the key list with the Org default and a line per Environment, scoped writes and clears", async ({
  page,
}) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/secrets");
  const panel = page.locator(".panel", { hasText: "Org secrets · acme" });
  const rows = panel.locator("ul.skey-list > li.skey");
  await expect(rows).toHaveCount(3);
  await expect(panel.locator(".panel-h .tok-count")).toHaveText("3");
  // Full width: the list spans the panel body, not a capped column.
  const listBox = (await panel.locator("ul.skey-list").boundingBox())!;
  const bodyBox = (await panel.locator(".secrets-body").boundingBox())!;
  expect(listBox.width).toBeGreaterThan(bodyBox.width - 60);

  // A key the org sets for two Environments, which one repository overrides.
  const role = panel.getByRole("button", { name: /AWS_DEPLOY_ROLE/ });
  await expect(role).toContainText(
    "unset by default · set in production and qa · scarab sets its own for production",
  );
  await role.click();
  const roleItem = rows.filter({ hasText: "AWS_DEPLOY_ROLE" });
  await expect(roleItem.locator(".skey-line").first()).toContainText("Org default");
  await expect(roleItem.locator(".skey-line", { hasText: "production" })).toContainText(
    "set here · scarab sets its own",
  );
  // No "unset on purpose" at org level: the markers belong to a repository.
  await expect(roleItem.getByRole("button", { name: /unset on purpose/ })).toHaveCount(0);

  // New secret, scoped to one Environment.
  await panel.getByRole("button", { name: "New secret" }).click();
  let dialog = page.getByRole("dialog");
  await expect(dialog.getByRole("heading", { name: "New secret" })).toBeVisible();
  await dialog.getByRole("textbox", { name: "Name" }).fill("NPM_TOKEN");
  await dialog.getByLabel("Value").fill("npm_x");
  await choose(page, dialog.getByLabel("Scope"), "production");
  await dialog.getByRole("button", { name: "Save" }).click();
  await expect(panel.getByRole("button", { name: /NPM_TOKEN/ })).toContainText(
    "unset by default · set in production",
  );

  // Edit one line: the Org default of GHCR_TOKEN.
  await panel.getByRole("button", { name: /GHCR_TOKEN/ }).click();
  await panel.getByRole("button", { name: "Edit GHCR_TOKEN in the Org default" }).click();
  dialog = page.getByRole("dialog");
  await expect(dialog).toContainText("GHCR_TOKEN · Org default");
  await expect(dialog.getByRole("button", { name: "Replace" })).toBeDisabled();
  await dialog.getByRole("button", { name: "Cancel" }).click();

  // Clearing the only scope that holds SENTRY_DSN takes the key off the list.
  await panel.getByRole("button", { name: /SENTRY_DSN/ }).click();
  await panel.getByRole("button", { name: "Clear SENTRY_DSN in the Org default" }).click();
  dialog = page.getByRole("dialog");
  await dialog.getByRole("button", { name: "Clear here" }).click();
  await expect(panel.getByRole("button", { name: /SENTRY_DSN/ })).toHaveCount(0);

  // One note, inside the panel; one New secret button.
  await expect(panel.getByText(/never displayed: you can overwrite a value but not read it back\./)).toHaveCount(1);
  await expect(page.locator("section.page").getByRole("button", { name: "New secret" })).toHaveCount(1);
  expect(errors).toEqual([]);
});

test("Check a leaked value: on the org list only, matches with who gets them, no match, and an empty box on reopen", async ({
  page,
}) => {
  const errors = collectErrors(page);
  // Not on a repository's Settings › Secrets.
  await page.goto("/acme/scarab?tab=settings&section=secrets");
  await expect(page.getByRole("button", { name: "New secret" }).first()).toBeVisible();
  await expect(page.getByRole("button", { name: "Check a leaked value" })).toHaveCount(0);

  await page.goto("/orgs/acme/settings/secrets");
  const panel = page.locator(".panel", { hasText: "Org secrets · acme" });
  await panel.getByRole("button", { name: "Check a leaked value" }).click();
  let dialog = page.getByRole("dialog");
  await expect(dialog.getByRole("heading", { name: "Check a leaked value" })).toBeVisible();
  const box = dialog.getByLabel("Text to check");
  await expect(dialog.getByRole("button", { name: "Check", exact: true })).toBeDisabled();
  const env = [
    "GHCR=ghcr_mock_7Hq2Lw9xPzR4tYv8NbK3",
    "ROLE=arn:aws:iam::123456789012:role/mock-deploy",
    "FORGE=forgejo_mock_token_4c1d9e3f0b4a2d6c",
  ].join("\n");
  await box.fill(env);
  await expect(dialog.getByText(`${env.length} / 4096 B`)).toBeVisible();
  await dialog.getByRole("button", { name: "Check", exact: true }).click();

  await expect(dialog.getByText("3 current values match")).toBeVisible();
  const rows = dialog.locator("li.smatch");
  await expect(rows).toHaveCount(3);
  await expect(rows.filter({ hasText: "GHCR_TOKEN" })).toContainText("org default");
  const role = rows.filter({ hasText: "AWS_DEPLOY_ROLE" });
  await expect(role).toContainText("production (org)");
  await expect(role.locator(".smatch-use.warn")).toContainText("No Run gets this value today");
  await expect(role).toContainText("It still works where it was issued.");
  await expect(rows.filter({ hasText: "forge connection" })).toContainText("https://git.acme.dev");

  // Check another: an empty box, and a paste that holds no stored value.
  await dialog.getByRole("button", { name: "Check another" }).click();
  await expect(box).toHaveValue("");
  await box.fill("nothing we store");
  await dialog.getByRole("button", { name: "Check", exact: true }).click();
  await expect(dialog.getByText("No current value matches")).toBeVisible();
  await expect(dialog).toContainText("does not keep old values");
  await dialog.getByRole("button", { name: "Check another" }).click();

  // The limit: 20 checks an hour, with the time of the next.
  await box.fill("MOCK_RATE_LIMIT");
  await dialog.getByRole("button", { name: "Check", exact: true }).click();
  await expect(dialog.getByRole("alert")).toContainText("The next check is allowed");

  // A match's "open" closes the dialog and opens its key in the list.
  await box.fill(env);
  await dialog.getByRole("button", { name: "Check", exact: true }).click();
  // Each key the list shows has an "open"; the forge connection has none.
  await expect(dialog.getByRole("button", { name: /^Open / })).toHaveCount(2);
  await dialog.getByRole("button", { name: "Open AWS_DEPLOY_ROLE, production (org)" }).click();
  await expect(page.getByRole("dialog")).toHaveCount(0);
  await expect(panel.locator('li.skey[data-key="AWS_DEPLOY_ROLE"] > .skey-h')).toHaveAttribute(
    "aria-expanded",
    "true",
  );

  // Reopened, the box is empty: the paste went with the dialog.
  await panel.getByRole("button", { name: "Check a leaked value" }).click();
  dialog = page.getByRole("dialog");
  await expect(dialog.getByLabel("Text to check")).toHaveValue("");
  await dialog.getByRole("button", { name: "Cancel" }).click();
  expect(errors).toEqual([]);
});

test("an Owner sets the leak-check limits to 0 and the check says it is off", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/security");
  const section = page.locator(".panel", { hasText: "Leak checks" });
  await expect(section).toContainText("20 checks per person per hour · 40 per day");

  // Out of bounds is caught before saving; 0 turns the check off.
  await section.getByRole("button", { name: "Edit limits" }).click();
  let dialog = page.getByRole("dialog");
  const hour = dialog.getByLabel("Checks per hour");
  await hour.fill("101");
  await expect(dialog.getByText("Checks per hour must be a whole number from 0 to 100.")).toBeVisible();
  await expect(dialog.getByRole("button", { name: "Save" })).toBeDisabled();
  await hour.fill("0");
  await dialog.getByRole("button", { name: "Save" }).click();
  await expect(page.getByRole("dialog")).toHaveCount(0);
  await expect(section).toContainText("Turned off");

  // The mock keeps the limits for the life of the page: move with the
  // settings nav, not a reload.
  const nav = page.getByRole("navigation", { name: "Settings" });
  await nav.getByRole("link", { name: "Secrets", exact: true }).click();
  await page.getByRole("button", { name: "Check a leaked value" }).click();
  dialog = page.getByRole("dialog");
  await expect(dialog).toContainText(
    "Leak checks are turned off for acme. An org Owner can turn them on in Settings › Security.",
  );
  await expect(dialog.getByLabel("Text to check")).toHaveCount(0);
  await dialog.locator(".dlg-f").getByRole("button", { name: "Close" }).click();

  // Restore.
  await nav.getByRole("link", { name: "Security", exact: true }).click();
  await section.getByRole("button", { name: "Edit limits" }).click();
  dialog = page.getByRole("dialog");
  await dialog.getByLabel("Checks per hour").fill("20");
  await dialog.getByRole("button", { name: "Save" }).click();
  await expect(section).toContainText("20 checks per person per hour · 40 per day");
  expect(errors).toEqual([]);
});

test("a token minted under Account settings shows in the org's list", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/settings/tokens");
  await expect(page.getByRole("heading", { level: 1, name: "API tokens", exact: true })).toBeVisible();
  const page_ = page.locator("section.page");
  const mine = page_.getByRole("table", { name: "Your API tokens" });
  await expect(mine.getByText("release-bot", { exact: true })).toBeVisible();
  // Your own list has no owner column; each row carries its state tags.
  await expect(mine.getByRole("columnheader", { name: "Owner" })).toHaveCount(0);
  await expect(mine.getByRole("row", { name: /status poller/ })).toContainText("expires soon");
  await expect(mine.getByRole("row", { name: /amy's laptop/ })).toContainText("revoked");
  await expect(mine.getByRole("row", { name: /amy's laptop/ }).getByRole("button", { name: "Revoke" })).toHaveCount(0);

  // New token sits in the panel header.
  await page_.locator(".panel-h").getByRole("button", { name: "New token" }).click();
  await page.getByRole("textbox", { name: "name" }).fill("e2e laptop");
  await page.getByRole("button", { name: "Mint token" }).click();
  await expect(page.getByText(/^scarab_pat_/)).toBeVisible();
  await page.getByRole("button", { name: "I've copied it" }).click();
  await expect(page_.getByText("e2e laptop", { exact: true })).toBeVisible();
  await expect(mine.getByRole("row", { name: /e2e laptop/ })).toContainText("never used");

  // The org's list: the new token with its owner, and no mint button there.
  // Organization settings is its own page, reached from the user menu.
  await page.locator("button.avatar").click();
  await page.getByRole("menu").getByRole("menuitem", { name: "Organization settings" }).click();
  const nav = page.getByRole("navigation", { name: "Settings" });
  await nav.getByRole("link", { name: "API tokens", exact: true }).click();
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/tokens$/);
  const row = page_.getByRole("row", { name: /e2e laptop/ });
  await expect(row).toBeVisible();
  await expect(row.getByText("a.kim", { exact: true })).toBeVisible();
  await expect(row).toContainText("active");
  await expect(row).toContainText("up to viewer");
  await expect(page_.getByRole("button", { name: "New token" })).toHaveCount(0);

  // By last use the project token is second; by calls the status poller,
  // which is used less recently but more often, takes its place.
  const second = page_.getByRole("row").nth(2);
  await expect(second).toContainText("orders-api deploy gate");
  await page_.getByRole("button", { name: "Calls", exact: true }).click();
  await expect(second).toContainText("status poller");
  await expect(page_.getByRole("row").nth(3)).toContainText("orders-api deploy gate");

  // Revoking asks for the token's name typed exactly.
  await row.getByRole("button", { name: "Revoke", exact: true }).click();
  const dialog = page.getByRole("dialog");
  const go = dialog.getByRole("button", { name: "Revoke token" });
  await expect(go).toBeDisabled();
  await dialog.getByRole("textbox", { name: "Type e2e laptop to confirm" }).fill("e2e laptop");
  await expect(go).toBeEnabled();
  expect(errors).toEqual([]);
});

/** Elements of the page body that reach past the right edge of the window
 *  without a sideways-scrolling box around them to hold them. */
function sticksOut(page: Page) {
  return page.locator("section.page").evaluate((root) => {
    const w = window.innerWidth;
    const out: string[] = [];
    for (const el of Array.from(root.querySelectorAll("*"))) {
      const r = el.getBoundingClientRect();
      if (r.width === 0 || r.right <= w + 1) continue;
      let p = el.parentElement;
      let held = false;
      while (p && p !== root) {
        if (["auto", "scroll", "hidden"].includes(getComputedStyle(p).overflowX)) {
          held = true;
          break;
        }
        p = p.parentElement;
      }
      if (!held) out.push(`${el.tagName.toLowerCase()}.${(el as HTMLElement).className}`);
    }
    return out;
  });
}

/** Whatever lies outside the window on either side, top bar included, and is
 *  not inside a box that scrolls sideways on its own. Decoration
 *  (`aria-hidden`) is left out. */
function outsideTheWindow(page: Page) {
  return page.evaluate(() => {
    const w = window.innerWidth;
    const out: string[] = [];
    for (const el of Array.from(document.body.querySelectorAll("*"))) {
      const r = el.getBoundingClientRect();
      if (r.width === 0 || (r.right <= w + 1 && r.left >= -1)) continue;
      if (el.closest('[aria-hidden="true"]')) continue;
      let p = el.parentElement;
      let held = false;
      while (p) {
        if (["auto", "scroll"].includes(getComputedStyle(p).overflowX)) {
          held = true;
          break;
        }
        p = p.parentElement;
      }
      if (!held) out.push(`${el.tagName.toLowerCase()}.${(el as HTMLElement).className}`);
    }
    return out;
  });
}

test("on a phone the Access and Members tables scroll inside their box, not the page", async ({ page }) => {
  await page.setViewportSize({ width: 375, height: 800 });
  await page.goto("/acme/scarab?tab=settings&section=access");
  await expect(page.getByRole("table", { name: "Access to scarab" })).toBeVisible();
  expect(await sticksOut(page)).toEqual([]);
  await page.goto("/orgs/acme/settings/members");
  await expect(page.getByRole("table", { name: "Members" })).toBeVisible();
  expect(await sticksOut(page)).toEqual([]);
});

test("on a phone no page scrolls sideways, and the top bar keeps every link", async ({ page }) => {
  await page.setViewportSize({ width: 375, height: 800 });
  const pages: [string, string][] = [
    ["/", "Dashboard"],
    ["/orgs/acme", "acme"],
    ["/acme/orders-api", "orders-api"],
    ["/acme/orders-api?tab=settings", "orders-api"],
    ["/acme/orders-api?tab=settings&section=access", "orders-api"],
    ["/acme/orders-api?tab=settings&section=secrets", "orders-api"],
    ["/acme/orders-api?tab=settings&section=cloud-identities", "orders-api"],
    ["/acme/orders-api?tab=settings&section=policies", "orders-api"],
    ["/acme/scarab?tab=schedules", "scarab"],
    ["/acme/orders-api/runs/0190f8a2000071fb8c00a0760421aaaa", "Bump chart to 1.8.2"],
    ["/orgs/acme/settings/libraries", "Libraries"],
    ["/orgs/acme/settings/plugins", "Plugins"],
    ["/orgs/acme/settings/plugins/4f2a1c9e7b/manage", "argocd"],
    ["/orgs/acme/settings/connections", "Connections"],
    ["/orgs/acme/settings/security", "Security"],
    ["/settings/security", "Security"],
  ];
  for (const [url, heading] of pages) {
    await page.goto(url);
    await expect(page.getByRole("heading", { level: 1 }).first()).toContainText(heading);
    const top = page.getByRole("navigation").first();
    for (const name of ["Search", "Docs", "API"]) {
      await expect(top.getByRole(name === "Search" ? "button" : "link", { name, exact: true })).toBeInViewport();
    }
    const width = await page.evaluate(() => [document.documentElement.scrollWidth, window.innerWidth]);
    expect(width[0], url).toBeLessThanOrEqual(width[1]!);
    expect(await outsideTheWindow(page), url).toEqual([]);
  }
});

/** The menu of a repository's Settings tab. */
const repoMenu = (page: Page) => page.getByRole("navigation", { name: "Repository settings" });

test("a repository's Settings has a menu, and each section opens at its own address", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/acme/scarab");
  await expect(page.locator(".tabs.repo-tabs").getByRole("button")).toHaveText([
    "Runs",
    "Schedules",
    "Environments",
    "Settings",
  ]);
  await page.locator(".tabs.repo-tabs").getByRole("button", { name: "Settings" }).click();
  await expect(page).toHaveURL(/\/acme\/scarab\?tab=settings$/);
  const menu = repoMenu(page);
  await expect(menu.getByRole("link")).toHaveText(["General", "Access", "Secrets", "Cloud identities", "Policies"]);
  await expect(menu.locator('[aria-current="page"]')).toHaveText("General");
  await expect(page.getByRole("button", { name: "Disable repository" })).toBeVisible();

  const access = page.getByRole("table", { name: "Access to scarab" });
  const newSecret = page.getByRole("button", { name: "New secret" });
  const newIdentity = page.getByRole("button", { name: "New cloud identity" });
  const policies = page.locator("#library-policies");
  for (const [label, section, content] of [
    ["Access", "access", access],
    ["Secrets", "secrets", newSecret],
    ["Cloud identities", "cloud-identities", newIdentity],
    ["Policies", "policies", policies],
  ] as const) {
    await menu.getByRole("link", { name: label, exact: true }).click();
    await expect(page).toHaveURL(new RegExp(`/acme/scarab\\?tab=settings&section=${section}$`));
    await expect(content).toBeVisible();
    await expect(menu.locator('[aria-current="page"]')).toHaveText(label);
    // One section at a time.
    for (const other of [access, newSecret, newIdentity, policies]) {
      if (other !== content) await expect(other).toHaveCount(0);
    }
    // The same address, opened.
    await page.reload();
    await expect(content).toBeVisible();
  }

  // Each section is a step in the history.
  await menu.getByRole("link", { name: "General", exact: true }).click();
  await menu.getByRole("link", { name: "Access", exact: true }).click();
  await expect(access).toBeVisible();
  await page.goBack();
  await expect(page).toHaveURL(/\/acme\/scarab\?tab=settings$/);
  await expect(page.getByRole("button", { name: "Disable repository" })).toBeVisible();
  await expect(access).toHaveCount(0);
  expect(errors).toEqual([]);
});

// Kills: a link sent before the menu existed that opens another section, and
// its anchor kept, so Settings opens at Policies for the rest of the visit.
test("the old addresses of a repository's settings open the section they named", async ({ page }) => {
  const errors = collectErrors(page);
  const here = repoMenu(page).locator('[aria-current="page"]');
  await page.goto("/acme/scarab?tab=secrets&secret_env=production");
  await expect(here).toHaveText("Secrets");
  await expect(page.locator(".skey-bar").getByRole("combobox")).toContainText("production");
  await page.goto("/acme/scarab/secrets");
  await expect(here).toHaveText("Secrets");
  for (const [anchor, panel] of [
    ["library-policies", "#library-policies"],
    ["project-lists", "#library-policies"],
    ["plugin-policies", "#plugin-policies"],
  ] as const) {
    // From another page: from this one only the anchor would change.
    await page.goto("/");
    await page.goto(`/acme/scarab?tab=settings#${anchor}`);
    await expect(here).toHaveText("Policies");
    await expect(page.locator(panel)).toBeInViewport();
  }
  await page.locator(".tabs.repo-tabs").getByRole("button", { name: "Runs" }).click();
  await expect(page).toHaveURL(/\/acme\/scarab$/);
  await page.locator(".tabs.repo-tabs").getByRole("button", { name: "Settings" }).click();
  await expect(here).toHaveText("General");
  await page.goto("/acme/scarab?tab=settings&section=nope");
  await expect(here).toHaveText("General");
  expect(errors).toEqual([]);
});

test("on a narrow screen a repository's Settings menu is a dropdown", async ({ page }) => {
  await page.setViewportSize({ width: 600, height: 900 });
  await page.goto("/acme/scarab?tab=settings");
  const section = page.getByRole("combobox", { name: "Repository settings section" });
  await expect(section).toHaveText("General");
  await expect(repoMenu(page).getByRole("link", { name: "Access" })).toBeHidden();
  await choose(page, section, "Access");
  await expect(page).toHaveURL(/\/acme\/scarab\?tab=settings&section=access$/);
  await expect(section).toHaveText("Access");
  await expect(page.getByRole("table", { name: "Access to scarab" })).toBeVisible();
});

// Each section names what an admin would find there first, so a section that
// never opened does not pass for one that hides it.
test("a repository's Access, Secrets and Cloud identities say who can see them", async ({ page }) => {
  const errors = collectErrors(page);
  const view = page.locator("section.page");
  await page.goto("/acme/scarab?tab=settings&section=access&admin_orgs=globex");
  await expect(view.getByText("Only an admin of acme can see and change who has access to scarab.")).toBeVisible();
  await expect(view.getByRole("button", { name: "Re-sync collaborators" })).toHaveCount(0);
  await expect(view.getByRole("button", { name: "Grant access" })).toHaveCount(0);

  await repoMenu(page).getByRole("link", { name: "Secrets", exact: true }).click();
  await expect(view.getByText("Only an admin of this repository can see and change its secrets.")).toBeVisible();
  await expect(view.getByRole("button", { name: "New secret" })).toHaveCount(0);
  await expect(view.getByText(/Could not load/)).toHaveCount(0);

  await repoMenu(page).getByRole("link", { name: "Cloud identities", exact: true }).click();
  await expect(
    view.getByText("Only an admin of this repository can see and change its cloud identities."),
  ).toBeVisible();
  await expect(view.getByRole("button", { name: "New cloud identity" })).toHaveCount(0);
  await expect(view.getByText(/Could not load/)).toHaveCount(0);

  await repoMenu(page).getByRole("link", { name: "General", exact: true }).click();
  await expect(view.locator(".panel-h", { hasText: "Repository" })).toBeVisible();
  await expect(view.getByRole("link", { name: /^https:\/\/github\.com\/acme\/scarab/ })).toBeVisible();
  await expect(view.getByRole("button", { name: "Disable repository" })).toHaveCount(0);
  expect(errors).toEqual([]);
});

// The Settings tab's Disable is the org page's: the same typed-name
// confirmation and unbind, then the repository has no page, so it lands on
// the org page with the repository not enabled.
test("an admin disables an unreachable repository from its Settings tab", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/acme/messaging?tab=settings");
  const repository = page.locator(".panel", {
    has: page.locator(".panel-h", { hasText: "Repository" }),
  });
  await expect(repository.locator(".repo-disable")).toContainText(
    "The GitHub App no longer covers this repository",
  );
  await repository.getByRole("button", { name: "Disable repository" }).click();

  const dialog = page.getByRole("dialog");
  await expect(dialog.getByRole("heading", { name: "Disable acme/messaging?" })).toBeVisible();
  await expect(dialog).toContainText("Its settings stay");
  const go = dialog.getByRole("button", { name: "Disable repository" });
  await expect(go).toBeDisabled();
  await dialog.getByRole("textbox").fill("acme/messaging");
  await go.click();

  await expect(page).toHaveURL(/\/orgs\/acme$/);
  await page.getByRole("textbox", { name: "Filter repositories by name" }).fill("messaging");
  const row = page.locator(".org-repo-row", { hasText: "messaging" });
  await expect(row).toContainText("Not enabled");
  await expect(row.getByRole("button", { name: "Enable" })).toBeVisible();
  expect(errors).toEqual([]);
});

// A repository's `on: cron:` schedules have a tab of their own, not a panel
// above the runs; a schedule's Runs link opens the Runs tab on the scheduled
// runs of its pipeline.
test("the Schedules tab lists the schedules and links to their scheduled runs", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/acme/scarab");
  const view = page.locator("section.page");
  await expect(view.locator(".runrow").first()).toBeVisible();
  await expect(view.locator(".panel-h", { hasText: "Schedules" })).toHaveCount(0);

  await view.locator(".tabs").getByRole("button", { name: "Schedules" }).click();
  await expect(page).toHaveURL(/\/acme\/scarab\?tab=schedules$/);
  const rows = view.getByRole("table", { name: "Schedules" }).locator("tbody tr");
  await expect(rows).toHaveCount(3);
  const nightly = rows.filter({ hasText: "nightly" });
  await expect(nightly.getByRole("cell").nth(1)).toHaveText("0 2 * * * UTC");
  await expect(nightly.getByRole("cell").nth(3).getByRole("link")).toHaveAttribute(
    "href",
    "/acme/scarab/runs/0190f8a2000071fb8c0011223344aabb",
  );
  await expect(nightly.getByRole("cell").nth(4)).toHaveText("ran");
  await expect(rows.filter({ hasText: "audit" }).getByRole("cell").nth(4)).toHaveText("missed");
  await expect(rows.filter({ hasText: "docs" }).getByRole("cell").nth(3)).toHaveText("not fired yet");

  await nightly.getByRole("link", { name: "Runs" }).click();
  await expect(page).toHaveURL(/\/acme\/scarab\?scheduled=1&pipeline=nightly$/);
  await expect(view.locator(".tabs .tab.on")).toHaveText("Runs");
  const chips = view.locator(".rl-chips");
  await expect(chips.locator(".rl-chip")).toHaveText(["pipelinenightly", "scheduled only"]);
  const runs = view.locator(".runrow");
  await expect(runs).toHaveCount(2);
  for (const run of await runs.all()) {
    await expect(run.locator(".rr-l1")).toContainText("nightly");
    await expect(run.locator(".rr-l2")).toContainText("0 2 * * *");
  }

  // Without the pipeline, the filter keeps only scheduled runs too.
  await chips.getByRole("button", { name: "Remove the pipeline filter" }).click();
  await expect(page).toHaveURL(/\/acme\/scarab\?scheduled=1$/);
  await expect(runs).toHaveCount(2);
  await chips.getByRole("button", { name: "Clear all" }).click();
  await expect(chips).toHaveCount(0);
  await view.getByRole("button", { name: "Filter" }).click();
  await view.getByRole("switch", { name: "Scheduled only" }).click();
  await expect(runs).toHaveCount(2);
  await page.keyboard.press("Escape");
  await expect(view.getByRole("dialog", { name: "Filter the Runs" })).toHaveCount(0);
  expect(errors).toEqual([]);
});

// Regression: on a page served over plain http, which has no clipboard, a
// Copy button said "copied" with nothing copied.
test("without a clipboard, Copy says so and shows the text", async ({ page }) => {
  await page.addInitScript(() => Object.defineProperty(navigator, "clipboard", { value: undefined }));
  await page.goto("/orgs/acme/settings/cloud-identities");
  const id = page.getByRole("button", { name: /^Copy the id of/ }).first();
  await id.click();
  await expect(id).toHaveText("could not copy");
  const jwks = page.getByRole("button", { name: "Copy JWKS" });
  await jwks.click();
  await expect(page.locator(".copy-text")).toContainText('"keys"');
  await expect(page.getByText("copied", { exact: true })).toHaveCount(0);
});

test("the certificate form loads the plugins again after a failure", async ({ page }) => {
  // The mock replaces window.fetch when the app boots: wrap what it installs.
  await page.addInitScript(() => {
    let inner = window.fetch;
    let failed = false;
    Object.defineProperty(window, "fetch", {
      configurable: true,
      get: () => (input: RequestInfo | URL, init?: RequestInit) => {
        const url = input instanceof Request ? input.url : String(input);
        if (!failed && url.includes("/cloud-identities/plugins")) {
          failed = true;
          return Promise.resolve(new Response("unavailable", { status: 503 }));
        }
        return inner(input, init);
      },
      set: (v: typeof fetch) => {
        inner = v;
      },
    });
  });
  await page.goto("/orgs/acme/settings/cloud-identities");
  await page.getByRole("button", { name: "New cloud identity" }).click();
  const dialog = page.getByRole("dialog");
  await choose(page, dialog.getByRole("combobox", { name: /^Form/ }), "certificate");
  await expect(dialog.getByRole("alert")).toContainText("Could not load the plugins");
  await dialog.getByRole("button", { name: "Retry" }).click();
  await expect(dialog.getByRole("alert")).toHaveCount(0);
  await expect(dialog.getByRole("combobox", { name: /^Plugin/ })).toBeVisible();
});

/** Fill a new token identity's form, all but its Environment. */
async function fillIdentity(dialog: Locator, name: string) {
  await dialog.getByRole("textbox", { name: "Name" }).fill(name);
  await dialog.getByRole("textbox", { name: "Audience" }).fill("vault.acme.internal");
}

// Kills: the Environment missing from the form of an org that has none, which
// left nobody to learn that an identity can be limited to one.
test("a new cloud identity asks for its Environment, and says so when the org has none", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/cloud-identities?environments=none");
  await page.getByRole("button", { name: "New cloud identity" }).click();
  const dialog = page.getByRole("dialog");
  await expect(dialog.getByRole("combobox", { name: "Environment" })).toHaveText("Any, or none");
  await expect(dialog.getByText("This org has no Environments.")).toBeVisible();
  await expect(dialog.getByRole("link", { name: "Environments" })).toHaveAttribute(
    "href",
    "/orgs/acme/settings/environments",
  );
  await fillIdentity(dialog, "vault-everywhere");
  await dialog.getByRole("button", { name: "Create", exact: true }).click();
  await expect(dialog).toHaveCount(0);
  await expect(page.getByRole("row").filter({ hasText: "vault-everywhere" })).toContainText("Any, or none");
  expect(errors).toEqual([]);
});

// Kills: a failed read taken for an org with no Environments, so an identity
// meant for one is created for every Run.
test("a new cloud identity waits for the Environments, and reads them again after a failure", async ({ page }) => {
  // The mock replaces window.fetch when the app boots: wrap what it installs.
  await page.addInitScript(() => {
    const w = window as unknown as { __environmentsDown: boolean };
    w.__environmentsDown = true;
    let inner = window.fetch;
    Object.defineProperty(window, "fetch", {
      configurable: true,
      get: () => (input: RequestInfo | URL, init?: RequestInit) => {
        const url = input instanceof Request ? input.url : String(input);
        if (w.__environmentsDown && url.endsWith("/v1/orgs/acme/environments")) {
          return Promise.resolve(new Response("unavailable", { status: 503 }));
        }
        return inner(input, init);
      },
      set: (v: typeof fetch) => {
        inner = v;
      },
    });
  });
  await page.goto("/orgs/acme/settings/cloud-identities");
  await page.getByRole("button", { name: "New cloud identity" }).click();
  const dialog = page.getByRole("dialog");
  await fillIdentity(dialog, "vault-qa");
  const create = dialog.getByRole("button", { name: "Create", exact: true });
  await expect(dialog.getByRole("alert")).toContainText("Could not load the Environments");
  await expect(dialog.getByText("This org has no Environments.")).toHaveCount(0);
  await expect(create).toBeDisabled();

  await page.evaluate(() => {
    (window as unknown as { __environmentsDown: boolean }).__environmentsDown = false;
  });
  await dialog.getByRole("button", { name: "Retry" }).click();
  await expect(dialog.getByRole("alert")).toHaveCount(0);
  await expect(create).toBeEnabled();
  await choose(page, dialog.getByRole("combobox", { name: "Environment" }), "qa");
  await create.click();
  await expect(dialog).toHaveCount(0);
  await expect(page.getByRole("row").filter({ hasText: "vault-qa" }).getByText("qa", { exact: true })).toBeVisible();
});

test("an Environment's page lists the cloud identities defined for it, and a new one is defined for it", async ({
  page,
}) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/environments/production/manage");
  const table = page.getByRole("table", { name: "Cloud identities" });
  const row = (name: string) => table.getByRole("row").filter({ hasText: name });
  // The org's own and a project's; the header is a row too.
  await expect(row("deploy-aws")).not.toContainText("only acme/");
  await expect(row("deploy-eks")).toContainText("only acme/scarab");
  await expect(table.getByRole("row")).toHaveCount(3);

  await page.getByRole("button", { name: "New cloud identity" }).click();
  const dialog = page.getByRole("dialog");
  await expect(dialog.getByRole("textbox", { name: "Environment" })).toHaveValue("production");
  await expect(dialog.getByRole("combobox", { name: "Environment" })).toHaveCount(0);
  await fillIdentity(dialog, "vault-production");
  await dialog.getByRole("button", { name: "Create", exact: true }).click();
  await expect(dialog).toHaveCount(0);
  await expect(row("vault-production")).toContainText("production");

  // The org's page has it too, in the page: the mock keeps it until a reload.
  const nav = page.getByRole("navigation", { name: "Settings" });
  await nav.getByRole("link", { name: "Cloud identities", exact: true }).click();
  const all = page.getByRole("table", { name: "Cloud identities of acme" });
  await expect(all.getByRole("row").filter({ hasText: "vault-production" })).toContainText("production");
  await expect(all.getByRole("columnheader", { name: "Environment" })).toBeVisible();

  // A project that may no longer deploy here keeps its identity, not used.
  await page.goto("/orgs/acme/settings/environments/staging/manage");
  await expect(row("orders-db")).toContainText("not used");
  await expect(row("orders-db")).toContainText("only acme/orders-api");
  expect(errors).toEqual([]);
});

test("a repository's Cloud identities are its own, in every Environment", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/acme/scarab?tab=settings&section=cloud-identities");
  const table = page.getByRole("table", { name: "Cloud identities" });
  await expect(table.getByRole("row").filter({ hasText: "vault-read" })).toContainText("Any, or none");
  await expect(table.getByRole("row").filter({ hasText: "deploy-eks" })).toContainText("production");
  await expect(table.getByRole("row")).toHaveCount(3);
  await expect(table).not.toContainText("only acme/scarab");
  expect(errors).toEqual([]);
});
