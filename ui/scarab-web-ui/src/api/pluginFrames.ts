// A Plugin's own page, shown in a sandboxed frame on the Run page: where the
// Run detail says one may show, and the call that mints the frame's session.
import type { components } from "./schema";
import { csrfToken } from "./http";

type S = components["schemas"];

/** One frame the Run page may show: an enabled installation whose gate this
 *  Run has. `step` names the gate step for `step_panel`, and is echoed into
 *  the mint as given. `height` is the manifest's initial height in CSS
 *  pixels. */
export type PluginFrameDto = S["PluginFrameDto"];

/** `POST /v1/runs/{run}/plugin-frames`. */
export type MintPluginFrameRequest = S["MintPluginFrameRequest"];

/** The frame's page (no credential in it), the token its page sends on
 *  each data call, when that token stops answering (Unix ms), and the
 *  installation's bound link slots (slot name to base URL). The token comes
 *  in the body only; the page hands it to the frame in `scarab:context`,
 *  with the names of the bound slots. */
export type MintPluginFrameResponse = S["MintPluginFrameResponse"];

/** The places on the Run page this page knows how to show a frame at. The
 *  server may name others; a frame at one of them is not shown. */
export type PluginFramePoint = "step_panel" | "run_panel";

/** The frames a Run detail lists; none when the server sends no list. */
export function pluginFramesOf(run: { plugin_frames?: PluginFrameDto[] | null } | null | undefined): PluginFrameDto[] {
  const frames = run?.plugin_frames;
  return Array.isArray(frames) ? frames : [];
}

/** What a mint answered: the session, or the status it was refused with and
 *  the `code` of its JSON body, if it had one. */
export type MintResult =
  | { ok: true; frame: MintPluginFrameResponse }
  | { ok: false; status: number; code: string | null; message: string };

/** How long a mint may take before it counts as a network failure. */
const MINT_TIMEOUT_MS = 15_000;

/** The `code` of an error body such as `{"code":"plugin_held","message":…}`,
 *  or `null` when the body is not one. */
export function errorCode(text: string): string | null {
  try {
    const v = JSON.parse(text) as unknown;
    if (v && typeof v === "object" && typeof (v as { code?: unknown }).code === "string") {
      return (v as { code: string }).code;
    }
  } catch {
    // Not JSON: a plain-text refusal.
  }
  return null;
}

/** Mint a frame session for `body` on Run `runId`. A refusal is returned,
 *  not thrown: the frame shows it in its own space. Only a browser session
 *  can mint, so this rides the session cookie and the CSRF header. It uses
 *  plain `fetch`, not the API client, so a 401 here shows in the frame's
 *  space instead of switching the whole app to its sign-in screen. */
export async function mintPluginFrame(runId: string, body: MintPluginFrameRequest): Promise<MintResult> {
  const headers: Record<string, string> = { "content-type": "application/json" };
  const csrf = csrfToken();
  if (csrf) headers["x-csrf-token"] = csrf;
  let res: Response;
  try {
    res = await fetch(`/v1/runs/${encodeURIComponent(runId)}/plugin-frames`, {
      method: "POST",
      headers,
      body: JSON.stringify(body),
      signal: AbortSignal.timeout(MINT_TIMEOUT_MS),
    });
  } catch {
    return { ok: false, status: 0, code: null, message: "network error" };
  }
  if (!res.ok) {
    const text = await res.text().catch(() => "");
    return { ok: false, status: res.status, code: errorCode(text), message: text };
  }
  try {
    return { ok: true, frame: (await res.json()) as MintPluginFrameResponse };
  } catch {
    return { ok: false, status: res.status, code: null, message: "unreadable answer" };
  }
}
