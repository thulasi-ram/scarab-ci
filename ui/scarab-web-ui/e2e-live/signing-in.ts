// A person who signs in to the release through the in-cluster Forgejo, as
// deploy/kind/signed-in.sh has just switched it to.
import { expect, type Page } from "@playwright/test";

export function env(name: string): string {
  const v = process.env[name];
  if (!v) throw new Error(`${name} is not set; run this through \`just test e2e signed-in\``);
  return v;
}

const forgejoHost = new URL(env("SCARAB_TEST_FORGEJO_HTTPS_URL")).hostname;

/** What `test.use` needs for the sign-in. Forgejo's address resolves inside
 * the cluster only; its certificate is from the stack's own CA. */
export const THROUGH_FORGEJO = {
  launchOptions: {
    args: [`--host-resolver-rules=MAP ${forgejoHost} 127.0.0.1:${env("SCARAB_E2E_FORGEJO_TLS_PORT")}`],
  },
  ignoreHTTPSErrors: true,
};

/** Sign in through Forgejo for the first time, and come back to the page that
 * asked for it: Account › Security. */
export async function signIn(page: Page, person: string, password: string) {
  await page.goto("/settings/security");
  await page.getByRole("link", { name: "Sign in" }).click();
  await page.locator("#user_name").fill(person);
  await page.locator("#password").fill(password);
  await page.locator("#password").press("Enter");
  await page.locator("#authorize-app").click();
  await expect(page).toHaveURL(/\/settings\/security$/);
}

/** Add the person's first passkey, named `name`, from Account › Security: this
 * login is fresh, so nothing else is asked. The browser's authenticator is a
 * platform one that verifies its user and answers every prompt. */
export async function enrollPasskey(page: Page, name: string) {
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
  await page.getByRole("button", { name: "Add passkey" }).click();
  const add = page.getByRole("dialog", { name: "Add a passkey" });
  await add.getByRole("textbox", { name: "Passkey name" }).fill(name);
  await add.getByRole("button", { name: "Add passkey" }).click();
  await expect(page.getByText(`Passkey "${name}" added.`)).toBeVisible();
}
