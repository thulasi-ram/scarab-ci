// Account → Security: your passkeys, adding and removing one, ending your
// other sessions, and your own security events.
//
// - A FIRST passkey needs a browser login from the last 5 minutes; an older
//   login gets `403 fresh_login_required`, shown here as "Log in again" (a
//   login that lands straight back on enrollment, `?enroll=1`).
// - A LATER passkey, and removing any, is always-ask: the step-up middleware
//   opens the confirm dialog in the middle of the call, so this panel only
//   ever sees the answer.
// - `?enroll=1` (where every "enroll a passkey" link points) starts enrolling
//   on arrival.
import { For, Show, createResource, createSignal, onMount } from "solid-js";
import { useLocation } from "@solidjs/router";
import {
  FreshLoginRequiredError,
  beginPasskeyRegistration,
  endMyOtherSessions,
  finishPasskeyRegistration,
  getMySecurity,
  listAuthProviders,
  listMySecurityEvents,
  removePasskey,
  type Passkey,
  type SecurityEvent,
} from "../api/client";
import { absTime, relTime } from "../fmt";
import { passkeyBadges, passkeyLabel, sessionsEnded, shouldAutoEnroll, wantsEnroll } from "../security";
import { createPasskey, webauthnAvailable, webauthnErrorText } from "../webauthn";
import BusyButton, { useAction } from "./BusyButton";
import { DetailItem, DetailRow, DetailRows, RowAction } from "./DetailRows";
import Icon from "./Icon";
import ConfirmDestructive from "./ConfirmDestructive";
import { Field, Input } from "./Field";
import Modal, { ModalMessage } from "./Modal";
import PageAction from "./PageAction";
import SecurityEventTable from "./SecurityEventTable";
import Pill from "./Pill";

