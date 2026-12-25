// Settings › Policies, in mock mode: the org's CEL policies listed with their
// counts, each Policy's page (editor, YAML view, history, decisions), Import
// YAML, and nothing erroring on the way.
import { test, expect, type Page } from "@playwright/test";

function collectErrors(page: Page): string[] {
  const errors: string[] = [];
  page.on("pageerror", (err) => errors.push(`pageerror: ${err.message}`));
  page.on("console", (msg) => {
    if (msg.type() === "error") errors.push(`console.error: ${msg.text()}`);
  });
  return errors;
}

/** Import YAML is in the menu beside the page title. */
async function openImport(page: Page) {
  await page.getByRole("button", { name: "More policy actions" }).click();
  await page.getByRole("menuitem", { name: "Import YAML" }).click();
}

test("the Policies page lists CEL policies with their 7-day counts, and each opens its own page", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/policies");
  await expect(page.getByRole("heading", { level: 1, name: "Policies", exact: true })).toBeVisible();
  // New policy sits beside the page title, Export YAML and Import YAML in
  // the menu next to it.
  const header = page.locator(".page-head");
  await expect(header.getByRole("link", { name: "New policy" })).toBeVisible();
  await header.getByRole("button", { name: "More policy actions" }).click();
  await expect(header.getByRole("menuitem", { name: "Export YAML" })).toBeEnabled();
  await expect(header.getByRole("menuitem", { name: "Import YAML" })).toBeEnabled();
  await page.keyboard.press("Escape");

  // CEL policies: live ones only, with what they apply to and their counts.
  const cel = page.getByRole("table", { name: "CEL policies" });
  await expect(cel.getByRole("columnheader")).toHaveText([
    "Policy",
    "Checkpoint",
    "Applies to",
    "Denied in 7 days",
    "",
  ]);
  await expect(cel.getByRole("row")).toHaveCount(5);
  const forks = cel.getByRole("row").filter({ hasText: "no-fork-deploys" });
  await expect(forks).toContainText("all projects");
  await expect(forks.getByRole("cell").nth(3)).toHaveText("1");
  const release = cel.getByRole("row").filter({ hasText: "release-from-main" });
  await expect(release).toContainText("audit");
  await expect(release).toContainText("orders-*, inventory-*, except inventory-legacy");
  // The decision 9 days old is outside the window.
  await expect(release.getByRole("cell").nth(3)).toHaveText("would deny 2");
  await expect(release.getByRole("button", { name: "Enforce" })).toBeVisible();
  await expect(forks.getByRole("button", { name: "Enforce" })).toHaveCount(0);
  await expect(cel).not.toContainText("old-rule");
  // The Helm chart owns this one: it says so, and is only opened from here.
  const charted = cel.getByRole("row").filter({ hasText: "no-deploys-from-forks" });
  await expect(charted).toContainText("managed by configuration");
  await expect(charted.getByRole("link", { name: "Open" })).toBeVisible();
  await expect(charted.getByRole("link", { name: "Manage" })).toHaveCount(0);
  await expect(charted.getByRole("button", { name: "Enforce" })).toHaveCount(0);

  // The org-wide decision log and the typed settings are not on this page:
  // each is on the page of what it is about.
  await expect(page.getByRole("list", { name: "Recent decisions" })).toHaveCount(0);
  await expect(page.getByText("Typed settings")).toHaveCount(0);
  await expect(cel).not.toContainText("approved-libraries");

  await forks.getByRole("link", { name: "Manage" }).click();
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/policies\/pol-1$/);
  await expect(page.getByRole("heading", { level: 1 })).toHaveText(/Policies\s*no-fork-deploys$/);
  await expect(page.getByRole("navigation", { name: "Settings" }).locator('[aria-current="page"]')).toHaveText(
    "Policies",
  );
  expect(errors).toEqual([]);
});

