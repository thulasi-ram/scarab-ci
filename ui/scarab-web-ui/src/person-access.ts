// What removing a person from the whole server would end, in words.
import type { PersonAccess, NamedIn } from "./api/client";

const count = (n: number, one: string, many = `${one}s`) => (n === 0 ? null : `${n} ${n === 1 ? one : many}`);

/** "Member in acme, Admin in acme/web": the roles that go, or null. */
function roles(a: PersonAccess): string | null {
  const held = a.roles.map((r) => (r.repository ? `${r.org}/${r.repository}` : r.org));
  const where = [...(a.all_orgs_role ? ["all orgs"] : []), ...new Set(held)];
  return where.length === 0 ? null : `their roles in ${where.join(", ")}`;
}

/** What ends at once, one line each. Empty: they hold nothing. */
export function endsAtOnce(a: PersonAccess): string[] {
  return [
    roles(a),
    count(a.sessions, "session"),
    count(a.tokens, "API token"),
    count(a.connected_apps, "connected app"),
    count(a.passkeys, "passkey"),
  ].filter((line): line is string => line !== null);
}

/** Where a list is: "approver of acme/production". */
export function placeLabel(n: NamedIn): string {
  const name = `${n.org}/${n.name}`;
  switch (n.place) {
    case "approver":
      return `approver of ${name}${n.repository ? ` for ${n.repository}` : ""}`;
    case "group_member":
      return `member of the group ${name}`;
    case "maintainer":
      return `maintainer of ${name}`;
    case "service_account_contact":
      return `contact of the service account ${name}`;
    default:
      return name;
  }
}

/** What an admin has to do after the removal, one line each. */
export function needsSomebodyElse(a: PersonAccess): string[] {
  return [
    ...a.only_owner_of.map((org) => `${org} has no other owner. An owner of this server still administers it.`),
    ...a.named_in.flatMap((n) => {
      const name = `${n.org}/${n.name}`;
      if (n.place === "service_account_contact") return [`The service account ${name} goes on, and needs another contact.`];
      if (!n.only_one) return [];
      if (n.place === "approver")
        return [`They are the only approver of ${name}${n.repository ? ` for ${n.repository}` : ""}. They stay on the list and their approval does not count, so no deploy to it is approved until you add another.`];
      if (n.place === "group_member") return [`The group ${name} will have no members.`];
      return [];
    }),
  ];
}

/** The lists a removal has not taken the person off yet. */
export const unfinished = (named: NamedIn[]): NamedIn[] => named.filter((n) => !n.kept);
