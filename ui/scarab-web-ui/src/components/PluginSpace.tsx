// The space on the Run page where a Plugin shows its own page: a bordered
// region, labelled with the installation, holding a sandboxed iframe.
//
// The iframe runs the Plugin's script in an opaque origin. Its sandbox allows
// scripts and nothing else: no same-origin, popups, forms, top navigation,
// modals or downloads. It sends no referrer and is granted no browser feature.
// The page and the frame talk only through the bridge in plugin-frame.ts.
import { Match, Show, Switch, createEffect, createMemo, createSignal, on, onCleanup, onMount } from "solid-js";
import {
  type MintPluginFrameResponse,
  type PluginFrameDto,
  mintPluginFrame,
  probePluginFrame,
} from "../api/pluginFrames";
import {
  type FrameDownState,
  type FrameStepLike,
  acceptFrameMessage,
  clampHeight,
  contextMessage,
  frameContext,
  frameKey,
  linkTarget,
  remintDelay,
  themeTokens,
} from "../plugin-frame";
import { palette, theme } from "../theme";

/** How long a frame has to say it is ready after its page loads. */
const READY_TIMEOUT_MS = 10_000;
/** How long to wait before trying a failed re-mint again. */
const REMINT_RETRY_MS = 30_000;

/** Minted sessions, kept across remounts (switching steps or run tabs) and
 *  reused until a minute before their token ends. */
const sessions = new Map<string, MintPluginFrameResponse>();

type Phase = "minting" | "loading" | "ready" | "error" | "off";

