// Environments in the mock: the org Environments, their project overlays and
// privilege grants, and the merge that resolves them.
import type { components } from "../api/schema";
import { detailsOf, personOf } from "./people/groups";
import {
  type EffectiveDto,
  type EnvironmentProjectDto,
  type GrantDto,
  type OrgEnvironmentDto,
  type OverlayDto,
  type ProjectEnvironmentDto,
  type RulesDto,
  ago,
  json,
  min,
} from "./base";

// ── environments / secrets ───────────────────────────────────────────────────
// A repository's Environments are org Environments: see `orgEnvironments`,
// `overlays` and `projectEnvironments` below.

// Who maintains each Environment; adding and removing last for the page load.
type Maintainer = components["schemas"]["EnvironmentMaintainerDto"];
const maintainers: Record<string, Maintainer[]> = {
  production: [{ person: personOf("j.lee"), granted_by: "a.kim", granted_at: ago(9 * 24 * 60 * min) }],
};

/** `…/environments/{env}/maintainers` and one of them. */
export function maintainersRoute(env: string, id: string | undefined, method: string, body: string): Response {
  const rows = maintainers[env] ?? [];
  if (method === "POST") {
    const { person } = JSON.parse(body || "{}") as { person?: string };
    const added = { person: personOf(person ?? ""), granted_by: "a.kim", granted_at: Date.now() };
    maintainers[env] = [...rows.filter((m) => m.person.id !== added.person.id), added];
    return json(added);
  }
  if (method === "DELETE") {
    maintainers[env] = rows.filter((m) => m.person.id !== id);
    return new Response(null, { status: 204 });
  }
  return json(rows);
}

// ── Org-level Environments — Settings › Environments. production
// has a baseline and a display name; qa still has the permissive one and shows
// its name. Writes echo back and persist nothing, except a duplicate, which is
// kept for the page load.
export const orgEnvironments: OrgEnvironmentDto[] = [
  {
    id: "enprodaaaaaaaaaaaaaaaaaaaa",
    org: "acme",
    name: "production",
    display_name: "Production",
    description: "customer-facing, eu-west-1 + us-east-1",
    protection: {
      approvers: ["ops-lead"],
      allowed_refs: ["refs/heads/main"],
      wait_timer_s: 0,
      require_reason: false,
      // The gate it adds to a pipeline that wrote none fails after a day.
      approval_gate: {
        missing_gate_mode: "add",
        added_gate_expiry_s: 86400,
        max_approval_age_s: 86400,
        replace_waiting_runs: "allow",
        self_approval: "allow",
        unknown_starter: "two_approvals",
      },
    },
    eligibility: { all_projects: true, projects: [] },
    created_at: ago(40 * 24 * 60 * min),
    updated_at: ago(3 * 24 * 60 * min),
    updated_by: "a.kim",
  },
  {
    id: "enqaaaaaaaaaaaaaaaaaaaaaaa",
    org: "acme",
    name: "qa",
    display_name: null,
    description: "",
    // Still the permissive baseline the migration gave it — the report flags it.
    protection: {
      approvers: [],
      allowed_refs: [],
      wait_timer_s: 0,
      require_reason: false,
    },
    eligibility: { all_projects: false, projects: ["scarab", "web-*"] },
    created_at: ago(2 * 60 * min),
    updated_at: ago(2 * 60 * min),
    updated_by: "j.lee",
  },
  {
    // A wait timer saved before the timer needed approvers: it does nothing,
    // and its pages say so.
    id: "enstagingaaaaaaaaaaaaaaaaa",
    org: "acme",
    name: "staging",
    display_name: "Staging",
    description: "pre-release checks, eu-west-1",
    protection: {
      approvers: [],
      allowed_refs: [],
      wait_timer_s: 600,
      require_reason: false,
    },
    eligibility: { all_projects: false, projects: ["web-*"] },
    created_at: ago(20 * 24 * 60 * min),
    updated_at: ago(20 * 24 * 60 * min),
    updated_by: "j.lee",
  },
  {
    // The Helm chart owns it: read-only, with one approver of each kind who
    // was not found, and the person among them has signed in since.
    id: "ensandboxaaaaaaaaaaaaaaaa",
    org: "acme",
    name: "sandbox",
    display_name: "Sandbox",
    description: "customer trials, set by the platform team",
    protection: {
      approvers: ["ops-lead", "~person:t.nguyen", "~group:trial-approvers", "~forge_group:acme/sre"],
      allowed_refs: ["refs/heads/main"],
      wait_timer_s: 0,
      require_reason: true,
    },
    eligibility: { all_projects: false, projects: ["trials-*"] },
    managed_by_chart: {
      changed_at: ago(6 * 60 * min),
      waiting: [
        { kind: "person", name: "t.nguyen", why: "not_found", person: personOf("t.nguyen") },
        { kind: "group", name: "trial-approvers", why: "not_found" },
        { kind: "forge_group", name: "acme/sre", why: "not_found" },
      ],
    },
    created_at: ago(9 * 24 * 60 * min),
    updated_at: ago(6 * 60 * min),
    updated_by: "server:chart",
  },
];

