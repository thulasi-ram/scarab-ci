// Secrets left under Environment names that no longer exist: written before
// an Environment had to exist, or left when one was deleted before deleting
// refused. Runs never read them; an org admin deletes them.
import type { components } from "./api/schema";
import type { SecretScope } from "./api/secrets";

export type OrphanedSecrets = components["schemas"]["OrphanedSecretsDto"];

/** One left-over key: where it sits, and the scope `deleteSecret` takes. */
export type OrphanedRow = { key: string; where: string; scope: SecretScope };

/** One row per key, in the order the server lists them. */
export function orphanedRows(org: string, groups: OrphanedSecrets[]): OrphanedRow[] {
  return groups.flatMap((g) => {
    const where = g.project
      ? `${g.project}'s value for ${g.environment}`
      : `Org value for ${g.environment}`;
    const scope: SecretScope = g.project
      ? { org, repo: g.project, environment: g.environment }
      : { org, environment: g.environment };
    return g.keys.map((key) => ({ key, where, scope }));
  });
}
