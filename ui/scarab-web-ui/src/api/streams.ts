// Live streams: logs and the event log over SSE, and the debug shell's
// WebSocket.
import { parseLogMarker, type LogStreamHandlers, type LogStreamQuery } from "../log-stream";
import { errorMessage, withStepUp } from "./step-up";
import { api, csrfToken, setUnauthenticated, stepPath, stepUpCeremony } from "./http";
import type { Service } from "./runs";

/** The subprotocols the debug shell's WebSocket offers. A browser cannot
 * send `x-csrf-token` on a WebSocket handshake, so the CSRF token rides as
 * the `scarab.csrf.<token>` entry; the server answers with `scarab.v1`. */
export function shellProtocols(csrf: string | undefined): string[] {
  return csrf ? ["scarab.v1", `scarab.csrf.${csrf}`] : ["scarab.v1"];
}

/** What asking for a debug shell came to. `cancelled`: the human closed the
 * passkey question, so there is nothing to say. */
export type ShellOpening =
  | { kind: "open"; socket: WebSocket }
  | { kind: "cancelled" }
  | { kind: "refused"; reason: string };

/**
 * Open the debug shell's WebSocket: `attach` (the live step Pod) or
 * `debug-pod` (a fresh Pod of a finished step). Settles once the socket is
 * open, so the caller shows a terminal only for a shell that is there; the
 * caller attaches its handlers at once and closes the socket.
 *
 * Both are crown jewels that need a step-up window, and a refused WebSocket
 * handshake tells the page nothing. So a plain GET of the same URL goes
 * first, through the usual step-up retry: the server asks for the window
 * there, and the human confirms it. That GET carries no upgrade headers, so
 * the server never opens a shell for it: past the checks it answers 400 (or
 * 426), that this is no WebSocket request.
 */
export async function openShellSocket(
  runId: string,
  step: string,
  mode: "attach" | "debug-pod",
): Promise<ShellOpening> {
  const refused = (reason: string): ShellOpening => ({ kind: "refused", reason });
  const path = `${stepPath(runId, step)}/${mode}`;
  const csrf = csrfToken();
  const init: RequestInit = { headers: csrf ? { "x-csrf-token": csrf } : {} };
  let cancelled = false;
  let probe: Response;
  try {
    probe = await withStepUp(await fetch(path, init), () => fetch(path, init), async (refusal, note) => {
      const answer = await stepUpCeremony(refusal, note);
      cancelled = answer === false;
      return answer;
    });
  } catch (e) {
    // The server could not be reached, or the step-up ceremony failed.
    return refused(`Could not open the shell: ${e instanceof Error ? e.message : "the request failed"}.`);
  }
  if (cancelled) return { kind: "cancelled" };
  if (probe.status === 401) {
    setUnauthenticated(true);
    return refused("You are signed out.");
  }
  if (!probe.ok && probe.status !== 400 && probe.status !== 426) {
    const text = await probe.text().catch(() => "");
    return refused(
      errorMessage(
        text,
        probe.status === 403
          ? "You may not open a shell here: it needs Administer and a step-up."
          : `Could not open the shell: the server answered ${probe.status}.`,
      ),
    );
  }
  const proto = location.protocol === "https:" ? "wss" : "ws";
  const socket = new WebSocket(`${proto}://${location.host}${path}`, shellProtocols(csrf));
  socket.binaryType = "arraybuffer";
  const opened = await new Promise<boolean>((settle) => {
    socket.onopen = () => settle(true);
    // A refused handshake ends in a close, with no reason a page may read.
    socket.onclose = () => settle(false);
  });
  return opened
    ? { kind: "open", socket }
    : refused(
        mode === "attach"
          ? "Could not open the shell: the server refused the connection. The step may have ended, or its Pod cannot be reached."
          : "Could not open a debug Pod: the server refused the connection. Debug Pods may be off on this server, or the step comes from a yanked library version.",
      );
}

// --- Live streams. Logs live-tail via SSE; the event log is a
// finite snapshot we can plain-fetch even mid-run. Both are text/event-stream,
// so they bypass the JSON openapi-fetch client. ---

/** A run/step lifecycle event (`EventKind`), as serialized by the events SSE. */
export type RunEvent = {
  version: number;
  run: string;
  at: number;
  // `kind` is either a bare string (unit variant, e.g. "RunCreated") or a
  // single-key object (e.g. { RunTransitioned: { from, to } }).
  kind: string | Record<string, Record<string, unknown>>;
};

/**
 * Live-stream a run's step log output (`GET /v1/runs/{id}/logs`). Replays every
 * committed chunk, then live-tails while the run is going; the server closes the
 * stream when the run is terminal. We close on the resulting error so the
 * browser's EventSource doesn't auto-reconnect and re-replay. Returns a cleanup
 * fn.
 */
