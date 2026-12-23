import { createSignal, onCleanup, Show } from "solid-js";
import { copyText } from "../clipboard";
import Icon from "./Icon";

/** A button that copies `text`, and says for two seconds whether it did.
 *  With no `label` it is the icon alone, named by `aria-label`. The text is
 *  on the page beside it, to select when the browser does not copy; with
 *  `reveal` it is not, and a copy that fails shows it under the button. */
export default function CopyButton(props: {
  text: string;
  label?: string;
  "aria-label"?: string;
  reveal?: boolean;
}) {
  const [copy, setCopy] = createSignal<"copied" | "failed" | null>(null);
  const [revealed, setRevealed] = createSignal(false);
  let timer: ReturnType<typeof setTimeout> | undefined;
  onCleanup(() => clearTimeout(timer));
  const onCopy = async () => {
    const copied = await copyText(props.text);
    setCopy(copied ? "copied" : "failed");
    setRevealed(!copied && !!props.reveal);
    clearTimeout(timer);
    timer = setTimeout(() => setCopy(null), 2000);
  };
  const said = () => (copy() === "copied" ? "copied" : copy() === "failed" ? "could not copy" : null);
  return (
    <>
      <button
        class="btn btn-ghost btn-sm"
        type="button"
        aria-label={props["aria-label"]}
        title={props.label ? undefined : props["aria-label"]}
        onClick={() => void onCopy()}
      >
        <Icon icon={copy() === "copied" ? "check" : "copy"} size={12} />
        {/* The icon alone says "copied"; a failure needs words. */}
        <Show when={props.label || copy() === "failed"}>{` ${said() ?? props.label}`}</Show>
      </button>
      <span class="sr-only" role="status">
        {said()}
      </span>
      <Show when={revealed()}>
        <p>The browser did not copy it. Select it here:</p>
        <pre class="copy-text">{props.text}</pre>
      </Show>
    </>
  );
}
