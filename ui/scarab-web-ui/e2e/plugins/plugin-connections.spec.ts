// The Connections tab of a plugin's page, in mock mode: a table per
// connection slot, Add, Rebind, Suspend and Resume, Remove refused by open
// waits, the 32 cap, the Last call link into the Journal tab, the empty
// and error states, and the folded rows of a narrow screen.
//
// Mock: installation `argocd` holds default, qa (suspended by j.lee, custom
// CA) and staging. Open waits chose default 3 times, staging twice and qa
// once. Every page.goto reloads the app, so each test starts from that state.
import { test, expect, type Locator, type Page } from "@playwright/test";

const MANAGE = "/orgs/acme/settings/plugins/4f2a1c9e7b/manage";
const ARGOCD = `${MANAGE}?tab=connections`;
const ARGOCD_STAGING = "/orgs/acme/settings/plugins/2b7e90f1c4/manage?tab=connections";
const DELAY_MS = 1500;

function collectErrors(page: Page): string[] {
  const errors: string[] = [];
  page.on("pageerror", (err) => errors.push(`pageerror: ${err.message}`));
  page.on("console", (msg) => {
    if (msg.type() === "error") errors.push(`console.error: ${msg.text()}`);
  });
  return errors;
}

/** Answer requests with `method` whose path matches `path` late. Call
 *  before page.goto. */
async function slow(page: Page, method: string, path: string) {
  await page.addInitScript(
    (k) => {
      (window as unknown as { __scarabMockSlow: unknown }).__scarabMockSlow = k;
    },
    { method, path, delayMs: DELAY_MS },
  );
}

const slotOf = (page: Page) => page.getByRole("region", { name: "Connection slot argocd" });
const tableOf = (page: Page) => page.getByRole("table", { name: "Connections of argocd" });
/** The table row of connection `name`. */
const rowOf = (page: Page, name: string) =>
  tableOf(page)
    .getByRole("row")
    .filter({ has: page.getByRole("button", { name: `Rebind ${name}`, exact: true }) });
/** Cell `i` of a row: 0 Name, 1 Destination, 2 Credential, 3 Last call,
 *  4 Open waits, 5 Link argocd-ui, 6 actions. */
const cell = (row: Locator, i: number) => row.locator("th, td").nth(i);

/** Add connection `name` through the Add dialog and wait for it to close. */
async function addConnection(page: Page, name: string, baseUrl: string) {
  await slotOf(page).getByRole("button", { name: "Add connection" }).click();
  const dialog = page.getByRole("dialog", { name: "Add a connection to argocd" });
  await dialog.getByRole("textbox", { name: "Name", exact: true }).fill(name);
  await dialog.getByRole("textbox", { name: "Base URL", exact: true }).fill(baseUrl);
  await dialog.getByLabel("Credential", { exact: true }).fill("tok-123");
  await dialog.getByRole("button", { name: "Save" }).click();
  await expect(dialog).toBeHidden({ timeout: DELAY_MS * 4 });
}

test("each connection slot is a table: a row per connection with its state, waits and link", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto(ARGOCD);
  const table = tableOf(page);
  await expect(table.locator("tbody tr")).toHaveCount(3);
  await expect(table.getByRole("columnheader", { name: "Link argocd-ui" })).toBeVisible();

  const qa = rowOf(page, "qa");
  await expect(qa.getByText("suspended", { exact: true })).toBeVisible();
  await expect(cell(qa, 0)).toContainText("by j.lee");
  await expect(cell(qa, 1).getByTitle("https://argocd-qa.internal.acme.example:8443")).toBeVisible();
  await expect(cell(qa, 1)).toContainText("custom CA");
  await expect(qa.getByRole("button", { name: "Resume qa" })).toBeVisible();
  await expect(qa.getByRole("button", { name: "Set the argocd-ui link for qa" })).toHaveText("Set link");

  const def = rowOf(page, "default");
  await expect(cell(def, 0)).toContainText("used when a step names none");
  await expect(def.getByText("suspended", { exact: true })).toHaveCount(0);
  await expect(def.getByRole("button", { name: "Suspend default" })).toBeVisible();
  await expect(cell(def, 5)).toHaveText("argocd.acme.example");
  await expect(cell(rowOf(page, "staging"), 5)).toHaveText("argocd.staging.acme.example");

  for (const [name, waits] of [["default", "3"], ["staging", "2"], ["qa", "1"]] as const) {
    await expect(cell(rowOf(page, name), 4)).toHaveText(waits);
  }
  expect(errors).toEqual([]);
});

