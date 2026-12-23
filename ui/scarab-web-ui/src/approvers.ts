// Who can approve a deploy to an Environment, as its approver list says it.
// Pure, no DOM and no fetch, so the Environment page, the overlay dialog and
// a repository's Environments tab agree with their tests.
//
// An approver list holds entries: people, by handle, and groups, by id. A
// group's id starts with `~`, which no handle does. The list is what a Save
// sends back, so an entry this page cannot name (a group deleted since, a
// kind a newer server knows) is kept as it is written, never dropped.

/** A person as the server names one. */
export type PersonLike = { id: string; handle: string; display_name?: string | null };

/** One entry of a stored approver list, as the server describes it in
 *  `approver_details` beside the rules. Structural, so the generated DTO
 *  satisfies it. */
export type ApproverDetail = {
  id: string;
  kind: "person" | "group" | "forge_group";
  name: string;
  size: number;
  /** Who is in the group; absent for a person, and for a reader who may not
   *  see the group's members. */
  people?: readonly PersonLike[] | null;
  /** The logins in a forge team nobody has signed in as. */
  not_signed_in?: readonly string[] | null;
  /** When who is in a forge team was last read (unix ms). */
  read_at?: number | null;
  /** Why nobody can approve through it now. */
  problem?: string | null;
};

/** A group an approver list may name, as Settings › Groups lists it. */
export type GroupLike = {
  id: string;
  name: string;
  members: readonly { person: PersonLike; left_org: boolean }[];
};

/** A forge team an approver list may name, as Settings › Groups lists it. The
 *  forge decides who is in it. */
export type TeamLike = {
  id: string;
  name: string;
  members: readonly { login: string; person?: PersonLike | null }[];
  read_at: number;
  problem?: string | null;
};

/** The org's groups and forge teams as they are now. */
export type NamedGroups = { groups: readonly GroupLike[]; teams: readonly TeamLike[] };

/** An entry, resolved: what a page shows for it. */
export type Entry = {
  /** What a Save sends back for it. */
  ref: string;
  kind: ApproverDetail["kind"];
  name: string;
  /** How many people it stands for. */
  size: number;
  /** Who they are; `null` when this reader may not see them. */
  people: readonly PersonLike[] | null;
  /** The logins in a forge team who can approve once they sign in; empty for
   *  any other entry. */
  notSignedIn: readonly string[];
  /** When who is in a forge team was last read; `null` for any other entry. */
  readAt: number | null;
  /** Why nobody can approve through it now, whoever is in it. */
  problem: string | null;
};

/** The entry names a group, not a person. */
export const namesAGroup = (ref: string) => ref.startsWith("~");

/** What the server said about each entry of a list, by the entry as it is
 *  written there. `details` has them one for one. */
export function knownApprovers(
  approvers: readonly string[],
  details: readonly ApproverDetail[] | null | undefined,
): Map<string, ApproverDetail> {
  const known = new Map<string, ApproverDetail>();
  approvers.forEach((ref, i) => {
    const d = details?.[i];
    if (d) known.set(ref, d);
  });
  return known;
}

/** The people of a listed group whose approval counts: someone who left the
 *  org since they were added does not. */
export const counted = (g: Pick<GroupLike, "members">) => g.members.filter((m) => !m.left_org).map((m) => m.person);

/** The people of a listed forge team who have signed in, and the logins of
 *  the rest. */
export function teamMembers(t: TeamLike): { people: PersonLike[]; notSignedIn: string[] } {
  return {
    people: t.members.flatMap((m) => (m.person ? [m.person] : [])),
    notSignedIn: t.members.filter((m) => !m.person).map((m) => m.login),
  };
}

/** Each entry of a list, resolved. `named` are the org's groups and forge
 *  teams as they are now, and win over what the server said when the list
 *  was read. */
export function resolveEntries(
  refs: readonly string[],
  known: ReadonlyMap<string, ApproverDetail>,
  named: Partial<NamedGroups> = {},
): Entry[] {
  return refs.map((ref) => {
    const d = known.get(ref);
    const none = { ref, notSignedIn: [], readAt: null, problem: null };
    if (!namesAGroup(ref)) {
      const person = { id: d?.id ?? ref, handle: d?.name ?? ref };
      const problem = d?.problem ?? null;
      return { ...none, kind: "person", name: person.handle, size: 1, people: [person], problem };
    }
    const g = named.groups?.find((x) => x.id === ref);
    if (g) {
      const people = counted(g);
      return { ...none, kind: "group", name: g.name, size: people.length, people };
    }
    const t = named.teams?.find((x) => x.id === ref);
    if (t) {
      const { people, notSignedIn } = teamMembers(t);
      return {
        ref,
        kind: "forge_group",
        name: t.name,
        size: people.length,
        people,
        notSignedIn,
        readAt: t.read_at,
        problem: t.problem ?? null,
      };
    }
    if (d) {
      return {
        ref,
        kind: d.kind,
        name: d.name,
        size: d.size,
        people: d.people ?? null,
        notSignedIn: d.not_signed_in ?? [],
        readAt: d.read_at ?? null,
        problem: d.problem ?? null,
      };
    }
    return {
      ...none,
      kind: "group",
      name: ref,
      size: 0,
      people: [],
      problem: "This group is not in the org any more, so nobody can approve through it.",
    };
  });
}

