// One service account's page,
// `/orgs/<org>/settings/service-accounts/<id>/manage`, inside the settings
// frame with Service accounts marked in the sidebar.
//
// It shows whom to ask about it, what it can read and its tokens. More, beside
// the title, has Disable (or Enable) and Delete. What gives access asks for a
// passkey; what takes it away does not.
import { createMemo, createResource, createSignal, For, Show, type JSX } from "solid-js";
import { A, useNavigate, useParams } from "@solidjs/router";
import {
  deleteServiceAccount,
  giveServiceAccountRole,
  listProjects,
  listServiceAccounts,
  removeServiceAccountRole,
  revokeApiToken,
  setServiceAccountContact,
  switchServiceAccount,
  type ApiToken,
  type ServiceAccount,
} from "../api/client";
import { sortTokens } from "../api-tokens";
import { absTime, relTime } from "../fmt";
import { roleName } from "../identities";
import { WHO_READS } from "../service-accounts";
import { decodeParam, orgHref } from "../settings-nav";
import { SettingsCrumbs, SettingsFrame } from "./Settings";
import BusyButton, { useAction } from "../components/BusyButton";
import ConfirmDestructive, { ConfirmAction } from "../components/ConfirmDestructive";
import ContactPick from "../components/ContactPick";
import { DetailRow, DetailRows, RowAction } from "../components/DetailRows";
import { Field, Select } from "../components/Field";
import Icon from "../components/Icon";
import Modal, { ModalMessage } from "../components/Modal";
import Pill from "../components/Pill";
import RowMenu from "../components/RowMenu";
import ServiceAccountToken from "../components/ServiceAccountToken";
import { Contact } from "../components/ServiceAccounts";
import { RevokeToken, TokenTable } from "../components/TokenTable";

/** `/orgs/:org/settings/service-accounts/:id/manage`. */
export default function ServiceAccountManage() {
  const params = useParams<{ org: string; id: string }>();
  const org = () => decodeParam(params.org);
  const id = () => decodeParam(params.id);
  const key = createMemo(() => JSON.stringify([org(), id()]));
  return (
    <SettingsFrame kind="org" org={org()} section="service-accounts">
      {/* Keyed: another service account in the URL is a new page. */}
      <Show when={key()} keyed>
        {(_key) => <Manage org={org()} id={id()} />}
      </Show>
    </SettingsFrame>
  );
}

type Role = ServiceAccount["roles"][number];
/** What is open over the page. */
type Dialog =
  | { kind: "contact" | "role" | "token" | "disable" | "enable" | "delete" }
  | { kind: "remove-role"; role: Role }
  | { kind: "revoke"; token: ApiToken };

const reach = (org: string, role: Role) => (role.project == null ? `all of ${org}` : `${org}/${role.project}`);

function Manage(props: { org: string; id: string }) {
  const back = () => orgHref(props.org, "service-accounts");
  const [accounts, { refetch }] = createResource(() => listServiceAccounts(props.org));
  const account = () => (accounts.error ? undefined : accounts.latest?.find((a) => a.id === props.id));
  const [dialog, setDialog] = createSignal<Dialog | null>(null);
  return (
    <>
      <SettingsCrumbs
        trail={[
          { label: "Service accounts", href: back() },
          { label: account()?.name ?? "service account" },
        ]}
        sub={
          <Show when={account()} fallback={<span class="mono">{props.org}</span>}>
            {(a) => (
              <>
                <span class="mono">{a().handle}</span>
                <span title={absTime(a().created_at)}>
                  {" "}
                  · created {relTime(a().created_at)} by {a().created_by}
                </span>
              </>
            )}
          </Show>
        }
        actions={
          account() ? <AccountMenu account={account()!} onPick={(kind) => setDialog({ kind })} /> : undefined
        }
      />
      <Show when={!accounts.error} fallback={<p class="error">Could not load this service account.</p>}>
        <Show when={!accounts.loading || accounts.latest} fallback={<p class="empty">loading…</p>}>
          <Show
            when={account()}
            fallback={
              <p class="empty">
                No such service account in {props.org}. <A href={back()}>All service accounts</A>
              </p>
            }
          >
            {(a) => (
              <>
                <About account={a()} onOpen={setDialog} />
                <Roles org={props.org} account={a()} onOpen={setDialog} />
                <Tokens account={a()} onOpen={setDialog} />
                <Show when={dialog()} keyed>
                  {(d) => (
                    <Dialogs
                      org={props.org}
                      account={a()}
                      dialog={d}
                      onChanged={() => refetch()}
                      onClose={() => setDialog(null)}
                    />
                  )}
                </Show>
              </>
            )}
          </Show>
        </Show>
      </Show>
    </>
  );
}