export function streamLogs(
  id: string,
  onChunk: (text: string) => void,
  onEnd?: () => void,
): () => void {
  const es = new EventSource(`/v1/runs/${encodeURIComponent(id)}/logs`);
  let closed = false;
  const close = () => {
    if (!closed) {
      closed = true;
      es.close();
    }
  };
  es.onmessage = (e) => onChunk(e.data);
  es.onerror = () => {
    // Fires when the server closes a terminal run's stream (or on a real error).
    close();
    onEnd?.();
  };
  return close;
}

/** The `?from=` / `?tail=` part of a log stream's URL. */
function logQuery(q: URLSearchParams, opts: LogStreamQuery): URLSearchParams {
  if (opts.from) q.set("from", opts.from);
  else if (opts.tail != null) q.set("tail", String(opts.tail));
  return q;
}

/** Open one log stream (a step's, a sidecar's or a service's). Each `data`
 * event is raw output, passed on as it came with its id (the resume cursor);
 * a `truncated` event says how much of the log the replay skipped, a
 * `marker` event is the server's note about the stored log (with an id, like
 * a `data` event), a `storing` event says whether the log is still being
 * stored after its try ended, and an `error` event that reading the stored
 * log failed. The server
 * ends the stream when nothing more will be written, which reads as an error
 * here; the stream is then closed so the browser's EventSource does not open
 * it again by itself. Returns a cleanup fn. */
function openLogStream(url: string, opts: LogStreamHandlers): () => void {
  const es = new EventSource(url);
  let closed = false;
  const close = () => {
    if (!closed) {
      closed = true;
      es.close();
    }
  };
  es.onopen = () => {
    if (!closed) opts.onOpen?.();
  };
  es.onmessage = (e) => opts.onChunk(e.data, e.lastEventId || null);
  es.addEventListener("truncated", (e) => {
    try {
      const t = JSON.parse((e as MessageEvent).data) as { skipped_bytes?: number; total_bytes?: number };
      opts.onTruncated?.({ skippedBytes: t.skipped_bytes ?? 0, totalBytes: t.total_bytes ?? 0 });
    } catch {
      // A malformed notice hides nothing on screen; skip it.
    }
  });
  es.addEventListener("marker", (e) => {
    const m = parseLogMarker((e as MessageEvent).data);
    // A malformed note has nothing to show; skip it.
    if (m) opts.onMarker?.(m, (e as MessageEvent).lastEventId || null);
  });
  es.addEventListener("storing", (e) => {
    try {
      const t = JSON.parse((e as MessageEvent).data) as { storing?: boolean; wait_over?: boolean };
      opts.onStoring?.(t.storing === true, t.wait_over === true);
    } catch {
      // A malformed notice changes nothing on screen; skip it.
    }
  });
  // A dropped or refused connection and the server's own `error` event
  // (reading the stored log failed) both arrive here; only the server's
  // carries a message.
  es.onerror = (e) => {
    if (closed) return;
    close();
    if (e instanceof MessageEvent) {
      const msg = typeof e.data === "string" ? e.data.trim() : "";
      opts.onError?.(msg || "the server could not read the log");
    }
    opts.onEnd?.();
  };
  return close;
}

/**
 * Live-stream ONE step's log output (`GET …/steps/{step}/logs`), optionally
 * scoped to a single `attempt` — the per-step fold's source, and how a rerun's
 * earlier (failed) attempt is read in isolation. Replays that scope's committed
 * chunks (the last `tail` bytes, or after the cursor `from`) then live-tails
 * while the run is going and the latest attempt is in scope; the server closes
 * the stream when nothing more will be written. Returns a cleanup fn.
 */
export function streamStepLogs(
  id: string,
  step: string,
  opts: { attempt?: string } & LogStreamQuery & LogStreamHandlers,
): () => void {
  return openLogStream(stepLogStreamUrl(id, step, opts), opts);
}

/** The URL of a step's log stream; `sidecar` picks a sidecar's log. */
export function stepLogStreamUrl(
  id: string,
  step: string,
  opts: { attempt?: string; sidecar?: number | null } & LogStreamQuery,
): string {
  const base = `${stepPath(id, step)}/logs`;
  const q = new URLSearchParams();
  if (opts.sidecar != null) q.set("sidecar", String(opts.sidecar));
  if (opts.attempt) q.set("attempt", opts.attempt);
  const qs = logQuery(q, opts).toString();
  return qs ? `${base}?${qs}` : base;
}

