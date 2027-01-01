// A person who signs in and has no role, against the real server with login on
// (deploy/kind/signed-in.sh): what they are told, how an owner finds them and
// gives them a role, and that they read from then on without signing in again.
import { test, expect, type Page } from "@playwright/test";
import { THROUGH_FORGEJO, enrollPasskey, env, signIn } from "./signing-in";

const org = env("SCARAB_E2E_UI_ORG");
const repo = env("SCARAB_E2E_UI_REPO");
const newcomer = env("SCARAB_E2E_NEWCOMER");
const password = env("SCARAB_E2E_PERSON_PASSWORD");
const handle = `forgejo:${newcomer}`;

test.use(THROUGH_FORGEJO);

/** The status of the repository's Runs, read with the page's session. */
async function runsStatus(page: Page) {
  return (await page.request.get(`/v1/repos/${org}/${repo}/runs`)).status();
}

test("a person with no role reads nothing until an owner gives them one", async ({ page, browser, baseURL }) => {
  await signIn(page, newcomer, password);
  await page.goto("/");
  const told = page.getByRole("status").filter({ hasText: "You have no role yet" });
  await expect(told).toContainText(handle);
  await page.goto(`/${org}/${repo}`);
  await expect(told).toBeVisible();
  expect(await runsStatus(page)).toBe(403);

  // An owner of the server finds them among the people who signed in, and the
  // role is given once the owner's passkey confirms it.
  const context = await browser.newContext({ baseURL, ignoreHTTPSErrors: true });
  const owner = await context.newPage();
  await signIn(owner, env("SCARAB_E2E_GIVER"), password);
  await enrollPasskey(owner, "giver key");
  await owner.goto(`/orgs/${org}/settings/members?view=signed-in`);
  await owner
    .getByRole("table", { name: "Signed in, no role" })
    .getByRole("row")
    .filter({ hasText: handle })
    .getByRole("button", { name: "Grant role" })
    .click();
  const grant = owner.getByRole("dialog", { name: "Grant role" });
  await grant.getByRole("combobox", { name: "Role" }).click();
  await owner.getByRole("listbox").getByRole("option").getByText("Reader", { exact: true }).click();
  await grant.getByRole("button", { name: "Grant role" }).click();
  await owner
    .getByRole("dialog", { name: "Confirm it's you" })
    .getByRole("button", { name: "Confirm with passkey" })
    .click();
  await expect(owner.getByText(`${handle} is Reader on all of ${org}.`)).toBeVisible();
  await context.close();

  // The same session reads.
  await page.goto("/");
  await expect(page.locator(`a.repo-row[href="/${org}/${repo}"]`)).toBeVisible();
  await expect(told).toHaveCount(0);
  await page.goto(`/${org}/${repo}`);
  await expect(page.getByRole("group", { name: "Status" })).toBeVisible();
  await expect(told).toHaveCount(0);
  expect(await runsStatus(page)).toBe(200);
});
