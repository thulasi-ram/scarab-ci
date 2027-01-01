// Saves who has access to an org, or to the whole server, as a CSV file for
// an access review. The server records each download as a security event.
import { Show } from "solid-js";
import { accessReviewCsv } from "../api/client";
import BusyButton, { useAction } from "./BusyButton";

/** `org`: one org; `null`: the whole server, for its owners. */
export default function AccessReviewDownload(props: { org: string | null; label: string }) {
  const downloading = useAction(async () => {
    const { name, file } = await accessReviewCsv(props.org);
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
        title="Who holds which role, token and approval, as a CSV file"
        onClick={() => void downloading.run()}
      >
        {props.label}
      </BusyButton>
      <Show when={downloading.failure()}>
        <span class="error" role="alert">{downloading.failure()}</span>
      </Show>
    </>
  );
}