test("Add checks the name, shows Saving… while it saves, then marks the new row", async ({ page }) => {
  const errors = collectErrors(page);
  await slow(page, "PUT", "/slots/argocd/connections/dev$");
  await page.goto(ARGOCD);
  await slotOf(page).getByRole("button", { name: "Add connection" }).click();
  const dialog = page.getByRole("dialog", { name: "Add a connection to argocd" });
  const name = dialog.getByRole("textbox", { name: "Name", exact: true });

  await name.fill("Dev_EU");
  await expect(dialog.getByText("Dev_EU is not a valid name: use lowercase letters, digits and -.")).toBeVisible();
  await name.fill("staging");
  await expect(
    dialog.getByText("staging already exists in argocd. To change its destination or credential, rebind it."),
  ).toBeVisible();

  await name.fill("dev");
  await dialog.getByRole("textbox", { name: "Base URL", exact: true }).fill("https://argocd.dev.acme.example");
  await dialog.getByLabel("Credential", { exact: true }).fill("tok-123");
  await dialog.getByRole("button", { name: "Save" }).click();
  const saving = dialog.getByRole("button", { name: "Saving…" });
  await expect(saving).toHaveAttribute("aria-busy", "true");

  await expect(dialog).toBeHidden({ timeout: DELAY_MS * 4 });
  await expect(page.getByText("argocd / dev is bound to https://argocd.dev.acme.example.")).toBeVisible();
  const dev = rowOf(page, "dev");
  await expect(dev).toHaveClass(/pc-hl/);
  await expect(cell(dev, 1).getByTitle("https://argocd.dev.acme.example")).toBeVisible();
  await expect(cell(dev, 4)).toHaveText("0");
  await expect(tableOf(page).locator("tbody tr")).toHaveCount(4);
  expect(errors).toEqual([]);
});

test("Rebind keeps the name, asks for the credential again, and updates the row", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto(ARGOCD);
  await page.getByRole("button", { name: "Rebind staging" }).click();
  const dialog = page.getByRole("dialog", { name: "Rebind staging" });
  const name = dialog.getByRole("textbox", { name: "Name", exact: true });
  await expect(name).toHaveValue("staging");
  await expect(name).not.toBeEditable();
  const credential = dialog.getByLabel("Credential", { exact: true });
  await expect(credential).toHaveValue("");
  await expect(dialog.getByRole("textbox", { name: "Base URL", exact: true })).toHaveValue(
    "https://argocd.staging.acme.example",
  );
  const save = dialog.getByRole("button", { name: "Save" });
  await expect(save).toBeDisabled();

  await dialog.getByRole("textbox", { name: "Base URL", exact: true }).fill("https://argocd-staging.acme.example");
  await expect(save).toBeDisabled();
  await credential.fill("tok-456");
  await expect(save).toBeEnabled();
  await save.click();
  await expect(dialog).toBeHidden();
  await expect(page.getByText("argocd / staging is bound to https://argocd-staging.acme.example.")).toBeVisible();
  const staging = rowOf(page, "staging");
  await expect(cell(staging, 1).getByTitle("https://argocd-staging.acme.example")).toBeVisible();
  await expect(staging).toHaveClass(/pc-hl/);
  expect(errors).toEqual([]);
});

test("Suspend marks a connection suspended and offers Resume; Resume clears the mark", async ({ page }) => {
  const errors = collectErrors(page);
  await slow(page, "POST", "/connections/staging/suspend$");
  await page.goto(ARGOCD);
  const staging = rowOf(page, "staging");
  await staging.getByRole("button", { name: "Suspend staging" }).click();
  let dialog = page.getByRole("dialog", { name: "Suspend staging?" });
  await dialog.getByRole("button", { name: "Suspend connection" }).click();
  await expect(dialog.getByRole("button", { name: "Suspending…" })).toHaveAttribute("aria-busy", "true");
  await expect(dialog).toBeHidden({ timeout: DELAY_MS * 4 });
  await expect(staging.getByText("suspended", { exact: true })).toBeVisible();
  await expect(staging.getByRole("button", { name: "Resume staging" })).toBeVisible();
  await expect(page.getByText(/^argocd \/ staging is suspended: /)).toBeVisible();

  const qa = rowOf(page, "qa");
  await qa.getByRole("button", { name: "Resume qa" }).click();
  dialog = page.getByRole("dialog", { name: "Resume qa?" });
  await expect(dialog).toContainText("Suspended by j.lee");
  await dialog.getByRole("button", { name: "Resume connection" }).click();
  await expect(dialog).toBeHidden();
  await expect(qa.getByText("suspended", { exact: true })).toHaveCount(0);
  await expect(qa.getByRole("button", { name: "Suspend qa" })).toBeVisible();
  expect(errors).toEqual([]);
});

