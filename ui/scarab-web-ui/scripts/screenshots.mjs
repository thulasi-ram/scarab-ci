// The committed UI screenshots, captured from the mock UI (src/mock/, the
// "acme" fixture) with Playwright. `just docs screenshots` runs it.
//
//   node scripts/screenshots.mjs           # capture: overwrite every committed screenshot
//   node scripts/screenshots.mjs check     # compare a fresh capture with the committed files
//
// SHOTS lists every screenshot the README and the docs site show, at the size
// it is committed in. Every shot uses the same look (THEME and PALETTE below). One capture can be committed at several paths
// (the README and the docs site share two). `clip` ([x, y, width, height])
// commits a part of the page, and `scale` captures at that many pixels per CSS
// pixel, for a picture the docs show in a narrow column. `check` writes the fresh capture
// and a diff image per file to target/release-screenshots/ (or $SCREENSHOT_OUT)
// and exits 1 when any file drifted: a different size, or more than
// MAX_RATIO of its pixels differing by more than CHANNEL_DELTA in a channel.
// The tolerance absorbs JPEG re-encoding and font antialiasing, not UI changes.
//
// The clock is fixed, so "6m ago" and running durations render the same on
// every capture. The mock's `?theme=` and `?palette=` pin the look.
import { chromium } from "@playwright/test";
import { spawn } from "node:child_process";
import { mkdirSync, readFileSync, writeFileSync, existsSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const ui = resolve(here, "..");
const repo = resolve(ui, "../..");

const PORT = Number(process.env.SCREENSHOT_PORT ?? 4174);
const BASE = `http://127.0.0.1:${PORT}`;
const CHANNEL_DELTA = Number(process.env.SCREENSHOT_CHANNEL_DELTA ?? 48);
const MAX_RATIO = Number(process.env.SCREENSHOT_MAX_RATIO ?? 0.002);
const QUALITY = 80;
const CLOCK = new Date("2026-07-22T12:00:00Z");

// The docs show the UI in the light Mono palette. Every capture pins both.
const THEME = "light";
const PALETTE = "mono";

// The run the README's run view shows (RUN_ID in src/mock/runs.ts).
const RUN_ID = "0190f8a2000071fb8c0011223344aabb";
// The run that reused an earlier run's file (FILE_REUSED_RUN_ID in
// src/mock/runs.ts).
const FILE_REUSED_RUN_ID = "0190f8a2000071fb8c00f11e5a7c9d42";
// The run with a shared database, a rerun and a manual gate (RICH_RUN_ID in
// src/mock/runs.ts).
const RICH_RUN_ID = "0190f8a2000071fb8c0099887766ccdd";

/** A list of acme's repositories, as the dashboard keeps its own in the browser
 * (src/visited.ts). */
const repos = (...names) => JSON.stringify(names.map((project) => ({ org: "acme", project })));

const SHOTS = [
  {
    name: "dashboard",
    // The whole dashboard: a short inbox, the pinned and visited rows, and
    // the repository list down to its last row.
    path: "/?gates=few",
    size: [1485, 1390],
    storage: {
      "scarab-pinned-repos": repos("scarab", "billing"),
      "scarab-visited-repos": repos("orders-api", "inventory-svc", "edge-gateway", "messaging"),
    },
    files: ["docs/assets/screenshots/dashboard.jpg", "ui/scarab-docs-ui/src/assets/dashboard.jpg"],
  },
  {
    name: "run-detail",
    path: `/acme/scarab/runs/${RUN_ID}`,
    size: [1485, 812],
    files: ["docs/assets/screenshots/run-detail.jpg", "ui/scarab-docs-ui/src/assets/run-detail.jpg"],
  },
  {
    // usage/environments.mdx: the New environment dialog (org Settings,
    // Environments section).
    name: "environments",
    path: "/orgs/acme/settings/environments",
    size: [1485, 812],
    files: ["ui/scarab-docs-ui/src/assets/environments.jpg"],
    async act(page) {
      await page.getByRole("button", { name: "New environment" }).click();
      await page.getByPlaceholder("production, staging, prod-eu").fill("production-eu");
    },
  },
  {
    // usage/secrets.mdx: the New secret dialog on a repository's
    // Settings › Secrets.
    name: "secrets",
    path: "/acme/scarab?tab=settings&section=secrets",
    size: [1562, 784],
    files: ["ui/scarab-docs-ui/src/assets/secrets.jpg"],
    async act(page) {
      await page.getByRole("button", { name: "New secret" }).first().click();
      await page.getByPlaceholder("NAME").fill("NPM_PUBLISH_TOKEN");
      await page.getByPlaceholder("value (write-only)").fill("x".repeat(24));
    },
  },
  {
    // get-started/deploy-helm.mdx: the Connections tab of a plugin's
    // page (argocd: default, staging and a suspended qa).
    name: "plugin-connections",
    path: "/orgs/acme/settings/plugins/4f2a1c9e7b/manage?tab=connections",
    size: [1485, 812],
    files: ["ui/scarab-docs-ui/src/assets/plugin-connections.jpg"],
    async act(page) {
      await page.getByRole("region", { name: "Connection slot argocd" }).waitFor();
    },
  },
  {
    // usage/file-parameters.mdx: a picked file on the Run pipeline page, waiting
    // for Upload, with the download warning.
    name: "file-input-confirm",
    path: "/acme/scarab/run",
    size: [1485, 980],
    files: ["ui/scarab-docs-ui/src/assets/file-input-confirm.jpg"],
    async act(page) {
      await page.getByRole("button", { name: "release-notes", exact: true }).click();
      const chooser = page.waitForEvent("filechooser");
      await page.getByRole("button", { name: "Choose file" }).click();
      await (await chooser).setFiles({
        name: "release-notes-0.8.2.md",
        mimeType: "text/markdown",
        buffer: Buffer.from("# 0.8.2\n\n".repeat(200)),
      });
      await page.getByRole("textbox", { name: "version" }).fill("0.8.2");
      // The clicks may have scrolled the page, and the pointer lights a button.
      await page.mouse.move(0, 0);
      await page.evaluate(() => window.scrollTo(0, 0));
    },
  },
  {
    // usage/file-parameters.mdx: "New run with these inputs" on a run with a
    // file: the file comes along from that run.
    name: "file-input-run-again",
    path: `/acme/scarab/runs/${FILE_REUSED_RUN_ID}`,
    size: [1485, 812],
    files: ["ui/scarab-docs-ui/src/assets/file-input-run-again.jpg"],
    async act(page) {
      // The Inputs tab's bar holds the button; the header's is "New run".
      await page.getByRole("tab", { name: /^Inputs/ }).click();
      await page.locator(".ri-bar").getByRole("button", { name: "New run with these inputs" }).click();
      const dialog = page.getByRole("dialog", { name: "Run release-notes" });
      await dialog.waitFor();
      // The file field folds to the earlier run's file, linking that run.
      await dumpOnTimeout(dialog, () =>
        dialog.locator(".fp-done").getByRole("link", { name: "Run #126" }).waitFor(),
      );
    },
  },
  {
    // usage/file-parameters.mdx: the Run page's Files table with Download.
    name: "file-input-run-page",
    path: `/acme/scarab/runs/${FILE_REUSED_RUN_ID}`,
    size: [1485, 812],
    files: ["ui/scarab-docs-ui/src/assets/file-input-run-page.jpg"],
    async act(page) {
      await page.getByRole("tab", { name: /^Inputs/ }).click();
      await page.locator(".ri-files").getByRole("link", { name: "Download" }).waitFor();
    },
  },
  {
    // articles/four-bugs-from-a-model-checker.md: a pull request's run with a
    // shared database and a rerun, waiting for Approve or Reject.
    name: "chronicle-run",
    path: `/acme/scarab/runs/${RICH_RUN_ID}`,
    size: [1160, 1000],
    clip: [0, 100, 1160, 756],
    scale: 2,
    files: ["ui/scarab-docs-ui/src/assets/chronicle-run.jpg"],
  },
  {
    // articles/ci-server-restart.md: a step that passed on an automatic retry.
    name: "chronicle-tries",
    path: `/acme/scarab/runs/${RICH_RUN_ID}`,
    size: [1000, 1400],
    clip: [36, 850, 928, 391],
    scale: 2,
    files: ["ui/scarab-docs-ui/src/assets/chronicle-tries.jpg"],
    async act(page) {
      await page.getByText("build", { exact: true }).first().click();
      await page.mouse.move(0, 0);
    },
  },
  {
    // articles/forgejo-ci-on-kubernetes.md: the form that adds a Forgejo.
    name: "chronicle-forgejo",
    path: "/orgs/acme/settings/connections",
    size: [1100, 840],
    clip: [230, 70, 640, 645],
    scale: 2,
    files: ["ui/scarab-docs-ui/src/assets/chronicle-forgejo.jpg"],
    async act(page) {
      await page.getByRole("button", { name: "Add forge connection" }).click();
      await page.getByText("Forgejo or Codeberg").click();
      await page.getByPlaceholder("https://codeberg.org").fill("https://git.acme.dev");
      await page.getByPlaceholder("token (write-only)").fill("x".repeat(24));
    },
  },
];

/** Where a file-input capture writes the dialog's HTML when a wait in it
 * times out, so the next run shows what rendered. */
const DIALOG_DUMP = process.env.SCREENSHOT_DIALOG_DUMP ?? join(repo, "target", "screenshot-dialog.html");

/** Run `wait`; on a failure, write `dialog`'s outerHTML to DIALOG_DUMP, then
 * rethrow. */
async function dumpOnTimeout(dialog, wait) {
  try {
    await wait();
  } catch (e) {
    try {
      mkdirSync(dirname(DIALOG_DUMP), { recursive: true });
      writeFileSync(DIALOG_DUMP, await dialog.evaluate((el) => el.outerHTML));
      console.error(`wrote the dialog's HTML to ${DIALOG_DUMP}`);
    } catch {
      /* no dialog to dump */
    }
    throw e;
  }
}

function startServer() {
  const child = spawn("npm", ["run", "dev:mock", "--", "--host", "127.0.0.1", "--port", String(PORT), "--strictPort"], {
    cwd: ui,
    detached: true,
    stdio: ["ignore", "ignore", "inherit"],
  });
  const stop = () => {
    try {
      process.kill(-child.pid, "SIGTERM");
    } catch {
      /* already gone */
    }
  };
  process.on("exit", stop);
  return { child, stop };
}

async function waitForServer(child) {
  const deadline = Date.now() + 60_000;
  while (Date.now() < deadline) {
    if (child.exitCode !== null) throw new Error(`the mock UI server exited (${child.exitCode})`);
    try {
      const res = await fetch(BASE);
      if (res.ok) return;
    } catch {
      /* not up yet */
    }
    await new Promise((r) => setTimeout(r, 250));
  }
  throw new Error(`the mock UI server did not answer on ${BASE} within 60 s`);
}

async function capture(browser, shot) {
  const [width, height] = shot.size;
  const context = await browser.newContext({
    viewport: { width, height },
    deviceScaleFactor: shot.scale ?? 1,
    colorScheme: THEME,
    reducedMotion: "reduce",
  });
  const page = await context.newPage();
  await page.clock.setFixedTime(CLOCK);
  await page.addInitScript((stored) => {
    for (const [key, value] of Object.entries(stored)) localStorage.setItem(key, value);
  }, shot.storage ?? {});
  const sep = shot.path.includes("?") ? "&" : "?";
  await page.goto(`${BASE}${shot.path}${sep}theme=${THEME}&palette=${PALETTE}`, { waitUntil: "networkidle" });
  await page.evaluate(() => document.fonts.ready);
  if (shot.act) await shot.act(page);
  await page.waitForTimeout(500);
  const [x, y, clipWidth, clipHeight] = shot.clip ?? [0, 0, width, height];
  const clip = { x, y, width: clipWidth, height: clipHeight };
  const jpeg = await page.screenshot({ type: "jpeg", quality: QUALITY, animations: "disabled", clip });
  await context.close();
  return jpeg;
}

// Decode both JPEGs in the browser (no image library needed) and count the
// pixels whose largest channel difference exceeds CHANNEL_DELTA. Returns the
// count, the sizes, and a PNG that paints those pixels red over a dimmed copy
// of the committed image.
async function compare(page, committed, fresh) {
  return page.evaluate(
    async ({ a, b, delta }) => {
      const load = async (b64) => {
        const img = new Image();
        img.src = `data:image/jpeg;base64,${b64}`;
        await img.decode();
        return img;
      };
      const [ia, ib] = [await load(a), await load(b)];
      const sizes = [
        [ia.naturalWidth, ia.naturalHeight],
        [ib.naturalWidth, ib.naturalHeight],
      ];
      if (sizes[0][0] !== sizes[1][0] || sizes[0][1] !== sizes[1][1]) {
        return { sizes, differing: -1, total: 0, diff: null };
      }
      const [w, h] = sizes[0];
      const pixels = (img) => {
        const c = document.createElement("canvas");
        c.width = w;
        c.height = h;
        const ctx = c.getContext("2d");
        ctx.drawImage(img, 0, 0);
        return ctx.getImageData(0, 0, w, h);
      };
      const pa = pixels(ia).data;
      const pb = pixels(ib).data;
      const out = document.createElement("canvas");
      out.width = w;
      out.height = h;
      const octx = out.getContext("2d");
      const od = octx.createImageData(w, h);
      let differing = 0;
      for (let i = 0; i < pa.length; i += 4) {
        const d = Math.max(
          Math.abs(pa[i] - pb[i]),
          Math.abs(pa[i + 1] - pb[i + 1]),
          Math.abs(pa[i + 2] - pb[i + 2]),
        );
        if (d > delta) {
          differing++;
          od.data.set([255, 0, 0, 255], i);
        } else {
          od.data.set([pa[i] >> 2, pa[i + 1] >> 2, pa[i + 2] >> 2, 255], i);
        }
      }
      octx.putImageData(od, 0, 0);
      return { sizes, differing, total: w * h, diff: out.toDataURL("image/png").split(",")[1] };
    },
    { a: committed.toString("base64"), b: fresh.toString("base64"), delta: CHANNEL_DELTA },
  );
}

async function main() {
  const mode = process.argv[2] ?? "capture";
  if (mode !== "capture" && mode !== "check") {
    console.error("usage: node scripts/screenshots.mjs [capture|check]");
    process.exit(2);
  }
  const outDir = resolve(process.env.SCREENSHOT_OUT ?? join(repo, "target", "release-screenshots"));
  const server = startServer();
  let browser;
  let drifted = 0;
  let files = 0;
  try {
    await waitForServer(server.child);
    browser = await chromium.launch();
    const scratch = await browser.newPage();
    if (mode === "check") mkdirSync(outDir, { recursive: true });
    for (const shot of SHOTS) {
      const fresh = await capture(browser, shot);
      if (mode === "capture") {
        for (const f of shot.files) {
          writeFileSync(join(repo, f), fresh);
          console.log(`wrote ${f} (${shot.size.join("x")}, ${THEME} ${PALETTE})`);
        }
        continue;
      }
      writeFileSync(join(outDir, `${shot.name}.jpg`), fresh);
      for (const f of shot.files) {
        files++;
        const path = join(repo, f);
        if (!existsSync(path)) {
          drifted++;
          console.log(`DRIFT ${f}: not committed`);
          continue;
        }
        const r = await compare(scratch, readFileSync(path), fresh);
        if (r.differing < 0) {
          drifted++;
          console.log(`DRIFT ${f}: committed ${r.sizes[0].join("x")}, capture ${r.sizes[1].join("x")}`);
          continue;
        }
        const ratio = r.differing / r.total;
        const pct = (ratio * 100).toFixed(2);
        if (ratio > MAX_RATIO) {
          drifted++;
          const diffName = `${f.replaceAll("/", "__")}.diff.png`;
          writeFileSync(join(outDir, diffName), Buffer.from(r.diff, "base64"));
          console.log(`DRIFT ${f}: ${pct}% of pixels differ (diff: ${join(outDir, diffName)})`);
        } else {
          console.log(`ok    ${f}: ${pct}% of pixels differ`);
        }
      }
    }
  } finally {
    await browser?.close();
    server.stop();
  }
  if (mode === "check") {
    console.log(`${drifted} of ${files} screenshots drifted; fresh captures in ${outDir}`);
    process.exit(drifted ? 1 : 0);
  }
}

main().catch((e) => {
  console.error(e);
  process.exit(2);
});
