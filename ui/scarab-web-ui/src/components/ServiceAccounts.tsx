// Settings › Service accounts: who an agent or a service is in Scarab when no
// one person stands behind each of its requests.
//
// This section is the list and the way to create one. Each row links to the
// service account's page (`…/settings/service-accounts/<id>/manage`,
// routes/ServiceAccountManage.tsx), which holds its roles, its tokens and
// every change to it.
import { createResource, createSignal, For, Show } from "solid-js";
import { A, useNavigate } from "@solidjs/router";
import { createServiceAccount, listServiceAccounts, type ServiceAccount } from "../api/client";
import { absTime, relTime } from "../fmt";
import { liveTokens, rolesLabel, serviceAccountNameError, WHO_READS } from "../service-accounts";
import { serviceAccountHref } from "../settings-nav";
import BusyButton, { useAction } from "./BusyButton";
import ContactPick from "./ContactPick";
import { Field, Input } from "./Field";
import Icon from "./Icon";
import Modal, { ModalMessage } from "./Modal";
import PageAction from "./PageAction";
import Pill from "./Pill";

export default function ServiceAccounts(props: { org: string }) {
  const [accounts] = createResource(() => props.org, listServiceAccounts);
  const [creating, setCreating] = createSignal(false);
  // `null`: this server keeps none.
  const kept = () => !accounts.loading && !accounts.error && accounts() !== null;
  const rows = () => (accounts.error ? [] : (accounts() ?? []));

  return (
    <>
      <Show when={kept()}>
        <PageAction>
          <button class="btn btn-primary btn-sm" onClick={() => setCreating(true)}>
            <Icon icon="plus" size={14} /> New service account
          </button>
        </PageAction>
      </Show>
      <div class="panel">
        <div class="secrets-body">
          <Show when={accounts.error}>
            <p class="error">Could not load the service accounts.</p>
          </Show>
          <Show when={!accounts.loading} fallback={<p class="empty">loading…</p>}>
            <Show
              when={rows().length > 0}
              fallback={
                <Show when={!accounts.error}>
                  <p class="empty">
                    {kept()
                      ? `No service accounts in ${props.org}. Create one for an agent that a whole team asks, or for a service such as a monitor. An agent that works for one person uses that person's own token.`
                      : "This server does not keep service accounts."}
                  </p>
                </Show>
              }
            >
              <div class="table-scroll">
                <table class="table lib-table person-table fold" aria-label="Service accounts">
                  <thead>
                    <tr>
                      <th>Service account</th>
                      <th>Can read</th>
                      <th>Contact</th>
                      <th>Tokens</th>
                      <th>Last used</th>
                      <th class="acts" />
                    </tr>
                  </thead>
                  <tbody>
                    <For each={rows()}>{(a) => <Row org={props.org} account={a} />}</For>
                  </tbody>
                </table>
              </div>
            </Show>
          </Show>
        </div>
      </div>
      <Show when={creating()}>
        <NewServiceAccount org={props.org} onClose={() => setCreating(false)} />
      </Show>
    </>
  );
}

function Row(props: { org: string; account: ServiceAccount }) {
  const a = () => props.account;
  return (
    <tr>
      <td class="keep">
        <span class="person-line">
          <A class="person-name oenv-link" href={serviceAccountHref(props.org, a().id)}>
            {a().name}
          </A>
          <Show when={a().disabled_at}>
            <Pill tone="muted" look="dashed">disabled</Pill>
          </Show>
        </span>
        <span class="person-id mono">{a().handle}</span>
      </td>
      <td data-th="Can read:">
        <Show when={rolesLabel(props.org, a().roles)} fallback={<span class="subtle">nothing yet</span>}>
          {(what) => what()}
        </Show>
      </td>
      <td data-th="Contact:">
        <Contact account={a()} />
      </td>
      <td data-th="Tokens:">{liveTokens(a().tokens, Date.now()) || <span class="subtle">none</span>}</td>
      <td class="nw" data-th="Last used:" title={a().last_used_at ? absTime(a().last_used_at!) : undefined}>
        {a().last_used_at ? relTime(a().last_used_at!) : "never"}
      </td>
      <td class="acts keep">
        <A class="row-act" href={serviceAccountHref(props.org, a().id)}>
          Manage
        </A>
      </td>
    </tr>
  );
}

/** Whom to ask about it, with a warning when they have no access to the org
 *  any more. */
export function Contact(props: { account: ServiceAccount }) {
  return (
    <>
      <span class="mono">{props.account.contact.name}</span>
      <Show when={!props.account.contact.has_access}>
        {" "}
        <Pill tone="warn" look="dashed" title="They have no access to the org any more. Name someone else.">
          no access
        </Pill>
      </Show>
    </>
  );
}

function NewServiceAccount(props: { org: string; onClose: () => void }) {
  const nav = useNavigate();
  const [name, setName] = createSignal("");
  const [contact, setContact] = createSignal<string | null>(null);
  const creating = useAction(async () => {
    const made = await createServiceAccount(props.org, name().trim(), contact()!);
    nav(serviceAccountHref(props.org, made.id));
  });
  const problem = () => serviceAccountNameError(name().trim());
  const ready = () => name().trim() !== "" && problem() === null && contact() !== null;
  return (
    <Modal
      size="narrow"
      eyebrow={`${props.org} · service accounts`}
      title="New service account"
      purpose="It can read nothing until you give it a role on its page."
      busy={creating.busy()}
      onClose={props.onClose}
      footer={
        <>
          <Show when={creating.failure()}>
            <ModalMessage>{creating.failure()}</ModalMessage>
          </Show>
          <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={creating.busy()}>
            Cancel
          </button>
          <BusyButton
            class="btn btn-primary"
            type="button"
            busy={creating.busy()}
            busyLabel="Creating service account…"
            disabled={!ready()}
            onClick={() => void creating.run()}
          >
            Create service account
          </BusyButton>
        </>
      }
    >
      <Field
        label="Name"
        required
        help="Lowercase letters, digits and -. It cannot be changed, or used again after you delete the service account."
        error={problem()}
      >
        <Input autofocus mono placeholder="claude-payments" value={name()} onValue={setName} />
      </Field>
      <ContactPick org={props.org} value={contact()} onValue={setContact} />
      <p class="f-help">{WHO_READS} Create one for each channel or team.</p>
    </Modal>
  );
}
