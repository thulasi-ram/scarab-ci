// Member groups and forge teams in the mock: two groups and one named team in
// acme, their routes, and the `approver_details` the server puts beside an
// approver list. Changes last for the page load.
import { type ApproverDto, type ForgeGroupDto, type MemberGroupDto, type OrgEnvironmentDto, type OverlayDto, ago, json, min, now, pid } from "../base";
import { principals } from "../identity";

const day = 24 * 60 * min;

export const personOf = (ref: string) => {
  const who = principals.find((p) => p.handle === ref || p.id === ref);
  return { id: who?.id ?? pid(ref), handle: who?.handle ?? ref, display_name: who?.display_name ?? null };
};
const member = (handle: string, addedAt: number) => ({
  person: personOf(handle),
  added_by: "a.kim",
  added_at: addedAt,
  left_org: false,
});

type StoredGroup = Omit<MemberGroupDto, "used_by">;
const groups: StoredGroup[] = [
  {
    id: "~g_5b1f0c9e7a3d4e2f8b6a1c0d9e8f7a6b",
    name: "release-managers",
    created_by: "a.kim",
    created_at: ago(12 * day),
    members: [member("m.diaz", ago(12 * day)), member("t.nguyen", ago(3 * day))],
  },
  {
    id: "~g_0c4d2e6f8a1b3c5d7e9f0a2b4c6d8e1f",
    name: "sre-oncall",
    created_by: "a.kim",
    created_at: ago(2 * day),
    members: [member("j.lee", ago(2 * day))],
  },
];

type Team = Omit<ForgeGroupDto, "used_by"> & { team_id: number };
/** Every team on acme's forge. The `named` ones were added before; qa has not
 *  been readable for two hours. */
const teams: (Team & { named: boolean })[] = [
  {
    id: "~t_2f7d9b1c3e5a4d6f8a0b2c4d6e8f1a3b",
    team_id: 41,
    name: "acme/platform",
    named: true,
    created_by: "a.kim",
    created_at: ago(5 * day),
    read_at: ago(7 * min),
    members: [
      { login: "mdiaz", person: personOf("m.diaz") },
      { login: "jlee", person: personOf("j.lee") },
      { login: "zed-contractor" },
    ],
  },
  {
    id: "~t_7a9c1e3f5b2d4c6e8f0a1b3c5d7e9f2a",
    team_id: 42,
    name: "acme/qa",
    named: true,
    created_by: "a.kim",
    created_at: ago(4 * day),
    read_at: ago(120 * min),
    problem:
      "GitHub says there is no such team, or hides it from Scarab. Approvals through this team are refused until it can be read, and deploys already approved through it do not start.",
    members: [{ login: "tnguyen", person: personOf("t.nguyen") }],
  },
  {
    id: "~t_4c6e8f0a2b1d3f5a7c9e1b3d5f7a9c0e",
    team_id: 43,
    name: "acme/sre",
    named: false,
    created_by: "a.kim",
    created_at: now,
    read_at: now,
    members: [{ login: "jlee", person: personOf("j.lee") }],
  },
];

const detail = (ref: string): ApproverDto => {
  const g = groups.find((x) => x.id === ref);
  if (g) {
    const people = g.members.map((m) => m.person);
    return { id: g.id, kind: "group", name: g.name, size: people.length, people };
  }
  const t = teams.find((x) => x.id === ref);
  if (t) {
    const people = t.members.flatMap((m) => (m.person ? [personOf(m.person.handle)] : []));
    const not_signed_in = t.members.filter((m) => !m.person).map((m) => m.login);
    const { name, read_at, problem } = t;
    return { id: t.id, kind: "forge_group", name, size: people.length, people, not_signed_in, read_at, problem };
  }
  // An approver the Helm chart names who was not found.
  const waits = ref.match(/^~(person|group|forge_group):(.+)$/);
  if (waits) {
    const kind = waits[1] as ApproverDto["kind"];
    return { id: ref, kind, name: waits[2]!, size: 0, problem: "not found, so nobody can approve through it" };
  }
  const who = personOf(ref);
  return { id: who.id, kind: "person", name: who.handle, size: 1 };
};

