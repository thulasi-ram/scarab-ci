// Environments: a repository's overlays and the org-level Environments
// deploys land in.
import type { components } from "./schema";
import { isDeleteBlockers, type EnvironmentWrite } from "../org-environments";
import { api, csvFile, errorText, RefusedError, send, setUnauthenticated, type CsvFile } from "./http";

// --- A repository's Environments. Since the migration an
// Environment is org-level; a repository sees the ones its Project may deploy
// into (or holds an overlay or grant in), each with the org's BASELINE, the
// Project's own tighten-only OVERLAY, and the EFFECTIVE rules admission
// enforces — merged by the server, never here. The old per-repo
// `PUT/DELETE …/environments/{name}` answer 410. ---

/** One Environment as this Project sees it. */
export type ProjectEnvironment = components["schemas"]["ProjectEnvironmentDto"];
/** One rules layer (a baseline or an overlay's rules). */
export type EnvironmentRules = components["schemas"]["EnvironmentProtectionRulesDto"];
/** The merged rules admission enforces. */
export type EffectiveRules = components["schemas"]["EffectiveProtectionDto"];
/** A Project's overlay as stored. */
export type EnvironmentOverlay = components["schemas"]["EnvironmentProjectOverlayDto"];
/** The overlay PUT body. */
export type PutOverlayRequest = components["schemas"]["PutEnvironmentProjectOverlayRequest"];

/** The Environments this repository's Project sees (`GET …/environments`). */
export async function listEnvironments(org: string, repo: string): Promise<ProjectEnvironment[]> {
  // Plain fetch: the spec declares this route's response but not its path
  // parameters, so the typed client cannot address it.
  const res = await fetch(
    `/v1/repos/${encodeURIComponent(org)}/${encodeURIComponent(repo)}/environments`,
  );
  if (res.status === 401) setUnauthenticated(true);
  if (!res.ok) throw new Error(`failed to list environments (${res.status})`);
  return (await res.json()) as ProjectEnvironment[];
}

const envPath = (org: string, env: string) =>
  `/v1/orgs/${encodeURIComponent(org)}/environments/${encodeURIComponent(env)}`;
const projectPath = (org: string, env: string, project: string) =>
  `${envPath(org, env)}/projects/${encodeURIComponent(project)}`;

/** A record with the `ETag` it was read or written with (`null` when the
 *  server sent none). A form sends the tag back as `If-Match`, so a Save
 *  from a form read before another admin's change is refused (412) instead
 *  of undoing it. */
export type Tagged<T> = T & { etag: string | null };

/** The `ETag` an answer carries, in its strong form. A proxy that compresses
 *  the answer marks the tag weak (`W/"…"`), and the server matches `If-Match`
 *  strongly; the tag is a hash of the record, so the strong form names the
 *  same record. */
