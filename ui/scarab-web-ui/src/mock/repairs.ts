// Org settings › Repairs in the mock: one repository created again on the
// forge. A Repair from the page closes it for the life of the page.
import type { components } from "../api/schema";
import { json, min, now } from "./base";

type Diagnosis = components["schemas"]["DiagnosisDto"];

const diagnoses: Diagnosis[] = [
  {
    id: "dg_7f3a91c2",
    org: "acme",
    state: "open",
    summary: "acme/web was deleted and created again on the forge (id 4102 recorded, 4388 now)",
    opened_at: now - 40 * min,
    last_seen_at: now - 5 * min,
    facts: {
      kind: "repository_recreated",
      connection_id: "forgejo-acme",
      owner: "acme",
      name: "web",
      recorded_id: 4102,
      new_id: 4388,
      new_owner_id: 12,
      new_owner_login: "acme",
      new_created_at: "2026-12-07T08:30:00Z",
    },
  },
];

/** `/v1/orgs/{org}/diagnoses[/{id}[/repair]]`, or `null` for another path. */
export function repairsRoute(p: string, method: string): Response | null {
  let m = p.match(/^\/v1\/orgs\/([^/]+)\/diagnoses$/);
  if (m && method === "GET") {
    const org = decodeURIComponent(m[1]!);
    const mine = diagnoses.filter((d) => d.org === org);
    return json({ open: mine.filter((d) => d.state === "open"), closed: mine.filter((d) => d.state !== "open") });
  }
  m = p.match(/^\/v1\/orgs\/[^/]+\/diagnoses\/([^/]+)(\/repair)?$/);
  if (!m) return null;
  const d = diagnoses.find((x) => x.id === decodeURIComponent(m![1]!));
  if (!d) return new Response("not found", { status: 404 });
  if (m[2] && method === "POST") {
    d.state = "repaired";
    d.repaired_by = "p_mock_admin";
    d.closed_at = Date.now();
    return json({ diagnosis: d, follow_up: ["The webhook of acme/web was registered."] });
  }
  return json({
    diagnosis: d,
    review: d.state === "open" ? { forge_answers_id: d.facts.new_id } : null,
  });
}
