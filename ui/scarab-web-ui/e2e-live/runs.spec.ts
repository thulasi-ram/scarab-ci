// Whole paths from the web UI through the real server to a Pod. The mock
// specs (../e2e) cannot see a request that admission, an Environment's rules
// or the secret store refuses.
//
// deploy/kind/forgejo.sh seeds the repository and its two pipelines, and
// deploy/kind/e2e.sh passes the org's connection.
import { createHash, randomUUID } from "node:crypto";
import { test, expect, type APIRequestContext, type Page } from "@playwright/test";

function env(name: string): string {
  const v = process.env[name];
  if (!v) throw new Error(`${name} is not set; run these through \`just test e2e web-ui\``);
  return v;
}

const org = env("SCARAB_E2E_UI_ORG");
const repo = env("SCARAB_E2E_UI_REPO");
const connection = env("SCARAB_E2E_UI_CONNECTION");

// New for every run of the suite, so a value an earlier run stored fails.
const greeting = `hello-${randomUUID()}`;
const token = randomUUID();
const tokenDigest = createHash("sha256").update(token).digest("hex").slice(0, 16);

const RUN_ENDS = { timeout: 180_000 };

async function send(request: APIRequestContext, method: "POST" | "PUT", path: string, data: unknown) {
  const res = await request.fetch(path, { method, data });
  expect(res.ok(), `${method} ${path}: ${res.status()} ${await res.text()}`).toBe(true);
}

const badge = (page: Page) => page.locator(".rh-state .pill");
const stepNode = (page: Page, id: string) => page.getByRole("button", { name: new RegExp(`^${id}\\b`) });

/** Start `pipeline` on the default branch from the Run pipeline page; ends on
 * the new Run's page. */
async function startFromUi(page: Page, pipeline: string, inputs: Record<string, string> = {}) {
  await page.goto(`/${org}/${repo}/run`);
  // A pipeline this person ran before is in the list twice.
  await page.getByRole("button", { name: pipeline, exact: true }).first().click();
  const form = page.getByRole("region", { name: "Run", exact: true });
  for (const [name, value] of Object.entries(inputs)) {
    await form.getByRole("textbox", { name }).fill(value);
  }
  await form.getByRole("button", { name: `Run ${pipeline}`, exact: true }).click();
  await expect(page).toHaveURL(new RegExp(`/${org}/${repo}/runs/[^/?]+`));
}

/** The id the `show` Step printed for its Pod, once the open try's log has the
 * line with this suite's input and secret. */
async function podOfShownTry(page: Page): Promise<string> {
  await stepNode(page, "show").click();
  const line = page.locator(".lgtx", { hasText: `greeting=${greeting} token=${tokenDigest} pod=` });
  await expect(line, "the Step got the input and the secret").toBeVisible();
  return (await line.innerText()).split("pod=")[1]!.trim();
}

test.beforeAll(async ({ playwright, baseURL }) => {
  const request = await playwright.request.newContext({ baseURL });
  const index = await request.get("/");
  expect(
    index.headers()["content-type"] ?? "",
    "the release serves no web UI: up.sh staged none (npm missing, or SCARAB_KIND_SKIP_UI=1)",
  ).toContain("text/html");

  await send(request, "POST", `/v1/connections/${connection}/repos`, { owner: org, name: repo });
  const environment = `/v1/orgs/${org}/environments/verify-ui`;
  await send(request, "PUT", environment, {});
  await send(request, "PUT", `${environment}/eligibility`, { all_projects: true });
  await send(request, "PUT", `${environment}/protection`, { allowed_refs: ["refs/heads/main"] });
  await send(request, "POST", "/v1/secrets", { org, environment: "verify-ui", name: "UI_TOKEN", value: token });
  await request.dispose();
});

test("a run started from the UI in a branch-limited Environment has its input and secret, and so has its rerun", async ({
  page,
}) => {
  await startFromUi(page, "deploy", { greeting });
  await expect(badge(page)).toHaveText("succeeded", RUN_ENDS);
  const firstPod = await podOfShownTry(page);

  await page.getByRole("button", { name: "Rerun from here" }).click();
  await page
    .getByRole("dialog", { name: "Rerun from show?" })
    .getByRole("button", { name: /^Rerun( 1 step)?$/ })
    .click();
  // The badge still reads `succeeded` for a moment after the click, so the new
  // Pod's line comes first.
  await expect(
    page.getByRole("group", { name: "Versions" }).getByRole("button", { name: /^v2 latest/ }),
  ).toBeVisible();
  await expect(async () => {
    expect(await podOfShownTry(page), "the rerun's own Pod printed the line").not.toBe(firstPod);
  }).toPass(RUN_ENDS);
  await expect(badge(page)).toHaveText("succeeded", RUN_ENDS);
});

test("a gate approved from the UI releases the step after it", async ({ page }) => {
  await startFromUi(page, "gate");
  await expect(badge(page)).toHaveText("suspended", RUN_ENDS);
  await page.locator(".gate-bar").getByRole("button", { name: "Approve" }).click();
  await expect(badge(page)).toHaveText("succeeded", RUN_ENDS);
  expect(await triesOf(page, "after")).toBe(1);
});

test("a gate rejected from the UI ends the run and the step after it never starts", async ({ page }) => {
  await startFromUi(page, "gate");
  await expect(badge(page)).toHaveText("suspended", RUN_ENDS);
  const bar = page.locator(".gate-bar");
  await bar.getByRole("button", { name: "Reject", exact: true }).click();
  await bar.getByRole("textbox", { name: "reason for rejecting approve" }).fill("not today");
  await bar.getByRole("button", { name: "Reject gate" }).click();
  await expect(badge(page)).toHaveText("rejected", RUN_ENDS);
  expect(await triesOf(page, "after")).toBe(0);
});

/** How many tries the server recorded for a step of the Run on the page. */
async function triesOf(page: Page, step: string): Promise<number> {
  const id = new URL(page.url()).pathname.split("/").pop();
  const res = await page.request.get(`/v1/runs/${id}`);
  expect(res.ok(), `GET the run: ${res.status()}`).toBe(true);
  const run = (await res.json()) as { steps: { id: string; attempts: number }[] };
  return run.steps.find((s) => s.id === step)!.attempts;
}