/** `?environments=none`: an org with no Environments yet. `own-run`: in
 *  production, whoever started a Run does not approve it. */
export function setEnvironmentsScene(scene: string | null) {
  if (scene === "none") orgEnvironments.length = 0;
  const gate = production()?.protection.approval_gate;
  if (scene === "own-run" && gate) gate.self_approval = "refuse";
}

const production = () => orgEnvironments.find((e) => e.name === "production");

/** What a waiting approval gate of a Run a.kim, the viewer, started in
 *  production says of who may approve it. */
export const ownRunInProduction = () =>
  production()?.protection.approval_gate?.self_approval === "refuse"
    ? { asked_by: ["a.kim"], you_asked: true, starter_unknown: false, two_people_needed: false, nobody_left: false }
    : undefined;

/** `POST …/environments/{env}/approvers/confirm`: the person counts from now;
 *  `false` when the chart does not wait for them. */
export function confirmApprover(env: OrgEnvironmentDto, name: string): boolean {
  const waiting = env.managed_by_chart?.waiting ?? [];
  const found = waiting.find((w) => w.name === name)?.person;
  if (!found) return false;
  env.managed_by_chart!.waiting = waiting.filter((w) => w.name !== name);
  env.protection.approvers = env.protection.approvers.map((a) => (a === `~person:${name}` ? found.handle : a));
  return true;
}

// Per-project overlays and grants, keyed environment →
// project. scarab tightens production (an extra approver, a reason, a wait);
// it holds a grant for one privileged image there. It also keeps an overlay
// on staging, which is no longer eligible for it (staging admits web-* only),
// so its Environments tab shows all three cases beside qa, where no rule
// protects a deploy.
export const overlays: Record<string, Record<string, OverlayDto>> = {
  production: {
    scarab: {
      approvers: ["j.lee"],
      allowed_refs: [],
      wait_timer_s: 300,
      require_reason: true,
    },
  },
  staging: {
    scarab: {
      approvers: [],
      allowed_refs: ["refs/heads/release/*"],
      wait_timer_s: 0,
      require_reason: false,
    },
  },
};
export const grants: Record<string, Record<string, GrantDto>> = {
  production: {
    scarab: {
      privileged_images: [
        {
          image_digest: "sha256:4b1c0f9e2d7a8c3e5f6a1b2c3d4e5f60718293a4b5c6d7e8f9a0b1c2d3e4f5a6",
          privileged: true,
          capabilities: [],
        },
      ],
      permit_k8s_overlay: false,
    },
  },
};

/** A copy of the server's merge, so the fixtures' `effective` blocks are
 *  what the server would answer: approvers union, ref layers ANDed, the
 *  stricter wait, reason if either sets it. `mock.test.ts` checks it against
 *  the merge cases the server's own test reads
 *  (crates/scarab-server/tests/fixtures/effective_protection_cases.json). */