test("Remove is refused while open waits chose the connection, and works once none did", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto(ARGOCD);
  await page.getByRole("button", { name: "Remove staging" }).click();
  let dialog = page.getByRole("dialog", { name: "Remove staging?" });
  const remove = dialog.getByRole("button", { name: "Remove connection" });
  await expect(remove).toBeDisabled();
  await dialog.getByRole("textbox").fill("staging");
  await remove.click();
  const refused = dialog.getByRole("alert");
  await expect(refused).toContainText("Refused: 2 waits chose staging.");
  await expect(refused.locator("li")).toHaveCount(2);
  for (const [short, id] of [
    ["Run 9c41e7a2", "9c41e7a2b85d0f13"],
    ["Run e07b5d1f", "e07b5d1f62a94c3e"],
  ]) {
    await expect(refused.getByRole("link", { name: short })).toHaveAttribute("href", `/acme/payments/runs/${id}`);
  }
  await expect(tableOf(page).locator("tbody tr")).toHaveCount(3);

  await dialog.getByRole("button", { name: "Suspend instead" }).click();
  await expect(page.getByRole("dialog", { name: "Suspend staging?" })).toBeVisible();
  await page.getByRole("dialog").getByRole("button", { name: "Cancel" }).click();
  await expect(page.getByRole("dialog")).toHaveCount(0);

  // A connection added just now has no open waits.
  await addConnection(page, "dev", "https://argocd.dev.acme.example");
  await expect(rowOf(page, "dev")).toHaveCount(1);
  await page.getByRole("button", { name: "Remove dev" }).click();
  dialog = page.getByRole("dialog", { name: "Remove dev?" });
  await dialog.getByRole("textbox").fill("dev");
  await dialog.getByRole("button", { name: "Remove connection" }).click();
  await expect(dialog).toBeHidden();
  await expect(page.getByText("argocd / dev is removed and its credential is deleted.")).toBeVisible();
  await expect(rowOf(page, "dev")).toHaveCount(0);
  await expect(tableOf(page).locator("tbody tr")).toHaveCount(3);
  expect(errors).toEqual([]);
});

test("a slot at 32 connections turns Add off and says why", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto(`${ARGOCD}&connections=cap`);
  const slot = slotOf(page);
  await expect(tableOf(page).locator("tbody tr")).toHaveCount(32);
  await expect(slot).toContainText("32 of 32");
  await expect(
    slot.getByText("32 of 32: a slot holds at most 32 connections. Remove one to add another."),
  ).toBeVisible();
  const add = slot.getByRole("button", { name: "Add connection" });
  await expect(add).toHaveAttribute("aria-disabled", "true");
  await add.click({ force: true });
  await expect(page.getByRole("dialog")).toHaveCount(0);
  expect(errors).toEqual([]);
});

test("a connection's Last call opens the broker journal filtered to that connection", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto(ARGOCD);
  await cell(rowOf(page, "qa"), 3).getByRole("link").click();
  await expect(page).toHaveURL(/\?tab=journal&calls=argocd%2Fqa$/);

  const journal = page.locator("section.page");
  await expect(journal.getByRole("combobox", { name: "Connection", exact: true })).toHaveText("argocd / qa");
  const rows = journal.getByRole("table", { name: "Broker journal" }).locator("tbody tr");
  const connections = rows.locator("td:nth-child(2)");
  await expect(connections.first()).toHaveText("argocd / qa");
  // The rows of other connections are gone once the filtered page answers.
  await expect(connections.filter({ hasNotText: "argocd / qa" })).toHaveCount(0);
  // Since qa was suspended, the broker refuses its calls.
  await expect(rows.filter({ hasText: "refused" }).filter({ hasText: "suspended" })).toHaveCount(3);

  // A tab is a step in the history, and leaving the Journal drops its filter.
  await page.locator(".tabs").getByRole("button", { name: "Overview" }).click();
  await expect(page).toHaveURL(new RegExp(`${MANAGE}$`));
  await expect(page.getByRole("button", { name: "Uninstall plugin" })).toBeVisible();
  await page.goBack();
  await expect(connections.first()).toHaveText("argocd / qa");

  // A link sent before the page had tabs still opens the journal.
  await page.goto(`${MANAGE}?calls=argocd%2Fqa#broker-journal`);
  await expect(connections.first()).toHaveText("argocd / qa");
  expect(errors).toEqual([]);
});

