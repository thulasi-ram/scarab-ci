// A pipeline with secret inputs: the run form, and the page of a
// run that was started with them.
import { test, expect, type Page } from "@playwright/test";
import { collectErrors } from "../page-helpers";

const SECRET_RUN = "/acme/scarab/runs/0190f8a2000071fb8c00f11e5a7c9d44";
const TYPED = "tr0ub4dor-horse-battery-a1b2";
const CREDS = '{"username": "billing",\n "word": "hunter2"}';

const dispatches = (page: Page) =>
  page.evaluate(() => (window as unknown as { __scarabMockDispatches?: unknown[] }).__scarabMockDispatches ?? []);

test("the run form takes secrets, says which steps get them, and checks the JSON", async ({ page }) => {
  const errors = collectErrors(page);
  await page.goto("/acme/scarab/run");
  await page.getByRole("button", { name: "rotate-password", exact: true }).click();
  const form = page.getByRole("region", { name: "Run", exact: true });
  await expect(form).toContainText("The password to set. Goes to step rotate only.");
  await expect(form).toContainText("Goes to steps rotate and check only.");

  // The file goes to a library's step, and is read here: nothing is sent
  // before the run starts.
  await expect(form).toContainText("Goes to step notify/send (library acme::notify) only.");
  const choosing = page.waitForEvent("filechooser");
  await form.getByRole("button", { name: "Choose file" }).click();
  await (await choosing).setFiles({ name: "client.p12", mimeType: "application/x-pkcs12", buffer: Buffer.from([0xff, 0]) });
  await expect(form).toContainText("client.p12");

  const password = form.getByRole("textbox", { name: "new_password" });
  const creds = form.getByRole("textbox", { name: "db_creds" });
  await password.fill(TYPED);
  await creds.fill('{"username": "billing", "word": hunter2}');
  await form.getByRole("textbox", { name: "options" }).click();
  // Said without a word of the value.
  await expect(form).toContainText("not valid JSON");
  await expect(form).not.toContainText("hunter2");
  await expect(form).not.toContainText(TYPED);
  await form.getByRole("button", { name: "Run rotate-password" }).click();
  expect(await dispatches(page)).toEqual([]);

  await form.getByRole("button", { name: "Edit value" }).last().click();
  await creds.fill(CREDS);
  await expect(form).not.toContainText("not valid JSON");
  await form.getByRole("button", { name: "Run rotate-password" }).click();
  await expect(page).toHaveURL(/\/runs\//);
  expect(await dispatches(page)).toMatchObject([
    {
      params: {
        new_password: { secret: TYPED },
        db_creds: { secret: CREDS },
        client_cert: { secret_base64: "/wA=" },
        options: "{}",
      },
    },
  ]);
  expect(errors).toEqual([]);
});

// A secret is typed for the steps one file sends it to.
test("a typed secret is not kept for another branch or after another pipeline", async ({ page }) => {
  await page.goto("/acme/scarab/run");
  const pick = (name: string) => page.locator(".rp-row").filter({ hasText: name }).first().click();
  await pick("rotate-password");
  const secret = page.getByRole("textbox", { name: "new_password" });
  await secret.fill(TYPED);
  await page.getByRole("button", { name: /^Start from/ }).click();
  await page.getByRole("option").nth(1).click();
  await expect(page.getByText("Type new_password again.")).toBeVisible();
  await expect(secret).toHaveValue("");
  await secret.fill(TYPED);
  await expect(page.getByText("Type new_password again.")).toHaveCount(0);
  await pick("release");
  await pick("rotate-password");
  await expect(page.getByText("Type new_password again.")).toBeVisible();
  await expect(secret).toHaveValue("");
});

// The commit the form is read again at may send it to other steps.
test("a typed secret is not kept when the form is read again at a newer commit", async ({ page }) => {
  await page.goto("/acme/scarab/run");
  await page.getByRole("button", { name: "rotate-password", exact: true }).click();
  const form = page.getByRole("region", { name: "Run", exact: true });
  const secret = form.getByRole("textbox", { name: "new_password" });
  await secret.fill(TYPED);
  await form.getByRole("textbox", { name: "db_creds" }).fill(CREDS);
  const choosing = page.waitForEvent("filechooser");
  await form.getByRole("button", { name: "Choose file" }).click();
  await (await choosing).setFiles({ name: "client.p12", mimeType: "application/x-pkcs12", buffer: Buffer.from([0xff, 0]) });
  await expect(form).toContainText("client.p12");
  await page.evaluate(() => {
    (window as unknown as { __scarabMockDispatchMoved: string }).__scarabMockDispatchMoved = "89abcdef".repeat(5);
  });
  await form.getByRole("button", { name: "Run rotate-password" }).click();
  await form.getByRole("button", { name: "Read the form again" }).click();
  await expect(form.getByText("Type new_password, db_creds, client_cert again.")).toBeVisible();
  await expect(secret).toHaveValue("");
  await expect(form).not.toContainText("client.p12");
});

test("a run shows what its secrets were, never the values, and asks for them again", async ({ page }) => {
  await page.goto(`${SECRET_RUN}?tab=inputs`);
  await page.getByRole("tab", { name: "Inputs 4" }).click();
  await expect(page.getByText("Secret, 28 characters, ends in a1b2")).toBeVisible();
  await expect(page.getByText("Secret, 4 lines, 96 characters")).toBeVisible();
  await expect(page.getByText("Value deleted", { exact: true })).toHaveCount(3);

  await page.getByRole("button", { name: "New run with these inputs" }).first().click();
  const dialog = page.getByRole("dialog", { name: "Run rotate-password" });
  await expect(dialog.getByRole("textbox", { name: "new_password" })).toHaveValue("");
  await dialog.getByRole("button", { name: "Cancel" }).click();
});

test("a step whose secret was deleted says so, and offers a new run", async ({ page }) => {
  await page.goto(`${SECRET_RUN}?step=publish`);
  await page.getByRole("button", { name: /^Retry/ }).first().click();
  const dialog = page.getByRole("dialog");
  await expect(dialog).toContainText("The secrets given for client_cert, db_creds and new_password were deleted, so this step can't run again.");
  await dialog.getByRole("button", { name: "New run" }).click();
  await expect(page.getByRole("dialog", { name: "Run rotate-password" })).toBeVisible();
});
