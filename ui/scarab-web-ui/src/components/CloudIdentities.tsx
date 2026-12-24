// Cloud identities at the scopes a page holds: Org settings › Cloud
// identities lists the Org and Environment scopes, a repository's Settings ›
// Cloud identities its Project and Environment+Project scopes, and an
// Environment's page every identity defined for it, the Org's and each
// Project's. One row per identity with its id, which the cloud's trust rule
// pins, so it can be copied. Org settings also shows the trust material a
// cloud is given once.
//
// An identity of a Project in an Environment the Project may no longer
// deploy into stays listed, marked as not used. With no trust material the
// server has no signing keys, and each page says identities are off. Reading
// a repository's list needs Administer on it: anyone else reads who can, and
// gets no New cloud identity.
import { createResource, createSignal, For, Show } from "solid-js";
import {
  deleteCloudIdentity,
  getCloudIdentityTrust,
  isForbidden,
  listCloudIdentities,
  listEnvironments,
  listOrgEnvironments,
  type CloudIdentity,
} from "../api/client";
import {
  CLOUD_IDENTITIES_DOCS,
  identityEnvironment,
  jwksText,
  mayChange,
  notUsedReason,
  onlyProject,
  onOrgPage,
  sortIdentities,
  type EnvironmentChoice,
} from "../cloud-identities";
import { absTime, relTime } from "../fmt";
import { me } from "../session";
import { administers } from "../settings-nav";
import CloudIdentityDialog, { ServiceAccountNote } from "./CloudIdentityDialog";
import ConfirmDestructive from "./ConfirmDestructive";
import CopyButton from "./CopyButton";
import Icon from "./Icon";
import Pill from "./Pill";

/** The Environments a page's identities can be defined in. */
async function pageEnvironments(org: string, project: string | undefined): Promise<string[]> {
  if (project === undefined) return ((await listOrgEnvironments(org)) ?? []).map((e) => e.name).sort();
  return (await listEnvironments(org, project)).map((e) => e.name).sort();
}

/** What reading a page's identities gave. `no-store`: this server has no
 *  cloud identity store. */
type IdentitiesRead =
  | { state: "list"; rows: CloudIdentity[] }
  | { state: "no-store" }
  | { state: "forbidden" }
  | { state: "failed" };

