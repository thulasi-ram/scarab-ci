// What the GitHub Apps section of an org's Connections shows: the state
// tags of a registered App and the result of looking for its
// installations. No DOM, so vitest covers it.
import type { Chip } from "./libraries";

/** What a registered App's row reads. */
export interface GithubAppLike {
  app_id: number;
  webhook_confirmed: boolean;
  shadowed: boolean;
  connections: readonly string[];
}

/** The state tags of a registered App, most urgent first. */
export function githubAppChips(app: GithubAppLike): Chip[] {
  const out: Chip[] = [];
  if (app.shadowed) {
    out.push({
      label: "server's own App",
      tone: "danger",
      title:
        "This server runs this App itself, so its deliveries are verified with the server's webhook secret, not this registration's.",
    });
  }
  if (!app.webhook_confirmed) {
    out.push({
      label: "webhook not confirmed",
      tone: "danger",
      title:
        "GitHub did not confirm the webhook URL and secret. The old and the new secret both verify deliveries for a day; rotate the webhook secret again to have GitHub confirm one.",
    });
  }
  if (app.connections.length === 0) {
    out.push({
      label: "not installed",
      tone: "muted",
      title: "No connection mints with this App yet. Install it on the organization's account.",
    });
  }
  return out;
}

/** One installation GitHub listed, and what became of it. */
export interface InstallationResultLike {
  installation_id: number;
  account_login: string;
  account_id: number;
  outcome: string;
  connection: string;
  reason?: string | null;
}

/** The installations that wait for an admin to confirm them: each is on an
 *  account known to be the org's only by its login. */
export function needingConfirmation<T extends InstallationResultLike>(results: readonly T[]): T[] {
  return results.filter((r) => r.outcome === "needs_confirmation");
}

/** What the confirm button asks about: the account the admin is vouching for. */
export function confirmationLine(r: InstallationResultLike): string {
  return `Installation ${r.installation_id} is on the account ${r.account_login} (id ${r.account_id}), which is known to be this organization's only by its login. Check it is the right account before you register it.`;
}

/** One line per installation GitHub listed: what became of it. */
export function installationLines(results: readonly InstallationResultLike[]): string[] {
  return results.map((r) => {
    const who = `Installation ${r.installation_id} on ${r.account_login}`;
    switch (r.outcome) {
      case "registered":
        return `${who}: added as ${r.connection}.`;
      case "exists":
        return `${who}: already ${r.connection}.`;
      case "other_app":
        return `${who}: ${r.connection} mints with another App; move it from its page.`;
      case "needs_confirmation":
        return `${who}: not added until you confirm it.`;
      default:
        return `${who}: not added. ${r.reason ?? ""}`.trim();
    }
  });
}

/** A private key as pasted: a PEM block, or the problem with it. */
export function privateKeyProblem(pem: string): string | null {
  const t = pem.trim();
  if (t === "") return null;
  if (!/^-----BEGIN (RSA )?PRIVATE KEY-----/.test(t) || !/-----END (RSA )?PRIVATE KEY-----$/.test(t)) {
    return "Paste the whole .pem file GitHub downloaded, from BEGIN to END.";
  }
  return null;
}
