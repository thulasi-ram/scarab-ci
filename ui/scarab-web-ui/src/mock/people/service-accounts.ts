// Service accounts in the mock: two in acme, one of them with a contact who
// has left, and their routes. Their tokens sit in `apiTokens` with everybody
// else's, as on the server. Changes last for the page load.
import type { components } from "../../api/schema";
import { ago, json, min, now, pid } from "../base";
import { detailsOf } from "./groups";
import { apiTokens, type MockToken } from "../identity";

const day = 24 * 60 * min;

type ServiceAccountDto = components["schemas"]["ServiceAccountDto"];
type Stored = Omit<ServiceAccountDto, "contact" | "tokens" | "last_used_at"> & { contact: string; has_access: boolean };

const ON_CALL = "~g_0c4d2e6f8a1b3c5d7e9f0a2b4c6d8e1f";

const account = (
  name: string,
  contact: string,
  has_access: boolean,
  created_at: number,
  roles: ServiceAccountDto["roles"],
): Stored => ({
  id: pid(`service:acme/${name}`),
  name,
  handle: `service:acme/${name}`,
  contact,
  has_access,
  created_by: "a.kim",
  created_at,
  roles,
});

const accounts: Stored[] = [
  account("claude-payments", ON_CALL, true, ago(9 * day), [
    { project: "orders-api", role: "viewer", given_by: "a.kim", given_at: ago(9 * day) },
  ]),
  account("grafana", "r.okafor", false, ago(70 * day), [
    { role: "viewer", given_by: "a.kim", given_at: ago(70 * day) },
  ]),
];

/** A token's record, for the service account `of`. */
function tokenOf(of: Stored, id: string, name: string, days: number, operations: string[]): MockToken {
  return {
    id,
    name,
    owner_subject: of.id,
    owner: { id: of.id, handle: of.handle, display_name: null },
    org: "acme",
    project: null,
    role: "viewer",
    created_by: "a.kim",
    created_at: now,
    expires_at: now + days * day,
    last_used_at: null,
    use_count: 0,
    revoked_at: null,
    kind: "service",
    operations,
  };
}

apiTokens.push(
  {
    ...tokenOf(accounts[0]!, "5e1f7a20-3b64-4c0d-9d7e-8a2f6b1c4d01", "payments channel", 81, [
      "repo.read",
      "run.read",
      "step.logs.read",
    ]),
    created_at: ago(9 * day),
    last_used_at: ago(3 * 60 * min),
    use_count: 214,
  },
  {
    ...tokenOf(accounts[1]!, "5e1f7a20-3b64-4c0d-9d7e-8a2f6b1c4d02", "status board", 20, ["run.read"]),
    created_at: ago(70 * day),
    last_used_at: ago(65 * min),
    use_count: 6_120,
  },
);

const tokensOf = (a: Stored) => apiTokens.filter((t) => t.owner_subject === a.id);

function served({ contact, has_access, ...a }: Stored): ServiceAccountDto {
  const tokens = tokensOf({ contact, has_access, ...a });
  const used = tokens.flatMap((t) => (t.last_used_at ? [t.last_used_at] : []));
  return {
    ...a,
    contact: { ...detailsOf([contact])[0]!, has_access },
    tokens,
    ...(used.length > 0 ? { last_used_at: Math.max(...used) } : {}),
  };
}

type Body = {
  name?: string;
  contact?: string;
  project?: string;
  expires_in_days?: number;
  operations?: string[];
};

let made = 0;
function mint(a: Stored, req: Body): Response {
  made += 1;
  const id = `5e1f7a20-3b64-4c0d-9d7e-${String(made).padStart(12, "0")}`;
  const record = tokenOf(a, id, req.name ?? "token", req.expires_in_days ?? 90, req.operations ?? []);
  apiTokens.unshift(record);
  return json({ token: "scarab_sat_EXAMPLE0NOTAREALTOKEN0000000000000000000000", record }, { status: 201 });
}

/** Every route of an org's service accounts; `null` for another path. */
export function serviceAccountsRoute(method: string, path: string, search: string, body: string): Response | null {
  const m = path.match(/^\/v1\/orgs\/([^/]+)\/service-accounts(?:\/([^/]+)(?:\/([a-z]+))?)?$/);
  if (!m) return null;
  const org = decodeURIComponent(m[1]!);
  const req = JSON.parse(body || "{}") as Body;
  const none = new Response(null, { status: 204 });
  const inOrg = accounts.filter((a) => a.handle.startsWith(`service:${org}/`));
  if (m[2] === undefined) {
    if (method !== "POST") return json(inOrg.map(served));
    const name = req.name ?? "";
    if (inOrg.some((a) => a.name === name)) {
      return new Response(`\`service:${org}/${name}\` was given out before`, { status: 409 });
    }
    const a = { ...account(name, req.contact ?? "", true, now, []), handle: `service:${org}/${name}` };
    accounts.push(a);
    return json(served(a), { status: 201 });
  }
  const a = inOrg.find((x) => x.id === decodeURIComponent(m[2]!));
  if (!a) return new Response("not found", { status: 404 });
  switch (m[3]) {
    case undefined:
      accounts.splice(accounts.indexOf(a), 1);
      for (const t of tokensOf(a)) t.revoked_at ??= Date.now();
      return none;
    case "contact":
      Object.assign(a, { contact: req.contact, has_access: true });
      return json(served(a));
    case "disable":
      a.disabled_at ??= Date.now();
      return json(served(a));
    case "enable":
      delete a.disabled_at;
      return json(served(a));
    case "tokens":
      return mint(a, req);
    case "roles": {
      const project = method === "DELETE" ? new URLSearchParams(search).get("project") : req.project;
      a.roles = a.roles.filter((r) => (r.project ?? null) !== (project ?? null));
      if (method === "PUT") {
        a.roles.push({ ...(project ? { project } : {}), role: "viewer", given_by: "a.kim", given_at: Date.now() });
      }
      return json(served(a));
    }
    default:
      return new Response("not found", { status: 404 });
  }
}
