// Organization settings → Security: the Org's step-up settings, then its
// security event log.
//
// - Whether step-up is enforced, and which admins hold no passkey: every
//   change that needs one is refused for them until they enroll.
// - An Owner's Reset passkeys, on the Passkeys row, for a member who lost
//   theirs: a dialog to pick the member, then the typed confirm. It is
//   always-ask, so the step-up middleware has the Owner confirm it with their
//   own passkey. An admin without a passkey in the list opens the same dialog
//   with that admin picked.
// - Leak checks (`LeakChecks.tsx`): how many leak checks each person gets per
//   hour and per day; an Owner changes them.
// - Fork Run approval (`ForkRunApproval.tsx`): which Runs of fork code wait
//   at an approval gate (off, Runs an app started, every one); an admin
//   changes it.
// - The event log (`EventLog.tsx`): its newest events, and the whole log with
//   its filters and paging; its "Refusals, last 24h" preset shows who was
//   asked to confirm, for what.
import { For, Show, createResource, createSignal } from "solid-js";
import { A } from "@solidjs/router";
import { getOrgSecuritySummary, listBindings, resetMemberPasskeys } from "../api/client";
import { canResetPasskeys, postureText, resetCandidates, resetResultText } from "../security";
import { accountHref } from "../settings-nav";
import { DetailItem, DetailRow, DetailRows, RowAction } from "./DetailRows";
import Modal from "./Modal";
import ConfirmDestructive from "./ConfirmDestructive";
import EventLog from "./EventLog";
import LeakChecks from "./LeakChecks";
import ForkRunApproval from "./ForkRunApproval";
import { canEditLeakChecks } from "../leak-checks";
import Pill from "./Pill";

export default function OrgSecurity(props: { org: string }) {
  const [summary, { refetch: refetchSummary }] = createResource(() => props.org, getOrgSecuritySummary);
  const [bindings] = createResource(() => props.org, listBindings);

  const [notice, setNotice] = createSignal<string | null>(null);
  // The reset dialog: closed (null), picking a member, or confirming one.
  const [step, setStep] = createSignal<"pick" | "confirm" | null>(null);
  // The picked member's Principal id (what the reset's URL carries).
  const [member, setMember] = createSignal("");
  const open = (id = "") => {
    setNotice(null);
    setMember(id);
    setStep("pick");
  };
  const owner = () => canResetPasskeys(summary());
  const candidates = () => resetCandidates(bindings() ?? [], summary()?.admins_without_passkey ?? []);

  // A refusal (a cancelled step-up included) shows in the confirm dialog.
  const reset = async () => {
    const r = await resetMemberPasskeys(props.org, member());
    setStep(null);
    setNotice(resetResultText(r));
    await refetchSummary();
  };

  return (
    <>
      <div class="panel">
        <Show when={summary.error || (summary.state === "ready" && !summary())}>
          <p class="panel-note error">Could not load the Org's security summary.</p>
        </Show>
        <DetailRows list="Security settings">
          <Show when={summary()}>
            {(s) => (
              <>
                <DetailItem>
                  <DetailRow
                    label="Step-up"
                    note={
                      s().pending_requests
                        ? `${s().pending_requests} confirmation ${s().pending_requests === 1 ? "request waits" : "requests wait"} for a person`
                        : undefined
                    }
                  >
                    {postureText(s())}
                  </DetailRow>
                </DetailItem>
                <DetailItem>
                  <DetailRow
                    label="Passkeys"
                    note={
                      s().admins_without_passkey.length > 0 ? (
                        <>
                          Changes that need a passkey are refused for them until they{" "}
                          <A href={`${accountHref("security")}?enroll=1`}>enroll a passkey</A> under Account settings
                          › Security.
                        </>
                      ) : undefined
                    }
                    action={owner() ? <RowAction onClick={() => open()}>Reset passkeys</RowAction> : undefined}
                  >
                    <Show when={s().admins_without_passkey.length > 0} fallback="Every admin has one">
                      <div class="sec-missing">
                        <span>Admins without one</span>
                        <ul class="sec-chips" aria-label="Admins without a passkey">
                          <For each={s().admins_without_passkey}>
                            {(a) => (
                              <li class="mono">
                                <Show when={owner()} fallback={a}>
                                  <button
                                    class="sec-chip-btn mono"
                                    title={`Reset the passkeys ${a} holds`}
                                    onClick={() => open(candidates().find((c) => c.handle === a)?.id ?? "")}
                                  >
                                    {a}
                                  </button>
                                </Show>
                              </li>
                            )}
                          </For>
                        </ul>
                      </div>
                    </Show>
                    <Show when={notice()}>
                      <p class="notice-ok" role="status">{notice()}</p>
                    </Show>
                  </DetailRow>
                </DetailItem>
                <Show when={s().build_sandbox_warning}>
                  {(w) => (
                    <DetailItem>
                      <DetailRow label="Build sandbox">
                        <span class="sec-warn">{w()}</span>
                      </DetailRow>
                    </DetailItem>
                  )}
                </Show>
              </>
            )}
          </Show>
          <LeakChecks org={props.org} owner={canEditLeakChecks(summary())} />
          <ForkRunApproval org={props.org} />
        </DetailRows>
      </div>

      <EventLog org={props.org} />

      <Show when={step() === "pick"}>
        <PickMember
          org={props.org}
          members={candidates()}
          loading={bindings.loading}
          picked={member()}
          onPick={setMember}
          onNext={() => setStep("confirm")}
          onClose={() => setStep(null)}
        />
      </Show>
      <Show when={step() === "confirm" && member()}>
        {(id) => {
          const handle = () => candidates().find((c) => c.id === id())?.handle ?? id();
          return (
          <ConfirmDestructive
            eyebrow={`${props.org} · security`}
            title={`Reset every passkey ${handle()} holds?`}
            purpose="They can no longer confirm anything until they enroll a new passkey from a fresh login."
            name={handle()}
            confirmLabel="Reset passkeys"
            busyLabel="Resetting passkeys…"
            onConfirm={reset}
            // Cancel goes back to the member list; after a reset the dialog is closed.
            onClose={() => setStep((s) => (s === "confirm" ? "pick" : s))}
          >
            <p>Any open step-up window of theirs closes now.</p>
            <p>You will be asked to confirm this with your own passkey.</p>
          </ConfirmDestructive>
          );
        }}
      </Show>
    </>
  );
}