/** What kind of entry it is, in words, with its size for a group, and for a
 *  forge team when it was last read (`ago` words the time). */
export function entryFacts(e: Entry, ago: (ms: number) => string): string {
  if (e.kind === "person") return "Person";
  if (e.kind === "group") return `Scarab group · ${peopleCount(e.size)}`;
  return `Forge team · ${peopleCount(e.size)}${e.readAt === null ? "" : ` · read ${ago(e.readAt)}`}`;
}

/** An approver the Helm chart names whom nobody can approve as now. */
export type WaitingApproverLike = {
  kind: ApproverDetail["kind"];
  name: string;
  why: "not_found" | "left_org";
  person?: PersonLike | null;
};

/** What an admin does about one. A person is confirmed by hand, because
 *  someone else may have taken the login. */
export function waitingApproverText(w: WaitingApproverLike): string {
  if (w.kind === "group") return "There is no group of this name. It approves once an admin creates it under Groups.";
  if (w.kind === "forge_group") return "No forge team of this name is added yet. It approves once an admin adds it.";
  const who = w.person && (w.person.display_name ? `${w.person.handle} (${w.person.display_name})` : w.person.handle);
  if (w.why === "left_org") {
    return who
      ? `They left the org, which took them off the approvers. If they are back, confirm that ${who} is the person.`
      : "They left the org, which took them off the approvers.";
  }
  return who
    ? `${who} has signed in. Is this the person? They approve once you confirm it.`
    : "Nobody of this name has signed in to Scarab yet.";
}

/** Who is in a forge team and cannot approve yet, or `null`. */
export function notSignedInText(e: Entry): string | null {
  const n = e.notSignedIn.length;
  if (n === 0) return null;
  return `${listed(e.notSignedIn)} in ${e.name} ${n === 1 ? "has" : "have"} not signed in to Scarab. ${
    n === 1 ? "They" : "Each"
  } can approve after signing in.`;
}

/** `1 person`, `4 people`. */
export const peopleCount = (n: number) => `${n} ${n === 1 ? "person" : "people"}`;

/** One person who can approve, and through which entries they count. */
export type RosterRow = { person: PersonLike; via: string[] };

/** The entries someone can approve through: a group or a team with a problem
 *  is left out, whoever is in it, and so is a person the Helm chart names who
 *  was not found. */
const usable = (entries: readonly Entry[]) =>
  entries.filter((e) => (e.kind === "person" ? e.size > 0 : e.problem === null));

/** Everyone who can approve, each once, in the order of the entries. A person
 *  is one by handle: an entry just picked has no id yet. */
export function roster(entries: readonly Entry[]): RosterRow[] {
  const rows = new Map<string, RosterRow>();
  for (const e of usable(entries)) {
    for (const p of e.people ?? []) {
      const via = e.kind === "person" ? "listed" : e.name;
      const row = rows.get(p.handle);
      if (!row) rows.set(p.handle, { person: p, via: [via] });
      else {
        row.via.push(via);
        // A listed person carries no display name; their group's entry may.
        if (!row.person.display_name && p.display_name) row.person = p;
      }
    }
  }
  return [...rows.values()];
}

/** How many people can approve. `exact` is false when a group's members are
 *  hidden from this reader: someone in two of them is then counted twice. */
export function headCount(entries: readonly Entry[]): { people: number; exact: boolean } {
  const hidden = usable(entries).filter((e) => e.people === null);
  return {
    people: roster(entries).length + hidden.reduce((n, e) => n + e.size, 0),
    exact: hidden.length === 0,
  };
}

/** The roster's heading: `9 people can approve now`. */
export function rosterHeading(entries: readonly Entry[]): string {
  if (entries.length === 0) return "Deploys here need no approval";
  const { people, exact } = headCount(entries);
  if (people === 0) return "Nobody can approve now";
  return `${exact ? "" : "Up to "}${peopleCount(people)} can approve now`;
}

/** Names in a sentence: `a`, `a and b`, `a, b and c`. */
function listed(names: readonly string[]): string {
  if (names.length < 2) return names.join("");
  return `${names.slice(0, -1).join(", ")} and ${names[names.length - 1]}`;
}

/** Why no deploy can get enough approvals under these entries, or `null`.
 *  `required` is how many different people must approve; `null` when every
 *  entry must be met. The gate then waits: an empty group never opens it. */
export function cannotBeMet(required: number | null, entries: readonly Entry[]): string | null {
  if (entries.length === 0) return null;
  const open = usable(entries);
  const empty = entries.filter((e) => e.size === 0 || !open.includes(e));
  const names = listed(empty.map((e) => e.name));
  const { people } = headCount(entries);
  if (required !== null && people > 0) {
    return people < required
      ? `${peopleCount(required)} must approve and only ${people} can, so deploys wait. Add people to a group, or add an approver.`
      : null;
  }
  if (empty.length === 0) return null;
  const them = empty.length === 1 ? "it" : "them";
  // Who is in a forge team is changed on the forge, not here.
  const fill = empty.every((e) => e.kind === "group") ? `Add people to ${them}, or ` : "";
  const instead = people === 0 ? "add another approver" : `take ${them} off the list`;
  const advice = `${fill}${instead}`;
  return `Nobody can approve through ${names}, so deploys wait. The gate never opens to everyone. ${
    advice[0]!.toUpperCase() + advice.slice(1)
  }.`;
}
