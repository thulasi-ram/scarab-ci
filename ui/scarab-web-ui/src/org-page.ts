// Pure rules behind the org page: its address, the counts in its stat tiles,
// and the paging of its repository list. No imports beyond gates.ts (itself
// import-free), so the mock fixture can use the paging too and the no-DOM
// vitest tier covers all of it.
import { inboxRuns, type InboxRunLike } from "./gates";

/**
 * The org page. Under the static `/orgs/` segment, beside the org's settings
 * (`/orgs/<org>/settings/…`), so it cannot collide with the two-segment
 * `/:org/:repo` tier: `orgs` is a reserved org name on the server. With
 * `connection`, its repository list shows only that connection's.
 */
export const orgPageHref = (org: string, connection?: string) =>
  `/orgs/${encodeURIComponent(org)}` +
  (connection ? `?connection=${encodeURIComponent(connection)}` : "");

/** What the run counts read from a run summary. */
export type OrgRunLike = InboxRunLike & { org?: string | null; created_at: number };

export interface OrgRunStats {
  /** The org's runs created in the last 24 hours. */
  lastDay: number;
  /** The org's runs created in the last 7 days. */
  lastWeek: number;
  /** The org's runs created in the last 24 hours that failed. */
  failedLastDay: number;
  /** The org's runs waiting on a gate, of any age. */
  waiting: number;
  /**
   * The counts may be short: the list was cut at `limit` runs and its oldest
   * run is younger than a week, so older runs of the week were not fetched.
   */
  partial: boolean;
}

const DAY_MS = 24 * 60 * 60 * 1000;
const WEEK_MS = 7 * DAY_MS;

/**
 * Count `org`'s runs among `runs`, the org's most recent runs
 * (`GET /v1/runs?org=&limit=`; runs of other orgs are ignored). `limit` is
 * the size that was asked for, so a full list whose oldest run falls inside
 * the week is reported as partial.
 */
export function orgRunStats<T extends OrgRunLike>(
  runs: readonly T[],
  org: string,
  now: number,
  limit: number,
): OrgRunStats {
  const mine = runs.filter((r) => r.org === org);
  const inDay = mine.filter((r) => now - r.created_at <= DAY_MS);
  const oldest = runs.reduce((min, r) => Math.min(min, r.created_at), Infinity);
  return {
    lastDay: inDay.length,
    lastWeek: mine.filter((r) => now - r.created_at <= WEEK_MS).length,
    failedLastDay: inDay.filter((r) => r.status === "failed" || r.status === "dead_lettered").length,
    waiting: inboxRuns(mine).length,
    partial: runs.length >= limit && now - oldest <= WEEK_MS,
  };
}

/** How many pages `total` items fill; at least one, so an empty list has a page. */
export function pageCount(total: number, perPage: number): number {
  if (perPage <= 0) return 1;
  return Math.max(1, Math.ceil(total / perPage));
}

/** `page` moved into `1..=pageCount`. */
export function clampPage(page: number, total: number, perPage: number): number {
  return Math.min(Math.max(1, Math.floor(page)), pageCount(total, perPage));
}

/**
 * The 1-based positions a page shows, for "26–32 of 32". `{ from: 0, to: 0 }`
 * when there is nothing to show.
 */
export function pageSpan(page: number, perPage: number, total: number): { from: number; to: number } {
  if (total <= 0 || perPage <= 0) return { from: 0, to: 0 };
  const p = clampPage(page, total, perPage);
  const from = (p - 1) * perPage + 1;
  return { from, to: Math.min(total, p * perPage) };
}

/** One page of `items`; past the last page, nothing. */
export function paginate<T>(items: readonly T[], page: number, perPage: number): T[] {
  if (perPage <= 0) return [];
  const start = (Math.max(1, Math.floor(page)) - 1) * perPage;
  return items.slice(start, start + perPage);
}

/** What the webhook note reads from an org page row. */
export interface WebhookRowLike {
  webhook?: "own" | "shared" | "missing" | null;
  managed_by_config: boolean;
}

/** The tag and line shown beside an enabled Forgejo repository whose webhook needs attention. */
export interface WebhookNote {
  tag: string;
  note: string;
  /** Anyone holding the old server-wide secret can start runs in it. */
  exposure: boolean;
}

/** The shared `/webhooks/forgejo` endpoint, as the org page's list reports it. */
export interface SharedEndpoint {
  /** It takes deliveries: the old secret is set and it has not closed. */
  open: boolean;
  /** Its closing time has passed. */
  closed: boolean;
  /** When it closes or closed, for people; null when unknown. */
  closesOn: string | null;
}

/** The shared endpoint from the list's `shared_webhook_open` and `shared_webhook_closes_at`. */
export function sharedEndpoint(
  open: boolean,
  closesAt: number | null | undefined,
  now: number,
  fmt: (ms: number) => string,
): SharedEndpoint {
  return {
    open,
    closed: closesAt != null && closesAt <= now,
    closesOn: closesAt != null ? fmt(closesAt) : null,
  };
}

