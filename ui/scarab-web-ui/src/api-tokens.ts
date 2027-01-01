// Issued API tokens, as the UI has to reason about them. Pure — no
// DOM, no fetch — so the parts that are easy to get subtly wrong (which state a
// record is in, what its role actually promises, whether a lifetime is
// mintable) are testable without rendering anything.
//
// The record the API returns carries three independent facts about a token's
// life — `revoked_at`, `expires_at`, and neither — and the panel has to collapse
// them into one word per row. Doing that inline at the call site is how "expired
// three weeks ago" ends up rendered next to a Revoke button.
import type { Chip } from "./libraries";

/** The record shape these helpers need — structural, so `ApiToken` satisfies it
 * without this module importing the generated schema. */
export type TokenLike = {
  expires_at: number;
  revoked_at?: number | null;
  created_at: number;
};

/**
 * What a token is right now.
 *
 * **Revocation outranks expiry**, deliberately. A revoked token that has since
 * sailed past its expiry is still, to an operator, the one somebody killed —
 * and the server treats the two very differently on the authentication path
 * (revocation is permanent and effective on the next request; expiry is just
 * the clock arriving). Reporting the later of the two events would rewrite the
 * moment the credential actually died.
 */
export type TokenState = "live" | "expired" | "revoked";

export function tokenState(t: TokenLike, now: number): TokenState {
  if (t.revoked_at != null) return "revoked";
  return t.expires_at <= now ? "expired" : "live";
}

/** Can this token still authenticate a request? The only state with a Revoke
 * button, and the only one worth warning about. */
export function isLive(t: TokenLike, now: number): boolean {
  return tokenState(t, now) === "live";
}

const DAY_MS = 86_400_000;

/**
 * Whole days until expiry, negative once past. Rounded DOWN so "expires in 1
 * day" never means "in twenty minutes" — a credential's remaining life is the
 * one number nobody should have to round up in their head.
 */
export function daysLeft(t: TokenLike, now: number): number {
  return Math.floor((t.expires_at - now) / DAY_MS);
}

/**
 * Should a live token's expiry be called out as imminent? Two weeks is the
 * window in which "renew this before it breaks your CI" is actionable rather
 * than noise.
 */
export const EXPIRY_WARNING_DAYS = 14;

export function expiresSoon(t: TokenLike, now: number): boolean {
  return isLive(t, now) && daysLeft(t, now) <= EXPIRY_WARNING_DAYS;
}

/** Expiry in words, for the fact line. Live tokens look forward; dead ones
 * report when the clock ran out. */
export function expiryLabel(t: TokenLike, now: number): string {
  const d = daysLeft(t, now);
  if (d < 0) return `expired ${-d === 1 ? "1 day" : `${-d} days`} ago`;
  if (d === 0) return "expires today";
  return `expires in ${d === 1 ? "1 day" : `${d} days`}`;
}

/**
 * List order: everything still usable first, newest mint at the top — so the
 * token you just minted is where you look for it — then the dead ones, most
 * recently dead first.
 *
 * Sorting purely by `created_at` would bury a fresh token under a wall of
 * revoked ones the moment an org has any history, and sorting live tokens by
 * soonest expiry would move a row out from under the cursor every time the list
 * refetches.
 */
export function sortTokens<T extends TokenLike>(tokens: readonly T[], now: number): T[] {
  const dead = (t: T) => (isLive(t, now) ? 0 : 1);
  const diedAt = (t: T) => t.revoked_at ?? t.expires_at;
  return [...tokens].sort(
    (a, b) => dead(a) - dead(b) || (dead(a) ? diedAt(b) - diedAt(a) : b.created_at - a.created_at),
  );
}

/** The longest lifetime any server will mint. A server may allow less: it says
 * so in `/v1/about` (`max_token_days`), and refuses more. */
export const MAX_TOKEN_DAYS = 365;

/** The lifetime a token gets unless someone says otherwise. A quarter: long
 * enough that rotating is not a weekly chore, short enough that an abandoned
 * credential dies on its own. */
export const DEFAULT_TOKEN_DAYS = 90;

/** The lifetimes the form offers with one press, on a server that allows
 * `most` days. */
export function lifetimePresets(most: number): number[] {
  return [...new Set([30, 90, 365].map((d) => Math.min(d, most)))];
}

/**
 * Why this lifetime cannot be minted, or `null` if it can.
 *
 * There is no "never expires" and no default, on purpose: `values.yaml` already
 * records what a credential with no verb and no expiry cost this repo once, and
 * the server makes both fields required so that shape cannot be minted twice.
 */
export function lifetimeError(days: number, most = MAX_TOKEN_DAYS): string | null {
  if (!Number.isInteger(days)) return "Lifetime must be a whole number of days.";
  if (days < 1) return "A token must expire — there is no unlimited lifetime.";
  if (days > most) return `The longest a token may live is ${most} ${most === 1 ? "day" : "days"}.`;
  return null;
}

/**
 * The roles a token's ceiling may be set to, least first.
 *
 * `what` describes the CEILING, which is not the same as what the token can do:
 * every request re-derives the owner's live role and takes the lower of the
 * two. The picker says "up to" for that reason.
 */
