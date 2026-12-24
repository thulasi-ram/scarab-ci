// Passkey step-up in a real browser against the real server, which
// deploy/kind/signed-in.sh has just switched to login through the in-cluster
// Forgejo. The ceremony's JSON crosses three parties (the browser, the page,
// the server), and the server's own tests stand in for the first two.
import { test, expect } from "@playwright/test";

function env(name: string): string {
  const v = process.env[name];
  if (!v) throw new Error(`${name} is not set; run this through \`just test e2e signed-in\``);
  return v;
}

const org = env("SCARAB_E2E_UI_ORG");
const person = env("SCARAB_E2E_PERSON");
const password = env("SCARAB_E2E_PERSON_PASSWORD");
const forgejoHost = new URL(env("SCARAB_TEST_FORGEJO_HTTPS_URL")).hostname;

test.use({
  // Forgejo's address resolves inside the cluster only; its certificate is from
  // the stack's own CA.
  launchOptions: {
    args: [`--host-resolver-rules=MAP ${forgejoHost} 127.0.0.1:${env("SCARAB_E2E_FORGEJO_TLS_PORT")}`],
  },
  ignoreHTTPSErrors: true,
});

test("a person signs in, enrolls a passkey, and confirms a secret write with it", async ({ page }) => {
  // Sign in through Forgejo, and come back to the page that asked for it.
  await page.goto("/settings/security");
  await page.getByRole("link", { name: "Sign in" }).click();
  await page.locator("#user_name").fill(person);
  await page.locator("#password").fill(password);
  await page.locator("#password").press("Enter");
  await page.locator("#authorize-app").click();
  await expect(page).toHaveURL(/\/settings\/security$/);

  // The browser's authenticator: a platform one that verifies its user and
  // answers every prompt.
  const cdp = await page.context().newCDPSession(page);
  await cdp.send("WebAuthn.enable");
  await cdp.send("WebAuthn.addVirtualAuthenticator", {
    options: {
      protocol: "ctap2",
      transport: "internal",
      hasResidentKey: true,
      hasUserVerification: true,
      isUserVerified: true,
      automaticPresenceSimulation: true,
    },
  });

  // The first passkey: this login is fresh, so nothing else is asked.
  await page.locator("#security").getByRole("button", { name: "Add passkey" }).click();
  const add = page.getByRole("dialog", { name: "Add a passkey" });
  await add.getByRole("textbox", { name: "Passkey name" }).fill("e2e key");
  await add.getByRole("button", { name: "Add passkey" }).click();
  await expect(page.getByText('Passkey "e2e key" added.')).toBeVisible();

  // A secret write is refused until the passkey confirms it; the page then
  // sends it again by itself.
  const secret = `STEP_UP_${Date.now()}`;
  await page.goto(`/orgs/${org}/settings/secrets`);
  const panel = page.locator(".panel", { hasText: `Org secrets · ${org}` });
  await panel.getByRole("button", { name: "New secret" }).click();
  const form = page.getByRole("dialog", { name: "New secret" });
  await form.getByRole("textbox", { name: "Name" }).fill(secret);
  await form.getByLabel("Value").fill("confirmed with a passkey");
  await form.getByRole("button", { name: "Save" }).click();

  const stepUp = page.getByRole("dialog", { name: "Confirm it's you" });
  await expect(stepUp).toContainText("Write a secret");
  await expect(panel.getByRole("button", { name: new RegExp(secret) })).toHaveCount(0);
  await stepUp.getByRole("button", { name: "Confirm with passkey" }).click();
  await expect(panel.getByRole("button", { name: new RegExp(secret) })).toBeVisible();
});
