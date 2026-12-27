// Issued API tokens (git-bug a4cb94f). A token belongs to the person who
// minted it, so there are two sections:
//
// - Account settings › API tokens (`MyApiTokens`): mint (top right), list and
//   revoke your own.
// - Organization settings › API tokens (`OrgApiTokens`): every token issued in
//   the org, whoever holds it, sorted by last use or creation from the column
//   headers. An admin revokes any of them here; nobody mints here.
//
// Both list one row per token with the same table (`TokenTable`); the org's
// adds the owner. A token has no page of its own: its row opens on the rest of
// its record, its operations and its calls among them.
//
// The plaintext exists in one response, the mint 201, because Scarab stores
// only a SHA-256 of it. There is no "show token" anywhere in this file: a token
// that is not copied out of the mint dialog is re-minted, never recovered. The
// dialog says so, and does not close by accident while the secret is on screen.
//
// A token's `role` is a ceiling, not a grant: every request takes the lower of
// that ceiling and whatever the owner holds at that moment, so demoting the
// owner demotes their tokens at once. Every place a role appears here says
// "up to" for that reason.
//
// A token may also carry a list of operations (`run.read`, `repo.dispatch`,
// …). The server refuses every request whose operation is not in it; a token
// with no list may use every operation its role allows.
import {
  createResource,
  createSignal,
  For,
  Match,
  Show,
  Switch,
} from "solid-js";
import { A } from "@solidjs/router";
import {
  getMe,
  listApiTokens,
  listMyApiTokens,
  listProjects,
  mintMyApiToken,
  revokeApiToken,
  revokeMyApiToken,
  type ApiToken,
  type MintedToken,
  type MintOwnTokenRequest,
  type TokenSort,
} from "../api/client";
import {
  expiresSoon,
  expiryLabel,
  lifetimeError,
  MAX_TOKEN_DAYS,
  mintableOrgs,
  operationsError,
  operationsLabel,
  ROLE_CHOICES,
  scopeLabel,
  sortTokens,
  TOKEN_OPERATION_CHOICES,
  tokenChips,
  tokenState,
  type TokenRole,
} from "../api-tokens";
import { roleName } from "../identities";
import { requestKeys } from "../request-keys";
import { accountHref } from "../settings-nav";
import { relTime, absTime } from "../fmt";
import Chips from "./Chips";
import { DetailRow, DetailRows, RowAction } from "./DetailRows";
import Icon from "./Icon";
import Modal, { ModalMessage, ModalSection } from "./Modal";
import BusyButton, { useAction } from "./BusyButton";
import ConfirmDestructive from "./ConfirmDestructive";
import { Checkbox, Field, Input, Select } from "./Field";
import PageAction from "./PageAction";
import Pill from "./Pill";

/** The lifetime a token gets unless someone says otherwise. A quarter: long
 * enough that rotating is not a weekly chore, short enough that an abandoned
 * credential dies on its own. */
const DEFAULT_DAYS = 90;

/** What the panel says when the server has no token store. */
function NoTokenStore() {
  return <p class="empty">This server cannot issue API tokens: it keeps no token store.</p>;
}

/** `null` is the deployment answering "I have no token store", which is not
 *  the same sentence as "there are no tokens". */
const noStore = (r: { loading: boolean; error: unknown; latest?: ApiToken[] | null }) =>
  !r.loading && !r.error && r.latest === null;

