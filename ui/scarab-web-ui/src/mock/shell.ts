// The debug shell's requests in mock mode: the check that goes before the
// WebSocket asks for a passkey until one is confirmed, as on the server. The
// mock has no shell to open, so a spec that confirms brings its own WebSocket.
import { stepUpRefusal } from "./plugins";

let confirmed = false;

export function shellRoute(p: string, method: string): Response | null {
  if (p === "/v1/me/step-up" && method === "POST") {
    confirmed = true;
    return new Response(JSON.stringify({ valid_until: Date.now() + 5 * 60_000 }), {
      headers: { "content-type": "application/json" },
    });
  }
  const m = /^\/v1\/runs\/([^/]+)\/steps\/[^/]+\/(attach|debug-pod)$/.exec(p);
  if (!m) return null;
  // The answer to a request that asks for no WebSocket.
  if (confirmed) return new Response("Connection header did not include 'upgrade'", { status: 400 });
  return m[2] === "attach"
    ? stepUpRefusal("step.attach", "Open a shell in a running step's Pod", "window", `run ${m[1]}`, [])
    : stepUpRefusal("step.debug_pod", "Open a debug Pod for a step", "window", `run ${m[1]}`, []);
}
