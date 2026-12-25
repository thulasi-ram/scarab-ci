// Shared by every mock fixture file: the DTO aliases the fixtures typecheck
// against, the mock clock, mock Principal ids, and the JSON Response helper.

// Type-only imports — erased at compile time, so the install-before-App-loads
// ordering in index.tsx is unaffected. The fixtures typecheck against the
// generated OpenAPI types (the same contract the real server serves).
import type { CheckLane } from "../api/runs";
import type { components } from "../api/schema";

/** A run detail fixture. It has no tag and its steps carry no key: the route
 * that serves it adds them ([`withStepKeys`]). */
export type RunStatusDto = Omit<components["schemas"]["RunStatusResponse"], "steps" | "rerun_etag"> & {
  steps: (Omit<components["schemas"]["StepStatusDto"], "key"> & { check_lane?: string | null })[];
  check_lanes?: CheckLane[];
};
export type RunSummaryDto = components["schemas"]["RunSummaryDto"];
export type ArtifactDto = components["schemas"]["ArtifactDto"];
export type ServiceStatusDto = components["schemas"]["ServiceStatusDto"];
export type RulesDto = components["schemas"]["EnvironmentProtectionRulesDto"];
export type OverlayDto = components["schemas"]["EnvironmentProjectOverlayDto"];
export type EffectiveDto = components["schemas"]["EffectiveProtectionDto"];
/** An Environment as the fixtures hold it: the route that serves it adds who
 *  its approvers are ([`detailsOf`] in groups.ts). */
export type OrgEnvironmentDto = Omit<components["schemas"]["OrgEnvironmentDto"], "approver_details">;
export type ApproverDto = components["schemas"]["ApproverDto"];
export type MemberGroupDto = components["schemas"]["MemberGroupDto"];
export type ForgeGroupDto = components["schemas"]["ForgeGroupDto"];
export type GrantDto = components["schemas"]["EnvironmentProjectPrivilegeGrantDto"];
export type ProjectEnvironmentDto = components["schemas"]["ProjectEnvironmentDto"];
export type EnvironmentProjectDto = components["schemas"]["EnvironmentProjectDto"];
export type PluginManifestDto = components["schemas"]["PluginManifestDto"];
export type FetchedPluginManifestDto = components["schemas"]["FetchedPluginManifestDto"];
export type FetchedPluginUpgradeDto = components["schemas"]["FetchedPluginUpgradeDto"];
export type PluginInstallationDto = components["schemas"]["PluginInstallationDto"];
export type PluginConnectionDto = components["schemas"]["PluginConnectionDto"];
export type PluginSlotConnectionDto = components["schemas"]["PluginSlotConnectionDto"];
export type PluginLinkDto = components["schemas"]["PluginLinkDto"];
export type BrokerJournalEntryDto = components["schemas"]["BrokerJournalEntryDto"];
export type ScheduleDto = components["schemas"]["ScheduleDto"];
export type RefusedRunDto = components["schemas"]["RefusedRunDto"];
export type RunManifestDto = components["schemas"]["RunManifestDto"];

export const now = Date.now();
export const ago = (ms: number) => now - ms;
export const min = 60000;

/** A mock Principal id (`p_` + 32 hex), fixed per handle so screenshots and
 *  links stay stable. The server mints random ones. */
export function pid(handle: string): string {
  let h = 0x811c9dc5;
  let out = "";
  for (let round = 0; round < 4; round++) {
    for (const c of `${round}:${handle}`) h = Math.imul(h ^ c.charCodeAt(0), 0x01000193) >>> 0;
    out += h.toString(16).padStart(8, "0");
  }
  return `p_${out}`;
}

export function json(body: unknown, init?: ResponseInit) {
  return new Response(JSON.stringify(body), {
    status: 200,
    headers: { "content-type": "application/json" },
    ...init,
  });
}