test("a policy's Decisions tab lists its own outcome in each decision it matched", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/policies/pol-2");
  await page.getByRole("button", { name: "Decisions", exact: true }).click();
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/policies\/pol-2\?tab=decisions$/);
  const list = page.getByRole("list", { name: "Decisions", exact: true });
  // release-from-main is in audit mode: it would have denied three times,
  // and two decisions it did not match are left out.
  await expect(list.getByRole("listitem")).toHaveCount(3);
  await expect(list.getByRole("listitem").first()).toContainText("would deny (audit)");
  await expect(list.getByRole("listitem").first()).toContainText("Deploy from main.");
  await expect(page.getByText(/2 decisions its match did not select are left out/)).toBeVisible();
  // Another policy's denial is not this one's.
  await expect(list).not.toContainText("A pull request from a fork may not deploy to production.");
  await list.getByRole("listitem").first().getByRole("link", { name: "run" }).click();
  await expect(page).toHaveURL(/\/acme\/orders-api\/runs\//);
  expect(errors).toEqual([]);
});

test("a library list's own page sends you to where it is edited", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/policies/pol-3");
  await expect(page.getByText("This is a list with a form of its own, edited under Libraries.")).toBeVisible();
  await expect(page.getByRole("textbox", { name: "Condition" })).toHaveCount(0);
  await page.locator("section.page").getByRole("link", { name: "Libraries", exact: true }).last().click();
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/libraries#library-policies$/);
  await expect(page.getByRole("list", { name: "Library policies" })).toContainText("approved-libraries");
  expect(errors).toEqual([]);
});

test("enforcing an audit-mode policy from the list says what it would have denied", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/policies");
  const release = page.getByRole("table", { name: "CEL policies" }).getByRole("row").filter({ hasText: "release-from-main" });
  await release.getByRole("button", { name: "Enforce" }).click();
  const dialog = page.getByRole("dialog");
  await expect(dialog).toContainText("Enforce release-from-main?");
  await expect(dialog).toContainText("would have denied 2 times");
  await dialog.getByRole("button", { name: "Enforce", exact: true }).click();
  await expect(page.getByText("release-from-main is enforced.")).toBeVisible();
  await expect(release.getByRole("cell").nth(3)).toHaveText("0");
  await expect(release.getByRole("button", { name: "Enforce" })).toHaveCount(0);
  expect(errors).toEqual([]);
});

test("a new policy shows the checker's findings at its rule, completes field names, and tries the draft", async ({
  page,
}) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/policies");
  await page.getByRole("link", { name: "New policy" }).click();
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/policies\/new$/);
  await expect(page.getByRole("combobox", { name: "Mode" })).toHaveText("audit");
  // What it applies to is one line until it is edited; Save stays in view.
  await expect(page.getByText("Every project, environment and trigger")).toBeVisible();
  await expect(page.getByRole("textbox", { name: "Projects", exact: true })).toHaveCount(0);
  await page.getByRole("button", { name: "Edit what it applies to" }).click();
  await expect(page.getByRole("textbox", { name: "Projects", exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "Add policy" })).toBeInViewport();

  await page.getByRole("textbox", { name: "Name", exact: true }).fill("no-dev-deploys");
  const condition = page.getByRole("textbox", { name: "Condition" });
  await condition.fill("pipeline.nope");
  const problems = page.getByRole("list", { name: "Problems with rule 1" });
  await expect(problems).toContainText("line 1, column 1");
  await expect(problems).toContainText("has no field `nope`");

  // Field names complete from the checkpoint's input schema.
  await condition.fill("");
  await condition.pressSequentially("trigger.re");
  const names = page.getByRole("listbox", { name: "Field names" });
  await expect(names.getByRole("option")).toHaveCount(2);
  await expect(names.getByRole("option").first()).toContainText("ref");
  await condition.press("Tab");
  await expect(condition).toHaveValue("trigger.ref");

  // An optional field read without has() is a warning, not an error.
  await condition.pressSequentially(" == 'refs/heads/dev'");
  await expect(problems).toContainText("has(trigger.ref)");
  await condition.fill("has(trigger.ref) && trigger.ref == 'refs/heads/dev'");
  await expect(problems).toHaveCount(0);
  await expect(page.getByText("Reads trigger, trigger.ref.")).toBeVisible();
  await page.getByRole("textbox", { name: "Message" }).fill("No deploys from dev.");

  await page.getByRole("button", { name: "Try it on recent decisions" }).click();
  await expect(page.getByText(/recent run\.create decisions read/)).toBeVisible();
  const changed = page.getByRole("list", { name: "Decisions that would change" });
  await expect(changed.getByRole("listitem").first()).toContainText("would deny (audit)");

  await page.getByRole("button", { name: "Add policy" }).click();
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/policies\/pol-\d+$/);
  await expect(page.getByText("no-dev-deploys is added in audit mode.")).toBeVisible();
  expect(errors).toEqual([]);
});

