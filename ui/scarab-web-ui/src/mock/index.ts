// Fixture / demo mode for the web UI. Gated behind VITE_SCARAB_MOCK=1
// (`just ui mock` / `npm run dev:mock`); patches window.fetch +
// window.EventSource to serve a fixed "acme" org so the UI renders with no
// server or DB. The fastest way to eyeball a UI change, and the source of the
// docs screenshots. Off by default — the guard in index.tsx never imports this
// module unless the flag is set, so it stays out of the production build.
//
// Neutral identity so nothing real leaks into screenshots: org=acme,
// author=a.kim, approver=j.lee; the `scarab` repo is kept (its build log
// references the crates), the rest are generic. Add `?theme=dark` (or `light`)
// to the URL to pin the theme, and `?palette=mono` (or `emerald`) to pin the
// palette (used for deterministic capture); otherwise the stored choices apply.
// The caller administers acme and globex, so the settings org dropdown has a
// choice; `?admin_orgs=acme` (any comma-separated list) makes them an admin of
// those orgs instead. `?gates=` picks the dashboard inbox's state (mock/gates.ts),
// and `?connections=` a plugin page's Connections section (mock/plugins.ts).
//
// The fixtures live in the files beside this one, one per domain; router.ts
// maps a request to them. This file installs the fetch and EventSource patch.
import { route } from "./router";
import { mockLogEvents } from "./rich-runs";
import { me } from "./identity";
import { setGateScene } from "./gates";
import { setConnectionScene } from "./plugins";

function urlOf(input: RequestInfo | URL): string {
  if (typeof input === "string") return input;
  if (input instanceof URL) return input.toString();
  return (input as Request).url;
}

/** The request body as text: from `init.body` when it is a string, else from
 * the built `Request` openapi-fetch passes (a clone, so a real fetch can still
 * send it). Empty when `read` is false or there is none. */
async function bodyOf(input: RequestInfo | URL, init: RequestInit | undefined, read: boolean): Promise<string> {
  if (!read) return "";
  if (typeof init?.body === "string") return init.body;
  if (typeof input !== "string" && !(input instanceof URL)) {
    try {
      return await (input as Request).clone().text();
    } catch {
      return "";
    }
  }
  return "";
}

/** The verb, from wherever the caller put it: `openapi-fetch` passes a built
 * `Request`, hand-rolled calls pass `init.method`, a bare URL means GET. */
function methodOf(input: RequestInfo | URL, init?: RequestInit): string {
  if (init?.method) return init.method.toUpperCase();
  if (typeof input !== "string" && !(input instanceof URL)) {
    return (input as Request).method.toUpperCase();
  }
  return "GET";
}

