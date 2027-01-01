// The API client's shared core: the openapi-fetch instance and its middleware
// (session, CSRF, step-up retry), the plain-`fetch` path beside it, and the
// step keys every step route names its step by. The domain files import it;
// api/client.ts re-exports the few names the app uses.
import createClient from "openapi-fetch";
import { createSignal } from "solid-js";
import type { paths } from "./schema";
import { askStepUp, errorMessage, shareCeremony, withStepUp } from "./step-up";

export const api = createClient<paths>({ baseUrl: "/" });

/**
 * Is there no usable session?
 *
 * Set by the 401 middleware below and read by the app shell, which swaps the
 * whole UI for the sign-in screen. It lives here rather than in `session.ts`
 * because the *client* is what learns the answer — every call goes through this
 * middleware, so a session that expires mid-visit surfaces on the next request
 * instead of leaving the page throwing "failed to load" at the user.
 */
const [unauthenticated, setUnauthenticated] = createSignal(false);
export { unauthenticated, setUnauthenticated };

// A 401 means "no session", and until this existed the UI had no answer for it:
// `GET /v1/me` failed, the identity menu rendered blank, every page threw its
// own "failed to load …", and there was no way to sign in from anywhere in the
// app. Only reachable with real auth configured, so dev-insecure deployments
// (every local loop) never saw it.
api.use({
  onResponse({ response }) {
    if (response.status === 401) {
      setUnauthenticated(true);
    }
    return response;
  },
});

// CSRF double-submit: the session rides as an HttpOnly cookie; the
// server pairs it with a script-READABLE `scarab_csrf` cookie whose value we
// echo in `x-csrf-token`. A cross-site page can trigger the cookie, but it can
// never read this token.
//
// On EVERY request, not just mutations. The server gates the check on the
// authorized ACTION, not the HTTP method — `authenticate()` demands the token
// whenever `action != Action::Read` on a cookie-authenticated request — and
// several endpoints are GETs that authorize as `Administer`:
// `GET /v1/secrets` and `GET /v1/connections` are the two the Settings page
// needs. Sending the token only on mutations left that whole page 403ing with
// nothing to explain it, while every Action::Read endpoint worked.
//
// Sending it on safe methods costs nothing and loses nothing: a cross-site page
// still cannot set a custom header (it would need a CORS preflight the server
// does not grant), so the double-submit property is unchanged.
api.use({
  onRequest({ request }) {
    const csrf = document.cookie
      .split(";")
      .map((c) => c.trim())
      .find((c) => c.startsWith("scarab_csrf="))
      ?.slice("scarab_csrf=".length);
    if (csrf) {
      request.headers.set("x-csrf-token", csrf);
    }
    return request;
  },
});

// Step-up confirmation. A crown-jewel operation answers
// `403 step_up_required` until this browser session holds a fresh passkey
// confirmation; this turns that 403 into the StepUpDialog, a passkey prompt, a
// `POST /v1/me/step-up`, and the SAME request again — so no call site in the
// app has to know step-up exists.
//
// Registered LAST, which matters twice over:
// - its `onRequest` runs after the CSRF middleware above, so the copy it
//   stashes already carries `x-csrf-token` and the retry passes the same
//   double-submit check the original did;
// - openapi-fetch runs `onResponse` in REVERSE order, so this one sees the 403
//   first and the 401 middleware above sees whatever the retry answered.
//
// The copy is taken before sending because a sent Request's body is spent: the
// retry needs a fresh clone of the original, once per round. A WeakMap keyed by
// the request object frees each stash with its request.
const stashedRequests = new WeakMap<Request, Request>();
/** One dialog at a time, shared by every request refused while it is open. */
export const stepUpCeremony = shareCeremony(askStepUp);

api.use({
  onRequest({ request }) {
    stashedRequests.set(request, request.clone());
    return undefined;
  },
  async onResponse({ request, response }) {
    if (response.status !== 403) return response;
    const original = stashedRequests.get(request);
    if (!original) return response;
    return withStepUp(response, () => fetch(original.clone()), stepUpCeremony);
  },
});

// --- Step keys. A step route names its step by key: 12 random characters
// the server gives each step of a run, listed in the run detail. An authored
// step id can hold `/` (`amd64/image`) or `[`, `,` and `=` (a matrix step),
// and a proxy in front of the server may turn an encoded `/` back into a path
// separator; a key needs no encoding. `getRun` and the run lists record the
// keys they read, and every step request names the step by its key. A step
// whose key this page has not read goes by its id, percent-encoded, which
// the server also takes. ---

const stepKeys = new Map<string, Map<string, string>>();

