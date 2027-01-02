// Security pages, as the UI has to reason about them. Pure — no
// DOM, no fetch — so the shaping the Account → Security panel, Settings →
// Security, the confirm page and the app banner share is testable without
// rendering anything.

/** An Org's step-up posture, structurally (`OrgSecuritySummary`). */
export type SummaryLike = {
  enforced: boolean;
  admins_without_passkey: string[];
  admins_total: number;
  /** Set when the server found the cluster cannot run BuildKit's process
   *  sandbox: every build step fails until it can, or until the operator
   *  turns the sandbox off. */
  build_sandbox_warning?: string | null;
};

/**
 * The app-wide banner: "step-up enforced; N admins have no passkey", that
 * build steps fail because the cluster cannot run BuildKit's process
 * sandbox, both joined, or `null` when there is nothing to act on.
 *
 * The step-up part is hidden when step-up is off (nothing is refused, so
 * nothing to warn about) and when every admin holds a passkey — a banner
 * that is always there when all is well is a banner nobody reads on the
 * day it matters. The admins it counts are exactly the ones every crown
 * jewel is refused for until they enroll. The sandbox part is short; the
 * Security page shows the server's full sentence.
 */
export function bannerText(s: SummaryLike | null | undefined): string | null {
  if (!s) return null;
  const parts: string[] = [];
  const n = s.admins_without_passkey.length;
  if (s.enforced && n > 0) {
    parts.push(`step-up enforced; ${n} ${n === 1 ? "admin has" : "admins have"} no passkey`);
  }
  if (s.build_sandbox_warning) {
    parts.push("build steps fail: this cluster cannot run BuildKit's process sandbox");
  }
  return parts.length > 0 ? parts.join(" · ") : null;
}

/** The posture in one line for the Settings → Security header. */
export function postureText(s: SummaryLike): string {
  if (!s.enforced) return "Off on this server: no change asks for a passkey.";
  const missing = s.admins_without_passkey.length;
  const have = Math.max(0, s.admins_total - missing);
  return `Enforced · ${have} of ${s.admins_total} ${
    s.admins_total === 1 ? "admin holds" : "admins hold"
  } a passkey`;
}

/** What ending a person's sessions did. A session that had expired does not
 *  count, so there may have been none. */
export function sessionsEnded(n: number): string {
  if (n === 0) return "There was no session to end.";
  return `${n} ${n === 1 ? "session" : "sessions"} ended.`;
}

/** The event kinds the server writes, in the order the filter offers them. */
export const EVENT_KINDS: readonly string[] = [
  "step_up.confirmed",
  "step_up.refused",
  "op.authorised",
  "op.completed",
  "request.raised",
  "request.confirmed",
  "request.executed",
  "request.failed",
  "passkey.enrolled",
  "passkey.removed",
  "passkey.reset",
  "passkey.break_glass_reset",
  "passkey.clone_suspected",
  "passkey.counter_regressed",
  "passkey.removed_on_merge",
  "passkey.moved_on_merge",
  "guard.not_consulted",
  "binding.operator_grant",
  "secret.match_checked",
  "secret.match_limits_changed",
  "fork_run_approval.changed",
  "oauth.loopback_redirects.changed",
  "left_org.binding_removed",
  "left_org.approver_removed",
  "left_org.approver_kept",
  "left_org.token_revoked",
  "left_org.access_removed",
  "left_org.group_member_removed",
  "left_org.environment_maintainer_removed",
  "forge_role.ended",
  "forge_role.kept",
  "member_group.created",
  "member_group.renamed",
  "member_group.deleted",
  "member_group.member_added",
  "member_group.member_removed",
  "environment_maintainer.granted",
  "environment_maintainer.moved",
  "environment_maintainer.revoked",
  "environment_maintainer.rules_changed",
  "forge_group.added",
  "forge_group.members_changed",
  "plugin_address.set",
  "plugin_address.stopped",
  "chart_item.applied",
  "chart_item.taken_over",
  "chart_item.released",
  "chart_item.approver_confirmed",
  "diagnosis.move_requested",
  "person.removed",
  "person.restored",
  "run.files.deletion_requested",
  "run.files.deletion_finished",
  "access.operator_ended",
  "access_review.read",
  "repository_differences.read",
  "repair.applied",
  "repair.refused",
];

