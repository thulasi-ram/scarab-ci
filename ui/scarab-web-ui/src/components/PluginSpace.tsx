// The space on the Run page where a Plugin shows its own page: a bordered
// region, labelled with the installation, holding a sandboxed iframe.
//
// The iframe runs the Plugin's script in an opaque origin. Its sandbox allows
// scripts and nothing else: no same-origin, popups, forms, top navigation,
// modals or downloads. It sends no referrer and is granted no browser feature.
// The page and the frame talk only through the bridge in plugin-frame.ts.
import { Match, Show, Switch, createEffect, createMemo, createRoot, createSignal, on, onCleanup, onMount } from "solid-js";
import { type MintPluginFrameResponse, type PluginFrameDto, mintPluginFrame } from "../api/pluginFrames";
import { unauthenticated } from "../api/http";
import { me } from "../session";
import {
  type FrameDownState,
  type FrameStepLike,
  FrameSessionCache,
  acceptFrameMessage,
  clampHeight,
  contextMessage,
  frameContext,
  frameKey,
  linkTarget,
  mayOpenLink,
  mintRefusal,
  openLinkBase,
  refusedRemintDelay,
  remintDelay,
  remintRetryDelay,
  sessionUsable,
  themeTokens,
} from "../plugin-frame";
import { palette, theme } from "../theme";

/** How long a frame on screen may take, from its mint to saying it is
 *  ready, before it shows the error state. */
const LOAD_TIMEOUT_MS = 15_000;

/** Minted sessions, kept across remounts (switching steps or run tabs) for
 *  the viewer who minted them, and reused until a minute before their token
 *  ends. */
const sessions = new FrameSessionCache<MintPluginFrameResponse>();
/** When each frame last re-minted because it said its token was refused. */
const refusedAt = new Map<string, number>();

// Signing out, or a session that ended, forgets every frame session.
createRoot(() => {
  createEffect(() => {
    if (unauthenticated()) {
      sessions.clear();
      refusedAt.clear();
    }
  });
});

/** The signed-in viewer's id, or `null` while it is not known. */
function viewer(): string | null {
  if (unauthenticated()) return null;
  return me.state === "ready" || me.state === "refreshing" ? (me()?.id ?? null) : null;
}

type Phase = "minting" | "loading" | "ready" | "error";

