// Whom to ask about a service account: one person, or one group, found by
// name. What is picked is shown in place of the search until it is changed.
import { createResource, Show } from "solid-js";
import { listGroups } from "../api/client";
import { counted, namesAGroup, peopleCount } from "../approvers";
import { Field } from "./Field";
import PrincipalSearch from "./PrincipalSearch";

export default function ContactPick(props: {
  org: string;
  /** A person's handle or a group's id. */
  value: string | null;
  onValue: (contact: string | null) => void;
}) {
  const [groups] = createResource(
    () => props.org,
    (org) => listGroups(org).catch(() => null),
  );
  const named = (ref: string) =>
    namesAGroup(ref) ? ((groups() ?? []).find((g) => g.id === ref)?.name ?? ref) : ref;
  return (
    <Field
      label="Contact"
      required
      help="The person or group to ask about it. They need access to the org. Being the contact gives no access."
    >
      <Show
        when={props.value}
        fallback={
          <PrincipalSearch
            org={props.org}
            placeholder="Find a person or a group"
            groups={(groups() ?? []).map((g) => ({
              id: g.id,
              name: g.name,
              note: `group · ${peopleCount(counted(g).length)}`,
            }))}
            onPick={props.onValue}
            onPickGroup={props.onValue}
          />
        }
      >
        {(ref) => (
          <div class="secrets-actions">
            <span class="mono">{named(ref())}</span>
            <button class="btn btn-ghost btn-sm" type="button" onClick={() => props.onValue(null)}>
              Change
            </button>
          </div>
        )}
      </Show>
    </Field>
  );
}