/** The reset dialog's first step: which member, with the admins who hold no
 *  passkey marked. */
function PickMember(props: {
  org: string;
  members: { id: string; handle: string; name: string; noPasskey: boolean }[];
  loading: boolean;
  /** The picked member's id. */
  picked: string;
  onPick: (id: string) => void;
  onNext: () => void;
  onClose: () => void;
}) {
  return (
    <Modal
      eyebrow={`${props.org} · security`}
      title="Reset a member's passkeys"
      purpose="For a member who lost their only passkey."
      onClose={props.onClose}
      footer={
        <>
          <button class="btn btn-ghost" type="button" onClick={props.onClose}>
            Cancel
          </button>
          <button class="btn btn-danger" type="button" disabled={!props.picked} onClick={props.onNext}>
            Continue
          </button>
        </>
      }
    >
      <Show
        when={props.members.length > 0}
        fallback={<p class="empty">{props.loading ? "loading…" : "No members to show."}</p>}
      >
        <div class="sec-pick" role="radiogroup" aria-label="Member">
          <For each={props.members}>
            {(m) => (
              <label classList={{ on: props.picked === m.id }}>
                <input
                  type="radio"
                  name="reset-member"
                  value={m.id}
                  checked={props.picked === m.id}
                  onChange={() => props.onPick(m.id)}
                />
                <span class="tok-name">{m.name}</span>
                <span class="tok-scope mono">{m.handle}</span>
                <Show when={m.noPasskey}>
                  <Pill tone="muted" look="dotted">no passkey</Pill>
                </Show>
              </label>
            )}
          </For>
        </div>
      </Show>
      <p class="dlg-text">
        A passkey is not Org-scoped, so you can reset only members of Orgs you own.
      </p>
    </Modal>
  );
}