const KIND_LABELS: Record<string, string> = {
  "step_up.confirmed": "Confirmed with passkey",
  "step_up.refused": "Refused: step-up required",
  "op.authorised": "Authorised",
  "op.completed": "Completed",
  "request.raised": "Request raised",
  "request.confirmed": "Request confirmed",
  "request.executed": "Request ran",
  "request.failed": "Request failed",
  "passkey.enrolled": "Passkey enrolled",
  "passkey.removed": "Passkey removed",
  "passkey.reset": "Passkeys reset",
  "passkey.break_glass_reset": "Passkeys reset (break-glass)",
  "passkey.clone_suspected": "Passkey clone suspected",
  "passkey.counter_regressed": "Passkey counter went back",
  "passkey.removed_on_merge": "Passkey deleted by an account merge",
  "passkey.moved_on_merge": "Passkey moved by an account merge",
  "guard.not_consulted": "Guard not consulted",
  "binding.operator_grant": "Role granted by an operator",
  "secret.match_checked": "Leaked value checked against secrets",
  "secret.match_limits_changed": "Leak check limits changed",
  "fork_run_approval.changed": "Fork Run approval setting changed",
  "oauth.loopback_redirects.changed": "Apps on a person's computer allowed or refused",
  "left_org.binding_removed": "Left the org: imported role removed",
  "left_org.approver_removed": "Left the org: removed as approver",
  "left_org.approver_kept": "Left the org: kept as approver",
  "left_org.token_revoked": "Left the org: API token revoked",
  "left_org.access_removed": "Removed by an owner: roles and API tokens ended",
  "left_org.group_member_removed": "Left the org: removed from a group",
  "left_org.environment_maintainer_removed": "Left the org: no longer maintains an environment",
  "forge_role.ended": "Last connection removed: role from the forge ended",
  "forge_role.kept": "Last connection removed: only admin kept",
  "member_group.created": "Group created",
  "member_group.renamed": "Group renamed",
  "member_group.deleted": "Group deleted",
  "member_group.member_added": "Person added to a group",
  "member_group.member_removed": "Person removed from a group",
  "environment_maintainer.granted": "Made a maintainer of an environment",
  "environment_maintainer.moved": "Maintains an environment through a linked account",
  "environment_maintainer.revoked": "No longer maintains an environment",
  "environment_maintainer.rules_changed": "Protection rules changed by a maintainer",
  "forge_group.added": "Forge team added as a possible approver",
  "forge_group.members_changed": "Members of a forge team changed",
  "plugin_address.set": "Plugin address set or moved",
  "plugin_address.stopped": "Plugin address no longer used",
  "chart_item.applied": "Set by the Helm chart",
  "chart_item.taken_over": "Taken over by the Helm chart",
  "chart_item.released": "No longer in the Helm chart",
  "chart_item.approver_confirmed": "Approver of the Helm chart confirmed",
  "diagnosis.move_requested": "Move to another connection asked for",
  "person.removed": "Person removed from every org",
  "person.restored": "Person allowed to sign in again",
  "run.files.deletion_requested": "A run's files closed for deletion",
  "run.files.deletion_finished": "A run's files deleted",
  "access.operator_ended": "Sessions and tokens ended by an operator",
  "access_review.read": "List of who has access read",
  "repository_differences.read": "List of repository differences read",
  "repair.applied": "Repair applied",
  "repair.refused": "Repair refused",
};

/** A kind in words; an unknown (newer) kind is shown verbatim. */
export function eventKindLabel(kind: string): string {
  return KIND_LABELS[kind] ?? kind;
}

/** Kinds that should catch the eye in a table. */
export function eventTone(kind: string): "danger" | "warn" | "ok" | "plain" {
  if (kind === "passkey.clone_suspected" || kind === "guard.not_consulted") return "danger";
  if (
    kind === "step_up.refused" ||
    kind === "request.failed" ||
    kind === "passkey.reset" ||
    kind === "passkey.break_glass_reset" ||
    kind === "passkey.removed" ||
    kind === "passkey.removed_on_merge" ||
    kind === "left_org.approver_kept" ||
    kind === "repair.refused"
  )
    return "warn";
  if (kind === "step_up.confirmed" || kind === "op.completed" || kind === "request.executed")
    return "ok";
  return "plain";
}

/** Who did something, for a page: a person's handle as it is, and the Helm
 *  chart by its name. */
export const actorName = (actor: string) => (actor === "server:chart" ? "Helm chart" : actor);

const TOKEN_CALLERS = [
  ["api_token:", "API token"],
  ["agent_token:", "an agent's API token"],
  ["service_account_token:", "service account token"],
] as const;

/** How the caller reached the server, in words. */
export function callerLabel(caller: string): string {
  if (caller === "session:cookie") return "browser";
  if (caller === "session:bearer") return "CLI session";
  if (caller.startsWith("operator:")) return "operator";
  if (caller === "server:forge_membership") return "forge membership check";
  if (caller === "server:chart") return "server start";
  if (caller === "server:identity_link") return "account link";
  for (const [prefix, holder] of TOKEN_CALLERS) {
    if (caller.startsWith(prefix)) return `${holder} ${caller.slice(prefix.length)}`;
  }
  return caller;
}

