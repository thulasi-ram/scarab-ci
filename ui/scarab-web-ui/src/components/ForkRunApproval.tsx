// The Fork Run approval row of Organization settings → Security: which Runs of fork
// code (a pull request from a fork, or a commit no branch or tag of the
// repository names) wait at an approval gate before any of their steps or
// services start. Members read it; an org admin opens the row to change it. A
// change that holds fewer Runs asks for a passkey confirmation through the
// client's step-up retry; one that holds more does not.
import { createResource, createSignal, For, Show } from "solid-js";
import {
  getForkRunApproval,
  setForkRunApproval,
  type ForkRunApprovalChoice,
} from "../api/client";
import { DetailItem, DetailRow, RowAction } from "./DetailRows";

const CHOICES: { id: ForkRunApprovalChoice; name: string; what: string }[] = [
  { id: "off", name: "Off", what: "No Run of fork code waits for approval." },
  {
    id: "agent_started",
    name: "Runs an app started",
    what: "Runs of fork code that an app connected to Scarab, such as an AI agent, started. The default.",
  },
  { id: "all", name: "Every Run of fork code", what: "Whoever or whatever started it." },
];

/** Gates fewer Runs: off < agent_started < all. */
const RANK: Record<ForkRunApprovalChoice, number> = { off: 0, agent_started: 1, all: 2 };

export default function ForkRunApproval(props: { org: string }) {
  const [setting, { mutate }] = createResource(() => props.org, getForkRunApproval);
  const [open, setOpen] = createSignal(false);
  const [busy, setBusy] = createSignal(false);
  const [notice, setNotice] = createSignal<string | null>(null);
  const [refusal, setRefusal] = createSignal<string | null>(null);
  // The radio inputs: the browser checks the clicked one before the server
  // answers, so a refused or cancelled change puts the saved value back.
  let inputs: HTMLInputElement[] = [];
  const showSaved = () => {
    const saved = setting()?.setting;
    for (const el of inputs) el.checked = el.value === saved;
  };

  const change = async (next: ForkRunApprovalChoice) => {
    setBusy(true);
    setNotice(null);
    setRefusal(null);
    try {
      mutate(await setForkRunApproval(props.org, next));
      setNotice("Saved. It applies to Runs created from now on.");
    } catch (e) {
      // Not an admin, a cancelled confirmation, another admin's change in
      // between: the server's message, and the saved value checked again.
      setRefusal(e instanceof Error ? e.message : "Could not save the setting.");
      showSaved();
    } finally {
      setBusy(false);
    }
  };

  const failed = () => !!setting.error || (setting.state === "ready" && !setting());
  const current = () => CHOICES.find((c) => c.id === setting()?.setting);

  return (
    <DetailItem>
      <Show
        when={open() && setting()}
        fallback={
          <DetailRow
            label="Fork Run approval"
            note={current()?.what}
            locked={!!setting() && !setting()!.can_change}
            why="Org admins only, in a browser"
            action={
              setting()?.can_change ? (
                <RowAction aria-label="Edit Fork Run approval" onClick={() => {
                    inputs = [];
                    setOpen(true);
                  }}>
                  Edit
                </RowAction>
              ) : undefined
            }
          >
            <Show
              when={!failed()}
              fallback={<span class="error">Could not load the org's Fork Run approval setting.</span>}
            >
              {current()?.name ?? <span class="subtle">loading…</span>}
            </Show>
          </DetailRow>
        }
      >
        {(s) => (
          <div class="dedit">
            <div class="dedit-h">
              <span>Fork Run approval</span>
              <RowAction
                aria-label="Close Fork Run approval"
                onClick={() => {
                  setNotice(null);
                  setRefusal(null);
                  setOpen(false);
                }}
              >
                Close
              </RowAction>
            </div>
            <div class="dedit-b">
              <div class="sec-pick" role="radiogroup" aria-label="Which Runs wait for approval">
                <For each={CHOICES}>
                  {(c) => (
                    <label classList={{ on: s().setting === c.id }}>
                      <input
                        ref={(el) => inputs.push(el)}
                        type="radio"
                        name="fork-run-approval"
                        value={c.id}
                        checked={s().setting === c.id}
                        disabled={busy()}
                        onChange={() => void change(c.id)}
                      />
                      <span class="conn-forge">
                        <span class="sec-pick-name">{c.name}</span>
                        <span class="subtle">{c.what}</span>
                      </span>
                    </label>
                  )}
                </For>
              </div>
              <Show when={notice()}>
                <p class="notice-ok" role="status">{notice()}</p>
              </Show>
              <Show when={refusal()}>
                <p class="error" role="alert">{refusal()}</p>
              </Show>
              <p class="f-help">
                Fork code is a pull request from a fork, or a commit no branch or tag of the repository
                names. Anyone with Write approves it on the Run page; an app cannot. An approved Run still
                gets no Environment secrets, registry credentials or cloud roles. The gate fails the Run
                after 72 hours.
                <Show when={RANK[s().setting] > 0}> A change that holds fewer Runs asks for your passkey.</Show>
              </p>
            </div>
          </div>
        )}
      </Show>
    </DetailItem>
  );
}
