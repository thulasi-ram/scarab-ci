// Org Members and a repository's Access, in mock mode: who holds which role,
// the people who signed in with no role, granting from a row or from beside
// the page title, and a member's page addressed by id.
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

test("Members lists one row per person, each managed on its own page", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/members");
  const table = page.getByRole("table", { name: "Members" });
  await expect(table.getByRole("row").first().getByRole("columnheader")).toHaveText([
    "Person",
    "Org role",
    "Repositories",
    "Forge account",
    "",
  ]);
  const jordan = table.getByRole("row").filter({ hasText: "Jordan Lee" });
  await expect(jordan.getByRole("cell")).toHaveText([
    /^Jordan Lee\s*j\.lee$/,
    "Writer",
    "2 repositories",
    "default:j.lee",
    "Manage",
  ]);
  // Sam signed in with Okta only: no account on acme's forge.
  const sam = table.getByRole("row").filter({ hasText: "Sam Patel" });
  await expect(sam.getByRole("cell").nth(3)).toHaveText("not linked");
  // "No forge account" shows only the people with none, with a count.
  const noForge = page.getByRole("checkbox", { name: /^No forge account/ });
  await expect(noForge).toHaveAccessibleName(/1$/);
  await expect(noForge).not.toBeChecked();
  await noForge.check();
  await expect(table.getByRole("row")).toHaveCount(2);
  await expect(sam).toHaveCount(1);
  await noForge.uncheck();
  await expect(jordan).toHaveCount(1);
  // Repository roles only: listed, with no org role.
  const okafor = table.getByRole("row").filter({ hasText: "r.okafor" });
  await expect(okafor.getByRole("cell").nth(0)).toContainText("not signed in yet");
  await expect(okafor.getByRole("cell").nth(1)).toHaveText("no org role");
  // No role at all: listed because the forge lists her in acme's account.
  const dana = table.getByRole("row").filter({ hasText: "Dana Okoye" });
  await expect(dana).toHaveCount(1);
  // With when the forge last said she is a member.
  await expect(dana.getByRole("cell").nth(1)).toHaveText(/^no org role\s*last checked 3d ago$/);
  // No inline revoke or grant form: those are on the person's page and in
  // the Grant role dialog. Re-sync lives on the repository.
  const view = page.locator("section.page");
  await expect(view.getByRole("button", { name: /revoke/i })).toHaveCount(0);
  await expect(view.getByRole("textbox", { name: "Find a user" })).toHaveCount(0);
  await expect(view.getByRole("button", { name: /re-sync/i })).toHaveCount(0);

  await jordan.getByRole("link", { name: "Manage" }).click();
  // The URL carries the Principal's id, never the handle.
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/members\/p_[0-9a-f]{32}\/manage$/);
  await expect(page.getByRole("heading", { level: 1 })).toHaveText(/Members\s*Jordan Lee$/);
  const nav = page.getByRole("navigation", { name: "Settings" });
  await expect(nav.locator('[aria-current="page"]')).toHaveText("Members");

  // Repository roles are read-only links to each repository's Access.
  await expect(page.getByRole("link", { name: "scarab", exact: true })).toHaveAttribute(
    "href",
    "/acme/scarab?tab=settings&section=access",
  );
  await expect(page.getByText("granted in Scarab").first()).toBeVisible();
  await expect(page.getByText("The higher of an org role and a repository role applies.")).toHaveCount(1);

  // Change the org role: a grant replaces it.
  const role = page.getByRole("combobox", { name: "Org role" });
  await expect(role).toHaveText("Writer");
  await expect(page.getByRole("button", { name: "Change role" })).toBeDisabled();
  await choose(page, role, "Admin");
  await page.getByRole("button", { name: "Change role" }).click();
  await expect(page.getByText("Jordan Lee is Admin on all of acme.")).toBeVisible();

  // Revoke asks for the handle typed exactly; repository roles stay.
  await page.getByRole("button", { name: "Revoke" }).click();
  const dialog = page.getByRole("dialog");
  const go = dialog.getByRole("button", { name: "Revoke role" });
  await expect(go).toBeDisabled();
  await dialog.getByRole("textbox").fill("j.lee");
  await go.click();
  await expect(page.getByText("Jordan Lee no longer holds an org role in acme.")).toBeVisible();
  await expect(page.getByText("No org role", { exact: true })).toBeVisible();

  await page.getByRole("link", { name: "scarab", exact: true }).click();
  await expect(page).toHaveURL(/\/acme\/scarab\?tab=settings&section=access$/);
  await expect(page.locator(".panel-h", { hasText: "Access" })).toBeVisible();
  expect(errors).toEqual([]);
});

