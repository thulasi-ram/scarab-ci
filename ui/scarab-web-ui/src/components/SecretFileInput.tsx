// A secret file input of the Run dialog, for a Field. The file is read here
// and sent with the request that starts the Run: nothing is uploaded before,
// and nothing of it is shown, so there is no eye as on SecretInput.
import { createSignal, Show } from "solid-js";
import { formatDeclaredSize, formatSize } from "../format";
import { SECRET_MAX_BYTES, type SecretFileValue } from "../params";
import { useFieldAttrs } from "./Field";
import Icon from "./Icon";

export default function SecretFileInput(props: {
  value: SecretFileValue | null;
  onValue: (v: SecretFileValue) => void;
  disabled?: boolean;
}) {
  const a = useFieldAttrs({});
  const [problem, setProblem] = createSignal<string | null>(null);
  let input!: HTMLInputElement;
  const choose = () => input.click();
  const picked = async () => {
    const file = input.files?.[0];
    // The same file can be picked again after it changed.
    input.value = "";
    if (!file) return;
    setProblem(null);
    if (file.size > SECRET_MAX_BYTES) {
      setProblem(`${file.name} is larger than the ${formatDeclaredSize(SECRET_MAX_BYTES)} a secret input takes`);
      return;
    }
    try {
      const bytes = new Uint8Array(await file.arrayBuffer());
      const base64 = btoa(Array.from(bytes, (b) => String.fromCharCode(b)).join(""));
      props.onValue({ kind: "secret", filename: file.name, size: bytes.length, base64 });
    } catch {
      setProblem(`could not read ${file.name}`);
    }
  };

  return (
    <>
      <input ref={input} type="file" class="sr-only" tabIndex={-1} aria-hidden="true" onChange={() => void picked()} />
      <Show
        when={props.value}
        fallback={
          <div class="fp-pick">
            <button
              type="button"
              id={a.id()}
              class="btn btn-ghost btn-sm"
              aria-label="Choose file"
              aria-describedby={a.describedBy()}
              disabled={props.disabled}
              onClick={choose}
            >
              <Icon icon="file" size={13} /> Choose file
            </button>
            <span class="fp-meta">up to {formatDeclaredSize(SECRET_MAX_BYTES)}</span>
          </div>
        }
      >
        {(v) => (
          <div class="fp-done">
            <span class="fp-ic">
              <Icon icon="key-round" size={15} />
            </span>
            <span class="fp-tx">
              <span class="fp-nm">{v().filename}</span>
              <span class="fp-sub">{formatSize(v().size)}</span>
            </span>
            <button
              type="button"
              id={a.id()}
              class="btn btn-ghost btn-sm"
              aria-label="Replace file"
              aria-describedby={a.describedBy()}
              disabled={props.disabled}
              onClick={choose}
            >
              Replace
            </button>
          </div>
        )}
      </Show>
      <Show when={problem()}>
        {(p) => (
          <p class="fp-cf-err" role="alert">
            <Icon icon="circle-alert" size={13} />
            <span>{p()}</span>
          </p>
        )}
      </Show>
    </>
  );
}
