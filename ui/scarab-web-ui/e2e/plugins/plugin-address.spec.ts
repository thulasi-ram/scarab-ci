// The readable address of a plugin endpoint, in mock mode: set and stopped on
// the plugin's page, a free one pointed at a plugin on Org settings › Plugins,
// and the consent page of an app that connects through one.
//
// Mock: `mcp-2` has an endpoint and no readable address; `mcp` is free since
// its plugin was removed, and 12 people were connected through it. Every
// page.goto reloads the app, so each test starts from that state.
import { test, expect } from "@playwright/test";

const MCP_2 = "/orgs/acme/settings/plugins/e07b5a92c6/manage";
const PREFIX = "https://scarab.example.com/v1/plugins/acme/";

test("a new address is set on the plugin's page, and stopping it makes it free", async ({ page }) => {
  await page.goto(MCP_2);
  const endpoint = page.getByRole("group", { name: "Endpoint mcp" });
  await expect(endpoint).toContainText(
    "https://scarab.example.com/v1/orgs/acme/plugin-installations/e07b5a92c6/endpoints/mcp",
  );
  await endpoint.getByRole("button", { name: "Set a readable address" }).click();
  const dialog = page.getByRole("dialog", { name: "Set a readable address" });
  const confirm = dialog.getByRole("button", { name: "Confirm with passkey" });
  const label = dialog.getByRole("textbox", { name: "Last part of the address" });
  await label.fill("Tools");
  await expect(dialog).toContainText("lowercase letters");
  await expect(confirm).toBeDisabled();
  await label.fill("tools");
  await confirm.click();
  await expect(dialog).toBeHidden();
  await expect(endpoint).toContainText(`${PREFIX}tools`);
  await expect(endpoint).toContainText("The long address keeps working. Nobody is connected through this one.");

  await endpoint.getByRole("button", { name: "Stop using this address" }).click();
  await page.getByRole("dialog", { name: "Stop using this address?" }).getByRole("button", { name: "Stop using it" }).click();
  await expect(endpoint.getByRole("button", { name: "Set a readable address" })).toBeVisible();
  await page.getByRole("link", { name: "Plugins", exact: true }).first().click();
  await expect(page.getByRole("table", { name: "Free addresses" })).toContainText("/v1/plugins/acme/tools");
});

test("a free address is pointed at the plugin installed since", async ({ page }) => {
  await page.goto("/orgs/acme/settings/plugins");
  const free = page.getByRole("table", { name: "Free addresses" });
  await expect(free).toContainText("/v1/plugins/acme/mcp");
  await free.getByRole("button", { name: "Point mcp at a plugin" }).click();
  const dialog = page.getByRole("dialog", { name: "Point this address at another plugin" });
  await expect(dialog).toContainText("12 people have to authorize again. Their app keeps the same address.");
  // Only plugins with an endpoint are offered.
  await expect(dialog.getByRole("radio")).toHaveCount(1);
  await dialog.getByRole("radio", { name: /mcp-2/ }).check();
  await dialog.getByRole("button", { name: "Confirm with passkey" }).click();
  await expect(dialog).toBeHidden();
  await expect(free).toBeHidden();
  await page.getByRole("link", { name: "mcp-2", exact: true }).click();
  await expect(page.getByRole("group", { name: "Endpoint mcp" })).toContainText(`${PREFIX}mcp`);
});

const consent = (state: string) =>
  "/oauth/authorize?" +
  new URLSearchParams({
    response_type: "code",
    client_id: "https://claude.ai/oauth/mcp-client",
    redirect_uri: "https://claude.ai/api/mcp/auth_callback",
    code_challenge: "abc",
    code_challenge_method: "S256",
    resource: `${PREFIX}mcp`,
    state,
  }).toString();

test("the consent page warns first, and shows the new plugin when the address moved meanwhile", async ({ page }) => {
  await page.goto(consent("moved"));
  await expect(page.getByRole("heading", { name: "Connect claude.ai to acme?" })).toBeVisible();
  await expect(page.getByText("It will act as you, through plugin mcp-2 in acme.")).toBeVisible();
  const text = await page.locator("section.page").innerText();
  const warning = "Only continue if you started this yourself. If someone sent you this link, you would be giving them your access.";
  expect(text.replace(/\s+/g, " ")).toMatch(new RegExp(`^Connect claude\\.ai to acme\\? ${warning.replaceAll(".", "\\.")}`));

  await page.getByRole("button", { name: "Authorize with passkey" }).click();
  await expect(page.getByText("so nothing was granted")).toBeVisible();
  await expect(page.getByText("It will act as you, through plugin mcp-3 in acme.")).toBeVisible();
  await expect(page).toHaveURL(/\/oauth\/authorize/);
  await page.getByRole("button", { name: "Authorize with passkey" }).click();
  await expect(page).toHaveURL(/\/settings\/profile/);
});