export default function PluginSpace(props: {
  runId: string;
  frame: PluginFrameDto;
  run: { id: string; status: string; steps: readonly FrameStepLike[] };
  /** `step_panel`: the gate step the frame sits under. */
  step: FrameStepLike | null;
  /** Set when the Run detail no longer lists this frame. */
  gone: FrameDownState | null;
}) {
  const cacheKey = () => frameKey(props.runId, props.frame);
  // Why the frame shows no page, if the Run detail stopped listing it. A
  // memo, so a poll that leaves the answer the same changes nothing.
  const gone = createMemo(() => props.gone);
  const [phase, setPhase] = createSignal<Phase>("minting");
  // Why the frame shows no page, if a mint was refused for good.
  const [refused, setRefused] = createSignal<FrameDownState | null>(null);
  const [session, setSession] = createSignal<MintPluginFrameResponse | null>(null);
  const [height, setHeight] = createSignal(clampHeight(props.frame.point, props.frame.height) ?? 80);
  const [loaded, setLoaded] = createSignal(false);
  // Set once the space has been on screen: the iframe loads lazily, so the
  // load timeout starts only then.
  const [onScreen, setOnScreen] = createSignal(typeof IntersectionObserver === "undefined");
  let section: HTMLElement | undefined;
  let iframe: HTMLIFrameElement | undefined;
  let loadTimer: ReturnType<typeof setTimeout> | undefined;
  let remintTimer: ReturnType<typeof setTimeout> | undefined;
  let refusedTimer: ReturnType<typeof setTimeout> | undefined;
  let remintWhenVisible = false;
  // Re-mints in a row that failed.
  let failures = 0;
  // Bumped by every fresh start: an answer to an older one is ignored.
  let generation = 0;
  // Set on unmount: a mint still in flight then only fills the cache.
  let disposed = false;
  // The session the load timeout's mint got back: "Try again" loads the page
  // with it instead of minting another.
  let spare: MintPluginFrameResponse | null = null;
  // When this frame last opened a link.
  let linkOpenedAt: number | null = null;

  const down = () => gone() ?? refused();

  const clearTimers = () => {
    clearTimeout(loadTimer);
    clearTimeout(remintTimer);
    clearTimeout(refusedTimer);
    loadTimer = remintTimer = refusedTimer = undefined;
    remintWhenVisible = false;
  };

  const mintBody = () => ({
    installation_id: props.frame.installation_id,
    point: props.frame.point,
    ...(props.frame.step != null ? { step: props.frame.step } : {}),
  });

  const scheduleRemint = (delay: number) => {
    clearTimeout(remintTimer);
    remintTimer = setTimeout(() => {
      if (document.visibilityState === "visible") void mint(true);
      else remintWhenVisible = true;
    }, delay);
  };

  /** Show `why` in place of the page, and stop. Only this frame's session
   *  is forgotten, unless the viewer has no login session: then no other
   *  frame's session works either. */
  const stop = (why: FrameDownState) => {
    clearTimers();
    spare = null;
    sessions.delete(cacheKey());
    if (why === "signin") sessions.clear();
    setRefused(why);
  };

  /** Mint a session. A re-mint keeps the page: the frame gets the new token
   *  in the next context. */
  const mint = async (again: boolean) => {
    const gen = again ? generation : ++generation;
    if (!again) {
      setRefused(null);
      setPhase("minting");
    }
    const key = cacheKey();
    const who = viewer();
    const res = await mintPluginFrame(props.runId, mintBody());
    if (res.ok && who != null && who === viewer()) sessions.set(who, key, res.frame);
    if (disposed || gone() || gen !== generation) return;
    if (res.ok) {
      failures = 0;
      setSession(res.frame);
      if (!again) setPhase("loading");
      scheduleRemint(remintDelay(res.frame.expires_at, Date.now()));
      return;
    }
    const why = mintRefusal(res.status, res.code);
    if (why !== "retry" && why !== "error") {
      stop(why);
      return;
    }
    if (again) {
      // The frame keeps its page and its current token while this tries
      // again: later each time, and not for ever.
      failures += 1;
      const wait = remintRetryDelay(failures);
      if (wait != null) {
        scheduleRemint(wait);
        return;
      }
    }
    clearTimers();
    setPhase("error");
  };

  const start = () => {
    const cached = sessions.get(viewer(), cacheKey());
    if (cached && sessionUsable(cached.expires_at, Date.now())) {
      setSession(cached);
      setPhase("loading");
      scheduleRemint(remintDelay(cached.expires_at, Date.now()));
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
          session: { token: s.token, expires_at: s.expires_at, links: s.links, connection_links: s.connection_links },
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
  };

  /** The frame on screen did not say it was ready in time. Ask the mint
   *  why: a refusal names the reason (turned off, held, signed out); a
   *  session means the page itself is broken, and is kept for "Try again". */
  const loadTimedOut = async () => {
    loadTimer = undefined;
    if (phase() === "ready" || down()) return;
    const gen = ++generation;
    if (phase() === "minting" || !session()) {
      clearTimers();
      setPhase("error");
      return;
    }
    const key = cacheKey();
    const who = viewer();
    const res = await mintPluginFrame(props.runId, mintBody());
    if (res.ok && who != null && who === viewer()) sessions.set(who, key, res.frame);
    if (disposed || gen !== generation || gone() || phase() === "ready") return;
    if (res.ok) spare = res.frame;
    const why = res.ok ? "error" : mintRefusal(res.status, res.code);
    if (why !== "retry" && why !== "error") {
      stop(why);
      return;
    }
    clearTimers();
    setPhase("error");
  };

  // The load timeout runs while the space is on screen and its page is not
  // ready; it starts once, not again when the mint turns into the load.
  const waiting = createMemo(() => onScreen() && !down() && (phase() === "minting" || phase() === "loading"));
  createEffect(
    on(waiting, (w) => {
      clearTimeout(loadTimer);
      loadTimer = w ? setTimeout(() => void loadTimedOut(), LOAD_TIMEOUT_MS) : undefined;
    }),
  );

  /** The frame's data route refused its token: mint a new one at once, at
   *  most once every 10 seconds per frame. The new token goes to the frame
   *  in the next context. */
  const onTokenRefused = () => {
    if (refusedTimer !== undefined || !session() || down() || phase() === "error") return;
    const key = cacheKey();
    refusedTimer = setTimeout(
      () => {
        refusedTimer = undefined;
        refusedAt.set(key, Date.now());
        void mint(true);
      },
      refusedRemintDelay(refusedAt.get(key) ?? null, Date.now()),
    );
  };

  const onMessage = (ev: MessageEvent) => {
    const m = acceptFrameMessage(ev, iframe?.contentWindow ?? null);
    if (!m) return;
    if (m.type === "scarab:ready") {
      setPhase("ready");
      post();
    } else if (m.type === "scarab:resize") {
      const h = clampHeight(props.frame.point, m.height);
      if (h != null) setHeight(h);
    } else if (m.type === "scarab:open-link") {
      // Only right after a click in this frame, at most once a second, only
      // a slot an admin bound (for the named connection, when the frame
      // names one), and only under its base URL.
      const now = Date.now();
      const may = mayOpenLink({
        ready: phase() === "ready",
        // Absent in an older browser: focus alone decides there.
        activation: (navigator.userActivation as UserActivation | undefined)?.isActive,
        focused: iframe != null && document.activeElement === iframe,
        lastOpenAt: linkOpenedAt,
        now,
      });
      if (!may) return;
      const base = openLinkBase(session(), m);
      const target = base == null ? null : linkTarget(base, m.path);
      if (!target) return;
      linkOpenedAt = now;
      window.open(target, "_blank", "noopener,noreferrer");
    } else if (m.type === "scarab:token-refused") {
      onTokenRefused();
    }
  };

  const onVisible = () => {
    if (document.visibilityState === "visible" && remintWhenVisible) {
      remintWhenVisible = false;
      void mint(true);
    }
  };

  /** Try again after an error: a fresh page, with the session the load
   *  timeout's mint got back if it is still good, else a fresh one. */
  const retry = async () => {
    clearTimers();
    failures = 0;
    setLoaded(false);
    const s = spare;
    spare = null;
    // The error state removed the iframe; the session mounts a new one.
    if (s && sessionUsable(s.expires_at, Date.now())) {
      // An answer to anything started before is ignored.
      ++generation;
      setRefused(null);
      setSession(s);
      setPhase("loading");
      scheduleRemint(remintDelay(s.expires_at, Date.now()));
      return;
    }
    sessions.delete(cacheKey());
    await mint(false);
  };

  onMount(() => {
    window.addEventListener("message", onMessage);
    document.addEventListener("visibilitychange", onVisible);
    if (typeof IntersectionObserver !== "undefined" && section) {
      const io = new IntersectionObserver((entries) => {
        if (entries.some((e) => e.isIntersecting)) {
          setOnScreen(true);
          io.disconnect();
        }
      });
      io.observe(section);
      onCleanup(() => io.disconnect());
    }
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
    on(gone, (gone) => {
      if (gone) {
        clearTimers();
        return;
      }
      const s = session();
      if (!s || refused()) {
        start();
        return;
      }
      setLoaded(false);
      setPhase("loading");
      scheduleRemint(remintDelay(s.expires_at, Date.now()));
    }),
  );

  return (
    <section
      ref={section}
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
        <Match when={down() === "held"}>
          <p class="pspace-msg">
            Held: the plugin runtime is not running this plugin. An org admin can see why in the org's plugin
            settings.
          </p>
        </Match>
        <Match when={down() === "unreadable"}>
          <p class="pspace-msg">
            This server cannot read this plugin's installation. An org admin can see which version of Scarab it
            needs in the org's plugin settings.
          </p>
        </Match>
        <Match when={down() === "signin"}>
          <p class="pspace-msg">Sign in to see this panel.</p>
        </Match>
        <Match when={down() === "forbidden"}>
          <p class="pspace-msg">You can no longer see this Run's plugin panel.</p>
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