export default function CloudIdentities(props: {
  org: string;
  /** The repository's Project; none is the Org's own list. */
  project?: string;
  /** The Environment whose page this is: every identity defined for it, and
   *  a new one is defined for it. */
  environment?: string;
}) {
  const isOrg = () => props.project === undefined && props.environment === undefined;
  /** What the list is of, as its sentences name it. */
  const owner = () => {
    if (props.environment !== undefined) return { of: "this environment's", in: "for this environment" };
    if (props.project !== undefined) return { of: "this repository's", in: "for this repository" };
    return { of: "the org's", in: "in the org" };
  };
  // Only an org admin defines, changes or deletes an identity in an
  // Environment; the server refuses anyone else.
  const orgAdmin = () => administers(me(), props.org);
  const [environments, { refetch: readEnvironments }] = createResource(
    () =>
      props.environment === undefined && orgAdmin() ? { org: props.org, project: props.project } : false,
    (k) => pageEnvironments(k.org, k.project),
  );
  // Never reads the resource's value while it holds an error: that throws.
  const environmentChoice = (): EnvironmentChoice => {
    if (props.environment !== undefined) return { state: "fixed", name: props.environment };
    if (!orgAdmin()) return { state: "org-admin" };
    if (environments.state === "ready") return { state: "ready", names: environments() ?? [] };
    if (environments.error) {
      return {
        state: "failed",
        why: String(environments.error.message ?? environments.error),
        retrying: environments.loading,
        retry: () => void readEnvironments(),
      };
    }
    return { state: "loading" };
  };
  // The read never throws: a resource in its error state throws wherever it
  // is used.
  const [identities, { refetch }] = createResource(
    () => ({ org: props.org, project: props.project, environment: props.environment }),
    async (k): Promise<IdentitiesRead> => {
      try {
        const list = await listCloudIdentities(k.org, k.project);
        if (list === null) return { state: "no-store" };
        const onPage = (i: CloudIdentity) => {
          if (k.environment !== undefined) return i.environment === k.environment;
          return k.project !== undefined || onOrgPage(i);
        };
        return { state: "list", rows: sortIdentities(list.filter(onPage)) };
      } catch (e) {
        return { state: isForbidden(e) ? "forbidden" : "failed" };
      }
    },
  );
  // No trust material: the server has no signing keys, so a Run whose Steps
  // ask for an identity is refused. A trust read that failed says nothing.
  const [trust] = createResource(() => getCloudIdentityTrust().catch(() => undefined));
  // `latest` keeps the rows on screen while a write refetches them.
  const read = () => identities.latest;
  const rows = () => {
    const r = read();
    return r?.state === "list" ? r.rows : [];
  };
  const noStore = () => read()?.state === "no-store";
  const forbidden = () => read()?.state === "forbidden";
  const off = () => trust() === null || noStore();
  // The install gives every Step a ServiceAccount, which one that asks for an
  // identity runs without: said here and in the dialog, before anyone writes
  // the `identities:` that loses it.
  const losesAccount = () => trust()?.steps_lose_service_account === true;

  const [creating, setCreating] = createSignal(false);
  const [editing, setEditing] = createSignal<CloudIdentity | null>(null);
  const [deleting, setDeleting] = createSignal<CloudIdentity | null>(null);

  return (
    <div class="panel">
      <div class="panel-h">
        <span>
          {isOrg() ? `Cloud identities · ${props.org}` : "Cloud identities"}{" "}
          <Show when={rows().length > 0}>
            <span class="tok-count">{rows().length}</span>
          </Show>
        </span>
        {/* Once the list has answered: until then nobody knows whether the
            caller may add to it. */}
        <Show when={read() && !noStore() && !forbidden()}>
          <button class="btn btn-primary btn-sm" type="button" onClick={() => setCreating(true)}>
            <Icon icon="plus" size={14} /> New cloud identity
          </button>
        </Show>
      </div>
      <div class="secrets-body">
        <Show when={forbidden()}>
          <p class="empty">
            Only an admin of {props.project === undefined ? props.org : "this repository"} can see and
            change its cloud identities.
          </p>
        </Show>
        <Show when={read()?.state === "failed"}>
          <p class="error">Could not load {owner().of} cloud identities.</p>
        </Show>
        <Show when={off() && !forbidden()}>
          <OffNote />
        </Show>
        <Show when={losesAccount() && !forbidden()}>
          <p class="plg-warn" role="status">
            <Icon icon="alert-triangle" size={12} /> <ServiceAccountNote />
          </p>
        </Show>
        <Show when={read()} fallback={<p class="empty">loading…</p>}>
          <Show when={!noStore() && !forbidden()}>
            <Show
              when={rows().length > 0}
              fallback={
                <Show when={read()?.state === "list" && !off()}>
                  <p class="empty">
                    No cloud identities {owner().in} yet. A cloud identity lets a Step that asks for it
                    by name act as one role in an outside cloud, such as an AWS role or a GCP service
                    account.{" "}
                    <a href={CLOUD_IDENTITIES_DOCS} target="_blank" rel="noreferrer">
                      How cloud identities work
                    </a>
                  </p>
                </Show>
              }
            >
              <IdentityTable
                label={isOrg() ? `Cloud identities of ${props.org}` : "Cloud identities"}
                namesProject={props.project === undefined}
                rows={rows()}
                orgAdmin={orgAdmin()}
                onEdit={setEditing}
                onDelete={setDeleting}
              />
            </Show>
            <p class="subtle">
              <small>
                A Step gets an identity only when it lists its name under <code>identities:</code>,
                from the most specific scope that defines it. One given to a library is refused to every
                other Step. The cloud's trust rule pins the id.
              </small>
            </p>
          </Show>
        </Show>
      </div>

      <Show when={creating()}>
        <CloudIdentityDialog
          org={props.org}
          project={props.project}
          environment={environmentChoice()}
          losesServiceAccount={losesAccount()}
          onClose={() => setCreating(false)}
          onSaved={() => void refetch()}
        />
      </Show>
      <Show when={editing()}>
        {(identity) => (
          <CloudIdentityDialog
            org={props.org}
            project={props.project}
            environment={environmentChoice()}
            losesServiceAccount={losesAccount()}
            identity={identity()}
            onClose={() => setEditing(null)}
            onSaved={() => void refetch()}
          />
        )}
      </Show>
      <Show when={deleting()}>
        {(identity) => (
          <ConfirmDestructive
            title={`Delete ${identity().name}?`}
            purpose="Steps that ask for it get none from the next launch. Credentials already signed for it work until they expire."
            eyebrow={`${identity().project ? `${props.org}/${identity().project}` : props.org} · Environment: ${identityEnvironment(identity())} · cloud identities`}
            name={identity().name}
            confirmLabel="Delete cloud identity"
            busyLabel="Deleting…"
            onConfirm={async () => {
              await deleteCloudIdentity(props.org, identity().id);
              await refetch();
            }}
            onClose={() => setDeleting(null)}
          >
            <p>
              A new identity of the same name gets a new id, so the cloud's trust rule would have to
              change to trust it.
            </p>
          </ConfirmDestructive>
        )}
      </Show>
    </div>
  );
}

/** One row per identity: name, form, what it serves, its Environment, who may
 *  have it, id, last change.
 *  A row in an Environment offers edit and delete to an org admin only. */
