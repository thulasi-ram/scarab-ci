// What the service account pages say, as pure functions: the name rule, the
// operations a token of one can have, and the facts a row shows.
import { TOKEN_OPERATION_CHOICES, tokenState, type TokenLike } from "./api-tokens";

/** The operations a service account's token can be limited to. The server
 *  refuses every other one. */
const SERVICE_ACCOUNT_OPERATIONS: readonly string[] = [
  "run.read",
  "step.logs.read",
  "step.workspace.read",
  "run.artifacts.read",
  "repo.read",
  "account.read",
];

export const SERVICE_ACCOUNT_OPERATION_CHOICES = TOKEN_OPERATION_CHOICES.filter((c) =>
  SERVICE_ACCOUNT_OPERATIONS.includes(c.op),
).map((c) => (c.op === "account.read" ? { op: c.op, what: "read its own name, as the CLI does" } : c));

/** What the form for a new one and the page of one say about who reads what
 *  it reads. */
export const WHO_READS =
  "Everybody who can ask the agent something can read what the service account can read, Step logs included, also without a role in Scarab.";

/** Why this name cannot be taken, or `null` if it can (or is still empty). */
export function serviceAccountNameError(name: string): string | null {
  if (name === "" || /^[a-z0-9]([a-z0-9-]{0,62}[a-z0-9])?$/.test(name)) return null;
  return "1 to 64 lowercase letters, digits and -, with a letter or a digit first and last.";
}

type RoleLike = { project?: string | null };

/** What its roles reach: "all of acme", or the repositories by name. */
export function rolesLabel(org: string, roles: readonly RoleLike[]): string | null {
  if (roles.length === 0) return null;
  if (roles.some((r) => r.project == null)) return `all of ${org}`;
  return roles.map((r) => r.project).join(", ");
}

/** How many of its tokens still work. */
export const liveTokens = (tokens: readonly TokenLike[], now: number) =>
  tokens.filter((t) => tokenState(t, now) === "live").length;