test("an empty slot asks for its first connection; a list that fails to load offers Try again", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto(ARGOCD_STAGING);
  const slot = slotOf(page);
  await expect(slot).toContainText(
    "No connection yet. The broker refuses the plugin's calls on argocd until one is added.",
  );
  await expect(tableOf(page)).toHaveCount(0);
  await expect(slot.getByRole("button", { name: "Add connection" })).toBeEnabled();

  await page.goto(`${ARGOCD}&connections=error`);
  await expect(page.getByText(/^Could not load the connections: /)).toBeVisible();
  const again = page.getByRole("button", { name: "Try again" });
  await expect(again).toBeVisible();
  await expect(slotOf(page)).toHaveCount(0);
  await again.click();
  // The scene keeps failing: the message and the button stay.
  await expect(page.getByText(/^Could not load the connections: /)).toBeVisible();
  await expect(page.getByRole("button", { name: "Try again" })).toBeVisible();
  expect(errors).toEqual([]);
});

test("on a narrow screen each row folds and its actions move into a menu", async ({ page }) => {
  const errors = collectErrors(page);
  await page.setViewportSize({ width: 600, height: 900 });
  await page.goto(ARGOCD);
  await expect(tableOf(page)).toBeHidden();
  const list = page.getByRole("list", { name: "Connections of argocd" });
  await expect(list.getByRole("listitem")).toHaveCount(3);

  await list.getByRole("button", { name: "Actions for qa" }).click();
  const menu = page.getByRole("menu", { name: "Actions for qa" });
  await expect(menu.getByRole("menuitem")).toHaveText(["Rebind", "Resume", "Set link", "Remove"]);
  await menu.getByRole("menuitem", { name: "Remove" }).click();
  await expect(menu).toBeHidden();
  await expect(page.getByRole("dialog", { name: "Remove qa?" })).toBeVisible();
  expect(errors).toEqual([]);
});

test("adding, resuming and setting a connection's link ask for a passkey; Cancel keeps the dialog", async ({ page }) => {
  const errors = collectErrors(page);
  // `?connections=stepup`: the mock answers as the server does without a
  // step-up window, with the passkey refusal.
  await page.goto(`${ARGOCD}&connections=stepup`);
  const slot = page.getByRole("region", { name: "Connection slot argocd" });

  await slot.getByRole("button", { name: "Add connection" }).click();
  const add = page.getByRole("dialog", { name: "Add a connection to argocd" });
  await expect(add).toContainText("Saving asks for your passkey, each time.");
  await add.getByRole("textbox", { name: "Name" }).fill("dev");
  await add.getByRole("textbox", { name: "Base URL" }).fill("https://argocd.dev.acme.example");
  await add.getByLabel("Credential", { exact: true }).fill("token-123");
  await add.getByRole("button", { name: "Save" }).click();
  const stepUp = page.getByRole("dialog").filter({ hasText: "Set a plugin connection" });
  await expect(stepUp).toBeVisible();
  await expect(stepUp.getByText("base_url = https://argocd.dev.acme.example", { exact: true })).toBeVisible();
  await expect(stepUp).not.toContainText("token-123");
  await stepUp.getByRole("button", { name: "Cancel" }).click();
  await expect(stepUp).toBeHidden();
  // Nothing was saved: the Add dialog stays open with the refusal.
  await expect(add).toBeVisible();
  await expect(add.getByRole("alert")).toBeVisible();
  await add.getByRole("button", { name: "Cancel" }).click();
  await expect(page.getByRole("table", { name: "Connections of argocd" }).getByRole("row")).toHaveCount(4);

  await slot.getByRole("button", { name: "Resume qa" }).click();
  const resume = page.getByRole("dialog", { name: "Resume qa?" });
  await resume.getByRole("button", { name: "Resume connection" }).click();
  const resumeStepUp = page.getByRole("dialog").filter({ hasText: "Resume a suspended plugin connection" });
  await expect(resumeStepUp).toBeVisible();
  await resumeStepUp.getByRole("button", { name: "Cancel" }).click();
  await expect(resume).toBeVisible();
  await resume.getByRole("button", { name: "Cancel" }).click();
  await expect(slot.getByRole("button", { name: "Resume qa" })).toBeVisible();

  await slot.getByRole("button", { name: "Set the argocd-ui link for qa" }).click();
  const link = page.getByRole("dialog", { name: "Set the argocd-ui link for qa" });
  await link.getByRole("textbox", { name: "Opens under" }).fill("https://argocd-qa.new.acme.example");
  await link.getByRole("button", { name: "Save" }).click();
  await expect(page.getByRole("dialog").filter({ hasText: "Set a plugin link" })).toBeVisible();
  expect(errors).toEqual([]);
});