/**
 * The webhook note for an org page row, or null when its webhook posts to its
 * connection's own endpoint (or it is a GitHub repository, or not enabled).
 *
 * A webhook still on the shared `/webhooks/forgejo` is a security exposure
 * while that endpoint is open: the admin of any Forgejo host given the old
 * server-wide secret can sign a push for the repository. The endpoint closes
 * seven days after the upgrade; closed, or with the secret unset, it refuses
 * everything, so the repository's pushes start nothing. A repository with no
 * webhook recorded starts nothing either, unless a hook exists on Forgejo
 * that Scarab failed to record. A connection managed by
 * configuration has no Register webhook: the server registers or moves its
 * webhooks at each start.
 */
export function webhookNote(row: WebhookRowLike, shared: SharedEndpoint): WebhookNote | null {
  const retry = row.managed_by_config
    ? "Its connection is managed by configuration, so the server tries again at each start; the server log says why it failed, often a token that may not manage the repository's hooks."
    : "Register webhook on the repository's Settings tab";
  switch (row.webhook) {
    case "shared":
      if (shared.open) {
        const until = shared.closesOn
          ? ` The shared endpoint closes on ${shared.closesOn}; after that this repository's pushes start no runs until its webhook moves.`
          : "";
        return {
          tag: "security exposure",
          exposure: true,
          note:
            "Security exposure: this repository's webhook still posts to the shared endpoint, /webhooks/forgejo, which accepts any push signed with the old server-wide secret. The admin of any Forgejo host given that secret can start runs here until the webhook moves." +
            until +
            " " +
            (row.managed_by_config
              ? retry
              : `${retry} moves it. Once no repository is marked, the operator unsets SCARAB_FORGEJO_WEBHOOK_SECRET.`),
        };
      }
      return {
        tag: "webhook not moved",
        exposure: false,
        note:
          "This repository's webhook still posts to the shared endpoint, /webhooks/forgejo, which " +
          (shared.closed
            ? `closed on ${shared.closesOn} and refuses every delivery`
            : "refuses every delivery while the server-wide secret is unset") +
          ", so its pushes start no runs. " +
          (row.managed_by_config ? retry : `${retry} moves it.`),
      };
    case "missing":
      // A hook the forge took when recording it failed still delivers, so
      // the note does not say pushes start nothing.
      return {
        tag: "no webhook recorded",
        exposure: false,
        note:
          "No webhook is recorded for this repository. Unless one exists on Forgejo anyway, its pushes start no runs. " +
          (row.managed_by_config ? retry : `${retry} registers and records one.`),
      };
    default:
      return null;
  }
}

/**
 * The line shown beside an unreachable repository: an enabled one whose
 * connection no longer reaches it. Its project is kept until an admin
 * disables it.
 */
export const UNREACHABLE_NOTE =
  "The GitHub App no longer covers this repository, so its events are ignored and no run can start. Add it back to the App's installation on GitHub, or disable it to remove it from Scarab.";

/** What enabling a repository answered, as the enable note reads it. */
export interface EnableResultLike {
  org: string;
  project: string;
  /** What is known of the webhook; absent from an older server. */
  webhook?: string | null;
  webhook_error?: string | null;
  schedules_error?: string | null;
}

/**
 * The note shown in a repository's row after Enable: what is known of its
 * webhook, and whether its cron schedules were read. Nothing more than
 * "Enabled" when the webhook is registered (or a GitHub App's has delivered)
 * and the schedules were read.
 */
export function enableNote(res: EnableResultLike): string {
  const parts = [`Enabled ${res.org}/${res.project}.`];
  const err = res.webhook_error ?? "";
  const webhook = res.webhook ?? (res.webhook_error ? "failed" : null);
  switch (webhook) {
    case "failed":
      parts.push(
        `Its webhook could not be registered: ${err}. Pushes start no runs until it is: use Register webhook on the repository's Settings tab.`,
      );
      break;
    case "not_recorded":
      parts.push(
        `No webhook is recorded for it: ${err}. Register webhook on the repository's Settings tab records one.`,
      );
      break;
    case "github_app_unconfirmed":
      parts.push(
        "No delivery from the GitHub App's webhook has been seen yet. If pushes start no runs, check the App's webhook URL and secret on GitHub.",
      );
      break;
    case "github_token":
      parts.push(
        "Scarab registers no webhook for a token connection: add one on GitHub that posts to this server's /webhooks/github, signed with its GitHub webhook secret.",
      );
      break;
  }
  if (res.schedules_error) {
    parts.push(
      `Its cron schedules could not be read (${res.schedules_error}); they are read at the next push to the default branch.`,
    );
  }
  return parts.join(" ");
}