export default function SecuritySettings() {
  const location = useLocation();
  const [sec, { refetch }] = createResource(getMySecurity);
  const [label, setLabel] = createSignal("");
  // The Add passkey dialog (the name field) is open while set.
  const [adding, setAdding] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);
  const [notice, setNotice] = createSignal<string | null>(null);
  const [freshLogin, setFreshLogin] = createSignal<{ message: string; url: string } | null>(null);

  // Own events, paged by `next_before`.
  const [events, setEvents] = createSignal<SecurityEvent[]>([]);
  const [nextBefore, setNextBefore] = createSignal<number | null>(null);
  const [eventsError, setEventsError] = createSignal(false);
  const loadEvents = async (before?: number) => {
    try {
      const page = await listMySecurityEvents(before);
      setEvents((prev) => (before === undefined ? page.events : [...prev, ...page.events]));
      setNextBefore(page.next_before ?? null);
      setEventsError(false);
    } catch {
      setEventsError(true);
    }
  };

  const olderEvents = useAction(() => loadEvents(nextBefore() ?? undefined));

  const enforced = () => sec()?.step_up === "enforce";

  const enrolling = useAction(async (auto: boolean) => {
    setError(null);
    setNotice(null);
    setFreshLogin(null);
    try {
      if (!webauthnAvailable()) {
        throw new Error("This browser cannot use passkeys here (passkeys need https, or localhost).");
      }
      const options = await beginPasskeyRegistration(passkeyLabel(label()));
      const credential = await createPasskey(options.public_key);
      const added = await finishPasskeyRegistration(options.id, credential);
      setNotice(`Passkey "${added.label}" added.`);
      setLabel("");
      setAdding(false);
      await refetch();
      await loadEvents();
    } catch (e) {
      if (e instanceof FreshLoginRequiredError) {
        setFreshLogin({ message: e.message, url: e.loginUrl });
        setAdding(false);
      } else if (auto && (e as { name?: string } | null)?.name === "NotAllowedError") {
        // The arrival-time start had no click behind it; some browsers refuse
        // that. Not an error the person made — just ask for the click.
        setNotice("Press “Add passkey” to enroll.");
      } else {
        setError(webauthnErrorText(e));
      }
    }
  });
  const busy = enrolling.busy;
  const enroll = (auto = false) => enrolling.run(auto);

  // The passkey being removed: the confirm dialog is open while set. A
  // refusal (a cancelled step-up included) shows in the dialog.
  const [removing, setRemoving] = createSignal<Passkey | null>(null);
  const remove = async (p: Passkey) => {
    setError(null);
    setNotice(null);
    await removePasskey(p.id);
    setNotice(`Passkey "${p.label}" removed.`);
    await refetch();
    await loadEvents();
  };

  // None on a server without sign-in, which has no sessions either.
  const [providers] = createResource(listAuthProviders);
  // How many sessions the last "End other sessions" ended.
  const [ended, setEnded] = createSignal<number | null>(null);
  const ending = useAction(async () => {
    setEnded(null);
    setEnded(await endMyOtherSessions());
  });

  onMount(() => {
    void loadEvents();
    // `?enroll=1`: start as soon as we know step-up is on. A browser that
    // demands a click for the passkey prompt refuses this one quietly, and
    // the Add button is right there.
    if (wantsEnroll(location.search)) {
      void (async () => {
        const s = await getMySecurity().catch(() => null);
        if (shouldAutoEnroll(location.search, s)) await enroll(true);
      })();
    }
  });

  return (
    <>
      <Show when={enforced()}>
        <PageAction>
          <BusyButton
            class="btn btn-primary btn-sm"
            busy={busy()}
            busyLabel="Adding passkey…"
            onClick={() => {
              setError(null);
              setAdding(true);
            }}
          >
            <Icon icon="plus" size={14} /> Add passkey
          </BusyButton>
        </PageAction>
      </Show>
      <Show when={notice()}>
        <p class="notice-ok" role="status">{notice()}</p>
      </Show>
      <Show when={error() && !adding()}>
        <p class="error">{error()}</p>
      </Show>
      <Show when={freshLogin()}>
        {(f) => (
          <div class="tok-warn">
            <Icon icon="alert-triangle" size={14} />
            <span>
              {f().message}{" "}
              {/* A server route (the OAuth start), so a plain anchor. */}
              <a class="btn btn-primary btn-sm" href={f().url}>
                Log in again
              </a>
            </span>
          </div>
        )}
      </Show>

      <div class="panel" id="security">
        <Show when={sec.error}>
          <p class="panel-note error">Could not load your security settings.</p>
        </Show>
        <Show when={sec.loading && !sec.latest}>
          <p class="panel-note subtle">loading…</p>
        </Show>
        <Show when={sec.error ? undefined : sec.latest}>
          {(s) => (
            <Show
              when={enforced()}
              fallback={
                <p class="panel-note subtle">
                  Step-up is off on this server: no change asks for a passkey, and none can be enrolled.
                </p>
              }
            >
              <Show
                when={s().passkeys.length > 0}
                fallback={
                  <p class="panel-note subtle">
                    No passkey yet. Changes to secrets, roles, tokens and connections are refused until you
                    add one. The first needs a login from the last 5 minutes.
                  </p>
                }
              >
                <DetailRows list="Passkeys">
                  <For each={s().passkeys}>
                    {(p) => (
                      <DetailItem>
                        <DetailRow
                          label={p.label}
                          note={<span title={absTime(p.created_at)}>Added {relTime(p.created_at)}</span>}
                          action={
                            <RowAction
                              aria-label={`Remove ${p.label}`}
                              disabled={busy()}
                              onClick={() => setRemoving(p)}
                            >
                              Remove
                            </RowAction>
                          }
                        >
                          <span title={p.last_used_at != null ? absTime(p.last_used_at) : undefined}>
                            {p.last_used_at != null ? `Last used ${relTime(p.last_used_at)}` : "Never used"}
                          </span>{" "}
                          <For each={passkeyBadges(p)}>
                            {(b) => (
                              <Pill tone={b.tone === "danger" ? "danger" : "plain"} look="dotted">
                                {b.text}
                              </Pill>
                            )}
                          </For>
                        </DetailRow>
                      </DetailItem>
                    )}
                  </For>
                </DetailRows>
                <div class="panel-foot">
                  <p>
                    Adding or removing a passkey asks for one you hold.
                    <Show when={s().window_expires_at}>
                      {(w) => <> Step-up window open in this session until {absTime(w())}.</>}
                    </Show>
                  </p>
                </div>
              </Show>
            </Show>
          )}
        </Show>
      </div>

      <Show when={providers.error || (providers() ?? []).length > 0}>
        <div class="panel">
          <DetailRows>
            <DetailRow
              label="Sessions"
              note="Your API tokens and connected apps keep working."
              action={
                <BusyButton
                  class="btn btn-ghost btn-sm"
                  type="button"
                  busy={ending.busy()}
                  busyLabel="Ending sessions…"
                  onClick={() => void ending.run()}
                >
                  End other sessions
                </BusyButton>
              }
            >
              Signs you out everywhere except in this browser.
              <Show when={ended() !== null}>
                <p class="notice-ok" role="status">{sessionsEnded(ended()!)}</p>
              </Show>
              <Show when={ending.failure()}>
                <p class="error">{ending.failure()}</p>
              </Show>
            </DetailRow>
          </DetailRows>
        </div>
      </Show>

      <div class="panel">
        <div class="panel-h">
          <span>Your security events</span>
        </div>
        <div class="secrets-body">
          <Show when={eventsError()}>
            <p class="error">Could not load your security events.</p>
          </Show>
          <SecurityEventTable events={events()} hideWho empty="Nothing recorded for you yet." />
          <Show when={nextBefore() !== null}>
            <div class="secrets-actions">
              <BusyButton
                class="btn btn-ghost btn-sm"
                busy={olderEvents.busy()}
                busyLabel="Loading older events…"
                onClick={() => void olderEvents.run()}
              >
                Older events
              </BusyButton>
            </div>
          </Show>
        </div>
      </div>

      <Show when={adding()}>
        <Modal
          title="Add a passkey"
          purpose="Your browser asks you to create it with Touch ID, Windows Hello or a security key."
          icon="plus"
          busy={busy()}
          onClose={() => setAdding(false)}
          footer={
            <>
              <Show when={error()}>
                <ModalMessage>{error()}</ModalMessage>
              </Show>
              <button
                class="btn btn-ghost"
                type="button"
                disabled={busy()}
                onClick={() => setAdding(false)}
              >
                Cancel
              </button>
              <BusyButton
                class="btn btn-primary"
                type="submit"
                form="add-passkey"
                busy={busy()}
                busyLabel="Adding passkey…"
              >
                Add passkey
              </BusyButton>
            </>
          }
        >
          <form
            id="add-passkey"
            onSubmit={(e) => {
              e.preventDefault();
              void enroll();
            }}
          >
            <Field label="Passkey name" help="Optional. Shown in your passkey list.">
              <Input
                placeholder="MacBook Touch ID, YubiKey…"
                maxLength={64}
                value={label()}
                onValue={setLabel}
                autofocus
              />
            </Field>
          </form>
        </Modal>
      </Show>

      <Show when={removing()}>
        {(p) => (
          <ConfirmDestructive
            title={`Remove the passkey "${p().label}"?`}
            purpose="It can no longer confirm anything."
            name={p().label}
            confirmLabel="Remove passkey"
            busyLabel="Removing passkey…"
            onConfirm={() => remove(p())}
            onClose={() => setRemoving(null)}
          >
            <p>
              If it is your last one, changes to secrets, roles, tokens and connections are refused
              until you enroll another.
            </p>
          </ConfirmDestructive>
        )}
      </Show>
    </>
  );
}