function AccountMenu(props: { account: ServiceAccount; onPick: (kind: "disable" | "enable" | "delete") => void }) {
  return (
    <RowMenu
      text="More"
      label={`Actions for ${props.account.name}`}
      items={[
        props.account.disabled_at
          ? {
              label: "Enable",
              icon: "play",
              note: "Its tokens work again",
              run: () => props.onPick("enable"),
            }
          : {
              label: "Disable",
              icon: "ban",
              note: "Its tokens are refused until you enable it",
              run: () => props.onPick("disable"),
            },
        {
          label: "Delete service account",
          icon: "trash-2",
          danger: true,
          note: "Revokes its tokens and removes its roles",
          run: () => props.onPick("delete"),
        },
      ]}
    />
  );
}

function About(props: { account: ServiceAccount; onOpen: (d: Dialog) => void }) {
  const a = () => props.account;
  return (
    <div class="panel">
      <DetailRows>
        <Show when={a().disabled_at}>
          {(at) => (
            <DetailRow
              label="State"
              action={<RowAction onClick={() => props.onOpen({ kind: "enable" })}>Enable</RowAction>}
            >
              <Pill tone="warn" look="dashed">disabled</Pill>{" "}
              <span class="subtle" title={absTime(at())}>
                since {relTime(at())}; its tokens are refused
              </span>
            </DetailRow>
          )}
        </Show>
        <DetailRow
          label="Contact"
          note={a().contact.has_access ? undefined : "They have no access to the org any more. Name someone else."}
          action={<RowAction onClick={() => props.onOpen({ kind: "contact" })}>Change</RowAction>}
        >
          <Contact account={a()} />
        </DetailRow>
      </DetailRows>
    </div>
  );
}

function Roles(props: { org: string; account: ServiceAccount; onOpen: (d: Dialog) => void }) {
  return (
    <div class="panel">
      <div class="panel-h">
        <span>Can read</span>
        <button class="btn btn-ghost btn-sm" type="button" onClick={() => props.onOpen({ kind: "role" })}>
          <Icon icon="plus" size={14} /> Give a role
        </button>
      </div>
      <Show when={props.account.roles.length > 0} fallback={<p class="empty">Nothing yet. Give it a role on a repository.</p>}>
        <DetailRows>
          <For each={props.account.roles}>
            {(r) => (
              <DetailRow
                label={<span class="mono">{reach(props.org, r)}</span>}
                action={<RowAction onClick={() => props.onOpen({ kind: "remove-role", role: r })}>Remove</RowAction>}
              >
                <Pill tone="copper">{roleName(r.role)}</Pill>{" "}
                <span class="subtle" title={absTime(r.given_at)}>
                  given {relTime(r.given_at)} by {r.given_by}
                </span>
              </DetailRow>
            )}
          </For>
        </DetailRows>
      </Show>
      <div class="panel-foot">
        <p>{WHO_READS}</p>
      </div>
    </div>
  );
}

function Tokens(props: { account: ServiceAccount; onOpen: (d: Dialog) => void }) {
  const rows = () => sortTokens(props.account.tokens, Date.now());
  return (
    <div class="panel">
      <div class="panel-h">
        <span>Tokens</span>
        <button class="btn btn-primary btn-sm" type="button" onClick={() => props.onOpen({ kind: "token" })}>
          <Icon icon="plus" size={14} /> New token
        </button>
      </div>
      <div class="secrets-body">
        <Show when={rows().length > 0} fallback={<p class="empty">No tokens yet.</p>}>
          <TokenTable
            label={`Tokens of ${props.account.name}`}
            tokens={rows()}
            onRevoke={(token) => props.onOpen({ kind: "revoke", token })}
          />
        </Show>
      </div>
    </div>
  );
}

