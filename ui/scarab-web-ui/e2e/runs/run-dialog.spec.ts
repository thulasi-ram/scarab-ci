// What the Run dialog sends to start a run (git-bug b60d54e). It used to send
// the commit the form was read at as the ref, so an Environment that allows
// only a branch refused every manual run, and the run was treated as code
// from a fork and got no secrets. It now sends the branch, and the commit as
// `sha`; the server refuses with 409 when the branch moved since. The mock
// records each body in `window.__scarabMockDispatches` (src/mock/runs.ts).
import { test, expect, type Page } from "@playwright/test";

// The commit the mock's catalog and pipeline forms are read at (src/mock/runs.ts).
const MOCK_PIPELINE_SHA = "7c2e91d4b0a1f6e3c58d92a7b4e0f1c3d2a9b8e7";
const MOVED_SHA = "89abcdef0123456789abcdef0123456789abcdef";

const dispatches = (page: Page) =>
  page.evaluate(() => (window as unknown as { __scarabMockDispatches?: unknown[] }).__scarabMockDispatches ?? []);

test("the launcher's Run dialog sends the branch and the commit the form was read at", async ({ page }) => {
  await page.goto("/acme/scarab/run");
  await page.getByRole("button", { name: /^ci$/ }).click();
  const dialog = page.getByRole("dialog", { name: "Run ci" });
  await expect(dialog).toContainText("This pipeline takes no inputs.");
  await dialog.getByRole("button", { name: "Run" }).click();
  await expect(dialog).toHaveCount(0);
  expect(await dispatches(page)).toEqual([
    { ref: "refs/heads/main", sha: MOCK_PIPELINE_SHA, pipeline: "ci", params: {}, kind: "manual" },
  ]);
});

test("a branch that moved since the form was read is refused, and the form can be read again", async ({ page }) => {
  await page.addInitScript((sha) => {
    (window as unknown as { __scarabMockDispatchMoved: string }).__scarabMockDispatchMoved = sha;
  }, MOVED_SHA);
  await page.goto("/acme/scarab/run");
  await page.getByRole("button", { name: /^ci$/ }).click();
  const dialog = page.getByRole("dialog", { name: "Run ci" });
  await dialog.getByRole("button", { name: "Run" }).click();
  await expect(dialog.getByRole("alert")).toContainText("`main` moved to 89abcde since the form was read at 7c2e91d");
  await dialog.getByRole("button", { name: "Read the form again" }).click();
  await expect(dialog).toContainText("89abcde");
  await dialog.getByRole("button", { name: "Run" }).click();
  await expect(dialog).toHaveCount(0);
  expect((await dispatches(page)).map((b) => (b as { sha: string }).sha)).toEqual([MOCK_PIPELINE_SHA, MOVED_SHA]);
});

// The answer to the first request is lost: the dialog says that Run can be
// pressed again, the second request has the same key, and the run opens.
test("after a lost answer, Run sends the same request again and opens the run", async ({ page }) => {
  await page.addInitScript(() => {
    (window as unknown as { __scarabMockDispatchLost: number }).__scarabMockDispatchLost = 1;
  });
  await page.goto("/acme/scarab/run");
  await page.getByRole("button", { name: /^ci$/ }).click();
  const dialog = page.getByRole("dialog", { name: "Run ci" });
  await dialog.getByRole("button", { name: "Run" }).click();
  await expect(dialog.getByRole("alert")).toContainText("it cannot start a second run");
  await dialog.getByRole("button", { name: "Run" }).click();
  await expect(dialog).toHaveCount(0);
  await expect(page).toHaveURL(/\/acme\/scarab\/runs\/0190f8a2000071fb8c0099887766ccdd/);
  const keys = await page.evaluate(
    () => (window as unknown as { __scarabMockDispatchKeys?: string[] }).__scarabMockDispatchKeys ?? [],
  );
  expect(keys).toHaveLength(2);
  expect(keys[0]).toMatch(/^[0-9a-f]{32}$/);
  expect(keys[1]).toBe(keys[0]);
});

// "New run with these inputs" on a run of `main`: the form is read at main's
// latest commit, and the dispatch names main.
test("a new run with a run's inputs sends the run's branch", async ({ page }) => {
  await page.goto("/acme/scarab/runs/0190f8a2000071fb8c00e7a9b0c1d2e3");
  await page.getByRole("button", { name: "More run actions" }).click();
  await page.getByRole("menu", { name: "More run actions" }).getByRole("menuitem", { name: /New run with these inputs/ }).click();
  const dialog = page.getByRole("dialog", { name: "Run deploy" });
  await expect(dialog).toContainText("at the latest commit on main");
  await dialog.getByRole("radio", { name: "staging" }).click();
  await dialog.getByRole("textbox", { name: "image_tag" }).fill("sha-7c1e2d4");
  await dialog.getByRole("button", { name: "Run" }).click();
  await expect(dialog).toHaveCount(0);
  const [body] = (await dispatches(page)) as { ref: string; sha: string; pipeline: string }[];
  expect(body).toMatchObject({ ref: "refs/heads/main", sha: MOCK_PIPELINE_SHA, pipeline: "deploy" });
});

