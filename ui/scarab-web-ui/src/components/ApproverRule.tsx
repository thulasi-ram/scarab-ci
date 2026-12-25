// An approver list being edited, and who it lets approve.
//
// `ApproverEntries` is the list: one line per person, group or forge team,
// each with a remove button, and a search that adds one. `whoCanApprove` is
// the other half in one line: every person who can approve under the list as
// it stands in the form. The Environment page and the overlay dialog show it
// under the list.
import { createResource, createSignal, For, Show } from "solid-js";
import { addForgeGroup, listForgeGroups, listForgeTeams, listGroups, type ForgeTeam } from "../api/client";
import {
  counted,
  entryFacts,
  headCount,
  namesAGroup,
  peopleCount,
  roster,
  rosterHeading,
  teamMembers,
  type Entry,
  type NamedGroups,
} from "../approvers";
import { relTime } from "../fmt";
import { useAction } from "./BusyButton";
import Icon from "./Icon";
import Pill from "./Pill";
import PrincipalSearch from "./PrincipalSearch";

/** What an approver list of the org may name besides people. */
export type ApproverGroups = {
  named: () => NamedGroups;
  /** Read the forge teams approvers may name again: one was just added. */
  reread: () => Promise<unknown>;
};

/** The org's groups and forge teams for an approver editor. Empty while they
 *  load, for a reader who may not see them and on a server that keeps none:
 *  the stored entries still show, by the names that came with them. */
export function useApproverGroups(org: () => string): ApproverGroups {
  const [groups] = createResource(org, (o) => listGroups(o).catch(() => null));
  const [teams, { refetch }] = createResource(org, (o) => listForgeGroups(o).catch(() => null));
  return {
    // `latest`: the entries keep their names while the teams are read again.
    named: () => ({ groups: groups() ?? [], teams: teams.latest ?? [] }),
    reread: async () => refetch(),
  };
}

/** What the search calls a team on the forge that no approver list could name
 *  yet, so it has no id here. */
const teamKey = (t: ForgeTeam) => `${t.connection}/${t.team_id}`;

export function ApproverEntries(props: {
  org: string;
  entries: Entry[];
  groups: ApproverGroups;
  /** The caller may not list the org's people or its forge's teams: they add
   *  a person by handle, or a group or team somebody named before. */
  byHandle?: boolean;
  /** Said in place of the list when it is empty. */
  none: string;
  /** Called with the entries as a Save sends them. */
  onRefs: (refs: string[]) => void;
}) {
  const refs = () => props.entries.map((e) => e.ref);
  const add = (ref: string) => {
    if (!refs().includes(ref)) props.onRefs([...refs(), ref]);
  };
  // The forge is asked for its teams once somebody types, not for each page,
  // and asked again by the next typing after it gave no list.
  const [typing, setTyping] = createSignal(false);
  const [forgeTeams, { refetch }] = createResource(
    () => typing() && props.org,
    (org) => listForgeTeams(org),
  );
  const onTyping = () => {
    if (forgeTeams.error && !forgeTeams.loading) void refetch();
    setTyping(true);
  };
  const newTeams = () => {
    const known = new Set(props.groups.named().teams.map((t) => t.id));
    const teams = forgeTeams.error ? [] : (forgeTeams() ?? []);
    return teams.filter((t) => !t.group || !known.has(t.group));
  };
  const adding = useAction(async (team: ForgeTeam) => {
    const added = await addForgeGroup(props.org, team);
    await props.groups.reread();
    add(added.id);
  });
  const offered = () => {
    const { groups, teams } = props.groups.named();
    return [
      ...groups.map((g) => ({
        id: g.id,
        name: g.name,
        note: `group · ${peopleCount(counted(g).length)}`,
      })),
      ...teams.map((t) => ({ id: t.id, name: t.name, note: `forge team · ${peopleCount(teamMembers(t).people.length)}` })),
      ...newTeams().map((t) => ({ id: teamKey(t), name: t.name, note: "forge team" })),
    ].filter((g) => !refs().includes(g.id));
  };
  const pickGroup = (id: string) => {
    const team = newTeams().find((t) => teamKey(t) === id);
    if (team) void adding.run(team);
    else add(id);
  };
  return (
    <>
      <Show when={props.entries.length > 0} fallback={<p class="fieldnote">{props.none}</p>}>
        <ul class="appr-entries" aria-label="Approvers">
          <For each={props.entries}>
            {(e) => (
              <li class="appr-entry">
                <Icon icon={e.kind === "person" ? "user" : "users"} size={14} />
                <div>
                  <span class="person-name">{e.name}</span>
                  <Show when={namesAGroup(e.ref) && e.size === 0}>
                    {" "}
                    <Pill tone="warn" look="dashed">nobody</Pill>
                  </Show>
                  <Show when={e.kind === "forge_group" || !e.problem}>
                    <div class="subtle">{entryFacts(e, relTime)}</div>
                  </Show>
                  <Show when={e.problem}>
                    <div class="subtle">{e.problem}</div>
                  </Show>
                </div>
                <button
                  type="button"
                  class="appr-rm"
                  aria-label={`Remove ${e.name}`}
                  title="Take off the list"
                  onClick={() => props.onRefs(refs().filter((r) => r !== e.ref))}
                >
                  <Icon icon="x" size={14} />
                </button>
              </li>
            )}
          </For>
        </ul>
      </Show>
      <PrincipalSearch
        org={props.org}
        placeholder={
          props.byHandle ? "Add a group, or a person by full handle" : "Add a person, a group or a forge team"
        }
        byHandle={props.byHandle}
        groups={offered()}
        onPickGroup={pickGroup}
        onPick={add}
        onTyping={onTyping}
        asking={forgeTeams.loading ? "Asking the forge for its teams…" : null}
      />
      <Show when={adding.busy()}>
        <p class="fieldnote" role="status">
          <span class="btn-spin" aria-hidden="true" /> Reading who is in the team…
        </p>
      </Show>
      <Show when={adding.failure()}>{(why) => <p class="error">{why()}</p>}</Show>
      <Show when={!forgeTeams.loading && forgeTeams.error}>
        <p class="fieldnote">No forge teams to add: {(forgeTeams.error as Error).message}</p>
      </Show>
      <Show when={props.entries.some((e) => e.kind === "forge_group")}>
        <p class="f-help">Who is in a forge team is decided on the forge. Each approval asks it.</p>
      </Show>
    </>
  );
}

/** How many people the line names before "and 4 more". */
const NAMED = 12;

/** The roster in one line: `9 people can approve now: alice, bob, …`. */
export function whoCanApprove(entries: readonly Entry[]): string {
  const heading = rosterHeading(entries);
  const { people, exact } = headCount(entries);
  if (people === 0 || !exact) return `${heading}.`;
  const names = roster(entries).map((r) => r.person.handle);
  const more = names.length - NAMED;
  return `${heading}: ${names.slice(0, NAMED).join(", ")}${more > 0 ? ` and ${more} more` : ""}.`;
}
