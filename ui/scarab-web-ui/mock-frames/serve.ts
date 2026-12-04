// Mock mode's stand-in for the server's plugin frame routes, for the Vite dev
// server only (vite.config.ts adds it when VITE_SCARAB_MOCK=1). It serves the
// pages in this directory the way the server serves a Plugin's UI, with the
// same headers, so `just ui mock` and the Playwright spec see a frame under
// the rules a real one lives under. The CSP comes from frame-csp.fixture.txt,
// the template the server's own tests compare its CSP to:
//
//   GET|HEAD /v1/plugin-frames/<installation>/<file>   a file of this directory
//   GET      /v1/plugin-frames/<installation>/api/data JSON, with a bearer token
//   OPTIONS  /v1/plugin-frames/<installation>/api/...  the CORS preflight
//
// It also gives the app's own pages the `frame-src` the server sets on them,
// which keeps a frame from navigating itself anywhere else.
//
// Nothing here is part of the production build.
import { readFileSync } from "node:fs";
import type { IncomingMessage, ServerResponse } from "node:http";

const DIR = new URL("./", import.meta.url);
const PREFIX = "/v1/plugin-frames/";
const TYPES: Record<string, string> = {
  html: "text/html; charset=utf-8",
  js: "text/javascript; charset=utf-8",
  css: "text/css; charset=utf-8",
  json: "application/json",
  svg: "image/svg+xml",
};

/** The CSP the server sets on every frame answer, as a template: `{base}`
 *  is the installation's frame path and `{ui}` the web UI's origin. The
 *  server's tests check that its CSP is this template filled in, so the
 *  mock cannot drift from it. */
const CSP_TEMPLATE = readFileSync(new URL("./frame-csp.fixture.txt", import.meta.url), "utf8").trim();

/** The server's frame CSP for installation frame path `base`, embeddable by
 *  the web UI at `ui`. */
export function frameCsp(base: string, ui: string): string {
  const csp = CSP_TEMPLATE.replaceAll("{base}", base).replaceAll("{ui}", ui);
  if (/[{}]/.test(csp)) throw new Error(`frame-csp.fixture.txt has a placeholder the mock does not fill: ${csp}`);
  return csp;
}

/** The headers the server sets on every frame answer. Here the frames and
 *  the web UI share one origin, as they do when no separate frame origin is
 *  set. */
function frameHeaders(origin: string, installation: string): Record<string, string> {
  return {
    "content-security-policy": frameCsp(`${origin}${PREFIX}${installation}/`, origin),
    "access-control-allow-origin": "*",
    "referrer-policy": "no-referrer",
    "x-content-type-options": "nosniff",
    "permissions-policy":
      "camera=(), microphone=(), geolocation=(), payment=(), usb=(), clipboard-read=(), clipboard-write=(), display-capture=(), fullscreen=()",
  };
}

function send(res: ServerResponse, status: number, headers: Record<string, string>, body: string, head: boolean) {
  res.writeHead(status, headers);
  res.end(head ? undefined : body);
}

/** The middleware: answers a frame route, or adds `frame-src` to an app
 *  page and hands it on. */
export function mockFrames(req: IncomingMessage, res: ServerResponse, next: () => void) {
  const url = new URL(req.url ?? "/", "http://localhost");
  const origin = `http://${req.headers.host ?? "localhost"}`;
  if (!url.pathname.startsWith(PREFIX)) {
    if (req.headers["sec-fetch-dest"] === "document") {
      res.setHeader("content-security-policy", `frame-src ${origin}${PREFIX}`);
    }
    next();
    return;
  }
  const [installation = "", ...rest] = url.pathname.slice(PREFIX.length).split("/");
  const path = rest.join("/");
  const headers = frameHeaders(origin, installation);
  const head = req.method === "HEAD";
  // A frame's page is only ever loaded inside an iframe.
  if (req.headers["sec-fetch-dest"] === "document") {
    send(res, 403, headers, "a plugin frame loads only in an iframe", head);
    return;
  }
  if (path.startsWith("api/")) {
    const cors = { ...headers, "access-control-allow-headers": "authorization", "access-control-allow-methods": "GET", "access-control-max-age": "600" };
    if (req.method === "OPTIONS") {
      send(res, 204, cors, "", true);
      return;
    }
    const auth = req.headers.authorization ?? "";
    if (!/^Bearer mock-token-\d+$/.test(auth)) {
      send(res, 401, { ...cors, "content-type": "application/json" }, '{"error":"no valid frame token"}', false);
      return;
    }
    const data = {
      // What the plugin's backend would read from its vendor: a canary at step 4 of 8.
      app: "payments-api",
      step: 4,
      steps: 8,
      weight: 20,
      phase: "Progressing",
      message: "analysis running",
      cookie_seen: req.headers.cookie != null,
      at: Date.now(),
    };
    send(res, 200, { ...cors, "content-type": "application/json", "cache-control": "no-store" }, JSON.stringify(data), false);
    return;
  }
  const ext = /^[a-z0-9-]+\.([a-z0-9]+)$/.exec(path)?.[1];
  const type = ext ? TYPES[ext] : undefined;
  let body: string;
  try {
    if (!type) throw new Error("not served");
    body = readFileSync(new URL(path, DIR), "utf8");
  } catch {
    send(res, 404, { ...headers, "content-type": "text/plain" }, "not found", head);
    return;
  }
  send(res, 200, { ...headers, "content-type": type, "cache-control": "no-cache" }, body, head);
}