// A pull request's run records no branch: a new one names the head branch of
// the repository's own pull request, so it is not treated as fork code.
test("a new run from a pull request's Run sends its head branch", async ({ page }) => {
  await page.goto("/acme/scarab/runs/0190f8a2000071fb8c0099887766ccdd");
  await page.getByRole("button", { name: "More run actions" }).click();
  await page.getByRole("menu", { name: "More run actions" }).getByRole("menuitem", { name: /New run with these inputs/ }).click();
  const dialog = page.getByRole("dialog", { name: "Run release" });
  await expect(dialog).toContainText("at the latest commit on feat/shared-postgres");
  await dialog.getByRole("radio", { name: "beta" }).click();
  await dialog.getByRole("button", { name: "Run" }).click();
  await expect(dialog).toHaveCount(0);
  const [body] = (await dispatches(page)) as { ref: string }[];
  expect(body!.ref).toBe("refs/heads/feat/shared-postgres");
});

// A run treated as code from a fork starts the steps that declare secrets
// without them, and with no cloud identity credentials. The Run page says
// so in one notice, and so does each such step's pane
// (`__scarabMockSecretsWithheld` in src/mock/runs.ts marks the ENVIRONMENT
// GATE run and its `ship` step).
test("a run whose steps get no secrets says so, on the run and on the step", async ({ page }) => {
  await page.addInitScript(() => {
    (window as unknown as { __scarabMockSecretsWithheld: string }).__scarabMockSecretsWithheld = "ship";
  });
  await page.goto("/acme/scarab/runs/0190f8a2000071fb8c00e7a9b0c1d2e3");
  const notice = page.getByRole("status").filter({ hasText: "treated as code from a fork" });
  await expect(notice).toContainText("Withheld: secrets (ship); a cloud identity (ship).");
  await expect(notice).toContainText("start it from a branch or tag of this repository");
  await page.getByRole("button", { name: /^ship/ }).first().click();
  await expect(page.getByText("so this step gets none of the secrets it declares")).toBeVisible();
  await page.getByRole("button", { name: /^build/ }).first().click();
  await expect(page.getByText("so this step gets none of the secrets it declares")).toHaveCount(0);
});

// A file input: the picked file waits in a confirm card with the download
// warning until Upload is pressed; the run then names the Upload. The mock's
// upload endpoint answers from src/mock/runs.ts (`mockUpload`).
test("a file input is picked, confirmed, uploaded, and the run names the upload", async ({ page }) => {
  await page.goto("/acme/scarab/run");
  // The catalog row's name ends with its API pill ("release-notes API").
  await page.getByRole("button", { name: /^release-notes\b/ }).click();
  const dialog = page.getByRole("dialog", { name: "Run release-notes" });
  await expect(dialog).toContainText("Upload notes to start the run.");
  const chooser = page.waitForEvent("filechooser");
  await dialog.getByRole("button", { name: "Choose file" }).click();
  await (await chooser).setFiles({ name: "notes.md", mimeType: "text/markdown", buffer: Buffer.from("# 0.8.2\n") });
  await expect(dialog).toContainText("Upload this file?");
  await expect(dialog).toContainText("Anyone who can view this project's Runs will be able to download notes.md.");
  await dialog.getByRole("button", { name: "Upload", exact: true }).click();
  await expect(dialog.getByRole("button", { name: "Replace" })).toBeVisible();
  await dialog.getByRole("textbox", { name: "version" }).fill("0.8.2");
  await dialog.getByRole("button", { name: "Run" }).click();
  await expect(dialog).toHaveCount(0);
  const [body] = (await dispatches(page)) as { pipeline: string; params: Record<string, unknown> }[];
  expect(body).toMatchObject({ pipeline: "release-notes", params: { notes: { upload: "upl_mock1" }, version: "0.8.2" } });
});

// "New run with these inputs" on a run with a file: the file field starts
// folded on that run's file, linking the run whose page this was (#126,
// FILE_REUSED_RUN_ID in src/mock/runs.ts), and the run sends a reference to
// it, not the bytes.
test("a new run with a run's inputs reuses its file", async ({ page }) => {
  await page.goto("/acme/scarab/runs/0190f8a2000071fb8c00f11e5a7c9d42");
  await page.getByRole("tab", { name: /^Inputs/ }).click();
  await page.locator(".ri-bar").getByRole("button", { name: "New run with these inputs" }).click();
  const dialog = page.getByRole("dialog", { name: "Run release-notes" });
  const card = dialog.locator(".fp-done");
  await expect(card.getByRole("link", { name: "Run #126" })).toHaveAttribute(
    "href",
    "/acme/scarab/runs/0190f8a2000071fb8c00f11e5a7c9d42",
  );
  await expect(card).toContainText("release.md");
  await dialog.getByRole("button", { name: "Run" }).click();
  await expect(dialog).toHaveCount(0);
  const [body] = (await dispatches(page)) as { params: Record<string, unknown> }[];
  expect(body.params.notes).toEqual({ from_run: "0190f8a2000071fb8c00f11e5a7c9d42", param: "notes" });
});