/** The `approver_details` of an approver list: each entry described. */
export const detailsOf = (approvers: string[]): ApproverDto[] => approvers.map(detail);

type Overlays = Record<string, Record<string, OverlayDto>>;

const usesOf = (id: string, envs: OrgEnvironmentDto[], overlays: Overlays) => [
  ...envs.filter((e) => e.protection.approvers.includes(id)).map((e) => ({ environment: e.name })),
  ...Object.entries(overlays).flatMap(([environment, byProject]) =>
    Object.entries(byProject)
      .filter(([, o]) => o.approvers.includes(id))
      .map(([project]) => ({ environment, project })),
  ),
];

/** The routes of the forge's teams; `null` for another path. */
function forgeRoute(
  method: string,
  path: string,
  body: string,
  envs: OrgEnvironmentDto[],
  overlays: Overlays,
): Response | null {
  const m = path.match(/^\/v1\/orgs\/[^/]+\/forge-(teams|groups)$/);
  if (!m) return null;
  if (m[1] === "teams") {
    return json(
      teams.map((t) => ({
        connection: "acme-github",
        team_id: t.team_id,
        name: t.name,
        ...(t.named ? { group: t.id } : {}),
      })),
    );
  }
  const show = ({ named: _named, team_id: _team, ...t }: (typeof teams)[number]): ForgeGroupDto => ({
    ...t,
    used_by: usesOf(t.id, envs, overlays),
  });
  if (method !== "POST") return json(teams.filter((t) => t.named).map(show));
  const team = teams.find((t) => t.team_id === (JSON.parse(body || "{}") as { team_id?: number }).team_id);
  if (!team) return new Response("not found", { status: 404 });
  const status = team.named ? 200 : 201;
  team.named = true;
  return json(show(team), { status });
}

/** Every route of an org's groups and of its forge's teams; `null` for
 *  another path. */
export function groupsRoute(
  method: string,
  path: string,
  body: string,
  envs: OrgEnvironmentDto[],
  overlays: Overlays,
): Response | null {
  const forge = forgeRoute(method, path, body, envs, overlays);
  if (forge) return forge;
  const m = path.match(/^\/v1\/orgs\/[^/]+\/groups(?:\/([^/]+)(?:\/members(?:\/([^/]+))?)?)?$/);
  if (!m) return null;
  const show = (g: StoredGroup): MemberGroupDto => ({ ...g, used_by: usesOf(g.id, envs, overlays) });
  const req = JSON.parse(body || "{}") as { name?: string; members?: string[] };
  const taken = (name: string, but?: string) =>
    groups.some((g) => g.id !== but && g.name.toLowerCase() === name.toLowerCase());
  const nameTaken = (name: string) => new Response(`the org already has a group named \`${name}\``, { status: 409 });
  const none = new Response(null, { status: 204 });

  if (m[1] === undefined) {
    if (method !== "POST") return json([...groups].sort((a, b) => a.name.localeCompare(b.name)).map(show));
    const name = (req.name ?? "").trim();
    if (taken(name)) return nameTaken(name);
    const made = { id: `~g_${pid(name).slice(2)}`, name, created_by: "a.kim", created_at: now, members: [] };
    groups.push(made);
    return json(show(made), { status: 201 });
  }

  const g = groups.find((x) => x.id === decodeURIComponent(m[1]!));
  if (!g) return new Response("not found", { status: 404 });
  if (m[2] !== undefined) {
    g.members = g.members.filter((x) => x.person.id !== decodeURIComponent(m[2]!));
    return none;
  }
  if (path.endsWith("/members")) {
    for (const handle of req.members ?? []) {
      g.members = [...g.members.filter((x) => x.person.handle !== handle), member(handle, now)];
    }
    return json(show(g));
  }
  if (method === "DELETE") {
    const at = show(g).used_by.map((u) => u.environment);
    if (at.length > 0) return new Response(`the group is an approver for ${at.join(", ")}`, { status: 409 });
    groups.splice(groups.indexOf(g), 1);
    return none;
  }
  const name = (req.name ?? "").trim();
  if (taken(name, g.id)) return nameTaken(name);
  g.name = name;
  return json(show(g));
}