test("Members lists a signed-in person with no role, granted a role from their row", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/members");
  const table = page.getByRole("table", { name: "Members" });
  const dana = table.getByRole("row").filter({ hasText: "Dana Okoye" });
  await expect(dana.getByRole("cell")).toHaveText([
    /^Dana Okoye\s*d\.okoye$/,
    /^no org role\s*last checked 3d ago$/,
    "none",
    "default:d.okoye",
    /^Grant role\s*Manage$/,
  ]);
  await expect(dana.getByRole("cell").nth(0)).not.toContainText("not signed in yet");
  // A person with a role has no Grant role on their row.
  const jordan = table.getByRole("row").filter({ hasText: "Jordan Lee" });
  await expect(jordan.getByRole("button", { name: "Grant role" })).toHaveCount(0);

  await dana.getByRole("button", { name: "Grant role" }).click();
  const dialog = page.getByRole("dialog");
  // The person is already picked: no search.
  await expect(dialog.getByRole("textbox", { name: "Find a user" })).toHaveCount(0);
  await expect(dialog.getByText("d.okoye", { exact: true })).toBeVisible();
  await choose(page, dialog.getByRole("combobox", { name: "Role" }), "Reader");
  await dialog.getByRole("button", { name: "Grant role" }).click();
  await expect(dialog).toHaveCount(0);
  await expect(page.getByText("d.okoye is Reader on all of acme.")).toBeVisible();
  await expect(dana.getByRole("cell").nth(1)).toHaveText("Reader");
  await expect(dana.getByRole("button", { name: "Grant role" })).toHaveCount(0);

  await dana.getByRole("link", { name: "Manage" }).click();
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/members\/p_[0-9a-f]{32}\/manage$/);
  await expect(page.getByRole("heading", { level: 1 })).toHaveText(/Members\s*Dana Okoye$/);
  expect(errors).toEqual([]);
});

test("a person with no role is granted one on their own page", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/members");
  const dana = page.getByRole("table", { name: "Members" }).getByRole("row").filter({ hasText: "Dana Okoye" });
  await dana.getByRole("link", { name: "Manage" }).click();
  await expect(page.getByText("No org role", { exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "Revoke" })).toHaveCount(0);

  await choose(page, page.getByRole("combobox", { name: "Org role" }), "Reader");
  await page.getByRole("button", { name: "Grant role" }).click();
  await expect(page.getByText("Dana Okoye is Reader on all of acme.")).toBeVisible();
  await expect(page.getByRole("button", { name: "Change role" })).toBeVisible();
  await expect(page.getByRole("button", { name: "Revoke" })).toBeVisible();
  expect(errors).toEqual([]);
});

