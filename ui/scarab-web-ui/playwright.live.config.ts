// The browser cases against the real server (`just test e2e`, the `web-ui`
// pass of deploy/kind/e2e.sh). The other config, playwright.config.ts, runs the
// UI against its built-in mock data; this one loads the UI the release serves
// and starts real Runs, so a request the server refuses fails here.
//
// One worker and no retries: a Run takes a real Pod, and a red run is a bug.
import { defineConfig, devices } from "@playwright/test";

const url = process.env.SCARAB_E2E_URL;
if (!url) throw new Error("SCARAB_E2E_URL is not set; run these through `just test e2e web-ui`");

export default defineConfig({
  testDir: "e2e-live",
  outputDir: "test-results/live",
  workers: 1,
  retries: 0,
  forbidOnly: !!process.env.CI,
  reporter: "list",
  // Two Runs, one Pod each, at most.
  timeout: 300_000,
  expect: { timeout: 20_000 },
  use: {
    baseURL: url,
    screenshot: "only-on-failure",
  },
  projects: [{ name: "chromium", use: { ...devices["Desktop Chrome"] } }],
});
