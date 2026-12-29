// What a library asks the org for, as the review page and the library's own
// page show it, and what an install sends for the state of each row. Pure, so
// the no-DOM vitest tier covers it. The server checks everything again and
// its answer wins.
import { targetNames } from "./cloud-identities";
import { trustCovers, type FromRepository } from "./libraries";
import type { CloudIdentity, LibraryPermission, LibraryPermissions, TrustGrant } from "./api/client";

export const LIBRARIES_DOCS = "https://thulasi-ram.github.io/scarab-ci/usage/libraries/#permissions";

const GRANTS: readonly string[] = ["build_sandbox", "registry_credential", "forge_credentials"];

/** The grant an entry is, or `null` for a secret or a cloud identity. */
export function grantOf(e: Pick<LibraryPermission, "kind">): TrustGrant | null {
  return GRANTS.includes(e.kind) ? (e.kind as TrustGrant) : null;
}

/** What a row is headed by. A secret and a cloud identity show their name
 *  next to it, in mono. */
export function kindLabel(kind: LibraryPermission["kind"]): string {
  switch (kind) {
    case "secret":
      return "Secret";
    case "build_sandbox":
      return "Build sandbox";
    case "registry_credential":
      return "Registry credential";
    case "forge_credentials":
      return "Forge credentials";
    case "cloud_identity":
      return "Cloud identity";
  }
}

/** The entries but the cloud identities, which have a section of their own:
 *  new and changed ones first, else as the file lists them. */
export function plainRows(p: LibraryPermissions): LibraryPermission[] {
  const rows = p.entries.filter((e) => e.kind !== "cloud_identity");
  return [...rows.filter((e) => e.change), ...rows.filter((e) => !e.change)];
}

export function identityRows(p: LibraryPermissions): LibraryPermission[] {
  return p.entries.filter((e) => e.kind === "cloud_identity");
}

/** What the page holds of a review. */
export type Review = {
  /** The keys of the rows ticked. */
  accepted: ReadonlySet<string>;
  /** The optional grants the install gives, by key. */
  given: ReadonlySet<string>;
  /** The identity name each entry gets, by the entry's name; `""` for none. */
  chosen: Readonly<Record<string, string>>;
  /** The grants ticked in the group of the ones the source holds already. */
  carried: ReadonlySet<string>;
};

/** The review as the page opens: what the source holds is filled in. On a
 *  first install an optional grant is ticked; on an upgrade a new one is not. */
export function openReview(p: LibraryPermissions, upgrade: boolean): Review {
  const optional = p.entries.filter((e) => p.declared && grantOf(e) && e.optional && !e.held);
  return {
    accepted: new Set(),
    given: new Set(upgrade ? [] : optional.map((e) => e.key)),
    chosen: Object.fromEntries(identityRows(p).map((e) => [e.name ?? "", e.identity ?? ""])),
    carried: new Set(),
  };
}

/** Whether `e` is a grant the page offers to give or leave out. */
export function isOffered(p: LibraryPermissions, e: LibraryPermission): boolean {
  return p.declared && grantOf(e) !== null && e.optional && !e.held;
}

/** Whether the row has a box that must be ticked before an upgrade: it is new
 *  or changed, or a required grant the source does not hold (one an admin
 *  stopped), and the version would receive it with no other control asked. A
 *  list Scarab built gives nothing, so only its secrets have one; the
 *  grants its source holds are ticked in their own group. */
export function needsTick(p: LibraryPermissions, e: LibraryPermission, r: Review, upgrade: boolean): boolean {
  if (!upgrade) return false;
  if (grantOf(e)) return p.declared && !isOffered(p, e) && (!!e.change || !e.held);
  if (!e.change) return false;
  if (e.kind === "cloud_identity") {
    const now = r.chosen[e.name ?? ""] ?? "";
    // Kept from before. One chosen on this page was chosen for this version.
    return now !== "" && now === (e.identity ?? "");
  }
  return true;
}

/** The grants the source holds that need a tick of their own: all of them for
 *  a library with no list, and those the list does not ask for. */
export function carriedToTick<G extends string>(p: LibraryPermissions, carried: readonly G[]): G[] {
  if (!p.declared) return [...carried];
  return carried.filter((g) => !p.entries.some((e) => e.kind === g));
}

/** What the install sends for the review, or how many boxes are left. The
 *  secrets and grants that need no box are accepted by installing. */
