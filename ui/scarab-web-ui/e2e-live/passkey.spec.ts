// Passkey step-up in a real browser against the real server, which
// deploy/kind/signed-in.sh has just switched to login through the in-cluster
// Forgejo. The ceremony's JSON crosses three parties (the browser, the page,
// the server), and the server's own tests stand in for the first two.
import { test, expect } from "@playwright/test";
import { THROUGH_FORGEJO, enrollPasskey, env, signIn } from "./signing-in";

const org = env("SCARAB_E2E_UI_ORG");

test.use(THROUGH_FORGEJO);

test("a person signs in, enrolls a passkey, and confirms a secret write with it", async ({ page }) => {
  await signIn(page, env("SCARAB_E2E_PERSON"), env("SCARAB_E2E_PERSON_PASSWORD"));
  await enrollPasskey(page, "e2e key");

  // A secret write is refused until the passkey confirms it; the page then
  // sends it again by itself.
  const secret = `STEP_UP_${Date.now()}`;
  await page.goto(`/orgs/${org}/settings/secrets`);
  const secrets = page.locator("section.page");
  await secrets.getByRole("button", { name: "New secret" }).click();
  const form = page.getByRole("dialog", { name: "New secret" });
  await form.getByRole("textbox", { name: "Name" }).fill(secret);
  await form.getByLabel("Value", { exact: true }).fill("confirmed with a passkey");
  await form.getByRole("button", { name: "Save" }).click();

  const stepUp = page.getByRole("dialog", { name: "Confirm it's you" });
  await expect(stepUp).toContainText("Write a secret");
  await expect(secrets.getByRole("button", { name: new RegExp(secret) })).toHaveCount(0);
  await stepUp.getByRole("button", { name: "Confirm with passkey" }).click();
  await expect(secrets.getByRole("button", { name: new RegExp(secret) })).toBeVisible();
});
