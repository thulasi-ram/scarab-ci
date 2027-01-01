// Saves a list the server answers as a CSV file: who has access, what
// repositories set differently. The server records each download as a security
// event.
import { Show } from "solid-js";
import type { CsvFile } from "../api/http";
import BusyButton, { useAction } from "./BusyButton";
import Icon from "./Icon";

export default function CsvDownload(props: {
  read: () => Promise<CsvFile>;
  label: string;
  /** What the file lists. */
  title: string;
}) {
  const downloading = useAction(async () => {
    const { name, file } = await props.read();
    const url = URL.createObjectURL(file);
    const a = document.createElement("a");
    a.href = url;
    a.download = name;
    a.click();
    setTimeout(() => URL.revokeObjectURL(url), 0);
  });
  return (
    <>
      <BusyButton
        class="btn btn-ghost btn-sm"
        type="button"
        busy={downloading.busy()}
        busyLabel="Preparing…"
        title={props.title}
        onClick={() => void downloading.run()}
      >
        <Icon icon="download" size={14} /> {props.label}
      </BusyButton>
      <Show when={downloading.failure()}>
        <span class="error" role="alert">{downloading.failure()}</span>
      </Show>
    </>
  );
}