/** An event, structurally (`SecurityEventDto`). */
export type EventLike = {
  seq: number;
  at: number;
  kind: string;
  subject: string;
  caller: string;
  op?: string | null;
  target?: string | null;
  org?: string | null;
  request_id?: string | null;
  detail?: unknown;
};

/** One table row's cells. */
export type EventRow = {
  key: number;
  at: number;
  kind: string;
  label: string;
  tone: ReturnType<typeof eventTone>;
  who: string;
  via: string;
  what: string;
  note: string;
};

/** The "what" cell: the op and its target, whichever the event has. */
function whatOf(e: EventLike): string {
  const op = e.op ?? "";
  const target = e.target ?? "";
  if (op && target) return `${op} · ${target}`;
  return op || target || "—";
}

/** The HTTP status of an operation that was confirmed and then failed: its
 *  `op.completed` event records the answer. `null` for every other event;
 *  101 is a debug shell that opened. */
function failedStatus(e: EventLike): number | null {
  const status = (e.detail as Record<string, unknown> | null | undefined)?.status;
  if (e.kind !== "op.completed" || typeof status !== "number") return null;
  return status === 101 || (status >= 200 && status < 300) ? null : status;
}

const TARGET_CHANGES = [
  ["targets_added", "targets added:"],
  ["targets_changed", "targets changed:"],
  ["targets_removed", "targets removed:"],
] as const;

/** The "note" cell: the refusal mode and reason the server recorded, which is
 * the whole answer to "why was I asked". */
function noteOf(e: EventLike): string {
  const d = e.detail as Record<string, unknown> | null | undefined;
  if (!d || typeof d !== "object") return "";
  const parts: string[] = [];
  if (typeof d.mode === "string") parts.push(`mode ${d.mode}`);
  if (typeof d.reason === "string") parts.push(d.reason);
  if (typeof d.kind === "string") parts.push(d.kind);
  // Which targets of a cloud identity the operation touched, by name.
  for (const [key, words] of TARGET_CHANGES) {
    const names = d[key];
    if (Array.isArray(names) && names.length > 0) parts.push(`${words} ${names.join(", ")}`);
  }
  const failed = failedStatus(e);
  if (failed !== null) parts.push(`answered ${failed}`);
  return parts.join(" · ");
}

export function eventRow(e: EventLike): EventRow {
  const failed = failedStatus(e) !== null;
  return {
    key: e.seq,
    at: e.at,
    kind: e.kind,
    label: failed ? "Failed" : eventKindLabel(e.kind),
    tone: failed ? "warn" : eventTone(e.kind),
    who: actorName(e.subject),
    via: callerLabel(e.caller),
    what: whatOf(e),
    note: noteOf(e),
  };
}

/** A passkey, structurally (`PasskeyDto`). */
export type PasskeyLike = {
  label: string;
  created_at: number;
  last_used_at?: number | null;
  backup_eligible: boolean;
  backup_state: boolean;
  clone_suspected: boolean;
};

/** The badges a passkey row carries. A clone-suspected passkey is refused for
 * good — that is the one to say loudly. */
export function passkeyBadges(p: PasskeyLike): { text: string; tone: "danger" | "plain" }[] {
  const out: { text: string; tone: "danger" | "plain" }[] = [];
  if (p.clone_suspected) out.push({ text: "clone suspected — refused", tone: "danger" });
  if (p.backup_state) out.push({ text: "synced", tone: "plain" });
  else if (p.backup_eligible) out.push({ text: "syncable", tone: "plain" });
  else out.push({ text: "device-bound", tone: "plain" });
  return out;
}

/** `?enroll=1` on the Account → Security URL starts enrollment. */
export function wantsEnroll(search: string): boolean {
  return new URLSearchParams(search).get("enroll") === "1";
}

/** Start enrollment on arrival? Only when asked (`?enroll=1`), step-up is
 * enforced, and the person has no passkey yet — an enrolled person following
 * an old link is not dropped into a ceremony they did not ask for. */
export function shouldAutoEnroll(
  search: string,
  s: { step_up: string; has_passkey: boolean } | null | undefined,
): boolean {
  return wantsEnroll(search) && s?.step_up === "enforce" && !s.has_passkey;
}

/** The label a new passkey gets when the person leaves it blank (the server
 * defaults the same way). */
export function passkeyLabel(raw: string): string | undefined {
  const t = raw.trim();
  return t ? t.slice(0, 64) : undefined;
}

// --- StepUpConfirmationRequest (the confirm page) -------------------------

