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
// those orgs instead. `?org_role=admin` makes them an acme admin and no global
// owner, `?maintains=acme/production` someone who only maintains that
// environment (mock/identity.ts). `?gates=` picks the dashboard inbox's state (mock/gates.ts),
// `?connections=` a plugin page's Connections section (mock/plugins.ts), and
// `?environments=none` empties the org's Environments, and `own-run` has
// production refuse the approval of whoever started a Run (mock/environments.ts).
//
// The fixtures live in the files beside this one, one per domain; router.ts
// maps a request to them. This file installs the fetch and EventSource patch.
import { route } from "./router";
import { mockUpload, uploadScene } from "./runs";
import { mockLogEvents } from "./rich-runs";
import { me, setMaintainsScene, setOrgRoleScene, setRepoAdminScene } from "./identity";
import { setDifferencesScene } from "./policies";
import { setEnvironmentsScene } from "./environments";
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

/** The request's `Idempotency-Key`, empty when it has none. */
function keyOf(input: RequestInfo | URL, init?: RequestInit): string {
  const headers = typeof input === "string" || input instanceof URL ? new Headers(init?.headers) : input.headers;
  return headers.get("idempotency-key") ?? "";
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
  // The caller's role in acme: `?org_role=admin` (default a global owner).
  setOrgRoleScene(new URLSearchParams(window.location.search).get("org_role"));
  // Someone who only maintains environments: `?maintains=acme/production`.
  setMaintainsScene(new URLSearchParams(window.location.search).get("maintains"));
  // Someone who is an admin of repositories of acme alone: `?repo_admin=scarab`.
  setRepoAdminScene(new URLSearchParams(window.location.search).get("repo_admin"));
  // Repository differences: `?differences=none|error|failed-part|refused`.
  setDifferencesScene(new URLSearchParams(window.location.search).get("differences"));
  // The org's Environments: `?environments=none` or `own-run`.
  setEnvironmentsScene(new URLSearchParams(window.location.search).get("environments"));
  // The dashboard inbox's state: `?gates=empty|waiting|failed|error|error-failed|live|cut|few`.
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
      const res = route(pathname, search, method, body, keyOf(input, init));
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

  installUploads();

  // eslint-disable-next-line no-console
  console.log("[scarab-mock] installed — acme fixture, dark theme");
}

/** The upload endpoint, which the app calls with XMLHttpRequest for its
 * progress events: a stand-in that reports the bytes going out over about a
 * second, then answers from `mockUpload` (`?upload=` picks a scene there).
 * `?upload=drop` loses the connection halfway, `?upload=slow` holds at a
 * third. Any other request
 * goes to the real XMLHttpRequest. */
function installUploads() {
  const RealXhr = window.XMLHttpRequest;
  class MockUploadXhr {
    status = 0;
    responseText = "";
    withCredentials = false;
    upload: { onprogress: ((e: { loaded: number }) => void) | null } = { onprogress: null };
    onload: (() => void) | null = null;
    onerror: (() => void) | null = null;
    onabort: (() => void) | null = null;
    private headers: Record<string, string> = {};
    private search = "";
    private timers: ReturnType<typeof setTimeout>[] = [];
    open(_method: string, url: string) {
      this.search = new URL(url, window.location.origin).search;
    }
    setRequestHeader() {}
    getResponseHeader(name: string): string | null {
      return this.headers[name.toLowerCase()] ?? null;
    }
    send(body: Blob) {
      const size = body?.size ?? 0;
      const scene = uploadScene();
      const steps = 8;
      const stopAt = scene === "drop" ? 5 : scene === "slow" ? 3 : steps;
      for (let i = 1; i <= stopAt; i++) {
        this.timers.push(setTimeout(() => this.upload.onprogress?.({ loaded: Math.round((size * i) / steps) }), i * 120));
      }
      if (scene === "slow") return;
      this.timers.push(
        setTimeout(() => {
          if (scene === "drop") {
            this.onerror?.();
            return;
          }
          const a = mockUpload(this.search, size);
          this.status = a.status;
          this.responseText = a.body;
          this.headers = a.headers ?? {};
          this.onload?.();
        }, (stopAt + 1) * 120),
      );
    }
    abort() {
      for (const t of this.timers) clearTimeout(t);
      this.onabort?.();
    }
  }
  window.XMLHttpRequest = new Proxy(RealXhr, {
    construct(target) {
      const real = new target();
      const open = real.open.bind(real);
      // Decided at `open`: an upload goes to the stand-in, the rest through.
      let mock: MockUploadXhr | null = null;
      return new Proxy(real, {
        get(t, k) {
          if (k === "open") {
            return (method: string, url: string, ...rest: unknown[]) => {
              if (/\/v1\/repos\/[^/]+\/[^/]+\/uploads(\?|$)/.test(url)) {
                mock = new MockUploadXhr();
                mock.open(method, url);
                return;
              }
              (open as (...a: unknown[]) => void)(method, url, ...rest);
            };
          }
          const src = (mock ?? t) as unknown as Record<string | symbol, unknown>;
          const v = src[k];
          return typeof v === "function" ? (v as (...a: unknown[]) => unknown).bind(src) : v;
        },
        set(t, k, v) {
          (((mock ?? t) as unknown) as Record<string | symbol, unknown>)[k] = v;
          return true;
        },
      });
    },
  });
}
