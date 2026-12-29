// What a library asks the org for, on its review page and on its own page:
// a table of the secrets and grants, the cloud identities in a section of
// their own, and the lists of the libraries it invokes. Each page passes what
// goes in a row's last cell (a box to tick, Allow, Change).
import { createMemo, For, Show, type JSX } from "solid-js";
import { A } from "@solidjs/router";
import type { CloudIdentity, LibraryPermission, LibraryPermissions } from "../api/client";
import { nameError } from "../cloud-identities";
import {
  LIBRARIES_DOCS,
  identityNames,
  identityRows,
  identityTargets,
  kindLabel,
  noIdentityNote,
  plainRows,
  identityUse,
  usableBeforeApprovalIn,
} from "../library-permissions";
import type { FromRepository } from "../libraries";
import { orgHref } from "../settings-nav";
import Chips from "./Chips";
import { Field, Input, Select } from "./Field";

type Control = (e: LibraryPermission) => JSX.Element;

/** The secrets and grants. */
export function PermissionTable(props: {
  rows: readonly LibraryPermission[];
  label: string;
  /** The last cell of each row; no such column without it. */
  control?: Control;
}) {
  return (
    <div class="table-scroll">
      <table class="table lib-table fold" aria-label={props.label}>
        <thead>
          <tr>
            <th>What</th>
            <th>Why</th>
            <th>Used by</th>
            <th>Needed</th>
            <Show when={props.control}>
              <th />
            </Show>
          </tr>
        </thead>
        <tbody>
          <For each={props.rows}>
            {(e) => (
              <tr>
                <td>
                  <What e={e} />
                </td>
                <td>
                  <Why e={e} />
                </td>
                <td data-th="Used by">
                  <UsedBy e={e} />
                </td>
                <td class="nowrap">{e.optional ? "Optional" : "Required"}</td>
                <Show when={props.control}>{(control) => <td>{control()(e)}</td>}</Show>
              </tr>
            )}
          </For>
        </tbody>
      </table>
    </div>
  );
}

function What(props: { e: LibraryPermission }) {
  return (
    <>
      {kindLabel(props.e.kind)}
      <Show when={props.e.name}>
        {" "}
        <span class="mono">{props.e.name}</span>
      </Show>
      <Show when={props.e.change}>
        {(change) => (
          <>
            {" "}
            <Chips
              chips={[
                change() === "new"
                  ? { label: "new", tone: "motion", title: "The installed version does not ask for it." }
                  : { label: "changed", tone: "motion", title: props.e.changed_because.join(" ") },
              ]}
            />
          </>
        )}
      </Show>
    </>
  );
}

function Why(props: { e: LibraryPermission }) {
  return (
    <>
      {props.e.reason ?? "No reason given"}
      <Show when={props.e.change === "changed"}>
        <div class="subtle">{props.e.changed_because.join(" ")}</div>
      </Show>
    </>
  );
}

function UsedBy(props: { e: LibraryPermission }) {
  return (
    <>
      <span class="mono">{props.e.steps.join(", ")}</span>
      <Show when={props.e.builds_dockerfile}>
        <div class="subtle">Used by a step that builds a Dockerfile.</div>
      </Show>
    </>
  );
}

/** The panel of secrets and grants, with what the list is and who else gets
 *  what it is given. `children` follow the table. */
