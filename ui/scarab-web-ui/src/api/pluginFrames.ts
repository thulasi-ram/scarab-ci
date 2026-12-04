// A Plugin's own page, shown in a sandboxed frame on the Run page: where the
// Run detail says one may show, and the call that mints the frame's URL.
//
// Written by hand until the generated client (schema.ts) carries these
// types; the shapes follow the server's Run detail and mint answers.
import { csrfToken } from "./http";

/** A place on the Run page where a Plugin's frame may show. */
export type PluginFramePoint = "step_panel" | "run_panel";

/** One frame the Run page may show: an enabled installation whose gate this
 *  Run has. `step` names the gate step for `step_panel`, and is echoed into
 *  the mint as given. `height` is the manifest's initial height in CSS
 *  pixels. */
export type PluginFrameDto = {
  installation_id: string;
  installation_name: string;
  point: PluginFramePoint;
  step?: string | null;
  height: number;
};

/** `POST /v1/runs/{run}/plugin-frames`. */
export type MintPluginFrameRequest = {
  installation_id: string;
  point: PluginFramePoint;
  step?: string;
};

/** The frame's page (no credential in it), the token its page sends on
 *  each data call, when that token stops answering (Unix ms), and the
 *  origins the frame may ask the page to open a link to. The token comes in
 *  the body only; the page hands it to the frame in `scarab:context`. */
export type MintPluginFrameResponse = {
  frame_url: string;
  token: string;
  expires_at: number;
  link_origins: string[];
};

/** The frames a Run detail lists; none when the server sends no list. */
export function pluginFramesOf(run: unknown): PluginFrameDto[] {
  const frames = (run as { plugin_frames?: PluginFrameDto[] | null } | null)?.plugin_frames;
  return Array.isArray(frames) ? frames : [];
}

/** What a mint answered: the session, or the status it was refused with. */
export type MintResult =
  | { ok: true; frame: MintPluginFrameResponse }
  | { ok: false; status: number; message: string };

/** Mint a frame session for `body` on Run `runId`. A refusal is returned,
 *  not thrown: the frame shows it in its own space. Only a browser session
 *  can mint, so this rides the session cookie and the CSRF header. */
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
    });
  } catch {
    return { ok: false, status: 0, message: "network error" };
  }
  if (!res.ok) {
    const text = await res.text().catch(() => "");
    return { ok: false, status: res.status, message: text };
  }
  try {
    return { ok: true, frame: (await res.json()) as MintPluginFrameResponse };
  } catch {
    return { ok: false, status: res.status, message: "unreadable answer" };
  }
}

/** The status a frame's page answers now, read without credentials, so a
 *  frame that never said it was ready can be told apart: turned off, or
 *  broken. The page is static and needs no credential. `0` when the
 *  request failed. */
export async function probePluginFrame(url: string): Promise<number> {
  try {
    const res = await fetch(url, { method: "HEAD", credentials: "omit", cache: "no-store", referrerPolicy: "no-referrer" });
    return res.status;
  } catch {
    return 0;
  }
}