/** A request's state in words. */
export function requestStateText(state: string): string {
  switch (state) {
    case "pending":
      return "Waiting for your confirmation.";
    case "executing":
      return "Confirmed — running now.";
    case "executed":
      return "Confirmed and run.";
    case "failed":
      return "Confirmed, but the operation failed when it ran.";
    case "expired":
      return "Expired without being confirmed — the requester has to ask again.";
    default:
      return state;
  }
}

/** Is it still waiting for a confirmation? (Expiry is checked too: a pending
 * row past its stamp can no longer be confirmed even before the reaper marks
 * it.) */
export function requestConfirmable(r: { state: string; expires_at: number }, now: number): boolean {
  return r.state === "pending" && r.expires_at > now;
}

/** A server error body in words: the `message` of a JSON error
 * (`{code, message}`), else the text itself. */
function messageOf(body: string): string {
  const t = body.trim();
  try {
    const j = JSON.parse(t) as { message?: unknown };
    if (j && typeof j.message === "string" && j.message) return j.message;
  } catch {
    /* plain text */
  }
  return t;
}

/** The confirm endpoints' refusals, each in words. A JSON error body
 * (`{code, message}`) reads as its message, never raw JSON. */
export function requestErrorText(status: number, body: string): string {
  const text = messageOf(body);
  if (status === 404) return "No such request for you. It may belong to someone else, or step-up is off.";
  if (status === 409) return `Already confirmed — it ran (or is running) once.${text ? ` ${text}` : ""}`;
  if (status === 410) return "This request has expired. Ask the requester to raise it again.";
  return text || `The confirmation failed (${status}).`;
}

/** Where a refusal points the person to fix it: a `400 no_passkey` (no
 * passkey to confirm with) points at enrollment. `null` otherwise. */
export function requestErrorLink(status: number, body: string): { text: string; href: string } | null {
  if (status !== 400) return null;
  try {
    const j = JSON.parse(body) as { code?: unknown };
    if (j && j.code === "no_passkey") {
      return { text: "Enroll a passkey first", href: "/settings/security?enroll=1" };
    }
  } catch {
    /* not JSON */
  }
  return null;
}

/**
 * The one secret a result body may carry, to show once with a copy button —
 * a minted API token's plaintext (`{token, record}`). `null` for any other
 * result, which is shown as data.
 */
export function resultSecret(body: unknown): string | null {
  if (!body || typeof body !== "object") return null;
  const t = (body as Record<string, unknown>).token;
  return typeof t === "string" && t ? t : null;
}

/** A result body for display: pretty JSON, a string as-is, nothing for an
 * empty body. A secret (see `resultSecret`) is left out — it has its own
 * once-only box, and printing it twice is how it ends up in a screenshot. */
export function resultText(body: unknown): string {
  if (body == null || body === "") return "";
  if (typeof body === "string") return body;
  if (resultSecret(body) !== null) {
    const { token: _hidden, ...rest } = body as Record<string, unknown>;
    body = rest;
  }
  try {
    return JSON.stringify(body, null, 2);
  } catch {
    return String(body);
  }
}

// --- Settings → Security --------------------------------------------------

/** Only an Owner of the Org may reset a member's passkeys. */
export function canResetPasskeys(s: { caller_role?: string | null } | null | undefined): boolean {
  return s?.caller_role === "owner";
}

/** What a passkey reset did, as one line. */
export function resetResultText(r: {
  subject: string;
  handle?: string | null;
  removed: number;
  windows_revoked: number;
}): string {
  const keys = `${r.removed} passkey${r.removed === 1 ? "" : "s"} removed`;
  const windows = `${r.windows_revoked} confirmation${r.windows_revoked === 1 ? "" : "s"} revoked`;
  return `Reset ${r.handle || r.subject}: ${keys}, ${windows}.`;
}

/** The members a reset can name: each person once (a person may hold a
 * binding on the org and on several projects), by handle, with whether they
 * are one of the admins holding no passkey (`withoutPasskey` lists
 * handles). `id` is what the reset's URL carries. */
export function resetCandidates(
  bindings: { id: string; handle: string; display_name?: string | null }[],
  withoutPasskey: string[],
): { id: string; handle: string; name: string; noPasskey: boolean }[] {
  const seen = new Map<string, { handle: string; name: string }>();
  for (const b of bindings) {
    if (!seen.has(b.id)) seen.set(b.id, { handle: b.handle, name: b.display_name || b.handle });
  }
  const missing = new Set(withoutPasskey);
  return [...seen.entries()]
    .sort(([, a], [, b]) => a.handle.localeCompare(b.handle))
    .map(([id, p]) => ({ id, handle: p.handle, name: p.name, noPasskey: missing.has(p.handle) }));
}