export function installMock() {
  // Optional theme pin via `?theme=dark|light` — deterministic for capture.
  // Without it, the app's normal stored/toggle theme applies.
  const pinned = new URLSearchParams(window.location.search).get("theme");
  if (pinned === "dark" || pinned === "light") {
    try {
      localStorage.setItem("scarab-theme", pinned);
    } catch {
      /* ignore */
    }
    document.documentElement.setAttribute("data-theme", pinned);
  }
  // The same for the palette: `?palette=mono|emerald`.
  const pinnedPalette = new URLSearchParams(window.location.search).get("palette");
  if (pinnedPalette === "mono" || pinnedPalette === "emerald") {
    try {
      localStorage.setItem("scarab-palette", pinnedPalette);
    } catch {
      /* ignore */
    }
    document.documentElement.setAttribute("data-palette", pinnedPalette);
  }

  // Which orgs the caller administers: `?admin_orgs=acme` (default acme and globex).
  const adminOrgs = new URLSearchParams(window.location.search).get("admin_orgs");
  if (adminOrgs) me.admin_orgs = adminOrgs.split(",").filter(Boolean);
  // The dashboard inbox's state: `?gates=empty|waiting|failed|error|error-failed|live|cut`.
  setGateScene(new URLSearchParams(window.location.search).get("gates"));
  // A plugin page's Connections section: `?connections=cap|error|loading`.
  setConnectionScene(new URLSearchParams(window.location.search).get("connections"));

  const realFetch = window.fetch.bind(window);
  // The last log stream the mock opened failed (see `__scarabMockLogs`
  // below): the pane's probe of a log stream gets a 503.
  let logStreamDown = false;
  window.fetch = ((input: RequestInfo | URL, init?: RequestInit) => {
    let pathname = "";
    let search = "";
    try {
      const u = new URL(urlOf(input), window.location.origin);
      pathname = u.pathname;
      search = u.search;
    } catch {
      /* fall through to real fetch */
    }
    if (!pathname) return realFetch(input as RequestInfo, init);
    if (logStreamDown && /^\/v1\/runs\/[^/]+\/(steps|services)\/[^/]+\/logs$/.test(pathname)) {
      return Promise.resolve(new Response("unavailable", { status: 503 }));
    }
    const method = methodOf(input, init);
    // A body is read only for the writes the fixture records.
    const reads = method === "POST" || method === "PUT";
    const slow = slowFor(method, pathname);
    return bodyOf(input, init, reads).then(async (body) => {
      if (slow) await new Promise((r) => setTimeout(r, slow.delayMs));
      const res = route(pathname, search, method, body);
      return res ?? realFetch(input as RequestInfo, init);
    });
  }) as typeof window.fetch;

  // A spec can hold back the answer to one kind of request, to see what a
  // button shows while its request runs, by setting `window.__scarabMockSlow`
  // before the app boots: requests with `method` whose path matches `path`
  // (a regular expression) are answered `delayMs` late, and counted in
  // `seen`.
  type MockSlowKnobs = { method: string; path: string; delayMs: number; seen?: number };
  function slowFor(method: string, pathname: string): MockSlowKnobs | null {
    const k = (window as unknown as { __scarabMockSlow?: MockSlowKnobs }).__scarabMockSlow;
    if (!k || k.method.toUpperCase() !== method || !new RegExp(k.path).test(pathname)) return null;
    k.seen = (k.seen ?? 0) + 1;
    return k;
  }

  // EventSource — step/service log streams. Replays the fixture's chunks
  // (`mockLogEvents`) then idles.
  //
  // A spec can slow or break the streams whose URL contains `match` (all of
  // them without it) by setting `window.__scarabMockLogs` before the app boots:
  // `delayMs` holds back each stream's open and events that long, and
  // `failStreams` fails that many streams before they open (a connection the
  // server refused), each counted down as it fails.
  type MockLogKnobs = { match?: string; delayMs?: number; failStreams?: number };
  const knobsFor = (url: string): MockLogKnobs | null => {
    const k = (window as unknown as { __scarabMockLogs?: MockLogKnobs }).__scarabMockLogs;
    return k && (!k.match || url.includes(k.match)) ? k : null;
  };
  const RealES = window.EventSource;
  class MockES extends EventTarget {
    static readonly CONNECTING = 0;
    static readonly OPEN = 1;
    static readonly CLOSED = 2;
    readyState = 1;
    url: string;
    onmessage: ((e: MessageEvent) => void) | null = null;
    onerror: ((e: Event) => void) | null = null;
    onopen: ((e: Event) => void) | null = null;
    constructor(url: string | URL) {
      super();
      this.url = url.toString();
      const knobs = knobsFor(this.url);
      logStreamDown = !!knobs?.failStreams;
      if (knobs?.failStreams) {
        knobs.failStreams -= 1;
        setTimeout(() => {
          if (this.readyState === 2) return;
          this.readyState = 2;
          this.onerror?.(new Event("error"));
        }, knobs.delayMs ?? 0);
        return;
      }
      const later = (fn: () => void) =>
        knobs?.delayMs ? setTimeout(fn, knobs.delayMs) : queueMicrotask(fn);
      const events = mockLogEvents(this.url);
      later(() => {
        if (this.readyState !== 2) this.onopen?.(new Event("open"));
      });
      if (events.length > 0) {
        later(() => {
          for (const ev of events) {
            if (this.readyState === 2) return;
            const e = new MessageEvent(ev.type, { data: ev.data, lastEventId: ev.id ?? "" });
            if (ev.type === "message") this.onmessage?.(e);
            this.dispatchEvent(e);
          }
          // leave open (running step keeps tailing) — no onerror.
        });
      }
    }
    close() {
      this.readyState = 2;
    }
  }
  // Only intercept our own log streams; anything else falls back to real ES.
  window.EventSource = new Proxy(RealES, {
    construct(target, args: [string | URL, EventSourceInit?]) {
      const url = args[0]?.toString() ?? "";
      let path = url;
      try {
        path = new URL(url, window.location.origin).pathname;
      } catch {
        /* keep raw */
      }
      if (path.startsWith("/v1/runs/") && /\/logs$/.test(path)) {
        return new MockES(args[0]) as unknown as EventSource;
      }
      return new target(...args);
    },
  });

  // eslint-disable-next-line no-console
  console.log("[scarab-mock] installed — acme fixture, dark theme");
}