test("Members › Signed in, no role lists who opened the org, and a grant takes the person off", async ({
  page,
}) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/members");
  const members = page.getByRole("tab", { name: /^Members/ });
  const signedIn = page.getByRole("tab", { name: /^Signed in, no role/ });
  await expect(members.locator(".tok-count")).toHaveText("7");
  await expect(signedIn.locator(".tok-count")).toHaveText("3");

  // The Grant role dialog's picker lists them before anything is typed.
  await page.locator(".page-head").getByRole("button", { name: "Grant role" }).click();
  const picker = page.getByRole("dialog");
  await expect(picker.getByText("Signed in and opened acme, no role yet:")).toBeVisible();
  await expect(picker.locator(".ps-hit")).toHaveCount(3);
  await expect(picker.locator(".ps-hit").first()).toContainText("Kofi Osei");
  await expect(picker.locator(".ps-hit").first()).toContainText("no role");
  await picker.getByRole("button", { name: "Cancel" }).click();

  await signedIn.click();
  await expect(page).toHaveURL(/[?&]view=signed-in/);
  await expect(signedIn).toHaveAttribute("aria-selected", "true");
  const table = page.getByRole("table", { name: "Signed in, no role" });
  await expect(table.getByRole("row")).toHaveCount(4);
  const kofi = table.getByRole("row").filter({ hasText: "Kofi Osei" });
  await expect(kofi.getByRole("cell").nth(0)).toContainText("default:k.osei");
  await expect(kofi.getByRole("cell").nth(1)).toHaveText("20m ago");

  await kofi.getByRole("button", { name: "Grant role" }).click();
  const dialog = page.getByRole("dialog");
  await expect(dialog.getByText("k.osei", { exact: true })).toBeVisible();
  await choose(page, dialog.getByRole("combobox", { name: "Role" }), "Reader");
  await dialog.getByRole("button", { name: "Grant role" }).click();
  await expect(dialog).toHaveCount(0);
  await expect(page.getByText("k.osei is Reader on all of acme.")).toBeVisible();
  await expect(kofi).toHaveCount(0);
  await expect(signedIn.locator(".tok-count")).toHaveText("2");
  await expect(members.locator(".tok-count")).toHaveText("8");

  // The address keeps the view.
  await page.goto("/orgs/acme/settings/members?view=signed-in");
  await expect(page.getByRole("table", { name: "Signed in, no role" })).toBeVisible();
  expect(errors).toEqual([]);
});

test("an admin who is not an owner is offered roles up to admin, and no change to an owner's", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/members?org_role=admin");
  const table = page.getByRole("table", { name: "Members" });
  await table.getByRole("link", { name: "Jordan Lee" }).click();
  await page.getByRole("combobox", { name: "Org role" }).click();
  await expect(listOptions(page)).toHaveText(["Reader", "Writer", "Admin"]);
  await page.keyboard.press("Escape");

  await page.getByRole("navigation", { name: "Settings" }).getByRole("link", { name: "Members" }).click();
  await table.getByRole("link", { name: "Morgan Diaz" }).click();
  await expect(page.getByText("Only an Owner can change or revoke this role.")).toBeVisible();
  await expect(page.getByRole("combobox", { name: "Org role" })).toHaveCount(0);
  await expect(page.getByRole("button", { name: "Revoke" })).toHaveCount(0);

  await page.goto("/acme/scarab?tab=settings&section=access&org_role=admin");
  const row = (who: string) =>
    page.getByRole("table", { name: "Access to scarab" }).getByRole("row").filter({ hasText: who });
  await expect(row("Jordan Lee").getByRole("button", { name: "Revoke" })).toBeDisabled();
  await expect(row("Taylor Nguyen").getByRole("button", { name: "Revoke" })).toBeEnabled();
  expect(errors).toEqual([]);
});

test("Grant role opens a dialog from beside the page title and grants an org role", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/members");
  await page.locator(".page-head").getByRole("button", { name: "Grant role" }).click();
  const dialog = page.getByRole("dialog");
  const grant = dialog.getByRole("button", { name: "Grant role" });
  await expect(grant).toBeDisabled();
  await dialog.getByRole("textbox", { name: "Find a user" }).fill("t.ng");
  await dialog.getByRole("button", { name: /Taylor Nguyen/ }).click();
  await choose(page, dialog.getByRole("combobox", { name: "Role" }), "Reader");
  await grant.click();
  await expect(dialog).toHaveCount(0);
  await expect(page.getByText("t.nguyen is Reader on all of acme.")).toBeVisible();
  await expect(
    page.getByRole("table", { name: "Members" }).getByRole("row").filter({ hasText: "Taylor Nguyen" }).getByRole("cell").nth(1),
  ).toHaveText("Reader");
  expect(errors).toEqual([]);
});