/** Record the keys of a run's steps, as the run detail or a waiting gate
 * lists them. */
export function rememberStepKeys(runId: string, steps: readonly { id: string; key?: string | null }[]): void {
  let keys = stepKeys.get(runId);
  if (!keys) {
    keys = new Map();
    stepKeys.set(runId, keys);
  }
  for (const s of steps) if (s.key) keys.set(s.id, s.key);
}

/** The `{step}` of a step route for the step `step` of run `runId`: its key
 * when known, else the id. Not encoded: openapi-fetch encodes a path param,
 * and `stepPath` encodes it for a URL built by hand. */
export function stepSegment(runId: string, step: string): string {
  return stepKeys.get(runId)?.get(step) ?? step;
}

/** `/v1/runs/{id}/steps/{step}` for a URL built by hand. */
export function stepPath(runId: string, step: string): string {
  return `/v1/runs/${encodeURIComponent(runId)}/steps/${encodeURIComponent(stepSegment(runId, step))}`;
}

/** The `scarab_csrf` double-submit token, for the few calls made
 * with plain `fetch` rather than through `api` (whose middleware adds it). */
export function csrfToken(): string | undefined {
  return document.cookie
    .split(";")
    .map((c) => c.trim())
    .find((c) => c.startsWith("scarab_csrf="))
    ?.slice("scarab_csrf=".length);
}

/** A request the server refused, with its status. */
export class RefusedError extends Error {
  constructor(
    message: string,
    readonly status: number,
  ) {
    super(message);
  }
}

/** Whether `e` is the server's 403: the caller may not do this. */
export const isForbidden = (e: unknown): boolean => e instanceof RefusedError && e.status === 403;

/**
 * `fetch` with the CSRF header and a JSON body, throwing the SERVER's own
 * message on failure. Several of these endpoints refuse with an explanation
 * worth showing verbatim — "`github:bob` is not a Scarab user…", "no login
 * provider is associated with the forge at …" — and a generic "failed" would
 * hide the one thing the admin needs to know.
 */
export async function send(
  path: string,
  method: string,
  body?: unknown,
  extra: Record<string, string> = {},
): Promise<Response> {
  const headers: Record<string, string> = { ...extra, "content-type": "application/json" };
  const csrf = csrfToken();
  if (csrf) headers["x-csrf-token"] = csrf;
  const init: RequestInit = {
    method,
    headers,
    body: body === undefined ? undefined : JSON.stringify(body),
  };
  // Several of these are crown jewels (role bindings, identity links): the
  // same step-up retry the `api` middleware does. The body is a string, so
  // re-sending the same init is the same request.
  const res = await withStepUp(await fetch(path, init), () => fetch(path, init), stepUpCeremony);
  if (res.status === 401) setUnauthenticated(true);
  if (!res.ok) {
    const text = await res.text().catch(() => "");
    throw new RefusedError(errorMessage(text, `${method} ${path} failed (${res.status})`), res.status);
  }
  return res;
}

/** Best-effort extraction of an error body to text. The dispatch/interface 4xx
 * bodies are plain text; openapi-fetch surfaces them in `error` (string), but a
 * stray JSON body is stringified rather than dropped. */
export function errorText(error: unknown): string {
  if (error == null) return "";
  if (typeof error === "string") return error;
  // A JSON error (`{code, message}` — a step-up refusal the human cancelled, a
  // WebAuthn ceremony error) reads as its message, not as a JSON dump.
  const message = (error as { message?: unknown }).message;
  if (typeof message === "string" && message) return message;
  try {
    return JSON.stringify(error);
  } catch {
    return String(error);
  }
}

// --- A list answered as a CSV file. Its last row says that it is the last, so a
// download that was cut off is told from a whole one. ---

export interface CsvFile {
  name: string;
  file: Blob;
}

/** Read `path` as a CSV whose last row is of the kind `last`. `name`: what the
 *  file is called when the server does not say. */
export async function csvFile(path: string, last: string, name: string): Promise<CsvFile> {
  const res = await send(path, "GET");
  const given = /filename="([^"]+)"/.exec(res.headers.get("content-disposition") ?? "")?.[1];
  const file = await res.blob();
  if (!isWholeCsv(await file.slice(-500).text(), last)) {
    throw new Error("The download was cut off, so the list is not whole. Try again.");
  }
  return { name: given ?? name, file };
}

/** Whether a CSV ends with the row `last`, which the server writes when it has
 *  written all the others. `end`: the end of the file. */
export function isWholeCsv(end: string, last: string): boolean {
  return new RegExp(`(^|\\r\\n)"${last}",[^\\r\\n]*\\r\\n$`).test(end);
}
