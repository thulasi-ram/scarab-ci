// Your sign-in accounts: the accounts linked to you, and the way
// to link another or unlink one. The Profile section of Account settings.
//
// Open to everyone signed in. Linking is a full browser round-trip to the
// provider (the server needs the provider to prove you control that account),
// so the Link button POSTs for an authorize URL and then NAVIGATES; the
// callback lands back on this section with the outcome in the query string,
// which is read once and shown as a notice.
import { For, Show, createResource, createSignal } from "solid-js";
import { useLocation } from "@solidjs/router";
import {
  beginLinkIdentity,
  confirmIdentityMerge,
  getIdentityMerge,
  getMe,
  listAuthProviders,
  unlinkIdentity,
} from "../api/client";
import BusyButton, { untilShownAgain, useBusy } from "./BusyButton";
import { DetailItem, DetailRow, DetailRows, RowAction } from "./DetailRows";
import Icon from "./Icon";
import ConfirmDestructive from "./ConfirmDestructive";
import Modal from "./Modal";
import PageAction from "./PageAction";
import {
  canUnlink,
  confirmMerge as runMergeConfirm,
  isLinkOnly,
  linkNotice,
  linkable,
  pendingMergeId,
  providerName,
  type Notice,
} from "../identities";
import { getAssertion, webauthnErrorText } from "../webauthn";