test("a member's page is addressed by id, never by an email handle", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/members");
  await page.getByRole("table", { name: "Members" }).getByRole("link", { name: "Sam Patel" }).click();
  await expect(page).toHaveURL(/\/members\/p_[0-9a-f]{32}\/manage$/);
  expect(page.url()).not.toContain("patel");
  await expect(page.locator(".page-sub")).toContainText("okta:s.patel@acme.example");
  await expect(page.getByText("No roles on single repositories.")).toBeVisible();
  await page.goto("/orgs/acme/settings/members/p_00000000000000000000000000000000/manage");
  await expect(page.getByText("No such person in acme.")).toBeVisible();
  expect(errors).toEqual([]);
});

test("a repository's Access lists its roles and the org roles that reach it, and re-syncs from the forge", async ({
  page,
}) => {
  const errors = collectErrors(page);
  await page.goto("/acme/scarab?tab=settings");
  const view = page.locator("section.page");
  // The placeholder rows are gone; the connection comes from the server.
  await expect(view.getByRole("button", { name: "Disable repository" })).toBeVisible();
  await expect(view.getByRole("link", { name: "gh-acme" })).toBeVisible();
  await expect(view.getByText("Default branch")).toHaveCount(0);

  await view.getByRole("navigation", { name: "Repository settings" }).getByRole("link", { name: "Access" }).click();
  const access = view.locator(".panel", { has: page.locator(".panel-h", { hasText: "Access" }) });
  const table = access.getByRole("table", { name: "Access to scarab" });
  await expect(table.getByRole("row").first().getByRole("columnheader")).toHaveText(["Person", "Role", "Source", "Actions"]);
  const row = (who: string) => table.getByRole("row").filter({ hasText: who });
  await expect(row("Jordan Lee").getByRole("cell").nth(2)).toHaveText("granted in Scarab");
  await expect(row("Jordan Lee").getByRole("button", { name: "Revoke" })).toBeVisible();
  const okafor = row("r.okafor").getByRole("cell");
  await expect(okafor.nth(0)).toContainText("not signed in yet");
  await expect(okafor.nth(2)).toHaveText("from GitHub collaborators");
  // Access through an org role sits below its own group row, read-only.
  const rows = table.getByRole("row");
  const group = rows.filter({ hasText: "Through their org role" });
  await expect(group).toHaveCount(1);
  const avery = row("Avery Kim");
  await expect(avery.getByRole("cell").nth(1)).toHaveText("via org role Owner");
  await expect(avery.getByRole("button")).toHaveCount(0);
  const texts = await rows.allTextContents();
  const at = (s: string) => texts.findIndex((t) => t.includes(s));
  expect(at("Jordan Lee")).toBeLessThan(at("Through their org role"));
  expect(at("Through their org role")).toBeLessThan(at("Avery Kim"));

  await access.getByRole("button", { name: "Re-sync collaborators" }).click();
  const dialog = page.getByRole("dialog");
  await expect(dialog.getByRole("heading", { name: "Re-sync collaborators from GitHub" })).toBeVisible();
  await expect(dialog).toContainText("write → Writer");
  await expect(dialog).toContainText("Roles granted or revoked in Scarab are never changed.");
  await dialog.getByRole("button", { name: "Re-sync", exact: true }).click();
  await expect(dialog).toContainText("Added: 1");
  await expect(dialog).toContainText("p.ito");
  await expect(dialog).toContainText("Changed: 1");
  await expect(dialog).toContainText("Reader → Writer");
  await dialog.getByRole("button", { name: "Done" }).click();
  await expect(dialog).toHaveCount(0);
  await expect(row("Taylor Nguyen").getByRole("cell").nth(1)).toHaveText("Writer");
  await expect(row("p.ito")).toBeVisible();
  expect(errors).toEqual([]);
});