/** Account settings › API tokens: the tokens you hold, in every org. */
export function MyApiTokens() {
  const [epoch, setEpoch] = createSignal(0);
  const [tokens] = createResource(epoch, () => listMyApiTokens());
  const [minting, setMinting] = createSignal(false);
  const [revoking, setRevoking] = createSignal<string | null>(null);
  const reload = () => setEpoch((e) => e + 1);

  const unavailable = () => noStore(tokens);
  const rows = () => sortTokens(tokens.error ? [] : (tokens.latest ?? []), Date.now());

  const revokingToken = () => rows().find((t) => t.id === revoking());
  // A refusal shows in the confirm dialog.
  const revoke = async (t: ApiToken) => {
    await revokeMyApiToken(t.id);
    reload();
  };

  return (
    <>
      <Show when={!unavailable()}>
        <PageAction>
          <button class="btn btn-primary btn-sm" onClick={() => setMinting(true)}>
            <Icon icon="plus" size={14} /> New token
          </button>
        </PageAction>
      </Show>
      <div class="panel">
        <div class="secrets-body">
          <Show when={tokens.error}>
            <p class="error">Could not load your API tokens.</p>
          </Show>
          <Show when={!tokens.loading || tokens.latest} fallback={<p class="empty">loading…</p>}>
            <Show when={!unavailable()} fallback={<NoTokenStore />}>
              <Show
                when={rows().length > 0}
                fallback={
                  <Show when={!tokens.error}>
                    <p class="empty">
                      You hold no tokens. A token lets the CLI, a script or an agent talk to Scarab as you.
                    </p>
                  </Show>
                }
              >
                <TokenTable label="Your API tokens" tokens={rows()} onRevoke={(t) => setRevoking(t.id)} />
              </Show>
            </Show>
          </Show>
        </div>
        <Show when={rows().length > 0}>
          <div class="panel-foot">
            <p>
              A token acts as you, up to its role and never above yours. Admins of an org see and revoke every
              token issued in it.
            </p>
          </div>
        </Show>
      </div>

      <Show when={minting()}>
        <MintTokenDialog onClose={() => setMinting(false)} onMinted={reload} />
      </Show>
      <Show when={revokingToken()}>
        {(t) => (
          <RevokeToken token={t()} onConfirm={() => revoke(t())} onClose={() => setRevoking(null)} />
        )}
      </Show>
    </>
  );
}

/**
 * One row per token: its name with its state tags, its owner (`showOwner`,
 * the org's list), its scope and ceiling, last use, creation and expiry, and
 * Revoke while it is live. The name opens the rest of the record under the
 * row. With `onSort`, the headers of the columns the server can sort by are
 * buttons, and `sort` marks the one in use.
 */
function TokenTable(props: {
  label: string;
  tokens: readonly ApiToken[];
  showOwner?: boolean;
  sort?: TokenSort;
  onSort?: (s: TokenSort) => void;
  onRevoke: (t: ApiToken) => void;
}) {
  // By id, so a list read again keeps its rows open.
  const [open, setOpen] = createSignal<string | null>(null);
  const sortable = (sort: TokenSort, label: string) => (
    <th aria-sort={props.sort === sort ? "descending" : undefined}>
      <Show when={props.onSort} fallback={label}>
        {(onSort) => (
          <button type="button" class="th-sort" onClick={() => onSort()(sort)}>
            {label}
            <Show when={props.sort === sort}>
              <Icon icon="chevron-down" size={12} />
            </Show>
          </button>
        )}
      </Show>
    </th>
  );
  return (
    <div class="tok-table-scroll">
      <table class="table tok-table fold" aria-label={props.label}>
        <thead>
          <tr>
            <th>Name</th>
            <Show when={props.showOwner}>
              <th>Owner</th>
            </Show>
            <th>Scope</th>
            {sortable("last_used", "Last used")}
            <Show when={props.showOwner}>{sortable("use_count", "Calls")}</Show>
            {sortable("created", "Created")}
            <th>Expires</th>
            <th class="acts" />
          </tr>
        </thead>
        <tbody>
          <For each={props.tokens}>
            {(t) => (
              <TokenRow
                token={t}
                showOwner={props.showOwner}
                open={open() === t.id}
                onOpen={() => setOpen((o) => (o === t.id ? null : t.id))}
                onRevoke={() => props.onRevoke(t)}
              />
            )}
          </For>
        </tbody>
      </table>
    </div>
  );
}