export const ROLE_CHOICES = [
  {
    role: "viewer",
    what: "read runs, logs and status",
  },
  {
    role: "member",
    what: "also start and re-run pipelines",
  },
  {
    role: "admin",
    what: "also change settings, secrets and bindings",
  },
  {
    role: "owner",
    what: "everything an owner of this scope can do",
  },
] as const;

export type TokenRole = (typeof ROLE_CHOICES)[number]["role"];

/**
 * The operations a token can be limited to, with what each lets it do. The
 * ids are the server's operation names: a token with a list may use only
 * those, and every other request it makes is refused. A token with no list
 * may use every operation its role allows. Reads come first, then writes.
 */
export const TOKEN_OPERATION_CHOICES = [
  { op: "run.read", what: "read Runs and Steps: status, the graph, results" },
  { op: "step.logs.read", what: "read Step logs" },
  { op: "step.workspace.read", what: "read a Step's workspace files" },
  { op: "run.artifacts.read", what: "read a Run's artifacts" },
  { op: "run.files.read", what: "download the files a Run took as inputs" },
  { op: "repo.read", what: "read repositories, refs and Pipelines" },
  { op: "account.read", what: "read your account, and the confirmations it asks you for" },
  { op: "repo.dispatch", what: "start a Pipeline" },
  { op: "step.rerun", what: "rerun a Step" },
  { op: "step.retry", what: "retry a failed Step" },
  { op: "run.cancel", what: "cancel a Run" },
  { op: "gate.reject", what: "reject a gate" },
  { op: "gate.approve", what: "approve a gate, which you confirm each time" },
] as const;

export type OperationChoice = { readonly op: string; readonly what: string };

/** Who holds a token someone creates for themselves. */
export const TOKEN_USERS = [
  {
    user: "me",
    label: "Me",
    what: "The CLI or a script that you run.",
  },
  {
    user: "agent",
    label: "An agent or a service, for me",
    what: "It cannot approve a gate, give a secret input or upload a file, and it never asks you to confirm anything.",
  },
] as const;

export type TokenUser = (typeof TOKEN_USERS)[number]["user"];

/** The operations offered for a token `user` holds. An agent never approves a
 * gate, whatever its token's list says. */
export function operationChoices(user: TokenUser | null): readonly OperationChoice[] {
  return user === "agent"
    ? TOKEN_OPERATION_CHOICES.filter((c) => c.op !== "gate.approve")
    : TOKEN_OPERATION_CHOICES;
}

/** Who uses a token, by the kind its record has. */
export function tokenUserLabel(kind: string): string {
  switch (kind) {
    case "issued":
      return "Its owner";
    case "agent":
      return "An agent or a service, for its owner";
    case "service":
      return "A service account";
    default:
      return kind;
  }
}

/** What a token's operation list allows, in a few words. */
export function operationsLabel(t: { operations?: readonly string[] | null }): string {
  if (t.operations == null) return "every operation its role allows";
  return t.operations.length === 1 ? "1 operation" : `${t.operations.length} operations`;
}

/** Why this operation choice cannot be minted, or `null` if it can. A list
 * must name at least one operation; no list means every operation. */
export function operationsError(limited: boolean, selected: readonly string[]): string | null {
  if (limited && selected.length === 0) {
    return "Pick at least one operation, or let the token use every operation its role allows.";
  }
  return null;
}

/** How a scope reads in a row: the org, or `org/project` when narrowed. */
export function scopeLabel(t: { org: string; project?: string | null }): string {
  return t.project ? `${t.org}/${t.project}` : t.org;
}

/** The orgs a person may be offered when minting a token for themselves:
 * those `/v1/me` lists in `token_mint_orgs` (where they hold a role), each
 * once, sorted. The server still checks the role in the exact scope. */
export function mintableOrgs(tokenMintOrgs: readonly string[]): string[] {
  return [...new Set(tokenMintOrgs)].filter((o) => o !== "").sort();
}

/**
 * A token's state tags: what it is (active, revoked or expired), then whether
 * a live one expires within two weeks, then whether it was made for an agent,
 * then whether it has never been used.
 */
export function tokenChips(t: TokenLike & { last_used_at?: number | null; kind?: string }, now: number): Chip[] {
  const out: Chip[] = [];
  const state = tokenState(t, now);
  if (state === "revoked") {
    out.push({ label: "revoked", tone: "danger", title: "Revoked: every request that presents it is refused." });
  } else if (state === "expired") {
    out.push({ label: "expired", tone: "muted", title: "Past its expiry: every request that presents it is refused." });
  } else {
    out.push({ label: "active", tone: "ok", title: "It can authenticate requests until it expires or is revoked." });
    if (expiresSoon(t, now)) {
      out.push({
        label: "expires soon",
        tone: "motion",
        title: `It expires within ${EXPIRY_WARNING_DAYS} days. Mint a replacement before then.`,
      });
    }
  }
  if (t.kind === "agent") {
    out.push({ label: "agent", tone: "muted", title: "Made for an agent or a service that acts for its owner." });
  }
  if (t.last_used_at == null) {
    out.push({ label: "never used", tone: "muted", title: "No request has presented it yet." });
  }
  return out;
}