function answeredTag(res: Response): string | null {
  return res.headers.get("etag")?.replace(/^W\//, "") ?? null;
}

/** The precondition headers for a write of a record read with `etag`:
 *  `If-Match: <etag>`, or `If-None-Match: *` when there was no record to
 *  read (`null`), so a write never replaces one made since. `undefined`:
 *  there was a record and no tag came with it, so none (the server then
 *  writes as it did before tags). */
export function preconditionHeaders(etag: string | null | undefined): Record<string, string> {
  if (etag === undefined) return {};
  return etag === null ? { "If-None-Match": "*" } : { "If-Match": etag };
}

/** Tighten an Environment for one Project — create or replace its overlay
 *  (Administer on the Project or Org). `etag` is the overlay's as listed
 *  (`listedOverlayTag`): its `overlay_etag`, `null` when the Project had
 *  none, `undefined` for one listed without a tag. Through `send`: the
 *  server's 400 (an approver who is not a Scarab user), 409 (not eligible)
 *  and 412 (changed since it was read) are the answer to "why will this not
 *  save", shown verbatim. */
export async function putEnvironmentOverlay(
  org: string,
  env: string,
  project: string,
  body: PutOverlayRequest,
  etag: string | null | undefined,
): Promise<Tagged<EnvironmentOverlay>> {
  const res = await send(`${projectPath(org, env, project)}/overlay`, "PUT", body, preconditionHeaders(etag));
  return { ...((await res.json()) as EnvironmentOverlay), etag: answeredTag(res) };
}

/** Remove a Project's overlay: its deploys fall back to the baseline. With
 *  the overlay's listed `etag`, only the overlay the page showed: one
 *  another admin changed since is refused (412), not removed unseen. */
export async function deleteEnvironmentOverlay(
  org: string,
  env: string,
  project: string,
  etag?: string | null,
): Promise<void> {
  await send(`${projectPath(org, env, project)}/overlay`, "DELETE", undefined, etag ? { "If-Match": etag } : {});
}

// --- Org-level Environments — the place deploys land in: its
// description (the whole-Environment PUT), and — each with its own write, so
// that PUT can never reset them — its baseline protection, its eligibility,
// and each Project's privilege grant. Org admins only. ---

/** An org-level Environment. */
export type OrgEnvironment = components["schemas"]["OrgEnvironmentDto"];
/** The PUT body: the whole Environment, replaced. */
export type PutOrgEnvironmentRequest = components["schemas"]["PutOrgEnvironmentRequest"];

/** The caller may not read this org's Environments (403): reading needs Read
 *  on the Org. */
export class OrgEnvironmentsForbiddenError extends Error {
  constructor(readonly org: string) {
    super(`no read access to ${org}'s environments`);
    this.name = "OrgEnvironmentsForbiddenError";
  }
}

/**
 * The org's Environments, by name (`GET /v1/orgs/{org}/environments`).
 *
 * `null` when the server has no org-Environment store (a 404, answered once
 * the caller is authorized) — "this server has no org Environments", not
 * "none registered".
 */
export async function listOrgEnvironments(org: string): Promise<OrgEnvironment[] | null> {
  const { data, error, response } = await api.GET("/v1/orgs/{org}/environments", {
    params: { path: { org } },
  });
  if (response.status === 404) return null;
  if (response.status === 403) throw new OrgEnvironmentsForbiddenError(org);
  if (error || !data) {
    throw new Error(errorText(error) || "failed to load the org's environments");
  }
  return data;
}

/**
 * One Environment (`GET /v1/orgs/{org}/environments/{env}`). `null` when the
 * org has no Environment of that name, or the server has no org-Environment
 * store (both are a 404).
 */
export async function getOrgEnvironment(org: string, env: string): Promise<Tagged<OrgEnvironment> | null> {
  const { data, error, response } = await api.GET("/v1/orgs/{org}/environments/{env}", {
    params: { path: { org, env } },
  });
  if (response.status === 404) return null;
  if (response.status === 403) throw new OrgEnvironmentsForbiddenError(org);
  if (error || !data) {
    throw new Error(errorText(error) || `failed to load ${env} (${response.status})`);
  }
  return { ...data, etag: answeredTag(response) };
}

/**
 * Create or replace an Environment (`PUT /v1/orgs/{org}/environments/{env}`),
 * org admins only. A full replace: send every field. The server's 400 is
 * passed through verbatim — it is the answer to "why will this not save".
 */
export async function putOrgEnvironment(
  org: string,
  env: string,
  body: PutOrgEnvironmentRequest,
  etag?: string | null,
): Promise<Tagged<OrgEnvironment>> {
  const { data, error, response } = await api.PUT("/v1/orgs/{org}/environments/{env}", {
    params: { path: { org, env } },
    body,
    // A replace from a form sends the tag it was read with; a create sends
    // none (`undefined`).
    headers: etag ? { "If-Match": etag } : {},
  });
  if (error || !data) {
    throw new Error(errorText(error) || `could not save ${env} (${response.status})`);
  }
  return { ...data, etag: answeredTag(response) };
}

/** That the Helm chart owns an Environment or a Policy. */
export type ManagedByChart = components["schemas"]["ManagedByChartDto"];
/** An approver the chart names whom nobody can approve as now. */
export type WaitingApprover = components["schemas"]["WaitingApproverDto"];

/** Say that `person` (an id) is who the Helm chart means by the approver
 *  `name`. Org admins, with a passkey. */
export async function confirmApprover(org: string, env: string, name: string, person: string): Promise<void> {
  await send(`${envPath(org, env)}/approvers/confirm`, "POST", { name, person });
}

/** Delete an Environment (`DELETE /v1/orgs/{org}/environments/{env}`), org
 *  admins only. */
/** What a plain delete answers (409) while projects hold overlays, grants or
 *  secrets in the Environment. */
export type EnvironmentDeleteBlockers = components["schemas"]["EnvironmentDeleteBlockersDto"];

/** Delete an org Environment. `null` once deleted; the blockers when a plain
 *  delete was refused because projects hold overlays, grants or secrets in
 *  it. `cascade` deletes those with it. Any other refusal throws. */
export async function deleteOrgEnvironment(
  org: string,
  env: string,
  cascade = false,
): Promise<EnvironmentDeleteBlockers | null> {
  const { error, response } = await api.DELETE("/v1/orgs/{org}/environments/{env}", {
    params: { path: { org, env }, query: cascade ? { cascade: true } : {} },
  });
  if (!error) return null;
  if (response.status === 409 && isDeleteBlockers(error)) return error;
  throw new Error(errorText(error) || `could not delete ${env} (${response.status})`);
}

/** A duplicate's answer: the new Environment, what was copied, and what was
 *  not (the checklist). */
export type DuplicateEnvironmentResult = components["schemas"]["DuplicateOrgEnvironmentResponse"];
export type DuplicateEnvironmentRequest = components["schemas"]["DuplicateOrgEnvironmentRequest"];

/** Copy an Environment under a new name (`POST …/environments/{env}/duplicate`),
 *  org admins only, after a step-up. The old one is not changed. */
export async function duplicateOrgEnvironment(
  org: string,
  env: string,
  body: DuplicateEnvironmentRequest,
): Promise<DuplicateEnvironmentResult> {
  const res = await send(`${envPath(org, env)}/duplicate`, "POST", body);
  return (await res.json()) as DuplicateEnvironmentResult;
}

/** The baseline PUT body. */
export type PutProtectionRequest = components["schemas"]["PutEnvironmentProtectionRequest"];
/** Which Projects may deploy into an Environment. */
export type EnvironmentEligibility = components["schemas"]["EnvironmentEligibilityDto"];
/** A Project's standing in one Environment: eligible, overlay, grant. */
export type EnvironmentProject = components["schemas"]["EnvironmentProjectDto"];
/** A Project's privileges in one Environment. */
export type PrivilegeGrant = components["schemas"]["EnvironmentProjectPrivilegeGrantDto"];
export type PutPrivilegeGrantRequest =
  components["schemas"]["PutEnvironmentProjectPrivilegeGrantRequest"];

/** Replace an Environment's baseline, if it is still the one read with
 *  `etag`. Returns the Environment as stored. */
export async function putEnvironmentProtection(
  org: string,
  env: string,
  body: PutProtectionRequest,
  etag: string | null,
): Promise<Tagged<OrgEnvironment>> {
  const res = await send(`${envPath(org, env)}/protection`, "PUT", body, etag ? { "If-Match": etag } : {});
  return { ...((await res.json()) as OrgEnvironment), etag: answeredTag(res) };
}

/** Replace an Environment's eligibility, if it is still the one read with
 *  `etag`. */
export async function putEnvironmentEligibility(
  org: string,
  env: string,
  body: EnvironmentEligibility,
  etag: string | null,
): Promise<Tagged<EnvironmentEligibility>> {
  const res = await send(`${envPath(org, env)}/eligibility`, "PUT", body, etag ? { "If-Match": etag } : {});
  return { ...((await res.json()) as EnvironmentEligibility), etag: answeredTag(res) };
}

/** Send one write of the manage page's Save with `If-Match: etag`, and
 *  answer the Environment's tag after it: the next write's precondition. */
export async function sendEnvironmentWrite(
  org: string,
  env: string,
  write: EnvironmentWrite,
  etag: string | null,
): Promise<string | null> {
  const stored =
    write.part === "details"
      ? await putOrgEnvironment(org, env, write.body, etag)
      : write.part === "baseline"
        ? await putEnvironmentProtection(org, env, write.body, etag)
        : await putEnvironmentEligibility(org, env, write.body, etag);
  return stored.etag;
}

/** Every Project holding an overlay or grant in an Environment. */
export async function listEnvironmentProjects(
  org: string,
  env: string,
): Promise<EnvironmentProject[]> {
  const { data, error, response } = await api.GET("/v1/orgs/{org}/environments/{env}/projects", {
    params: { path: { org, env } },
  });
  if (error || !data) {
    throw new Error(errorText(error) || `failed to list ${env}'s projects (${response.status})`);
  }
  return data;
}

/** Grant a Project privileges in an Environment, replacing its grant.
 *  `etag` is the tag of the grant the form was loaded with (its listed
 *  `privilege_grant_etag`), `null` when the form saw no grant (create only),
 *  `undefined` for one listed without a tag. A grant another admin changed
 *  since is refused (412), not replaced. */
export async function putPrivilegeGrant(
  org: string,
  env: string,
  project: string,
  body: PutPrivilegeGrantRequest,
  etag: string | null | undefined,
): Promise<Tagged<PrivilegeGrant>> {
  const res = await send(`${projectPath(org, env, project)}/privilege-grant`, "PUT", body, preconditionHeaders(etag));
  return { ...((await res.json()) as PrivilegeGrant), etag: answeredTag(res) };
}

/** Withdraw a Project's privilege grant. */
export async function deletePrivilegeGrant(org: string, env: string, project: string): Promise<void> {
  await send(`${projectPath(org, env, project)}/privilege-grant`, "DELETE");
}

// --- An Environment's maintainers: people who change its protection rules
// without being an org admin. Org admins read and change the list. ---

/** A person who maintains an Environment, who added them and when. */
export type EnvironmentMaintainer = components["schemas"]["EnvironmentMaintainerDto"];

/** An Environment's maintainers, longest first. */
export async function listEnvironmentMaintainers(org: string, env: string): Promise<EnvironmentMaintainer[]> {
  const res = await send(`${envPath(org, env)}/maintainers`, "GET");
  return (await res.json()) as EnvironmentMaintainer[];
}

/** Make `person` (a handle) a maintainer. Asks for a passkey. The server's
 *  409 (no role on the org) is shown verbatim. */
export async function addEnvironmentMaintainer(org: string, env: string, person: string): Promise<void> {
  await send(`${envPath(org, env)}/maintainers`, "POST", { person });
}

/** Take a maintainer (by id) off the list. */
export async function removeEnvironmentMaintainer(org: string, env: string, id: string): Promise<void> {
  await send(`${envPath(org, env)}/maintainers/${encodeURIComponent(id)}`, "DELETE");
}

// --- What an Environment's approvers can name besides people: the org's
// member groups, and teams on its forge. Whoever may read the org reads them;
// its admins change the groups and add the teams. Adding a person to a group
// asks for a passkey, which `send` handles. ---

/** A group, its members and where it is an approver. */
export type MemberGroup = components["schemas"]["MemberGroupDto"];

const groupsPath = (org: string, id?: string) =>
  `/v1/orgs/${encodeURIComponent(org)}/groups${id === undefined ? "" : `/${encodeURIComponent(id)}`}`;

/** The org's groups, by name. `null`: this server keeps none. */
export async function listGroups(org: string): Promise<MemberGroup[] | null> {
  const res = await fetch(groupsPath(org));
  if (res.status === 404) return null;
  if (res.status === 401) setUnauthenticated(true);
  if (!res.ok) throw new Error((await res.text()).trim() || `could not list groups (${res.status})`);
  return (await res.json()) as MemberGroup[];
}

/** Create an empty group. */
export async function createGroup(org: string, name: string): Promise<MemberGroup> {
  return (await (await send(groupsPath(org), "POST", { name })).json()) as MemberGroup;
}

/** Rename a group. An Environment names it by id, so nothing else changes. */
export async function renameGroup(org: string, id: string, name: string): Promise<void> {
  await send(groupsPath(org, id), "PUT", { name });
}

/** Delete a group. Refused while an Environment's approvers name it. */
export async function deleteGroup(org: string, id: string): Promise<void> {
  await send(groupsPath(org, id), "DELETE");
}

/** Add people by handle, all or none. */
export async function addGroupMembers(org: string, id: string, members: string[]): Promise<void> {
  await send(`${groupsPath(org, id)}/members`, "POST", { members });
}

/** Take a person out, by id. */
export async function removeGroupMember(org: string, id: string, principal: string): Promise<void> {
  await send(`${groupsPath(org, id)}/members/${encodeURIComponent(principal)}`, "DELETE");
}

/** A forge team approvers may name, with who was in it when last read. */
export type ForgeGroup = components["schemas"]["ForgeGroupDto"];

/** A team on the org's forge. `group` is set once approvers may name it. */
export type ForgeTeam = components["schemas"]["ForgeTeamDto"];

const forgeGroupsPath = (org: string) => `/v1/orgs/${encodeURIComponent(org)}/forge-groups`;

/** The forge teams approvers may name, by name. `null`: this server
 *  keeps no groups. The forge is not asked. */
export async function listForgeGroups(org: string): Promise<ForgeGroup[] | null> {
  const res = await fetch(forgeGroupsPath(org));
  if (res.status === 404) return null;
  if (res.status === 401) setUnauthenticated(true);
  if (!res.ok) throw new Error((await res.text()).trim() || `could not list forge teams (${res.status})`);
  return (await res.json()) as ForgeGroup[];
}

/** Every team of the org's forge account, asked of the forge now. Org admins
 *  only: `null` for anyone else, and on a server that keeps no groups. The
 *  error says why the forge's teams cannot be named. */
export async function listForgeTeams(org: string): Promise<ForgeTeam[] | null> {
  const res = await fetch(`/v1/orgs/${encodeURIComponent(org)}/forge-teams`);
  if (res.status === 403 || res.status === 404) return null;
  if (res.status === 401) setUnauthenticated(true);
  if (!res.ok) throw new Error((await res.text()).trim() || `could not list forge teams (${res.status})`);
  return (await res.json()) as ForgeTeam[];
}

/** Let approvers name a forge team. It gives nobody a right by itself. */
export async function addForgeGroup(org: string, team: ForgeTeam): Promise<ForgeGroup> {
  const body = { connection: team.connection, team_id: team.team_id };
  return (await (await send(forgeGroupsPath(org), "POST", body)).json()) as ForgeGroup;
}

// --- What the repositories of an org set differently from it
// (`GET /v1/orgs/{org}/repository-differences`). ---

export type RepositoryDifferences = components["schemas"]["RepositoryDifferencesDto"];
export type Difference = components["schemas"]["DifferenceDto"];

/** Which rows: the enabled repositories' unless `left`. */
export interface DifferencesAsk {
  verdict?: string;
  kind?: string;
  repository?: string;
  left?: boolean;
  cursor?: string;
  /** 0 asks for the counts alone. */
  limit?: number;
}

/** A page of the differences, the weakest first. A refusal keeps its status
 *  (`isForbidden`). */
export async function repositoryDifferences(org: string, ask: DifferencesAsk = {}): Promise<RepositoryDifferences> {
  const { left, ...query } = ask;
  const { data, error, response } = await api.GET("/v1/orgs/{org}/repository-differences", {
    params: { path: { org }, query: left ? { ...query, state: "left" } : query },
  });
  if (error !== undefined || !data) {
    throw new RefusedError(errorText(error) || `the server answered ${response.status}`, response.status);
  }
  return data;
}

/** Every difference of `org`, as the CSV file the server names. */
export const repositoryDifferencesCsv = (org: string): Promise<CsvFile> =>
  csvFile(
    `/v1/orgs/${encodeURIComponent(org)}/repository-differences?format=csv`,
    "end_of_differences",
    "scarab-differences.csv",
  );