export function installGives(
  p: LibraryPermissions,
  carried: readonly TrustGrant[],
  r: Review,
  upgrade: boolean,
):
  | {
      body: {
        carry_grants: TrustGrant[];
        allow: TrustGrant[];
        cloud_identities: Record<string, string | null>;
        shown_cloud_identities: Record<string, string>;
        accept: string[];
      };
      left?: undefined;
    }
  | { body?: undefined; left: number } {
  const left =
    p.entries.filter((e) => needsTick(p, e, r, upgrade) && !r.accepted.has(e.key)).length +
    carriedToTick(p, carried).filter((g) => !r.carried.has(g)).length;
  if (left > 0) return { left };
  const allow = p.declared
    ? p.entries.filter((e) => grantOf(e) && !e.held && (!e.optional || r.given.has(e.key))).map((e) => grantOf(e)!)
    : [];
  return {
    body: {
      carry_grants: [...carried],
      allow,
      cloud_identities: p.declared
        ? Object.fromEntries(identityRows(p).map((e) => [e.name ?? "", r.chosen[e.name ?? ""]?.trim() || null]))
        : {},
      // What the page showed: the server refuses the install when it moved.
      shown_cloud_identities: p.declared
        ? Object.fromEntries(identityRows(p).flatMap((e) => (e.identity ? [[e.name ?? "", e.identity]] : [])))
        : {},
      accept: p.entries.filter((e) => e.change).map((e) => e.key),
    },
  };
}

/** What the row says when its entry has no identity. */
export function noIdentityNote(e: LibraryPermission): string {
  return e.optional
    ? "The library works without it: its Steps run with no cloud identity."
    : "Runs that use this library are refused until you choose one.";
}

const list = (names: string[]) => names.join(", ");

/** The org's identity names, each once, with where it is defined:
 *  "acme", "Projects web, api", "Environment prod". */
export function identityNames(identities: readonly CloudIdentity[]): { name: string; where: string }[] {
  const names = [...new Set(identities.map((i) => i.name))].sort();
  return names.map((name) => {
    const at = identities.filter((i) => i.name === name);
    const projects = [...new Set(at.flatMap((i) => (i.project ? [i.project] : [])))].sort();
    const environments = [
      ...new Set(at.flatMap((i) => (!i.project && i.environment ? [i.environment] : []))),
    ].sort();
    const where = [];
    if (at.some((i) => !i.project && !i.environment)) where.push("the org");
    if (environments.length) where.push(`${environments.length === 1 ? "Environment" : "Environments"} ${list(environments)}`);
    if (projects.length) where.push(`${projects.length === 1 ? "Project" : "Projects"} ${list(projects)}`);
    return { name, where: where.join(" and ") };
  });
}

/** The targets the identities named `name` have, sorted, each with the
 *  Environments of the scopes that have it: "data, web (Environment
 *  staging)". `null` when none has any. */
export function identityTargets(name: string, identities: readonly CloudIdentity[]): string | null {
  const scopes = identities
    .filter((i) => i.name === name && targetNames(i).length > 0)
    .map((i) => {
      const at = [
        ...(i.project ? [`Project ${i.project}`] : []),
        ...(i.environment ? [`Environment ${i.environment}`] : []),
      ];
      return `${targetNames(i).join(", ")}${at.length > 0 ? ` (${at.join(", ")})` : ""}`;
    });
  return scopes.length > 0 ? [...new Set(scopes)].sort().join("; ") : null;
}

/** Where the identity `name` is usable before approval: "Environment
 *  production (Project infra)", or `null` when it is nowhere. */
export function usableBeforeApprovalIn(name: string, identities: readonly CloudIdentity[]): string | null {
  const scopes = identities
    .filter((i) => i.name === name && i.usable_before_approval)
    .map((i) => `Environment ${i.environment}${i.project ? ` (Project ${i.project})` : ""}`);
  return scopes.length > 0 ? scopes.sort().join(", ") : null;
}

/** Whether a library `p`'s one invokes has a cloud identity. */
export const innerHasIdentity = (p: LibraryPermissions | null | undefined): boolean =>
  !!p?.inner.some((l) => l.entries.some((e) => e.kind === "cloud_identity" && !!e.identity));

/** Who can use the identity `name` when it is chosen for `library`:
 *  - `undefined`: no scope defines it.
 *  - `other`: every scope limits it to another library, so a Run is refused;
 *    `some_other`: some scopes do.
 *  - `only`: every scope limits it to this library.
 *  - else who else can, which choosing it does not change: "Any Pipeline in
 *    Projects api, web". */
export function identityUse(
  name: string,
  identities: readonly CloudIdentity[],
  library: FromRepository,
): "undefined" | "other" | "some_other" | "only" | { others: string } {
  const named = identities.filter((i) => i.name === name);
  if (named.length === 0) return "undefined";
  const other = named.filter((i) => i.only_library && !trustCovers(i.only_library, library));
  if (other.length > 0) return other.length === named.length ? "other" : "some_other";
  const open = named.filter((i) => !i.only_library);
  if (open.length === 0) return "only";
  return { others: `Any Pipeline in ${identityNames(open)[0]!.where}` };
}