/** One token, and under it, while open, the rest of its record. */
function TokenRow(props: {
  token: ApiToken;
  showOwner?: boolean;
  open: boolean;
  onOpen: () => void;
  onRevoke: () => void;
}) {
  const t = () => props.token;
  const now = Date.now();
  const state = () => tokenState(t(), now);
  return (
    <>
      <tr classList={{ "tok-dead": state() !== "live", "has-line": props.open }}>
        <td class="keep">
          <button type="button" class="tok-open" aria-expanded={props.open} onClick={props.onOpen}>
            <Icon icon={props.open ? "chevron-down" : "chevron-right"} size={14} />
            <span class="tok-name">{t().name}</span>
          </button>
          <Chips chips={tokenChips(t(), now)} />
        </td>
        <Show when={props.showOwner}>
          <td data-th="Owner:">
            <span class="mono">{t().owner.handle}</span>
          </td>
        </Show>
        <td data-th="Scope:">
          <span class="mono">{scopeLabel(t())}</span>{" "}
          <Pill tone="copper">up to {roleName(t().role)}</Pill>
          <Show when={t().operations}>
            <span class="tok-limit">{operationsLabel(t())}</span>
          </Show>
        </td>
        <td class="nw" data-th="Last used:" title={t().last_used_at ? absTime(t().last_used_at!) : undefined}>
          {t().last_used_at ? relTime(t().last_used_at!) : "never"}
        </td>
        {/* On the org's list, which sorts by it. */}
        <Show when={props.showOwner}>
          <td class="nw" data-th="Calls:">
            {t().use_count.toLocaleString("en-US")}
          </td>
        </Show>
        <td class="nw" data-th="Created:" title={absTime(t().created_at)}>
          {relTime(t().created_at)}
        </td>
        <td title={absTime(t().revoked_at ?? t().expires_at)}>
          <Show
            when={state() === "revoked"}
            fallback={
              <span class={expiresSoon(t(), now) ? "tok-soon" : undefined}>{expiryLabel(t(), now)}</span>
            }
          >
            revoked {relTime(t().revoked_at!)}
          </Show>
        </td>
        <td class="acts">
          <Show when={state() === "live"}>
            <RowAction onClick={props.onRevoke}>Revoke</RowAction>
          </Show>
        </td>
      </tr>
      <Show when={props.open}>
        <tr class="tok-more">
          <td colspan={props.showOwner ? 8 : 6}>
            <DetailRows>
              <DetailRow label="Operations">
                <Show when={t().operations} fallback="Every operation its role allows">
                  {(ops) => <span class="mono">{ops().join(", ")}</span>}
                </Show>
              </DetailRow>
              <DetailRow label="Calls" note="Calls and last use can lag by a minute">
                {t().use_count.toLocaleString("en-US")}
              </DetailRow>
              <DetailRow label="Created">{absTime(t().created_at)}</DetailRow>
              <DetailRow label="Expires">{absTime(t().expires_at)}</DetailRow>
              <Show when={t().revoked_at}>
                {(at) => <DetailRow label="Revoked">{absTime(at())}</DetailRow>}
              </Show>
            </DetailRows>
          </td>
        </tr>
      </Show>
    </>
  );
}

/** The revoke confirm: what stops working, and the token's name typed exactly. */
function RevokeToken(props: { token: ApiToken; onConfirm: () => Promise<void>; onClose: () => void }) {
  return (
    <ConfirmDestructive
      title={`Revoke ${props.token.name}?`}
      purpose="The next request that presents it is refused."
      name={props.token.name}
      confirmLabel="Revoke token"
      busyLabel="Revoking token…"
      onConfirm={props.onConfirm}
      onClose={props.onClose}
    >
      <p>
        Held by <span class="mono">{props.token.owner.handle}</span>. Anything still using it (a
        CI job, a script, an agent) starts failing, and the token cannot be restored, only
        replaced.
      </p>
    </ConfirmDestructive>
  );
}