export function effectiveOf(
  b: RulesDto,
  overlay: OverlayDto | undefined,
): EffectiveDto {
  return {
    approvers: [...new Set([...b.approvers, ...(overlay?.approvers ?? [])])],
    allowed_ref_layers: overlay ? [b.allowed_refs, overlay.allowed_refs] : [b.allowed_refs],
    wait_timer_s: Math.max(b.wait_timer_s, overlay?.wait_timer_s ?? 0),
    require_reason: b.require_reason || (overlay?.require_reason ?? false),
    approval_gate: b.approval_gate ?? {
      missing_gate_mode: "add" as const,
      max_approval_age_s: 86400,
      replace_waiting_runs: "allow" as const,
      self_approval: "allow" as const,
      unknown_starter: "two_approvals" as const,
    },
  };
}

const eligible = (env: OrgEnvironmentDto, project: string) =>
  env.eligibility.all_projects ||
  (env.eligibility.projects ?? []).some((p) =>
    new RegExp(`^${p.split("*").map((x) => x.replace(/[.+?^${}()|[\]\\]/g, "\\$&")).join(".*")}$`, "i").test(project),
  );

/** `GET /v1/repos/{org}/{repo}/environments`: the org Environments the
 *  project may deploy into or holds an overlay/grant in, by name. */
export function projectEnvironments(project: string): ProjectEnvironmentDto[] {
  return orgEnvironments
    .map((env) => {
      const overlay = overlays[env.name]?.[project];
      const effective = effectiveOf(env.protection, overlay);
      return {
        name: env.name,
        display_name: env.display_name ?? null,
        eligible: eligible(env, project),
        baseline: env.protection,
        overlay: overlay ?? null,
        effective,
        approver_details: detailsOf(effective.approvers),
        privilege_grant: grants[env.name]?.[project] ?? null,
      };
    })
    .filter((e) => e.eligible || e.overlay || e.privilege_grant)
    .sort((a, b) => a.name.localeCompare(b.name));
}

/** Secrets in each Environment's per-project scopes, by project: what a
 *  delete of the Environment would take with it. Matches `secretMatrix`. */
const environmentSecrets: Record<string, Record<string, string[]>> = {
  production: { scarab: ["DATABASE_URL", "SLACK_WEBHOOK_URL"] },
  qa: { scarab: ["DATABASE_URL"] },
};

/** The 409 a plain `DELETE …/environments/{env}` answers while overlays,
 *  grants, secrets or cloud identities (`identities`, those defined at its
 *  scopes) are held in it; `null` when nothing does. */
export function deleteBlockers(
  env: string,
  identities: readonly { id: string; name: string; project: string | null }[],
) {
  const overlayProjects = Object.keys(overlays[env] ?? {}).sort();
  const grantProjects = Object.keys(grants[env] ?? {}).sort();
  const secrets = Object.entries(environmentSecrets[env] ?? {})
    .filter(([, keys]) => keys.length > 0)
    .map(([project, keys]) => ({ project, keys }));
  const secretCount = secrets.reduce((n, s) => n + s.keys.length, 0);
  if (overlayProjects.length + grantProjects.length + secretCount + identities.length === 0) return null;
  return {
    code: "environment_in_use",
    message: `environment \`${env}\` still has project overlays, privilege grants, secrets or cloud identities`,
    overlay_count: overlayProjects.length,
    privilege_grant_count: grantProjects.length,
    secret_count: secretCount,
    overlays: overlayProjects,
    privilege_grants: grantProjects,
    secrets,
    cloud_identity_count: identities.length,
    cloud_identities: identities,
  };
}

/** An Environment as its routes answer it. */
export const servedEnvironment = (env: OrgEnvironmentDto) => ({
  ...env,
  approver_details: detailsOf(env.protection.approvers),
});

/** `GET …/environments/{env}/projects`: who holds an overlay or grant. */
export function environmentProjects(env: OrgEnvironmentDto): EnvironmentProjectDto[] {
  const names = new Set([
    ...Object.keys(overlays[env.name] ?? {}),
    ...Object.keys(grants[env.name] ?? {}),
  ]);
  return [...names].sort().map((project) => ({
    project,
    eligible: eligible(env, project),
    overlay: overlays[env.name]?.[project] ?? null,
    approver_details: detailsOf(overlays[env.name]?.[project]?.approvers ?? []),
    privilege_grant: grants[env.name]?.[project] ?? null,
  }));
}
