// Global setup: load the app once before any spec runs.
//
// The Vite dev server transforms each module on its first request. A cold
// first load of `/` fetches about 245 modules (the mock entry, then App and
// everything it imports) and takes about 3 s on an idle laptop, against about
// 0.4 s once they are transformed. On a CI runner, with two workers loading
// at once, the first specs passed the 5 s expect timeout before the app had
// mounted. Loading the page here, until the network is quiet, transforms the
// whole module graph before the first spec starts.
//
// This only warms the server; it asserts nothing about the app. A page that
// fails to boot is reported by boot.spec.ts, not here.
import { chromium, type FullConfig } from "@playwright/test";

export default async function warmServer(config: FullConfig) {
  const baseURL = config.projects[0]?.use.baseURL;
  if (!baseURL) return;
  const browser = await chromium.launch();
  try {
    const page = await browser.newPage();
    // `networkidle`: every module request, the dynamic imports included, has
    // finished. The mock serves the API in the page, so nothing else keeps the
    // network busy.
    await page.goto(baseURL, { waitUntil: "networkidle", timeout: 120_000 });
  } finally {
    await browser.close();
  }
}