function IdentityTable(props: {
  label: string;
  /** The Org's and an Environment's pages, which name the Project of a
   *  Project's identity. */
  namesProject: boolean;
  rows: readonly CloudIdentity[];
  orgAdmin: boolean;
  onEdit: (i: CloudIdentity) => void;
  onDelete: (i: CloudIdentity) => void;
}) {
  return (
    <div class="tok-table-scroll">
      <table class="table tok-table" aria-label={props.label}>
        <thead>
          <tr>
            <th>Name</th>
            <th>Audience or plugin</th>
            <th>Environment</th>
            <th>Given to</th>
            <th>Id</th>
            <th>Updated</th>
            <th />
          </tr>
        </thead>
        <tbody>
          <For each={props.rows}>
            {(i) => (
              <tr>
                <td class="nw">
                  <span class="tok-name">{i.name}</span>
                  <span class="chips">
                    <Pill title={i.form === "token" ? "a signed token file in the Step" : "exchanged by a plugin"}>
                      {i.form}
                    </Pill>
                    <Show when={notUsedReason(i)}>
                      {(why) => (
                        <Pill tone="warn" look="dotted" title={why()}>
                          not used
                        </Pill>
                      )}
                    </Show>
                  </span>
                </td>
                <td>
                  <span class="mono ci-serves" title={(i.form === "token" ? i.audience : i.plugin) ?? undefined}>
                    {i.form === "token" ? i.audience : i.plugin}
                  </span>
                </td>
                <td classList={{ nw: !notUsedReason(i) }}>
                  <span classList={{ mono: !!i.environment }}>{identityEnvironment(i)}</span>
                  <Show when={props.namesProject && onlyProject(i)}>
                    {(only) => (
                      <div class="subtle">
                        <small>{only()}</small>
                      </div>
                    )}
                  </Show>
                  <Show when={notUsedReason(i)}>
                    {(why) => (
                      <div class="subtle">
                        <small>{why()}</small>
                      </div>
                    )}
                  </Show>
                </td>
                <td>
                  <Show when={i.only_library} fallback="any step that asks">
                    {(l) => (
                      <span
                        class="mono ci-library"
                        title={`Only steps of the library ${l().source}, repository id ${l().repository_id}`}
                      >
                        {l().source}
                      </span>
                    )}
                  </Show>
                </td>
                <td class="nw">
                  <span class="mono">{i.id}</span>{" "}
                  <CopyButton text={i.id} aria-label={`Copy the id of ${i.name}`} />
                </td>
                <td class="nw" title={absTime(i.updated_at)}>
                  {relTime(i.updated_at)}
                </td>
                <td class="nw">
                  <Show
                    when={mayChange(i, props.orgAdmin)}
                    fallback={<span class="subtle" title="Only an org admin changes an identity in an Environment.">org admin</span>}
                  >
                    <button
                      class="btn btn-ghost btn-sm"
                      type="button"
                      aria-label={`Edit ${i.name}`}
                      onClick={() => props.onEdit(i)}
                    >
                      edit
                    </button>
                    <button
                      class="btn btn-danger btn-sm"
                      type="button"
                      aria-label={`Delete ${i.name}`}
                      onClick={() => props.onDelete(i)}
                    >
                      Delete
                    </button>
                  </Show>
                </td>
              </tr>
            )}
          </For>
        </tbody>
      </table>
    </div>
  );
}

/** What a page says when the server has no signing keys. */
function OffNote() {
  return (
    <p class="empty">
      Cloud identities are off: this server has no signing keys, so Steps cannot get identities,
      and a Run whose Steps ask for one is refused. An operator mounts the keys from a Kubernetes
      Secret.{" "}
      <a href={CLOUD_IDENTITIES_DOCS} target="_blank" rel="noreferrer">
        How cloud identities work
      </a>
    </p>
  );
}

/** Org settings: the issuer, JWKS and CA bundle a cloud is given once to
 *  trust this install's credentials. Public material, no key. */
export function TrustMaterial() {
  const [trust] = createResource(() => getCloudIdentityTrust());
  return (
    <div class="panel">
      <div class="panel-h">
        <span>Trust material</span>
      </div>
      <div class="secrets-body">
        <Show when={!trust.loading} fallback={<p class="empty">loading…</p>}>
          <Show when={!trust.error} fallback={<p class="error">Could not load the trust material.</p>}>
            <Show
              when={trust()}
              fallback={<p class="empty">No trust material: this server has no signing keys.</p>}
            >
              {(t) => (
                <>
                  <p>
                    Upload these to the cloud once, for every identity of this install. Nothing is
                    fetched from Scarab.
                  </p>
                  <dl class="kv">
                    <dt>Issuer</dt>
                    <dd>
                      <span class="mono">{t().issuer}</span>{" "}
                      <CopyButton text={t().issuer} aria-label="Copy the issuer" />
                    </dd>
                    <dt>JWKS</dt>
                    <dd>
                      For clouds that take tokens (a GCP workload identity provider, Vault).{" "}
                      <CopyButton text={jwksText(t().jwks)} label="Copy JWKS" reveal />
                    </dd>
                    <dt>CA bundle</dt>
                    <dd>
                      For clouds that take certificates (an AWS Roles Anywhere trust anchor).{" "}
                      <CopyButton text={t().ca_bundle_pem} label="Copy CA bundle" reveal />
                    </dd>
                  </dl>
                </>
              )}
            </Show>
          </Show>
        </Show>
      </div>
    </div>
  );
}