test("Grant access opens a dialog from the Access header and the person joins the table", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/acme/scarab?tab=settings&section=access");
  const access = page.locator(".panel", { has: page.locator(".panel-h", { hasText: "Access" }) });
  await access.locator(".panel-h").getByRole("button", { name: "Grant access" }).click();
  const dialog = page.getByRole("dialog");
  const grant = dialog.getByRole("button", { name: "Grant access" });
  await expect(grant).toBeDisabled();
  await dialog.getByRole("textbox", { name: "Find a user" }).fill("t.ng");
  await dialog.getByRole("button", { name: /Taylor Nguyen/ }).click();
  await choose(page, dialog.getByRole("combobox", { name: "Role" }), "Admin");
  await grant.click();
  await expect(dialog).toHaveCount(0);
  await expect(access.getByText("t.nguyen is Admin on scarab.")).toBeVisible();
  const taylor = access.getByRole("table").getByRole("row").filter({ hasText: "Taylor Nguyen" });
  await expect(taylor.getByRole("cell").nth(1)).toHaveText("Admin");
  await expect(taylor.getByRole("cell").nth(2)).toHaveText("granted in Scarab");
  expect(errors).toEqual([]);
});

// Kills: the shown name of a role sent to the server, which takes the stored
// one.
test("a role reads Writer and is sent as member", async ({ page }) => {
  const errors = collectErrors(page);
  // The mock replaces window.fetch when the app boots: wrap what it installs.
  await page.addInitScript(() => {
    const w = window as unknown as { __sent: string[] };
    w.__sent = [];
    let inner = window.fetch;
    Object.defineProperty(window, "fetch", {
      configurable: true,
      get: () => (input: RequestInfo | URL, init?: RequestInit) => {
        if (init?.method === "PUT" && String(input).endsWith("/bindings")) w.__sent.push(String(init.body));
        return inner(input, init);
      },
      set: (v: typeof fetch) => {
        inner = v;
      },
    });
  });
  await page.goto("/orgs/acme/settings/members");
  await page.locator(".page-head").getByRole("button", { name: "Grant role" }).click();
  const dialog = page.getByRole("dialog");
  await dialog.getByRole("textbox", { name: "Find a user" }).fill("t.ng");
  await dialog.getByRole("button", { name: /Taylor Nguyen/ }).click();
  await choose(page, dialog.getByRole("combobox", { name: "Role" }), "Writer");
  await dialog.getByRole("button", { name: "Grant role" }).click();
  await expect(page.getByText("t.nguyen is Writer on all of acme.")).toBeVisible();
  await expect(
    page.getByRole("table", { name: "Members" }).getByRole("row").filter({ hasText: "Taylor Nguyen" }).getByRole("cell").nth(1),
  ).toHaveText("Writer");
  const sent = await page.evaluate(() => (window as unknown as { __sent: string[] }).__sent);
  expect(sent.map((body) => (JSON.parse(body) as { role: string }).role)).toEqual(["member"]);
  expect(errors).toEqual([]);
});