test("Import YAML previews each document and imports the ones it can", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/policies");
  await openImport(page);
  const dialog = page.getByRole("dialog");
  await dialog.getByRole("textbox", { name: "Policy YAML" }).fill(
    [
      "# a new one",
      "kind: policy",
      "name: pasted-rule",
      "checkpoint: step.admit",
      "mode: audit",
      "rules:",
      "  - when: step.deploy",
      "    effect: deny",
      '    message: "No deploy Steps."',
      "---",
      "kind: policy",
      "name: release-from-main",
      "checkpoint: run.create",
      "mode: audit",
      "rules:",
      "  - when: pipeline.deploy",
      "    effect: deny",
      '    message: "Deploy from main."',
      "---",
      "kind: policy",
      "name: no-fork-deploys",
      "checkpoint: run.create",
      "rules:",
      "  - when: trigger.fork",
      "    effect: deny",
      '    message: "No forks."',
      "---",
      "kind: policy",
      "name: approved-libraries",
      "checkpoint: run.create",
      "setting:",
      '  libraries_allowed:',
      '    sources: ["github.com/acme/*"]',
      "---",
      "kind: policy",
      "name: broken",
      "checkpoint: run.create",
      "rules:",
      "  - when: pipeline.nope",
      "    effect: deny",
      '    message: "x"',
      "---",
      "kind: policy",
      "name: unguarded",
      "checkpoint: run.create",
      "mode: audit",
      "rules:",
      "  - when: trigger.ref == 'refs/heads/dev'",
      "    effect: deny",
      '    message: "No dev."',
    ].join("\n"),
  );
  await dialog.getByRole("button", { name: "Preview" }).click();
  const docs = dialog.getByRole("list", { name: "Documents in the file" });
  // One row each; a row's problems are a list of their own.
  const rows = docs.locator(":scope > li");
  await expect(rows).toHaveCount(6);
  const row = (name: string) => rows.filter({ hasText: name });
  await expect(row("pasted-rule")).toContainText("new");
  await expect(row("release-from-main")).toContainText("changes an audit-mode policy");
  // No mode is enforce.
  await expect(row("no-fork-deploys")).toContainText("enforce");
  await expect(row("no-fork-deploys")).toContainText("changes an enforced policy");
  // An enforced list changed into the same kind of list is saved by the
  // import, which first shows what it adds and removes.
  await expect(row("approved-libraries")).toContainText(
    "changes an enforced list: saving it needs a passkey, unless a step-up window is open",
  );
  await expect(row("approved-libraries").getByRole("list", { name: /What importing/ })).toContainText(
    "removes github.com/thulasi-ram/*",
  );
  await expect(row("approved-libraries").getByRole("button", { name: "Open in editor" })).toHaveCount(0);
  await expect(row("broken")).toContainText("has no field `nope`");
  // A warning is listed too, and does not stop the import.
  await expect(row("unguarded")).toContainText("new");
  await expect(row("unguarded").getByRole("list")).toContainText("has(trigger.ref)");

  await dialog.getByRole("textbox", { name: "Reason" }).fill("from the repo");
  await dialog.getByRole("button", { name: "Import 4 policies" }).click();
  await expect(row("pasted-rule")).toContainText("added");
  await expect(row("release-from-main")).toContainText("saved as version 2");
  await expect(row("approved-libraries")).toContainText("saved as version 2");
  await expect(row("unguarded")).toContainText("added");
  await expect(dialog.getByRole("button", { name: /^Import/ })).toHaveCount(0);

  // Preview again plans the same text: what landed is unchanged now.
  await dialog.getByRole("button", { name: "Preview again" }).click();
  await expect(row("pasted-rule")).toContainText("unchanged");
  await expect(row("release-from-main")).toContainText("unchanged");
  await expect(row("approved-libraries")).toContainText("unchanged");
  await expect(dialog.getByRole("button", { name: "Import 0 policies" })).toBeDisabled();

  // The change to an enforced policy opens in its editor, unsaved.
  await row("no-fork-deploys").getByRole("button", { name: "Open in editor" }).click();
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/policies\/pol-1$/);
  await expect(page.getByRole("textbox", { name: "Policy YAML" })).toHaveValue(/when: trigger\.fork\n/);
  await expect(page.getByRole("button", { name: "Save" })).toBeEnabled();
  expect(errors).toEqual([]);
});

