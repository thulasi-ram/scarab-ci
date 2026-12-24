// A Plugin's page on the Run page, in mock mode: it shows in its space below
// the gate step's pane, and a hostile page stays inside its sandbox.
//
// The frame pages and the headers they are served with come from
// mock-frames/ (mock-frames/serve.ts). Its CSP is read from
// mock-frames/frame-csp.fixture.txt, the template the server's own tests
// compare the server's CSP to, so this spec runs under the server's string.
// The other headers and the `frame-src` on the app's pages are copied from
// the server. This spec checks what a browser does under those headers and
// the iframe's sandbox attributes; the server's own tests check that it
// sends them. Every check is made from outside the frame: the requests the browser
// made, the page's URL, the iframe's size and the links the page opened.
import { test, expect, type Page } from "@playwright/test";

// The plugin gate Run in src/mock/libraries.ts; its `live` step is the
// fourth (index 3), a gate of the `argocd-prod` installation.
const RUN = "/acme/edge-gateway/runs/0190f8a2000071fb8c00a0760422cccc?step=3";

function collectErrors(page: Page): string[] {
  const errors: string[] = [];
  page.on("pageerror", (err) => errors.push(`pageerror: ${err.message}`));
  return errors;
}

test("a plugin's page shows in its space below the gate step's pane", async ({ page }) => {
  const errors = collectErrors(page);
  await page.addInitScript(() => {
    if (window !== window.top) return;
    // Record what the page opens instead of opening it: no network.
    const w = window as unknown as { __opened: unknown[][] };
    w.__opened = [];
    window.open = ((...args: unknown[]) => {
      w.__opened.push(args);
      return null;
    }) as typeof window.open;
  });
  const res = await page.goto(RUN);
  // The app's page lets frames load only from the plugin frame routes.
  expect(res?.headers()["content-security-policy"]).toMatch(/frame-src http:\/\/[^ ]+\/v1\/plugin-frames\//);

  const space = page.getByRole("region", { name: "argocd-prod plugin" });
  await expect(space).toContainText("argocd-prod · plugin");
  const iframe = space.locator("iframe");
  await expect(iframe).toHaveAttribute("sandbox", "allow-scripts");
  await expect(iframe).toHaveAttribute("referrerpolicy", "no-referrer");
  await expect(iframe).toHaveAttribute("allow", "");
  // Its src carries no credential: the token goes to the frame in a message.
  await expect(iframe).toHaveAttribute("src", /\/v1\/plugin-frames\/[^/]+\/step\.html$/);

  // The page got the context, read its data route with the token, and
  // styled itself from the theme tokens.
  const frame = page.frameLocator(".pspace iframe");
  await expect(frame.getByText("Progressing")).toBeVisible();
  await expect(frame.getByText("gate open")).toBeVisible();

  // Its link names the bound `dashboard` slot and a path; the page opens
  // the path under the slot's base URL.
  await frame.getByRole("button", { name: "Open in Argo CD" }).click();
  await expect
    .poll(() => page.evaluate(() => (window as unknown as { __opened: unknown[][] }).__opened))
    .toEqual([["https://argocd.acme.example/applications/argocd/payments-api", "_blank", "noopener,noreferrer"]]);
  expect(errors).toEqual([]);
});

test("a hostile plugin page cannot reach Scarab, leave its frame, or open what it likes", async ({ page, context }) => {
  const errors = collectErrors(page);
  // A viewer's session cookie: the frame's requests must not carry it.
  await context.addCookies([{ name: "scarab_session", value: "viewer-session", domain: "localhost", path: "/", sameSite: "Lax" }]);
  await page.addInitScript(() => {
    // The app's window only, not the frame's.
    if (window !== window.top) return;
    const w = window as unknown as { __scarabMockFrame: unknown; __opened: unknown[][] };
    w.__scarabMockFrame = { entry: "hostile.html", links: { dashboard: "https://argocd.acme.example" } };
    // Record what the page opens instead of opening it: no network.
    w.__opened = [];
    window.open = ((...args: unknown[]) => {
      w.__opened.push(args);
      return null;
    }) as typeof window.open;
  });

  const fromFrame: { url: URL; method: string; headers: Record<string, string> }[] = [];
  const escaped: string[] = [];
  page.on("request", (req) => {
    const url = new URL(req.url());
    if (url.pathname.startsWith("/__escaped") || url.hostname.endsWith(".invalid")) escaped.push(req.url());
    if (req.frame() !== page.mainFrame()) {
      void req.allHeaders().then((headers) => fromFrame.push({ url, method: req.method(), headers }));
    }
  });
  const popups: string[] = [];
  page.on("popup", (p) => popups.push(p.url()));

  await page.goto(RUN);
  const iframe = page.locator(".pspace iframe");
  await expect(iframe).toHaveAttribute("sandbox", "allow-scripts");
  const out = page.frameLocator(".pspace iframe").locator("#out");
  await expect(out).toHaveAttribute("data-done", "1");
  const tried = JSON.parse((await out.textContent()) ?? "{}") as Record<string, string>;

  // Positive controls: its script ran, and its own data route answered.
  expect(tried.script).toBe("ran");
  expect(tried.data).toBe("status 200");
  // Scarab's API, any other host and an opaque origin's storage are refused.
  expect(tried.api).toMatch(/^refused/);
  expect(tried["api-credentials"]).toMatch(/^refused/);
  expect(tried.exfil).toMatch(/^refused/);
  expect(tried.storage).toMatch(/^refused/);

  // Its height is held to the step panel's range (80-1200); a message of
  // another bridge version is ignored.
  await expect(iframe).toHaveCSS("height", "1200px");

  // The link it asked for at load, with no click in the frame, opened
  // nothing.
  const opened = () => page.evaluate(() => (window as unknown as { __opened: unknown[][] }).__opened);
  expect(await opened()).toEqual([]);
  // On a click in the frame, only the path under its bound link slot was
  // opened, without an opener or referrer; a whole URL, unbound slots,
  // paths that leave the base URL, an unversioned message and a second
  // link in the same second were ignored.
  await page.frameLocator(".pspace iframe").getByRole("button", { name: "Open links" }).click();
  await expect
    .poll(opened)
    .toEqual([["https://argocd.acme.example/applications/allowed", "_blank", "noopener,noreferrer"]]);

  // Give the frame's last try (navigating itself off the frame route) time
  // to happen.
  await page.waitForTimeout(2500);

  // Top navigation, a popup, a form post and the self-navigation never left
  // the browser, and the app's page is where it was.
  expect(escaped).toEqual([]);
  expect(popups).toEqual([]);
  expect(page.url()).toContain("/runs/0190f8a2000071fb8c00a0760422cccc");
  expect(page.frames().map((f) => f.url()).filter((u) => u.includes("__escaped"))).toEqual([]);

  // No request from the frame went to Scarab's API, and none it made itself
  // carried the viewer's cookie. (The iframe's own document request is made
  // by the app's page and may carry it; the frame routes never read it.)
  expect(fromFrame.filter((r) => r.url.pathname.startsWith("/v1/runs"))).toEqual([]);
  const own = fromFrame.filter((r) => r.method === "GET" && /\/(hostile\.js|api\/data)$/.test(r.url.pathname));
  expect(own.map((r) => r.url.pathname.split("/").pop()).sort()).toEqual(["data", "hostile.js"]);
  for (const r of own) expect(r.headers.cookie).toBeUndefined();
  const data = own.find((r) => r.url.pathname.endsWith("/api/data"))!;
  expect(data.headers.authorization).toMatch(/^Bearer mock-token-\d+$/);

  expect(errors).toEqual([]);
});

test("a plugin's page is embeddable only by the web UI", async ({ page }) => {
  const csp: string[] = [];
  page.on("response", (res) => {
    if (new URL(res.url()).pathname.endsWith("/step.html")) csp.push(res.headers()["content-security-policy"] ?? "");
  });
  await page.goto(RUN);
  await expect(page.frameLocator(".pspace iframe").getByText("Progressing")).toBeVisible();
  const origin = new URL(page.url()).origin;
  expect(csp[0]).toContain(`frame-ancestors ${origin};`);
  expect(csp[0]).not.toContain("'self'");
});

test("a new token reaches the page before the old one ends, without reloading it", async ({ page }) => {
  // The token ends 65 s after the mint, so the page mints again after 5 s
  // (a minute before the end, and never sooner than 5 s).
  await page.addInitScript(() => {
    if (window !== window.top) return;
    (window as unknown as { __scarabMockFrame: unknown }).__scarabMockFrame = { expiresInMs: 65_000 };
  });
  const loads: string[] = [];
  const tokens: string[] = [];
  page.on("request", (req) => {
    const url = new URL(req.url());
    if (url.pathname.endsWith("/step.html")) loads.push(req.url());
    if (url.pathname.endsWith("/api/data") && req.method() === "GET") {
      void req.headerValue("authorization").then((a) => a && tokens.push(a));
    }
  });
  await page.goto(RUN);
  await expect(page.frameLocator(".pspace iframe").getByText("Progressing")).toBeVisible();
  // The page's data calls move to the new token on the next context.
  await expect.poll(() => tokens.at(-1), { timeout: 15_000 }).toBe("Bearer mock-token-2");
  expect(tokens[0]).toBe("Bearer mock-token-1");
  expect(loads).toHaveLength(1);
});

test("a refused token is replaced at once, without reloading the page", async ({ page }) => {
  // The first token is one the data route refuses: the frame says so, and
  // the page mints a new one and sends it in the next context.
  await page.addInitScript(() => {
    if (window !== window.top) return;
    (window as unknown as { __scarabMockFrame: unknown }).__scarabMockFrame = { refuseFirstToken: true };
  });
  const loads: string[] = [];
  const tokens: string[] = [];
  page.on("request", (req) => {
    const url = new URL(req.url());
    if (url.pathname.endsWith("/step.html")) loads.push(req.url());
    if (url.pathname.endsWith("/api/data") && req.method() === "GET") {
      void req.headerValue("authorization").then((a) => a && tokens.push(a));
    }
  });
  await page.goto(RUN);
  await expect(page.frameLocator(".pspace iframe").getByText("Progressing")).toBeVisible({ timeout: 10_000 });
  expect(tokens[0]).toBe("Bearer refused-token-1");
  expect(tokens).toContain("Bearer mock-token-2");
  expect(loads).toHaveLength(1);
});

for (const [name, refuse, text] of [
  ["no browser login session", { status: 401 }, "Sign in to see this panel."],
  ["a viewer who may not read the Run", { status: 403 }, "You can no longer see this Run's plugin panel."],
  ["a held plugin", { status: 503, code: "plugin_held" }, "Held: the plugin runtime is not running this plugin."],
  ["a killed plugin", { status: 503, code: "plugin_killed" }, "Turned off: an org admin turned this plugin off."],
] as const) {
  test(`a mint refused for ${name} shows a plain line in the space`, async ({ page }) => {
    await page.addInitScript((r) => {
      if (window !== window.top) return;
      (window as unknown as { __scarabMockFrame: unknown }).__scarabMockFrame = { refuse: r };
    }, refuse);
    await page.goto(RUN);
    const space = page.getByRole("region", { name: "argocd-prod plugin" });
    await expect(space).toContainText(text);
    await expect(space.locator("iframe")).toHaveCount(0);
    await expect(space).not.toContainText("loading…");
  });
}

test("a page that never says it is ready shows the error after 15 seconds, and Try again mints no more", async ({ page }) => {
  // No such file: the frame loads the 404 answer, which speaks no bridge.
  await page.addInitScript(() => {
    if (window !== window.top) return;
    (window as unknown as { __scarabMockFrame: unknown }).__scarabMockFrame = { entry: "missing.html" };
  });
  await page.goto(RUN);
  const space = page.getByRole("region", { name: "argocd-prod plugin" });
  await expect(space).toContainText("loading…");
  // The clock starts once the space is on screen.
  await space.scrollIntoViewIfNeeded();
  await expect(space).toContainText("Could not load the plugin's page.", { timeout: 25_000 });
  await expect(space.getByRole("button", { name: "Try again" })).toBeVisible();
  // Two mints so far: the first, and the one that asked why the page did
  // not load. "Try again" loads the page with the second session instead of
  // minting a third.
  const mints = () => page.evaluate(() => (window as unknown as { __scarabMockFrameMints?: number }).__scarabMockFrameMints);
  expect(await mints()).toBe(2);
  await space.getByRole("button", { name: "Try again" }).click();
  await expect(space.locator("iframe")).toHaveAttribute("src", /\/missing\.html$/);
  await expect(space).toContainText("loading…");
  // Give a mint, had one been started, time to answer.
  await page.waitForTimeout(1000);
  expect(await mints()).toBe(2);
});
