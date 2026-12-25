// The Leak checks row of Organization settings → Security: how many times each person
// may run "Check a leaked value" (Org settings › Secrets) per rolling hour and
// per rolling day. Admins read the two limits; an Owner changes them from a
// dialog, and each change asks for its own passkey confirmation through the
// client's step-up retry. 0 in either limit turns the check off for the org.
import { createResource, createSignal, Show } from "solid-js";
import { getLeakCheckLimits, setLeakCheckLimits, type LeakCheckLimits } from "../api/client";
import { leakChecksOff, limitsText, validateLimits } from "../leak-checks";
import { DetailItem, DetailRow, RowAction } from "./DetailRows";
import BusyButton, { useAction } from "./BusyButton";
import Modal, { ModalMessage } from "./Modal";
import { Field, Input } from "./Field";

export default function LeakChecks(props: { org: string; owner: boolean }) {
  const [limits, { mutate }] = createResource(() => props.org, getLeakCheckLimits);
  const [editing, setEditing] = createSignal(false);
  const [notice, setNotice] = createSignal<string | null>(null);

  const failed = () => !!limits.error || (limits.state === "ready" && !limits());

  return (
    <DetailItem>
      <DetailRow
        label="Leak checks"
        note="How often each person can run Check a leaked value, in Secrets"
        locked={!props.owner}
        why="Owners only"
        action={
          props.owner && !failed() ? (
            <RowAction
              aria-label="Edit leak-check limits"
              onClick={() => {
                setNotice(null);
                if (limits()) setEditing(true);
              }}
            >
              Edit
            </RowAction>
          ) : undefined
        }
      >
        <Show when={!failed()} fallback={<span class="error">Could not load the org's leak-check limits.</span>}>
          <Show when={limits()} fallback={<span class="subtle">loading…</span>}>
            {(l) => <span classList={{ "sec-warn": leakChecksOff(l()) }}>{limitsText(l())}</span>}
          </Show>
        </Show>
        <Show when={notice()}>
          <p class="notice-ok" role="status">{notice()}</p>
        </Show>
      </DetailRow>

      <Show when={editing() && limits()}>
        {(l) => (
          <EditLimits
            org={props.org}
            limits={l()}
            onClose={() => setEditing(false)}
            onSaved={(next) => {
              mutate(next);
              setEditing(false);
              setNotice("Saved.");
            }}
          />
        )}
      </Show>
    </DetailItem>
  );
}

function EditLimits(props: {
  org: string;
  limits: LeakCheckLimits;
  onClose: () => void;
  onSaved: (l: LeakCheckLimits) => void;
}) {
  const [hour, setHour] = createSignal(String(props.limits.per_hour));
  const [day, setDay] = createSignal(String(props.limits.per_day));
  const [refusal, setRefusal] = createSignal<string | null>(null);
  const checked = () => validateLimits(hour(), day(), props.limits);
  const problem = (box: "hour" | "day") => {
    const c = checked();
    return c.ok ? null : (c[box] ?? null);
  };

  const saving = useAction(async () => {
    const c = checked();
    if (!c.ok) return;
    setRefusal(null);
    try {
      props.onSaved(await setLeakCheckLimits(props.org, c.value));
    } catch (e) {
      // `out_of_bounds`, not an Owner, a cancelled confirmation: the server's message.
      setRefusal(e instanceof Error ? e.message : "Could not save the limits.");
    }
  });
  const busy = saving.busy;

  return (
    <Modal
      eyebrow={`${props.org} · security`}
      icon="search"
      title="Leak-check limits"
      purpose="How many checks each person can run in this org."
      size="narrow"
      busy={busy()}
      onClose={props.onClose}
      footer={
        <>
          <Show when={refusal()}>
            <ModalMessage>{refusal()}</ModalMessage>
          </Show>
          <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={busy()}>
            Cancel
          </button>
          <BusyButton
            class="btn btn-primary"
            type="button"
            busy={busy()}
            busyLabel="Saving…"
            disabled={!checked().ok}
            onClick={() => void saving.run()}
          >
            Save
          </BusyButton>
        </>
      }
    >
      <Field label="Checks per hour" help={`0 to ${props.limits.max_per_hour}.`} error={problem("hour")} required>
        <Input mono inputmode="numeric" suffix="per person" value={hour()} onValue={setHour} disabled={busy()} />
      </Field>
      <Field label="Checks per day" help={`0 to ${props.limits.max_per_day}.`} error={problem("day")} required>
        <Input mono inputmode="numeric" suffix="per person" value={day()} onValue={setDay} disabled={busy()} />
      </Field>
      <div class="dlg-text">
        <p>0 in either limit turns the check off for the org.</p>
        <p>You will be asked to confirm this change with your passkey. It is recorded in the org's security events with the old and new limits.</p>
      </div>
    </Modal>
  );
}
