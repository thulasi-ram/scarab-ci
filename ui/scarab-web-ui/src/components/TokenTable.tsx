// The list of API tokens the settings pages share: one row per token, the
// rest of its record under the row, and the confirm that revokes it.
import { createSignal, For, Show } from "solid-js";
import type { ApiToken, TokenSort } from "../api/client";
import {
  expiresSoon,
  expiryLabel,
  operationsLabel,
  scopeLabel,
  tokenChips,
  tokenState,
  tokenUserLabel,
} from "../api-tokens";
import { roleName } from "../identities";
import { relTime, absTime } from "../fmt";
import Chips from "./Chips";
import ConfirmDestructive from "./ConfirmDestructive";
import { DetailRow, DetailRows, RowAction } from "./DetailRows";
import Icon from "./Icon";
import Pill from "./Pill";

/**
 * One row per token: its name with its state tags, its owner (`showOwner`,
 * the org's list), its scope and ceiling, last use, creation and expiry, and
 * Revoke while it is live. The name opens the rest of the record under the
 * row. With `onSort`, the headers of the columns the server can sort by are
 * buttons, and `sort` marks the one in use.
 */
export function TokenTable(props: {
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
              <DetailRow label="Used by">{tokenUserLabel(t().kind)}</DetailRow>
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
export function RevokeToken(props: { token: ApiToken; onConfirm: () => Promise<void>; onClose: () => void }) {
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
