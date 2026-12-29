// What a Step was launched with, by name: the lines of the Step's pane and the
// event log's entry. The server records names only, never a value. Pure, so
// the no-DOM vitest tier covers it.

/** What one Attempt was given, structurally (`StepCredentialsDto`, and the
 *  event log's `StepCredentials` entry). */
export type GivenCredentials = {
  secrets?: string[];
  cloud_identities?: { name: string; id: string; target?: string | null; usable_before_approval?: boolean }[];
  forge_token?: { repository: string; access: string; minted: boolean } | null;
  /** The entry holds `{ source }`, the API the source alone. */
  registry_credential?: string | { source: string } | null;
};

/** Where a registry credential is from. An open set: a value this UI does not
 *  know is shown as it is. */
const REGISTRY_SOURCE: Record<string, string> = {
  secret: "from the REGISTRY_AUTH secret",
  forge: "for the forge's registry",
  placement_profile: "from the operator's placement profile",
};

/** One line per kind of credential. `id` is a cloud identity's, which the
 *  cloud's own log shows. */
export function givenLines(c: GivenCredentials): { text: string; id?: string }[] {
  const lines: { text: string; id?: string }[] = [];
  const secrets = c.secrets ?? [];
  if (secrets.length > 0) lines.push({ text: `${secrets.length === 1 ? "secret" : "secrets"} ${secrets.join(", ")}` });
  for (const i of c.cloud_identities ?? []) {
    const target = i.target ? `, target ${i.target}` : "";
    const early = i.usable_before_approval ? ", usable before approval" : "";
    lines.push({ text: `cloud identity ${i.name}${target}${early}`, id: i.id });
  }
  if (c.forge_token) {
    const own = c.forge_token.minted ? "" : ", the connection's own";
    lines.push({ text: `forge token: ${c.forge_token.access} on ${c.forge_token.repository}${own}` });
  }
  const registry = c.registry_credential;
  if (registry) {
    const source = typeof registry === "string" ? registry : registry.source;
    lines.push({ text: `registry credential ${REGISTRY_SOURCE[source] ?? source}` });
  }
  return lines;
}

/** The same on one line. */
export const givenSummary = (c: GivenCredentials): string =>
  givenLines(c)
    .map((l) => l.text)
    .join("; ");
