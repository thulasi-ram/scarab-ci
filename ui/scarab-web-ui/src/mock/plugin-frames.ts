// Plugin frames in mock mode: the plugin gate Run (libraries.ts) lists a
// frame of `argocd-prod`, and the mint answers with a page the Vite dev server
// serves from `mock-frames/` (vite.config.ts, mock mode only). Pick which
// frames the Run lists with `?frames=`:
//
//   /acme/edge-gateway/runs/<PLUGIN>               a frame below the `live` gate's pane
//   /acme/edge-gateway/runs/<PLUGIN>?frames=run    a frame below the step graph
//   /acme/edge-gateway/runs/<PLUGIN>?frames=both   both
//   /acme/edge-gateway/runs/<PLUGIN>?frames=none   none
//
// The mint hands out one bound link slot, `dashboard`, under the mock Argo
// CD's address. A Playwright spec can point the mint at another page, bind
// other link slots, shorten the token's life, refuse the mint, or make the
// first token one the frame's data route refuses, by setting
// `window.__scarabMockFrame` before the app boots:
// `{ entry, links, expiresInMs, refuse: {status, code?}, refuseFirstToken }`.
// The mock counts the sessions it mints in `window.__scarabMockFrameMints`.
import type { PluginFrameDto } from "../api/pluginFrames";

/** The mock's `argocd-prod` installation, the releaser of the plugin gate. */
export const MOCK_FRAME_INSTALLATION = "5c3e8a1d07";
const NAME = "argocd-prod";

type MockFrameKnobs = {
  entry?: string;
  /** The bound link slots: slot name to base URL. */
  links?: Record<string, string>;
  expiresInMs?: number;
  /** Refuse every mint with this status, and `code` in a JSON body. */
  refuse?: { status: number; code?: string };
  /** Give out a first token the mock data route refuses (401). */
  refuseFirstToken?: boolean;
};
const knobs = (): MockFrameKnobs =>
  (window as unknown as { __scarabMockFrame?: MockFrameKnobs }).__scarabMockFrame ?? {};

/** The frames the plugin gate Run lists, by the page's `?frames=`. A killed
 *  installation lists none, as the server does. */
export function mockPluginFrames(killed: boolean): PluginFrameDto[] {
  if (killed) return [];
  const which = new URLSearchParams(window.location.search).get("frames") ?? "step";
  const step: PluginFrameDto = {
    installation_id: MOCK_FRAME_INSTALLATION,
    installation_name: NAME,
    point: "step_panel",
    step: "live",
    height: 300,
  };
  const run: PluginFrameDto = {
    installation_id: MOCK_FRAME_INSTALLATION,
    installation_name: NAME,
    point: "run_panel",
    height: 120,
  };
  return which === "none" ? [] : which === "run" ? [run] : which === "both" ? [step, run] : [step];
}

let minted = 0;

/** `POST /v1/runs/{run}/plugin-frames` for `runId`, or `null` for any other
 *  request. */
export function pluginFrameRoute(
  p: string,
  method: string,
  body: string,
  runId: string,
  json: (body: unknown, init?: ResponseInit) => Response,
): Response | null {
  if (method !== "POST" || p !== `/v1/runs/${runId}/plugin-frames`) return null;
  let req: { installation_id?: string; point?: string };
  try {
    req = JSON.parse(body) as typeof req;
  } catch {
    return new Response("the body is not JSON", { status: 400 });
  }
  if (req.installation_id !== MOCK_FRAME_INSTALLATION) {
    return new Response("no such installation in this org", { status: 404 });
  }
  const k = knobs();
  if (k.refuse) {
    const { status, code } = k.refuse;
    return code ? json({ code, message: `refused: ${code}` }, { status }) : new Response("refused", { status });
  }
  const entry = k.entry ?? (req.point === "run_panel" ? "run.html" : "step.html");
  minted += 1;
  (window as unknown as { __scarabMockFrameMints?: number }).__scarabMockFrameMints = minted;
  return json({
    frame_url: `${window.location.origin}/v1/plugin-frames/${MOCK_FRAME_INSTALLATION}/${entry}`,
    // The mock data route (mock-frames/serve.ts) takes `mock-token-<n>` only.
    token: k.refuseFirstToken && minted === 1 ? "refused-token-1" : `mock-token-${minted}`,
    expires_at: Date.now() + (k.expiresInMs ?? 10 * 60_000),
    links: k.links ?? { dashboard: "https://argocd.acme.example" },
  });
}
