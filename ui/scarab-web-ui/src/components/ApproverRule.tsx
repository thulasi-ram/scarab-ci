// An approver list being edited, and who it lets approve.
//
// `ApproverEntries` is the list: one line per person, group or forge team,
// each with a remove button, and a search that adds one. `ApproverRoster` is the other
// half: every person who can approve under the list as it stands in the form,
// each once, with how they count. The Environment page shows both side by
// side; the overlay dialog shows the list with `whoCanApprove` under it.
import { createResource, createSignal, For, Show } from "solid-js";
import { addForgeGroup, listForgeGroups, listForgeTeams, listGroups, type ForgeTeam } from "../api/client";
import {
  counted,
  entryFacts,
  headCount,
  namesAGroup,
  notSignedInText,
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
  /** Shown, not edited: no entry can be added or removed. */
  readOnly?: boolean;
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
                <Show when={!props.readOnly}>
                  <button
                    type="button"
                    class="appr-rm"
                    aria-label={`Remove ${e.name}`}
                    title="Take off the list"
                    onClick={() => props.onRefs(refs().filter((r) => r !== e.ref))}
                  >
                    <Icon icon="x" size={14} />
                  </button>
                </Show>
              </li>
            )}
          </For>
        </ul>
      </Show>
      <Show when={!props.readOnly}>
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
      </Show>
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

/** How many people the roster shows before "Show all". */
const SHOWN = 12;

export function ApproverRoster(props: { entries: Entry[] }) {
  const [all, setAll] = createSignal(false);
  const rows = () => roster(props.entries);
  const shown = () => (all() ? rows() : rows().slice(0, SHOWN));
  const hidden = () => props.entries.filter((e) => e.people === null && !e.problem);
  return (
    <>
      <h3 class="appr-now-h" aria-live="polite">
        {rosterHeading(props.entries)}
      </h3>
      <Show when={rows().length > 0}>
        <ul class="appr-roster" aria-label="Who can approve">
          <For each={shown()}>
            {(r) => (
              <li>
                <span>
                  <Show when={r.person.display_name}>
                    <span class="ps-name">{r.person.display_name}</span>{" "}
                  </Show>
                  <span class="ps-id mono">{r.person.handle}</span>
                </span>
                <span class="appr-via">{r.via.join(", ")}</span>
              </li>
            )}
          </For>
        </ul>
      </Show>
      <Show when={rows().length > shown().length}>
        <button type="button" class="btn btn-ghost btn-sm" onClick={() => setAll(true)}>
          Show all {rows().length}
        </button>
      </Show>
      <For each={props.entries.flatMap((e) => notSignedInText(e) ?? [])}>{(text) => <p class="f-help">{text}</p>}</For>
      <For each={hidden()}>
        {(e) => (
          <p class="f-help">
            {peopleCount(e.size)} in {e.name}
          </p>
        )}
      </For>
      <Show when={props.entries.length > 0}>
        <p class="f-help">Each of them also needs Write on the repository the run belongs to.</p>
      </Show>
    </>
  );
}

/** The roster in one line: `9 people can approve now: alice, bob, …`. */
export function whoCanApprove(entries: readonly Entry[]): string {
  const heading = rosterHeading(entries);
  const { people, exact } = headCount(entries);
  if (people === 0 || !exact) return `${heading}.`;
  const names = roster(entries).map((r) => r.person.handle);
  const more = names.length - SHOWN;
  return `${heading}: ${names.slice(0, SHOWN).join(", ")}${more > 0 ? ` and ${more} more` : ""}.`;
}
