// The debug shell's WebSocket (git-bug aeba20a). A browser cannot send
// `x-csrf-token` on a handshake, so the token rides as a subprotocol; and a
// refused handshake says nothing, so a plain GET of the same URL goes first,
// through the step-up retry, to open the window.
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { openShellSocket } from "./api/client";
import { stepUpPrompt } from "./api/step-up";

const fetches: { url: string; init: RequestInit | undefined }[] = [];
const sockets: { url: string; protocols: string[] }[] = [];
let probeStatus = 400;
let handshake: "open" | "close" = "open";

class FakeSocket {
  constructor(url: string, protocols: string[]) {
    sockets.push({ url, protocols });
    queueMicrotask(() => (handshake === "open" ? this.onopen?.() : this.onclose?.()));
  }
  onopen?: () => void;
  onclose?: () => void;
  close() {}
}

beforeEach(() => {
  fetches.length = 0;
  sockets.length = 0;
  probeStatus = 400;
  handshake = "open";
  vi.stubGlobal("document", { cookie: "theme=dark; scarab_csrf=tok-123" });
  vi.stubGlobal("location", { protocol: "https:", host: "ci.example.com" });
  vi.stubGlobal("WebSocket", FakeSocket);
  vi.stubGlobal("fetch", async (url: string, init?: RequestInit) => {
    fetches.push({ url, init });
    return new Response("connection header did not include 'upgrade'", { status: probeStatus });
  });
});

afterEach(() => vi.unstubAllGlobals());

describe("openShellSocket", () => {
  it("checks the URL first, then offers the CSRF token as a subprotocol", async () => {
    const opened = await openShellSocket("r 1", "build", "debug-pod");
    expect(opened.kind).toBe("open");
    expect(fetches.map((f) => f.url)).toEqual(["/v1/runs/r%201/steps/build/debug-pod"]);
    expect((fetches[0]!.init?.headers as Record<string, string>)["x-csrf-token"]).toBe("tok-123");
    expect(sockets).toEqual([
      {
        url: "wss://ci.example.com/v1/runs/r%201/steps/build/debug-pod",
        protocols: ["scarab.v1", "scarab.csrf.tok-123"],
      },
    ]);
  });

  it("says why when the server cannot be reached, instead of hanging", async () => {
    vi.stubGlobal("fetch", async () => {
      throw new TypeError("Failed to fetch");
    });
    const opened = await openShellSocket("r1", "build", "attach");
    expect(opened).toEqual({ kind: "refused", reason: "Could not open the shell: Failed to fetch." });
    expect(sockets).toEqual([]);
  });

  it.each([403, 404, 503])("opens no socket when the check answers %i, and says why", async (status) => {
    probeStatus = status;
    expect((await openShellSocket("r1", "build", "attach")).kind).toBe("refused");
    expect(sockets).toEqual([]);
  });

  it("says so when the server refuses the connection", async () => {
    handshake = "close";
    expect(await openShellSocket("r1", "build", "attach")).toMatchObject({ kind: "refused", reason: expect.stringContaining("refused the connection") });
  });

  it("asks for the passkey before any socket, and Cancel opens none and says nothing", async () => {
    const refusal = { code: "step_up_required", mode: "window", op: "step.attach", message: "Confirm.", summary: { operation: "Open a shell", target: "r1", changes: [] } };
    let confirmed = false;
    vi.stubGlobal("fetch", async () =>
      confirmed ? new Response("no upgrade", { status: 400 }) : new Response(JSON.stringify(refusal), { status: 403 }),
    );
    const cancelled = openShellSocket("r1", "build", "attach");
    await vi.waitFor(() => expect(stepUpPrompt()).not.toBeNull());
    expect(sockets).toEqual([]);
    stepUpPrompt()!.settle(false);
    expect(await cancelled).toEqual({ kind: "cancelled" });
    expect(sockets).toEqual([]);

    const opening = openShellSocket("r1", "build", "attach");
    await vi.waitFor(() => expect(stepUpPrompt()).not.toBeNull());
    expect(sockets).toEqual([]);
    confirmed = true;
    stepUpPrompt()!.settle(true);
    expect((await opening).kind).toBe("open");
    expect(sockets).toHaveLength(1);
  });
});