export function PermissionsPanel(props: {
  p: LibraryPermissions;
  control?: Control;
  children?: JSX.Element;
}) {
  const rows = createMemo(() => plainRows(props.p));
  return (
    <div class="panel">
      <div class="panel-h">
        <span>Permissions</span>
      </div>
      <p class="kv-note kv-lead">
        <Show
          when={props.p.declared}
          fallback="This library has no permissions list. Scarab built this one from its steps."
        >
          What the library asks the org for.
        </Show>{" "}
        <a href={LIBRARIES_DOCS} target="_blank" rel="noreferrer">
          How permissions work
        </a>
      </p>
      <Show when={rows().length > 0} fallback={<p class="kv-note">No secret and no credential.</p>}>
        <PermissionTable rows={rows()} label="Permissions" control={props.control} />
      </Show>
      <Show when={props.p.installed_from_another_repository.length > 0}>
        <p class="kv-note">
          <For each={props.p.installed_from_another_repository}>
            {(name, i) => (
              <>
                {i() > 0 ? ", " : ""}
                <span class="mono">lib:{name}</span>
              </>
            )}
          </For>{" "}
          {props.p.installed_from_another_repository.length === 1 ? "is" : "are"} installed from another repository that
          had this name, and {props.p.installed_from_another_repository.length === 1 ? "loses" : "lose"} each grant and
          cloud identity you give this one.
        </p>
      </Show>
      <Show when={props.p.also_installed_as.length > 0}>
        <p class="kv-note kv-lead">
          Also installed as{" "}
          <For each={props.p.also_installed_as}>
            {(name, k) => (
              <>
                {k() > 0 ? ", " : ""}
                <span class="mono">lib:{name}</span>
              </>
            )}
          </For>
          : it receives the same.
        </p>
      </Show>
      {props.children}
    </div>
  );
}

/** The cloud identities, one block each. Nothing when the library asks for
 *  none. */
export function IdentitiesPanel(props: { p: LibraryPermissions; control: Control }) {
  const rows = createMemo(() => identityRows(props.p));
  return (
    <Show when={rows().length > 0}>
      <div class="panel">
        <div class="panel-h">
          <span>Cloud identities</span>
        </div>
        <p class="kv-note kv-lead">
          The org's identity each one stands for, which lets the library's steps act as a role in a cloud.
        </p>
        <dl class="kv">
          <For each={rows()}>
            {(e) => (
              <>
                <dt>
                  <span class="mono">{e.name}</span>
                </dt>
                <dd>
                  <p class="lib-ask">
                    {e.reason ?? "No reason given"} · used by <span class="mono">{e.steps.join(", ")}</span> ·{" "}
                    {e.optional ? "optional" : "required"}
                    <Show when={e.change}>
                      {(change) => (
                        <>
                          {" "}
                          <Chips
                            chips={[
                              {
                                label: change(),
                                tone: "motion",
                                title:
                                  change() === "new"
                                    ? "The installed version does not ask for it."
                                    : e.changed_because.join(" "),
                              },
                            ]}
                          />
                        </>
                      )}
                    </Show>
                  </p>
                  <Show when={e.change === "changed"}>
                    <p class="lib-ask subtle">{e.changed_because.join(" ")}</p>
                  </Show>
                  <Show when={e.builds_dockerfile}>
                    <p class="lib-ask subtle">Used by a step that builds a Dockerfile.</p>
                  </Show>
                  {props.control(e)}
                </dd>
              </>
            )}
          </For>
        </dl>
      </div>
    </Show>
  );
}

/** Picks one of the org's identity names, or none. With no identity in the
 *  org, or a list that could not be read, it takes a name typed. */