export default function PluginSpace(props: {
  runId: string;
  frame: PluginFrameDto;
  run: { id: string; status: string; steps: readonly FrameStepLike[] };
  /** `step_panel`: the gate step the frame sits under. */
  step: FrameStepLike | null;
  /** Set when the Run detail no longer lists this frame. */
  gone: FrameDownState | null;
}) {
  const cacheKey = () => `${props.runId}|${frameKey(props.frame)}`;
  // Why the frame shows no page, if the Run detail stopped listing it. A
  // memo, so a poll that leaves the answer the same changes nothing.
  const gone = createMemo(() => props.gone);
  const [phase, setPhase] = createSignal<Phase>("minting");
  const [session, setSession] = createSignal<MintPluginFrameResponse | null>(null);
  const [height, setHeight] = createSignal(clampHeight(props.frame.point, props.frame.height) ?? 80);
  const [loaded, setLoaded] = createSignal(false);
  let iframe: HTMLIFrameElement | undefined;
  let readyTimer: ReturnType<typeof setTimeout> | undefined;
  let remintTimer: ReturnType<typeof setTimeout> | undefined;
  let remintWhenVisible = false;
  // Set on unmount: a mint still in flight then only fills the cache.
  let disposed = false;

  const clearTimers = () => {
    clearTimeout(readyTimer);
    clearTimeout(remintTimer);
    readyTimer = remintTimer = undefined;
    remintWhenVisible = false;
  };

  const scheduleRemint = (s: MintPluginFrameResponse, delay = remintDelay(s.expires_at, Date.now())) => {
    clearTimeout(remintTimer);
    remintTimer = setTimeout(() => {
      if (document.visibilityState === "visible") void mint(true);
      else remintWhenVisible = true;
    }, delay);
  };

  /** Mint a session. A re-mint keeps the page: the frame gets the new token
   *  in the next context. */
  const mint = async (again: boolean) => {
    if (!again) setPhase("minting");
    const body = {
      installation_id: props.frame.installation_id,
      point: props.frame.point,
      ...(props.frame.step != null ? { step: props.frame.step } : {}),
    };
    const key = cacheKey();
    const res = await mintPluginFrame(props.runId, body);
    if (res.ok) sessions.set(key, res.frame);
    if (disposed || gone()) return;
    if (res.ok) {
      setSession(res.frame);
      if (!again) setPhase("loading");
      scheduleRemint(res.frame);
      return;
    }
    if (res.status === 503) {
      setPhase("off");
      return;
    }
    const s = session();
    if (again && s && s.expires_at > Date.now()) {
      // The token still works for a while: try again before it ends.
      scheduleRemint(s, Math.min(REMINT_RETRY_MS, Math.max(0, s.expires_at - Date.now())));
      return;
    }
    setPhase("error");
  };

  const start = () => {
    const cached = sessions.get(cacheKey());
    if (cached && remintDelay(cached.expires_at, Date.now()) > 0) {
      setSession(cached);
      setPhase("loading");
      scheduleRemint(cached);
    } else {
      void mint(false);
    }
  };

  const tokens = () => {
    // Read after the theme attributes changed: the signals are set after the
    // attribute, so the computed style already has the new values.
    theme();
    palette();
    const style = getComputedStyle(document.documentElement);
    return themeTokens((n) => style.getPropertyValue(n));
  };

  /** The context as text: the effect below posts it only when it changes,
   *  not on every poll of the Run. */
  const context = createMemo(() => {
    const s = session();
    if (!s) return null;
    return JSON.stringify(
      contextMessage(
        frameContext({
          point: props.frame.point,
          name: props.frame.installation_name,
          run: props.run,
          step: props.step,
          theme: { mode: theme(), palette: palette(), tokens: tokens() },
          session: { token: s.token, expires_at: s.expires_at },
        }),
      ),
    );
  });

  const post = () => {
    const c = context();
    // Any origin: the frame's is opaque. The message holds only what the
    // viewer sees on this page, and the frame's own data token.
    if (c && iframe?.contentWindow) iframe.contentWindow.postMessage(JSON.parse(c), "*");
  };

  createEffect(() => {
    context();
    if (loaded()) post();
  });

  const onLoad = () => {
    setLoaded(true);
    post();
    clearTimeout(readyTimer);
    if (phase() === "ready") return;
    readyTimer = setTimeout(async () => {
      const s = session();
      if (!s || phase() === "ready") return;
      const status = await probePluginFrame(s.frame_url);
      if (disposed || phase() === "ready") return;
      setPhase(status === 503 ? "off" : "error");
    }, READY_TIMEOUT_MS);
  };

  const onMessage = (ev: MessageEvent) => {
    const m = acceptFrameMessage(ev, iframe?.contentWindow ?? null);
    if (!m) return;
    if (m.type === "scarab:ready") {
      clearTimeout(readyTimer);
      setPhase("ready");
      post();
    } else if (m.type === "scarab:resize") {
      const h = clampHeight(props.frame.point, m.height);
      if (h != null) setHeight(h);
    } else if (m.type === "scarab:open-link") {
      const target = linkTarget(m.url, session()?.link_origins ?? []);
      if (target) window.open(target, "_blank", "noopener,noreferrer");
    }
  };

  const onVisible = () => {
    if (document.visibilityState === "visible" && remintWhenVisible) {
      remintWhenVisible = false;
      void mint(true);
    }
  };

  /** Try again after an error: a fresh session and a fresh page. */
  const retry = async () => {
    clearTimers();
    sessions.delete(cacheKey());
    setLoaded(false);
    // The error state removed the iframe; the new session mounts a new one.
    await mint(false);
  };

  onMount(() => {
    window.addEventListener("message", onMessage);
    document.addEventListener("visibilitychange", onVisible);
  });
  onCleanup(() => {
    disposed = true;
    window.removeEventListener("message", onMessage);
    document.removeEventListener("visibilitychange", onVisible);
    clearTimers();
  });

  // Start; stop when the Run detail stops listing the frame, and start
  // again if it lists it again.
  createEffect(
    on(
      gone,
      (gone) => {
        if (gone) {
          clearTimers();
          return;
        }
        const s = session();
        if (!s) {
          start();
          return;
        }
        setLoaded(false);
        setPhase("loading");
        scheduleRemint(s);
      },
    ),
  );

  const down = () => gone() ?? (phase() === "off" ? "off" : null);

  return (
    <section
      class="pspace"
      classList={{ "pspace-run": props.frame.point === "run_panel" }}
      aria-label={`${props.frame.installation_name} plugin`}
    >
      <div class="pspace-label">
        <span>{props.frame.installation_name} · plugin</span>
        <Show when={!down() && (phase() === "minting" || phase() === "loading")}>
          <span class="pspace-note">loading…</span>
        </Show>
      </div>
      <Switch>
        <Match when={down() === "uninstalled"}>
          <p class="pspace-msg">Uninstalled: this plugin is no longer installed in the org.</p>
        </Match>
        <Match when={down() === "off"}>
          <p class="pspace-msg">Turned off: an org admin turned this plugin off.</p>
        </Match>
        <Match when={phase() === "error"}>
          <p class="pspace-msg">
            Could not load the plugin's page.{" "}
            <button type="button" class="linklike" onClick={() => void retry()}>
              Try again
            </button>
          </p>
        </Match>
        <Match when={session()}>
          {(s) => (
            <iframe
              ref={iframe}
              title={`${props.frame.installation_name} plugin`}
              src={s().frame_url}
              sandbox="allow-scripts"
              referrerpolicy="no-referrer"
              allow=""
              loading="lazy"
              style={{ height: `${height()}px` }}
              onLoad={onLoad}
            />
          )}
        </Match>
      </Switch>
    </section>
  );
}