export default function LinkedAccounts() {
  const location = useLocation();
  const [me, { refetch }] = createResource(getMe);
  const [providers] = createResource(listAuthProviders);
  // The merge confirm, and a link per provider (`link:<id>`).
  const work = useBusy();
  const busy = work.any;
  const [choosing, setChoosing] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);

  // A confirmed merge replaces the callback's notice.
  const [merged, setMerged] = createSignal<Notice | null>(null);
  const notice = () => merged() ?? linkNotice(location.search, providers() ?? []);
  const identities = () => me()?.identities ?? [];

  // The link landed on an account that holds passkeys: one of ITS passkeys
  // must confirm the merge, or nothing changes.
  const mergeId = () => (merged() ? null : pendingMergeId(location.search));
  const [merge, { refetch: reloadMerge }] = createResource(mergeId, getIdentityMerge);
  const [mergeError, setMergeError] = createSignal<string | null>(null);
  const confirmMerge = () =>
    void work.run("merge", async () => {
      const m = merge();
      if (!m) return;
      setMergeError(null);
      const outcome = await runMergeConfirm(m.id, m.public_key, {
        assert: getAssertion,
        confirm: confirmIdentityMerge,
        reload: reloadMerge,
        webauthnError: webauthnErrorText,
      });
      if ("notice" in outcome) {
        setMerged(outcome.notice);
        await refetch();
      } else {
        setMergeError(outcome.error);
      }
    });

  const linkKey = (provider: string) => `link:${provider}`;
  const link = (provider: string) =>
    void work.run(linkKey(provider), async () => {
      setError(null);
      try {
        window.location.assign(await beginLinkIdentity(provider));
      } catch (e) {
        setError(e instanceof Error ? e.message : "Could not start linking.");
        return;
      }
      // The browser is leaving for the forge: the button stays busy until
      // the page goes, or until Back shows this page again.
      await untilShownAgain();
    });
  const left = () => linkable(providers() ?? [], identities());
  const unlinkable = (provider: string) => canUnlink(identities(), providers() ?? [], provider);
  const linkingAny = () => left().some((p) => work.busy(linkKey(p.id)));

  // The account the confirm dialog is about to unlink. A refusal shows in
  // the dialog.
  const [unlinking, setUnlinking] = createSignal<{ provider: string; handle: string } | null>(null);
  const unlink = async (provider: string) => {
    setError(null);
    await unlinkIdentity(provider);
    await refetch();
  };

  return (
    <>
      <Show when={notice()}>
        {(n) => <p class={n().kind === "error" ? "error" : "notice-ok"}>{n().text}</p>}
      </Show>

      <Show when={mergeId()}>
        <div class="panel">
          <div class="panel-h">
            <span>Merge an account into yours</span>
          </div>
          <div class="secrets-body">
            <Show when={merge.error}>
              <p class="error">{(merge.error as Error).message}</p>
            </Show>
            <Show when={merge()}>
              {(m) => (
                <>
                  <p>
                    The {providerName(providers() ?? [], m().provider)} account{" "}
                    <code class="mono">{m().handle}</code> is the only way to sign in as{" "}
                    <code class="mono">{m().from}</code>, which has {m().passkeys}{" "}
                    {m().passkeys === 1 ? "passkey" : "passkeys"}. To merge it into your account,
                    confirm with a passkey of <code class="mono">{m().from}</code>. Signing in to
                    the account is not enough on its own.
                  </p>
                  <p class="subtle">
                    Its history, roles and tokens become yours. Its passkeys are deleted; add one of
                    yours under Security if you want to use that device here.
                  </p>
                  <Show when={mergeError() ?? work.failure("merge")}>
                    {(msg) => <p class="error">{msg()}</p>}
                  </Show>
                  <div class="secrets-actions">
                    <BusyButton
                      class="btn btn-primary btn-sm"
                      busy={work.busy("merge")}
                      busyLabel="Confirming with passkey…"
                      onClick={confirmMerge}
                    >
                      <Icon icon="shield-check" size={14} /> Confirm with a passkey of {m().from}
                    </BusyButton>
                  </div>
                </>
              )}
            </Show>
          </div>
        </div>
      </Show>

      <Show when={left().length > 0 && identities().length > 0}>
        <PageAction>
          {/* One button whatever the operator named its providers: with one
              left to link it goes straight there, with several it asks
              which. */}
          <BusyButton
            class="btn btn-primary btn-sm"
            busy={linkingAny()}
            busyLabel="Linking…"
            disabled={busy() && !linkingAny()}
            onClick={() => {
              if (left().length === 1) link(left()[0]!.id);
              else setChoosing(true);
            }}
          >
            <Icon icon="plus" size={14} /> Link a forge account
          </BusyButton>
        </PageAction>
      </Show>
      <Show when={error()}>
        <p class="error">{error()}</p>
      </Show>
      <div class="panel">
        <div class="panel-h">
          <span>Sign-in accounts</span>
        </div>
        <Show when={me.error}>
          <p class="panel-note error">Could not load your identity.</p>
        </Show>
        <Show when={me.loading && !me.latest}>
          <p class="panel-note subtle">loading…</p>
        </Show>
        <Show
          when={identities().length > 0}
          fallback={
            <Show when={!me.error && me()}>
              <p class="panel-note subtle">This server keeps no linked accounts.</p>
            </Show>
          }
        >
          <DetailRows list="Sign-in accounts">
            <For each={identities()}>
              {(i) => (
                <DetailItem>
                  <DetailRow
                    label={providerName(providers() ?? [], i.provider)}
                    note={unlinkable(i.provider) ? undefined : "Your only way to sign in. Link another account to unlink it."}
                    action={
                      <RowAction
                        aria-label={`Unlink ${i.handle}`}
                        disabled={busy() || !unlinkable(i.provider)}
                        onClick={() => setUnlinking({ provider: i.provider, handle: i.handle })}
                      >
                        Unlink
                      </RowAction>
                    }
                  >
                    <span class="mono">{i.handle}</span>
                  </DetailRow>
                </DetailItem>
              )}
            </For>
          </DetailRows>
          <div class="panel-foot">
            <p>
              Accounts link by signing in to them, never by email address. Linking an account that already
              signed in here merges it into yours; if it has passkeys, one of them must confirm.
            </p>
          </div>
        </Show>
      </div>

      <Show when={choosing()}>
        <Modal
          title="Link a forge account"
          purpose="Pick where the account lives. You will sign in there and come back here."
          icon="plus"
          busy={busy()}
          onClose={() => setChoosing(false)}
          footer={
            <button class="btn btn-ghost" type="button" onClick={() => setChoosing(false)}>
              Cancel
            </button>
          }
        >
          <div class="link-choices">
            <For each={left()}>
              {(p) => (
                <BusyButton
                  class="btn btn-ghost"
                  type="button"
                  busy={work.busy(linkKey(p.id))}
                  busyLabel={`Linking ${p.name}…`}
                  disabled={busy() && !work.busy(linkKey(p.id))}
                  onClick={() => link(p.id)}
                >
                  {p.name}
                </BusyButton>
              )}
            </For>
          </div>
        </Modal>
      </Show>
      <Show when={unlinking()}>
        {(u) => (
          <ConfirmDestructive
            title={`Unlink your ${providerName(providers() ?? [], u().provider)} account?`}
            purpose={
              isLinkOnly(providers() ?? [], u().provider)
                ? "Runs started from that account on the forge will no longer name you."
                : "You will no longer be able to sign in with it."
            }
            name={u().handle}
            confirmLabel="Unlink account"
            busyLabel="Unlinking account…"
            onConfirm={() => unlink(u().provider)}
            onClose={() => setUnlinking(null)}
          >
            <p>Any roles that were imported from that forge account are removed with it.</p>
          </ConfirmDestructive>
        )}
      </Show>
    </>
  );
}