export function IdentityPicker(props: {
  org: string;
  entry: LibraryPermission;
  value: string;
  onValue: (name: string) => void;
  /** The org's identities; `undefined` while they load. */
  identities: readonly CloudIdentity[] | undefined;
  /** Why they could not be read. */
  failure?: string;
  /** The library that asks. */
  library: FromRepository;
}) {
  const names = createMemo(() => identityNames(props.identities ?? []));
  const unknown = () => props.value !== "" && !names().some((n) => n.name === props.value);
  const note = () => {
    if (props.value === "") return noIdentityNote(props.entry);
    const use = identityUse(props.value, props.identities ?? [], props.library);
    const name = <span class="mono">{props.value}</span>;
    if (use === "undefined") {
      return props.identities && !props.failure ? "No identity of this name is defined in the org yet." : undefined;
    }
    if (use === "only") return <>Only steps of this library can use {name}.</>;
    if (use === "other") return <>{name} is limited to another library, so this library's steps do not get it.</>;
    if (use === "some_other") {
      return <>{name} is limited to another library in some scopes, where this library's steps do not get it.</>;
    }
    return (
      <>
        {use.others} can use {name} too. Limit it to this library under{" "}
        <A href={orgHref(props.org, "cloud-identities")}>Cloud identities</A>.
      </>
    );
  };
  // The Pipeline picks the target, so approving the identity approves them all.
  const Targets = () => (
    <Show when={identityTargets(props.value, props.identities ?? [])}>
      {(targets) => (
        <p class="lib-ask">
          <span class="mono">{props.value}</span> has targets: {targets()}. The library's steps can use any of
          them, and any added later. The Pipeline picks one where it invokes the library, with{" "}
          <span class="mono">
            targets: {"{"} {props.entry.name}: {"<target>"} {"}"}
          </span>
          .
        </p>
      )}
    </Show>
  );
  const BeforeApproval = () => (
    <Show when={usableBeforeApprovalIn(props.value, props.identities ?? [])}>
      {(where) => (
        <p class="lib-ask">
          <span class="mono">{props.value}</span> is usable before approval in {where()}: there, the library's steps
          get it before anyone approves.
        </p>
      )}
    </Show>
  );
  const label = () => (
    <>
      Identity for <span class="mono">{props.entry.name}</span>
    </>
  );
  return (
    <Show
      when={!props.failure && (!props.identities || names().length > 0)}
      fallback={
        <>
          <Show
            when={props.failure}
            fallback={
              <p class="lib-ask">
                No cloud identities yet. <A href={orgHref(props.org, "cloud-identities")}>Create one</A>, or type the
                name it will have.
              </p>
            }
          >
            <p class="lib-ask error">Could not list the org's cloud identities: {props.failure}. Type the name.</p>
          </Show>
          <Field label={label()} help={note()} error={nameError(props.value)}>
            <Input mono value={props.value} onValue={props.onValue} placeholder="ecr-push" />
          </Field>
        </>
      }
    >
      <Field label={label()} help={note()}>
        <Select value={props.value} onValue={props.onValue}>
          <option value="">None</option>
          <Show when={unknown()}>
            <option value={props.value}>{props.value} · not defined</option>
          </Show>
          <For each={names()}>
            {(n) => (
              <option value={n.name}>
                {n.name} · {n.where}
              </option>
            )}
          </For>
        </Select>
      </Field>
      <Targets />
      <BeforeApproval />
    </Show>
  );
}

/** The lists of the libraries this one invokes. Read-only: each is reviewed
 *  and given its permissions on its own page. */
export function InnerLibraries(props: {
  p: LibraryPermissions;
  href: (library: string) => string | null;
  /** The org's identities, for what a nested library's cannot do. */
  identities: readonly CloudIdentity[] | undefined;
}) {
  // Only a library the Pipeline invokes itself can be given a target.
  const noTarget = (l: { entries: readonly LibraryPermission[] }) =>
    l.entries.some((e) => e.kind === "cloud_identity" && e.identity && identityTargets(e.identity, props.identities ?? []));
  return (
    <For each={props.p.inner}>
      {(l) => (
        <div class="panel">
          <div class="panel-h">
            <span>
              Through{" "}
              <Show when={props.href(l.library)} fallback={<span class="mono">lib:{l.library}</span>}>
                {(href) => (
                  <A class="mono" href={href()}>
                    lib:{l.library}
                  </A>
                )}
              </Show>
            </span>
          </div>
          <Show when={l.installed} fallback={<p class="kv-note kv-lead">Not installed.</p>}>
            <Show
              when={l.entries.length > 0}
              fallback={<p class="kv-note kv-lead">It asks the org for nothing.</p>}
            >
              <PermissionTable
                rows={l.entries}
                label={`Permissions of lib:${l.library}`}
                control={(e) => (
                  <span class="subtle">
                    {e.kind === "secret"
                      ? "Read when the step starts"
                      : e.kind === "cloud_identity"
                        ? (e.identity ?? "None chosen")
                        : e.held
                          ? "Allowed"
                          : "Not allowed"}
                  </span>
                )}
              />
              <Show when={noTarget(l)}>
                <p class="kv-note">
                  Its cloud identity has targets, and a Pipeline cannot give one here. Invoke{" "}
                  <span class="mono">lib:{l.library}</span> from the Pipeline.
                </p>
              </Show>
            </Show>
          </Show>
        </div>
      )}
    </For>
  );
}