test("CEL rules over an enforced list are not imported: they open in that Policy's editor", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/policies");
  await openImport(page);
  const dialog = page.getByRole("dialog");
  await dialog
    .getByRole("textbox", { name: "Policy YAML" })
    .fill(
      [
        "kind: policy",
        "name: approved-libraries",
        "checkpoint: run.create",
        "rules:",
        "  - when: trigger.fork",
        "    effect: deny",
        '    message: "No forks."',
      ].join("\n"),
    );
  await dialog.getByRole("button", { name: "Preview" }).click();
  await expect(dialog).toContainText("changes an enforced policy: review it in the editor");
  await expect(dialog.getByRole("button", { name: "Import 0 policies" })).toBeDisabled();
  await dialog.getByRole("button", { name: "Open in editor" }).click();
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/policies\/pol-3$/);
  await expect(page.getByRole("textbox", { name: "Policy YAML" })).toHaveValue(/when: trigger\.fork\n/);
  await expect(page.getByRole("button", { name: "Save" })).toBeEnabled();
  expect(errors).toEqual([]);
});

test("a list over an enforced CEL policy is not imported: it opens in that Policy's editor", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/policies");
  await openImport(page);
  const dialog = page.getByRole("dialog");
  await dialog
    .getByRole("textbox", { name: "Policy YAML" })
    .fill(
      [
        "kind: policy",
        "name: no-fork-deploys",
        "checkpoint: run.create",
        "setting:",
        "  libraries_blocked:",
        '    sources: ["github.com/evil/*"]',
      ].join("\n"),
    );
  await dialog.getByRole("button", { name: "Preview" }).click();
  await expect(dialog).toContainText("changes an enforced policy: review it in the editor");
  await expect(dialog.getByRole("button", { name: "Import 0 policies" })).toBeDisabled();
  await dialog.getByRole("button", { name: "Open in editor" }).click();
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/policies\/pol-1$/);
  await expect(page.getByRole("textbox", { name: "Policy YAML" })).toHaveValue(/libraries_blocked:/);
  await expect(page.getByRole("button", { name: "Save" })).toBeEnabled();
  expect(errors).toEqual([]);
});

test("a single new policy from Import YAML opens in the editor", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/policies");
  await openImport(page);
  const dialog = page.getByRole("dialog");
  await dialog
    .getByRole("textbox", { name: "Policy YAML" })
    .fill(
      [
        "kind: policy",
        "name: pasted-rule",
        "checkpoint: step.admit",
        "rules:",
        "  - when: step.deploy",
        "    effect: deny",
        '    message: "No deploy Steps."',
      ].join("\n"),
    );
  await dialog.getByRole("button", { name: "Preview" }).click();
  await dialog.getByRole("button", { name: "Open in editor" }).click();
  await expect(page).toHaveURL(/\/orgs\/acme\/settings\/policies\/new$/);
  await expect(page.getByRole("textbox", { name: "Policy YAML" })).toHaveValue(/name: pasted-rule/);
  await page.getByRole("button", { name: "Form", exact: true }).click();
  await expect(page.getByRole("textbox", { name: "Name", exact: true })).toHaveValue("pasted-rule");
  await expect(page.getByRole("combobox", { name: "Checkpoint" })).toHaveText("step.admit");
  await expect(page.getByRole("textbox", { name: "Condition" })).toHaveValue("step.deploy");
  expect(errors).toEqual([]);
});