/** Organization settings › API tokens: every token issued in `org`. */
export function OrgApiTokens(props: { org: string }) {
  const [epoch, setEpoch] = createSignal(0);
  const [sort, setSort] = createSignal<TokenSort>("last_used");
  const [tokens] = createResource(
    () => ({ org: props.org, sort: sort(), epoch: epoch() }),
    (k) => listApiTokens(k.org, k.sort),
  );
  const [revoking, setRevoking] = createSignal<string | null>(null);
  const reload = () => setEpoch((e) => e + 1);

  const unavailable = () => noStore(tokens);
  // The server's order, as asked for: a stale row keeps its place, so the list
  // does not move under the cursor between refetches.
  const rows = () => (tokens.error ? [] : (tokens.latest ?? []));
  const revokingToken = () => rows().find((t) => t.id === revoking());

  // A refusal shows in the confirm dialog.
  const revoke = async (t: ApiToken) => {
    await revokeApiToken(props.org, t.id);
    reload();
  };

  return (
    <div class="panel">
      <div class="secrets-body">
        <Show when={tokens.error}>
          <p class="error">Could not load API tokens.</p>
        </Show>
        <Show when={!unavailable()} fallback={<NoTokenStore />}>
          <Show
            when={!tokens.error && tokens.latest !== undefined}
            fallback={
              <Show when={!tokens.error}>
                <p class="empty">loading…</p>
              </Show>
            }
          >
            <Show
              when={rows().length > 0}
              fallback={
                <p class="empty">
                  No tokens in {props.org}. Each person creates their own under{" "}
                  <A href={accountHref("tokens")}>Account settings › API tokens</A>.
                </p>
              }
            >
              <TokenTable
                label={`API tokens issued in ${props.org}`}
                tokens={rows()}
                showOwner
                sort={sort()}
                onSort={setSort}
                onRevoke={(t) => setRevoking(t.id)}
              />
            </Show>
          </Show>
        </Show>
      </div>
      <Show when={rows().length > 0}>
        <div class="panel-foot">
          <p>
            Each person creates their own under{" "}
            <A href={accountHref("tokens")}>Account settings › API tokens</A>.
          </p>
        </div>
      </Show>
      <Show when={revokingToken()}>
        {(t) => (
          <RevokeToken token={t()} onConfirm={() => revoke(t())} onClose={() => setRevoking(null)} />
        )}
      </Show>
    </div>
  );
}

/**
 * Mint a token for yourself, then reveal it once.
 *
 * Two states in one modal rather than two dialogs: the second is the result of
 * the first, and a fresh scrim to dismiss is how a secret gets clicked away.
 * While the plaintext is showing, the scrim and Escape do not close the
 * dialog; the only way out is the button that says the secret is copied.
 */