function Dialogs(props: {
  org: string;
  account: ServiceAccount;
  dialog: Dialog;
  onChanged: () => unknown;
  onClose: () => void;
}): JSX.Element {
  const nav = useNavigate();
  const d = props.dialog;
  // The account when the dialog opened: its words do not change under a save.
  const { id, name, handle } = props.account;
  const then = (change: () => Promise<unknown>) => async () => {
    await change();
    await props.onChanged();
  };
  const eyebrow = `${props.org} · service accounts`;
  switch (d.kind) {
    case "contact":
      return <ChangeContact {...props} />;
    case "role":
      return <GiveRole {...props} />;
    case "token":
      return (
        <ServiceAccountToken
          org={props.org}
          account={props.account}
          onMinted={() => void props.onChanged()}
          onClose={props.onClose}
        />
      );
    case "remove-role":
      return (
        <ConfirmAction
          danger
          eyebrow={handle}
          title={`Remove its role on ${reach(props.org, d.role)}?`}
          purpose="It takes effect at its next request. You can give the role again."
          confirmLabel="Remove role"
          busyLabel="Removing role…"
          onConfirm={then(() => removeServiceAccountRole(props.org, id, d.role.project ?? null))}
          onClose={props.onClose}
        />
      );
    case "revoke":
      return (
        <RevokeToken
          token={d.token}
          onConfirm={then(() => revokeApiToken(props.org, d.token.id))}
          onClose={props.onClose}
        />
      );
    case "disable":
      return (
        <ConfirmAction
          danger
          eyebrow={eyebrow}
          title={`Disable ${name}?`}
          purpose="Its tokens are refused until you enable it again. It keeps its roles."
          confirmLabel="Disable"
          busyLabel="Disabling…"
          onConfirm={then(() => switchServiceAccount(props.org, id, "disable"))}
          onClose={props.onClose}
        />
      );
    case "enable":
      return (
        <ConfirmAction
          eyebrow={eyebrow}
          title={`Enable ${name}?`}
          purpose="Its tokens that have not expired work again. This asks for your passkey."
          confirmLabel="Enable"
          busyLabel="Enabling…"
          onConfirm={then(() => switchServiceAccount(props.org, id, "enable"))}
          onClose={props.onClose}
        />
      );
    case "delete":
      return (
        <ConfirmDestructive
          eyebrow={eyebrow}
          title={`Delete ${name}?`}
          purpose="This revokes its tokens and removes its roles. The name cannot be used again."
          name={name}
          confirmLabel="Delete service account"
          busyLabel="Deleting service account…"
          onConfirm={async () => {
            await deleteServiceAccount(props.org, id);
            nav(orgHref(props.org, "service-accounts"));
          }}
          onClose={props.onClose}
        />
      );
  }
}

/** A short form in a dialog, with the one button that sends it. */
function FormDialog(props: {
  eyebrow: string;
  title: string;
  submit: string;
  submitting: string;
  ready: boolean;
  onSubmit: () => Promise<unknown>;
  onClose: () => void;
  children: JSX.Element;
}) {
  const saving = useAction(async () => {
    await props.onSubmit();
    props.onClose();
  });
  return (
    <Modal
      size="narrow"
      eyebrow={props.eyebrow}
      title={props.title}
      busy={saving.busy()}
      onClose={props.onClose}
      footer={
        <>
          <Show when={saving.failure()}>
            <ModalMessage>{saving.failure()}</ModalMessage>
          </Show>
          <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={saving.busy()}>
            Cancel
          </button>
          <BusyButton
            class="btn btn-primary"
            type="button"
            busy={saving.busy()}
            busyLabel={props.submitting}
            disabled={!props.ready}
            onClick={() => void saving.run()}
          >
            {props.submit}
          </BusyButton>
        </>
      }
    >
      {props.children}
    </Modal>
  );
}

type FormProps = { org: string; account: ServiceAccount; onChanged: () => unknown; onClose: () => void };

function ChangeContact(props: FormProps) {
  const [contact, setContact] = createSignal<string | null>(null);
  return (
    <FormDialog
      eyebrow={props.account.handle}
      title="Change the contact"
      submit="Save"
      submitting="Saving…"
      ready={contact() !== null}
      onSubmit={async () => {
        await setServiceAccountContact(props.org, props.account.id, contact()!);
        await props.onChanged();
      }}
      onClose={props.onClose}
    >
      <ContactPick org={props.org} value={contact()} onValue={setContact} />
    </FormDialog>
  );
}

/** The Reader role, on the repositories it does not have it on yet. */
function GiveRole(props: FormProps) {
  const has = (project: string | null) => props.account.roles.some((r) => (r.project ?? null) === project);
  const [projects] = createResource(async () =>
    (await listProjects().catch(() => []))
      .filter((p) => p.org === props.org && !has(p.project))
      .map((p) => p.project)
      .sort(),
  );
  const [where, setWhere] = createSignal("");
  // The value of "all of the org": a repository's name has no slash.
  const ALL = "/";
  return (
    <FormDialog
      eyebrow={props.account.handle}
      title="Give a role"
      submit={`Give ${roleName("viewer")}`}
      submitting="Giving the role…"
      ready={where() !== ""}
      onSubmit={async () => {
        await giveServiceAccountRole(props.org, props.account.id, where() === ALL ? null : where());
        await props.onChanged();
      }}
      onClose={props.onClose}
    >
      <Field
        label="Can read"
        required
        help={`${roleName("viewer")} is the only role a service account can have. Choose the repositories of the team that asks the agent.`}
      >
        <Select mono value={where()} onValue={setWhere}>
          <option value="">Choose a repository</option>
          <For each={projects() ?? []}>
            {(p) => (
              <option value={p}>
                {props.org}/{p}
              </option>
            )}
          </For>
          <Show when={!has(null)}>
            <option value={ALL}>All of {props.org}, and repositories added later</option>
          </Show>
        </Select>
      </Field>
      <p class="f-help">{WHO_READS}</p>
    </FormDialog>
  );
}