test("a policy saved from YAML keeps its comments, and Save shows once something changes", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/policies/pol-2");
  const save = page.getByRole("button", { name: "Save" });
  // The bar with Save shows once there is something to save.
  await expect(page.getByRole("textbox", { name: "Message" })).toHaveValue("Deploy from main.");
  await expect(save).toHaveCount(0);
  // An edit undone is no change.
  const message = page.getByRole("textbox", { name: "Message" });
  await message.fill("Deploy from main only.");
  await expect(save).toBeEnabled();
  await expect(page.getByText("Its YAML has comments, which saving from the form drops.")).toBeVisible();
  await message.fill("Deploy from main.");
  await expect(save).toHaveCount(0);

  await page.getByRole("button", { name: "YAML", exact: true }).click();
  const yaml = page.getByRole("textbox", { name: "Policy YAML" });
  await expect(yaml).toHaveValue(/^# Deploys come from main/);
  await expect(save).toHaveCount(0);
  // A comment is a change.
  await yaml.fill((await yaml.inputValue()).replace("# at who", "# at who still"));
  await expect(save).toBeEnabled();
  await save.click();
  await expect(page.getByText("Saved as version 2.")).toBeVisible();
  await expect(save).toHaveCount(0);
  await page.getByRole("button", { name: "History", exact: true }).click();
  await expect(page.getByRole("list", { name: "Versions" }).getByRole("listitem").first()).toContainText(
    "+ # at who still",
  );
  expect(errors).toEqual([]);
});

test("a comment added to a policy saved from the form can be saved from the YAML view", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/policies/pol-1");
  await page.getByRole("button", { name: "YAML", exact: true }).click();
  const save = page.getByRole("button", { name: "Save" });
  await expect(save).toHaveCount(0);
  const yaml = page.getByRole("textbox", { name: "Policy YAML" });
  const rendered = await yaml.inputValue();
  await yaml.fill(`# Forks never deploy.\n${rendered}`);
  await expect(save).toBeEnabled();
  await yaml.fill(rendered);
  await expect(save).toHaveCount(0);
  expect(errors).toEqual([]);
});

test("a policy's history diffs each version against the one before", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/policies/pol-1?tab=history");
  const versions = page.getByRole("list", { name: "Versions" });
  await expect(versions.getByRole("listitem")).toHaveCount(3);
  const newest = versions.getByRole("listitem").first();
  await expect(newest).toContainText("version 3");
  await expect(newest).toContainText("no would-denies in a week of audit");
  await expect(newest).toContainText("Changes from version 2");
  await expect(newest).toContainText("- mode: audit");
  await expect(newest).toContainText("+ mode: enforce");
  await page.getByRole("button", { name: "Edit", exact: true }).click();
  await expect(page.getByRole("textbox", { name: "Condition" })).toHaveValue("trigger.fork && pipeline.deploy");
  await page.getByRole("textbox", { name: "Message" }).fill("Forks never deploy.");
  await expect(page.getByText("This policy is enforced: saving a change asks for a passkey.")).toBeVisible();
  expect(errors).toEqual([]);
});

test("a policy saved as JSON shows no comments note until its YAML has one", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/policies/pol-1");
  const note = page.getByText("Its YAML has comments, which saving from the form drops.");
  await expect(note).toHaveCount(0);
  await page.getByRole("button", { name: "YAML", exact: true }).click();
  const yaml = page.getByRole("textbox", { name: "Policy YAML" });
  await yaml.fill((await yaml.inputValue()).replace("mode: enforce", "mode: enforce  # since the audit week"));
  // The form opens once the text is read, and says the comment would go.
  const form = page.getByRole("button", { name: "Form", exact: true });
  await expect(form).toBeEnabled();
  await form.click();
  await expect(note).toBeVisible();
  expect(errors).toEqual([]);
});

test("a library list's Save is off until the list changes", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/orgs/acme/settings/libraries#library-policies");
  const list = page.getByRole("list", { name: "Library policies" });
  await list.getByRole("listitem").filter({ hasText: "approved-libraries" }).getByRole("button", { name: "Edit" }).click();
  const dialog = page.getByRole("dialog");
  const save = dialog.getByRole("button", { name: "Save" });
  await expect(save).toBeDisabled();
  await expect(dialog).toContainText("Nothing to save: this is the saved version.");
  const sources = dialog.getByRole("textbox", { name: "Sources" });
  const saved = await sources.inputValue();
  await sources.fill(`${saved}\ngithub.com/more/*`);
  await expect(save).toBeEnabled();
  await sources.fill(saved);
  await expect(save).toBeDisabled();
  expect(errors).toEqual([]);
});
