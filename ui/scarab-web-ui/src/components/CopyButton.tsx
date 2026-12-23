import { createSignal, onCleanup, Show } from "solid-js";
import Icon from "./Icon";

/** A button that copies `text`, and says so for two seconds. With no
 *  `label` it is the icon alone, named by `aria-label`. */
export default function CopyButton(props: { text: string; label?: string; "aria-label"?: string }) {
  const [copied, setCopied] = createSignal(false);
  let timer: ReturnType<typeof setTimeout> | undefined;
  onCleanup(() => clearTimeout(timer));
  const copy = async () => {
    try {
      await navigator.clipboard?.writeText(props.text);
      setCopied(true);
      clearTimeout(timer);
      timer = setTimeout(() => setCopied(false), 2000);
    } catch {
      /* the clipboard refused; the text is on screen to select */
    }
  };
  return (
    <button
      class="btn btn-ghost btn-sm"
      type="button"
      aria-label={props["aria-label"]}
      title={props.label ? undefined : props["aria-label"]}
      onClick={() => void copy()}
    >
      <Icon icon={copied() ? "check" : "copy"} size={12} />
      <Show when={props.label}>{copied() ? " copied" : ` ${props.label}`}</Show>
    </button>
  );
}
