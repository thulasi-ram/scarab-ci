// Removing people from the whole server in the mock, and the access review.
// Morgan shows a removal that leaves something: the only approver of
// production stays on its list, and the group is left for Finish. Changes last
// for the page load.
import type { components } from "../../api/schema";
import { json, pid } from "../base";
import { allOrgsRoles, bindings, me, principals } from "../identity";

type NamedIn = components["schemas"]["NamedInDto"];
type Removed = components["schemas"]["RemovedPersonDto"];

const removed = new Map<string, { at: number; named_in: NamedIn[] }>();

const personOf = (id: string) => {
  const who = principals.find((x) => x.id === id) ?? bindings.find((b) => b.id === id);
  return { id, handle: who?.handle ?? id, display_name: who?.display_name ?? null };
};

function namedIn(id: string): NamedIn[] {
  if (id !== pid("m.diaz")) return [];
  return [
    { org: "acme", place: "approver", name: "production", only_one: true, kept: false },
    { org: "acme", place: "group_member", name: "release-managers", only_one: false, kept: false },
  ];
}

function held(id: string): components["schemas"]["PersonAccessDto"] {
  const gone = removed.get(id);
  const counts = { sessions: 0, tokens: 0, connected_apps: 0, passkeys: 0 };
  return {
    person: personOf(id),
    ...(gone ? { ...counts, removed_at: gone.at } : { sessions: 2, tokens: 1, connected_apps: 0, passkeys: 1 }),
    ...(id === me.id ? { cannot_remove: "You cannot remove your own access. Ask another owner." } : {}),
    ...(allOrgsRoles.has(id) ? { all_orgs_role: allOrgsRoles.get(id)! } : {}),
    roles: bindings
      .filter((b) => b.id === id)
      .map((b) => ({ org: "acme", role: b.role, ...(b.project ? { repository: b.project } : {}) })),
    only_owner_of: [],
    named_in: gone?.named_in ?? namedIn(id),
  };
}

function remove(id: string): components["schemas"]["AccessRemovedDto"] {
  const again = removed.get(id);
  const { sessions, tokens, connected_apps, passkeys, roles, named_in } = held(id);
  const left = again ? named_in.filter((n) => n.kept) : named_in.map((n) => ({ ...n, kept: n.place === "approver" }));
  removed.set(id, { at: again?.at ?? Date.now(), named_in: left });
  allOrgsRoles.delete(id);
  for (let i = bindings.length - 1; i >= 0; i--) if (bindings[i]!.id === id) bindings.splice(i, 1);
  return { sessions, tokens, connected_apps, passkeys, roles: roles.length, finished: left.every((n) => n.kept), named_in: left };
}

/** These routes' answer, or `null` for any other path. */
export function personAccessRoute(method: string, path: string, search: string): Response | null {
  if (path === "/v1/removed-people") {
    const rows: Removed[] = [...removed]
      .map(([id, r]) => ({ person: personOf(id), removed_at: r.at, removed_by: personOf(me.id), named_in: r.named_in }))
      .sort((a, b) => b.removed_at - a.removed_at);
    return json(rows);
  }
  if (path === "/v1/access-review") {
    const scope = new URLSearchParams(search).get("org") ?? "all-orgs";
    const rows = bindings.map((b) => `"${b.project ? "repository_role" : "org_role"}","${b.id}","${b.handle}","${b.role}"`);
    const end = `"end_of_review","","","${rows.length}"`;
    return new Response(["\"kind\",\"person_id\",\"handle\",\"name\"", ...rows, end, ""].join("\r\n"), {
      headers: {
        "content-type": "text/csv; charset=utf-8",
        "content-disposition": `attachment; filename="scarab-access-${scope}-2026-07-01.csv"`,
      },
    });
  }
  const person = path.match(/^\/v1\/principals\/([^/]+)\/access(\/restore)?$/);
  if (!person) return null;
  const id = decodeURIComponent(person[1]!);
  if (person[2]) {
    removed.delete(id);
    return new Response(null, { status: 204 });
  }
  return json(method === "DELETE" ? remove(id) : held(id));
}
