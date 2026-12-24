// Debug shell — an interactive TTY into a RUNNING step's Pod, or into a fresh
// debug Pod of a finished step. It bridges an open WebSocket to an xterm
// terminal: keystrokes → the Pod's shell stdin, shell output → the terminal.
// The page opens the socket first (`openShellSocket`), which may ask for a
// passkey, and mounts this once it is open, so the terminal never covers the
// question. Rendered as a modal overlay; it closes the socket when it goes.
import { onMount, onCleanup } from "solid-js";
import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import "@xterm/xterm/css/xterm.css";

export default function DebugShell(props: {
  step: string;
  /** Open, and this component's to close. */
  socket: WebSocket;
  /** "attach" = shell into the live step Pod; "debug-pod" = reproduce a
   * finished step in a fresh ephemeral Pod and shell into that. */
  mode: "attach" | "debug-pod";
  /** What had the focus when the shell was asked for. */
  openedFrom: Element | null;
  onClose: () => void;
}) {
  let host: HTMLDivElement | undefined;
  let overlay: HTMLDivElement | undefined;
  let term: Terminal | undefined;

  onMount(() => {
    // xterm draws on a canvas, so it takes colours, not CSS variables: read
    // the terminal tokens once, so the shell matches the palette in use.
    const css = getComputedStyle(document.documentElement);
    const token = (name: string, fallback: string) => css.getPropertyValue(name).trim() || fallback;
    const t = new Terminal({
      fontFamily: '"JetBrains Mono", ui-monospace, Menlo, monospace',
      // The Mono text style (--t-mono, 12px): a canvas takes a number, not the CSS token.
      fontSize: 12,
      cursorBlink: true,
      theme: {
        background: token("--terminal", "#0e1a14"),
        foreground: token("--terminal-ink", "#cfe2d6"),
        cursor: token("--terminal-cursor", "#2ea77f"),
      },
    });
    const fit = new FitAddon();
    t.loadAddon(fit);
    t.open(host!);
    fit.fit();
    term = t;

    if (props.mode === "debug-pod") t.writeln(`\x1b[2m reproducing ${props.step} in a fresh pod…\x1b[0m`);
    t.writeln("\x1b[2m attached — type below (Ctrl-D to end)\x1b[0m\r\n");
    const sock = props.socket;
    sock.onmessage = (e) => {
      const data =
        typeof e.data === "string" ? e.data : new TextDecoder().decode(new Uint8Array(e.data));
      t.write(data);
    };
    sock.onclose = () => t.writeln("\r\n\x1b[2m — shell closed —\x1b[0m");
    sock.onerror = () =>
      t.writeln("\r\n\x1b[31m — connection error (is the step still running?) —\x1b[0m");
    // Keystrokes → the Pod's shell stdin.
    t.onData((d) => {
      if (sock.readyState === WebSocket.OPEN) sock.send(d);
    });

    const onResize = () => fit.fit();
    window.addEventListener("resize", onResize);
    // Take the keyboard, unless the user went on to something else on the page
    // while the shell was opening. The passkey dialog has given the focus back
    // by now.
    const at = document.activeElement;
    if (!at || at === document.body || at === props.openedFrom) t.focus();
    onCleanup(() => window.removeEventListener("resize", onResize));
  });

  onCleanup(() => {
    if (overlay?.contains(document.activeElement)) (props.openedFrom as HTMLElement | null)?.focus?.();
    props.socket.close();
    term?.dispose();
  });

  return (
    <div class="shell-overlay" ref={overlay} onClick={props.onClose}>
      <div class="shell-modal" onClick={(e) => e.stopPropagation()}>
        <div class="shell-h">
          <span class="mono">
            ⌗ {props.mode === "debug-pod" ? "debug pod" : "debug shell"} · {props.step}
          </span>
          <span class="shell-sub mono">
            {props.mode === "debug-pod" ? "reproduction · " : ""}interactive · Administer-gated
          </span>
          <button class="shell-close" onClick={props.onClose} title="close">
            ✕
          </button>
        </div>
        <div class="shell-term" ref={host} />
      </div>
    </div>
  );
}