// Kills: "End sessions" offered to an org's own admin, on your own page or for
// someone who never signed in; a page that does not say API tokens go on.
test("a global administrator ends a member's sessions from their page", async ({ page }) => {
  const errors = collectErrors(page);
  const manage = async (person: string, query = "") => {
    await page.goto(`/orgs/acme/settings/members${query}`);
    const row = page.getByRole("table", { name: "Members" }).getByRole("row").filter({ hasText: person });
    await row.getByRole("link", { name: "Manage" }).click();
    await expect(page.getByText("Sign-in", { exact: true })).toBeVisible();
  };
  const open = page.getByRole("button", { name: "End sessions" });
  for (const [person, query] of [["Avery Kim", ""], ["r.okafor", ""], ["Jordan Lee", "?org_role=admin"]] as const) {
    await manage(person, query);
    await expect(open).toHaveCount(0);
  }

  await manage("Jordan Lee");
  await expect(page.getByText(/Their API tokens and connected apps keep working\.$/)).toBeVisible();
  await open.click();
  const dialog = page.getByRole("dialog", { name: "End every session of Jordan Lee?" });
  await dialog.getByRole("button", { name: "End sessions" }).click();
  await expect(dialog).toHaveCount(0);
  await expect(page.getByText("2 sessions ended.")).toBeVisible();
  await expect(page.getByText(/^Has signed in/)).toBeVisible();
  expect(errors).toEqual([]);
});

// Kills: Remove access offered to an org's own admin or on your own page; a
// dialog that does not say what goes or that the login provider must block
// them; a removal whose clean-up stopped half way and looks finished; a
// removed person nobody can bring back.
test("an owner removes a person everywhere, finishes it, and restores them", async ({ page }) => {
  const errors = collectErrors(page);
  const manage = async (person: string, query = "") => {
    await page.goto(`/orgs/acme/settings/members${query}`);
    const row = page.getByRole("table", { name: "Members" }).getByRole("row").filter({ hasText: person });
    await row.getByRole("link", { name: "Manage" }).click();
    await expect(page.getByText("Sign-in", { exact: true })).toBeVisible();
  };
  const open = page.getByRole("button", { name: "Remove access" });
  await manage("Jordan Lee", "?org_role=admin");
  await expect(open).toHaveCount(0);
  await manage("Avery Kim");
  await expect(open).toBeDisabled();
  await expect(page.getByText("You cannot remove your own access.")).toBeVisible();

  await manage("Morgan Diaz");
  await open.click();
  const dialog = page.getByRole("dialog", { name: "Remove Morgan Diaz's access everywhere?" });
  await expect(dialog.getByRole("listitem")).toHaveText([
    "their roles in acme",
    "2 sessions",
    "1 API token",
    "1 passkey",
    /^They are the only approver of acme\/production\./,
  ]);
  await expect(dialog.getByText(/Block them at the login provider too/)).toBeVisible();
  await dialog.getByRole("button", { name: "Remove access" }).click();
  await expect(dialog).toHaveCount(0);
  await expect(page.getByText(/^Not finished: still named as member of the group/)).toBeVisible();

  await page.getByRole("button", { name: "Finish" }).click();
  await expect(page.getByText(/^Not finished/)).toHaveCount(0);

  await page.getByRole("link", { name: "Members", exact: true }).first().click();
  await page.getByRole("tab", { name: "Removed people" }).click();
  const row = page.getByRole("table", { name: "Removed people" }).getByRole("row").filter({ hasText: "Morgan Diaz" });
  await expect(row).toContainText("approver of acme/production");
  await row.getByRole("link", { name: "Manage" }).click();
  await page.getByRole("button", { name: "Restore" }).click();
  await page.getByRole("dialog").getByRole("button", { name: "Restore" }).click();
  await expect(page.getByText(/^Morgan Diaz can sign in again/)).toBeVisible();
  await expect(open).toBeEnabled();
  expect(errors).toEqual([]);
});

test("an admin saves who has access to the org as a file", async ({ page }) => {
  await page.goto("/orgs/acme/settings/members?org_role=admin");
  await expect(page.getByRole("tab", { name: "Removed people" })).toHaveCount(0);
  const saved = page.waitForEvent("download");
  await page.getByRole("button", { name: "Download access review" }).click();
  expect((await saved).suggestedFilename()).toBe("scarab-access-acme-2026-07-01.csv");
});