function MintTokenDialog(props: { onClose: () => void; onMinted: () => void }) {
  const [name, setName] = createSignal("");
  const [org, setOrg] = createSignal("");
  const [project, setProject] = createSignal("");
  const [role, setRole] = createSignal<TokenRole>("viewer");
  const [days, setDays] = createSignal(DEFAULT_DAYS);
  const [limited, setLimited] = createSignal(false);
  const [ops, setOps] = createSignal<string[]>([]);
  const [error, setError] = createSignal<string | null>(null);
  const [minted, setMinted] = createSignal<MintedToken | null>(null);
  const [copied, setCopied] = createSignal(false);
  // The same form sent again after a lost answer leaves one token.
  const keyOf = requestKeys<MintOwnTokenRequest>();

  // Escape and the scrim dismiss the form and nothing else: once the
  // plaintext is on screen, the reflex that closes a modal is the reflex that
  // loses it, so the dialog counts as busy until "I've copied it".

  // The orgs where you hold a role (the server's list) and the projects you
  // can see, so the scope picker offers only orgs a mint can succeed in. A
  // failure here is not fatal: the org can still be typed.
  const [scopes] = createResource(async () => {
    const [me, projects] = await Promise.all([
      getMe().catch(() => null),
      listProjects().catch(() => []),
    ]);
    // No list (the call failed, or a server from before the field): type it.
    const orgs = me?.token_mint_orgs ? mintableOrgs(me.token_mint_orgs) : null;
    if (org() === "" && orgs && orgs.length > 0) setOrg(orgs[0]!);
    return { orgs, projects };
  });
  const orgProjects = () =>
    (scopes()?.projects ?? [])
      .filter((p) => p.org === org())
      .map((p) => p.project)
      .sort();

  const lifetimeProblem = () => lifetimeError(days());
  const operationsProblem = () => operationsError(limited(), ops());
  const ready = () =>
    name().trim().length > 0 &&
    org().trim().length > 0 &&
    lifetimeProblem() === null &&
    operationsProblem() === null;
  const toggleOp = (op: string, on: boolean) =>
    setOps((cur) => (on ? [...cur.filter((o) => o !== op), op] : cur.filter((o) => o !== op)));

  const minting = useAction(async () => {
    setError(null);
    const request: MintOwnTokenRequest = {
      org: org().trim(),
      name: name().trim(),
      role: role(),
      expires_in_days: days(),
      ...(project() ? { project: project() } : {}),
      // Sorted: unticking and ticking one again asks for the same token.
      ...(limited() ? { operations: [...ops()].sort() } : {}),
    };
    try {
      setMinted(await mintMyApiToken(request, keyOf(request)));
      // Refresh the list underneath now, so closing the reveal lands on a list
      // that already holds the new row.
      props.onMinted();
    } catch (e) {
      setError(e instanceof Error ? e.message : "Could not mint the token.");
      // A lost answer may have left a token in the list.
      props.onMinted();
    }
  });
  const saving = minting.busy;
  const mint = () => {
    if (ready()) void minting.run();
  };

  const copy = () => {
    const secret = minted()?.token;
    if (!secret) return;
    navigator.clipboard?.writeText(secret).then(
      () => setCopied(true),
      () => {},
    );
  };

  return (
    <Modal
      title={minted() ? "Your new token" : "New API token"}
      purpose={
        minted()
          ? "Shown once. Copy it before you close this dialog."
          : "A token lets something that is not a browser talk to Scarab as you."
      }
      busy={saving() || !!minted()}
      onClose={props.onClose}
      footer={
        <Show
          when={minted()}
          fallback={
            <>
              <Show when={error()}>
                <ModalMessage>{error()}</ModalMessage>
              </Show>
              <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={saving()}>
                Cancel
              </button>
              <BusyButton
                class="btn btn-primary"
                type="button"
                busy={saving()}
                busyLabel="Minting token…"
                disabled={!ready()}
                onClick={mint}
              >
                <Icon icon="plus" size={14} /> Mint token
              </BusyButton>
            </>
          }
        >
          <button class="btn btn-ghost" type="button" onClick={props.onClose}>
            {copied() ? "Done" : "I've copied it"}
          </button>
          <button class="btn btn-primary" type="button" onClick={copy}>
            {copied() ? "Copied" : "Copy token"}
          </button>
        </Show>
      }
    >
      <Show
        when={minted()}
        fallback={
          <>
            <ModalSection title="Token">
              <Field label="Name" required help="Tells this token from your others.">
                <Input
                  autofocus
                  placeholder="release-bot, laptop CLI, demo keepalive"
                  value={name()}
                  onValue={setName}
                />
              </Field>
            </ModalSection>

            <ModalSection title="Scope">
              <Switch
                fallback={
                  <Field label="Organization" required>
                    <Input mono placeholder="acme" value={org()} onValue={setOrg} />
                  </Field>
                }
              >
                <Match when={scopes()?.orgs?.length === 0}>
                  <p class="f-help" role="status">
                    You hold no role in any organization, so there is nowhere to mint a token
                    yet. An org admin can grant you one.
                  </p>
                </Match>
                <Match when={(scopes()?.orgs?.length ?? 0) > 0}>
                  <Field label="Organization" required>
                    <Select
                      mono
                      value={org()}
                      onValue={(v) => {
                        setOrg(v);
                        setProject("");
                      }}
                    >
                      <For each={scopes()?.orgs ?? []}>{(o) => <option value={o}>{o}</option>}</For>
                    </Select>
                  </Field>
                </Match>
              </Switch>
              <Field
                label="Repository"
                help="With one repository, the token cannot see another's Runs."
              >
                <Select mono value={project()} onValue={setProject}>
                  <option value="">All of {org() || "the org"}</option>
                  <For each={orgProjects()}>
                    {(p) => (
                      <option value={p}>
                        {org()}/{p}
                      </option>
                    )}
                  </For>
                </Select>
              </Field>
            </ModalSection>

            <ModalSection title="Limits">
              <Field
                label="Role ceiling"
                help="Each request takes the lower of this and your own role at that moment."
              >
                <Select value={role()} onValue={(v) => setRole(v as TokenRole)}>
                  <For each={ROLE_CHOICES}>
                    {(r) => (
                      <option value={r.role}>
                        up to {roleName(r.role)}: {r.what}
                      </option>
                    )}
                  </For>
                </Select>
              </Field>
              <Field
                label="Expires in"
                required
                help={`1 to ${MAX_TOKEN_DAYS} days.`}
                error={lifetimeProblem()}
              >
                <div class="tok-life">
                  <Input
                    mono
                    class="tok-days"
                    inputmode="numeric"
                    suffix="days"
                    value={String(days())}
                    onValue={(v) => setDays(Number(v))}
                  />
                  <For each={[30, 90, 365]}>
                    {(d) => (
                      <button
                        class="btn btn-ghost btn-sm"
                        type="button"
                        classList={{ "tok-preset-on": days() === d }}
                        onClick={() => setDays(d)}
                      >
                        {d}d
                      </button>
                    )}
                  </For>
                </div>
              </Field>
              <Field
                label="Operations"
                help={limited() ? "Every other request it makes is refused." : "Every operation its role allows."}
                error={operationsProblem()}
              >
                <div>
                  <Checkbox
                    checked={limited()}
                    onChecked={setLimited}
                    label="Only the operations I pick"
                  />
                  <Show when={limited()}>
                    <div class="tok-ops">
                      <For each={TOKEN_OPERATION_CHOICES}>
                        {(c) => (
                          <Checkbox
                            checked={ops().includes(c.op)}
                            onChecked={(on) => toggleOp(c.op, on)}
                            label={
                              <>
                                <span class="mono">{c.op}</span>: {c.what}
                              </>
                            }
                          />
                        )}
                      </For>
                    </div>
                  </Show>
                </div>
              </Field>
            </ModalSection>
          </>
        }
      >
        {(m) => (
          <>
            <p class="tok-warn">
              <Icon icon="alert-triangle" size={14} />
              <span>
                Copy this now. Scarab keeps only its SHA-256 and cannot show it again.
              </span>
            </p>
            <code class="tok-secret mono">{m().token}</code>
            <p class="dlg-text">
              Send it as <code class="mono">Authorization: Bearer …</code>, or give it to the CLI as{" "}
              <code class="mono">SCARAB_TOKEN</code>. It acts as <b>{m().record.owner.handle}</b>, up
              to <b>{roleName(m().record.role)}</b> on <b>{scopeLabel(m().record)}</b>, and expires{" "}
              {absTime(m().record.expires_at)}.
              <Show when={m().record.operations}>
                {(list) => (
                  <>
                    {" "}It may use only: <span class="mono">{list().join(", ")}</span>.
                  </>
                )}
              </Show>
            </p>
          </>
        )}
      </Show>
    </Modal>
  );
}