/** Ask for a log stream without reading it: the HTTP status once the headers
 * arrive (the body is not read), or null when the server did not answer. A
 * log pane uses it to tell a cursor the server refuses (400) from a server
 * that is down, which an EventSource reports the same way. */
export async function probeLogStream(url: string): Promise<number | null> {
  const ctl = new AbortController();
  try {
    const resp = await fetch(url, { headers: { accept: "text/event-stream" }, signal: ctl.signal });
    return resp.status;
  } catch {
    return null;
  } finally {
    ctl.abort();
  }
}

/**
 * Live-stream ONE of a step's co-located SIDECAR containers' log output
 * (`GET …/steps/{step}/logs?sidecar=<index>`), optionally scoped to a
 * single `attempt`. A sidecar lives inside the step's Pod, so its logs are
 * stored under the step's REAL attempt ids — the same attempt scoping as the
 * step's main container applies unchanged (`?sidecar=` composes with
 * `?attempt=`). Same SSE contract as `streamStepLogs`; returns a cleanup fn.
 */
export function streamStepSidecarLogs(
  id: string,
  step: string,
  index: number,
  opts: { attempt?: string } & LogStreamQuery & LogStreamHandlers,
): () => void {
  return openLogStream(stepLogStreamUrl(id, step, { ...opts, sidecar: index }), opts);
}

/** The whole log of one try as a plain-text download
 * (`GET …/steps/{step}/logs/raw`); `sidecar` picks a sidecar's log. */
export function stepLogsRawUrl(id: string, step: string, attempt: string, sidecar?: number | null): string {
  const base = `${stepPath(id, step)}/logs/raw`;
  const q = new URLSearchParams({ attempt });
  if (sidecar != null) q.set("sidecar", String(sidecar));
  return `${base}?${q.toString()}`;
}

/** The whole log of one shared service as a plain-text download
 * (`GET …/services/{service}/logs/raw`); `take` picks an older Take's
 * instance, absent = the current one. */
export function serviceLogsRawUrl(id: string, service: string, take?: number | null): string {
  const base = `/v1/runs/${encodeURIComponent(id)}/services/${encodeURIComponent(service)}/logs/raw`;
  return take != null ? `${base}?take=${take}` : base;
}

/**
 * List a run's shared services (`GET /v1/runs/{id}/services`) — the current
 * Take's instances + lifecycle status, for the Services panel beside the DAG.
 * Empty when the pipeline declares no shared services.
 */
export async function listServices(id: string): Promise<Service[]> {
  const { data, error } = await api.GET("/v1/runs/{id}/services", {
    params: { path: { id } },
  });
  if (error) throw new Error(`failed to load services for ${id}`);
  return data ?? [];
}

/**
 * Live-stream ONE shared service's log output (`GET …/services/{service}/logs`),
 * optionally scoped to a `take` — the Services panel's "logs" view.
 * Best-effort, same SSE contract as step logs: replays committed chunks then
 * live-tails while the run is going. Returns a cleanup fn.
 */
export function streamServiceLogs(
  id: string,
  service: string,
  opts: { take?: number } & LogStreamQuery & LogStreamHandlers,
): () => void {
  return openLogStream(serviceLogStreamUrl(id, service, opts), opts);
}

/** The URL of a shared service's log stream. */
export function serviceLogStreamUrl(
  id: string,
  service: string,
  opts: { take?: number } & LogStreamQuery,
): string {
  const base = `/v1/runs/${encodeURIComponent(id)}/services/${encodeURIComponent(service)}/logs`;
  const q = new URLSearchParams();
  if (opts.take != null) q.set("take", String(opts.take));
  const qs = logQuery(q, opts).toString();
  return qs ? `${base}?${qs}` : base;
}

/** Parse the SSE wire body into `data:` payloads (one per event block). */
function ssePayloads(body: string): string[] {
  return body
    .split(/\n\n+/)
    .map((block) =>
      block
        .split("\n")
        .filter((l) => l.startsWith("data:"))
        .map((l) => l.slice(5).trim())
        .join("\n"),
    )
    .filter((s) => s.length > 0);
}

/** Fetch the run's event log snapshot (`GET /v1/runs/{id}/events`). */
export async function fetchEvents(id: string): Promise<RunEvent[]> {
  const res = await fetch(`/v1/runs/${encodeURIComponent(id)}/events`);
  if (!res.ok) throw new Error(`failed to load events for ${id}`);
  const body = await res.text();
  const out: RunEvent[] = [];
  for (const payload of ssePayloads(body)) {
    try {
      out.push(JSON.parse(payload) as RunEvent);
    } catch {
      // Skip a malformed frame rather than dropping the whole timeline.
    }
  }
  return out;
}
