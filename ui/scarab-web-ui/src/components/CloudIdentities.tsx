// Cloud identities at the scopes a page holds: Org settings › Cloud
// identities lists the Org and Environment scopes, a repository's Settings ›
// Cloud identities its Project and Environment+Project scopes, and an
// Environment's page every identity defined for it, the Org's and each
// Project's. One row per identity: its name, Environment, who may have it
// and its last change. Opened, a row shows what it serves and its id, which
// the cloud's trust rule pins, so it can be copied. Org settings also shows
// the trust material a cloud is given once.
//
// In Org settings the page title names the list and holds its button; in a
// repository's Settings and on an Environment's page the panel has its own
// heading.
//
// An identity of a Project in an Environment the Project may no longer
// deploy into stays listed, marked as not used. With no trust material the
// server has no signing keys, and each page says identities are off. Reading
// a repository's list needs Administer on it: anyone else reads who can, and
// gets no New cloud identity.
import { createResource, createSignal, createUniqueId, For, Show } from "solid-js";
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
  heldTargets,
  type EnvironmentChoice,
} from "../cloud-identities";
import { absTime, relTime } from "../fmt";
import { me } from "../session";
import { administers } from "../settings-nav";
import CloudIdentityDialog, { ServiceAccountNote } from "./CloudIdentityDialog";
import ConfirmDestructive from "./ConfirmDestructive";
import CopyButton from "./CopyButton";
import { DetailRow, DetailRows, RowAction } from "./DetailRows";
import Icon from "./Icon";
import PageAction from "./PageAction";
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

  // Once the list has answered: until then nobody knows whether the caller
  // may add to it.
  const NewButton = () => (
    <Show when={read() && !noStore() && !forbidden()}>
      <button class="btn btn-primary btn-sm" type="button" onClick={() => setCreating(true)}>
        <Icon icon="plus" size={14} /> New cloud identity
      </button>
    </Show>
  );
  /** Something to say above the table, or in place of it. */
  const says = () => read()?.state !== "list" || off() || losesAccount() || rows().length === 0;

  return (
    <div class="panel">
      <Show
        when={!isOrg()}
        fallback={
          <PageAction>
            <NewButton />
          </PageAction>
        }
      >
        <div class="panel-h">
          <span>
            Cloud identities{" "}
            <Show when={rows().length > 0}>
              <span class="tok-count">{rows().length}</span>
            </Show>
          </span>
          <NewButton />
        </div>
      </Show>
      <Show when={says()}>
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
            <Show when={read()?.state === "list" && rows().length === 0 && !off()}>
              <p class="empty">
                No cloud identities {owner().in} yet. A cloud identity lets a Step that asks for it by
                name act as one role in an outside cloud, such as an AWS role or a GCP service
                account.{" "}
                <a href={CLOUD_IDENTITIES_DOCS} target="_blank" rel="noreferrer">
                  How cloud identities work
                </a>
              </p>
            </Show>
          </Show>
        </div>
      </Show>
      <Show when={rows().length > 0}>
        <IdentityTable
          label={isOrg() ? `Cloud identities of ${props.org}` : "Cloud identities"}
          namesProject={props.project === undefined}
          rows={rows()}
          orgAdmin={orgAdmin()}
          onEdit={setEditing}
          onDelete={setDeleting}
        />
      </Show>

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

/** One row per identity: name, Environment, who may have it, last change. The
 *  row opens on what it serves and its id. A row in an Environment offers
 *  Edit and Delete to an org admin only. */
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
  // Open rows by id: a write reads the list again, and each stays open.
  const [open, setOpen] = createSignal<ReadonlySet<string>>(new Set());
  const toggle = (id: string) =>
    setOpen((was) => {
      const next = new Set(was);
      if (!next.delete(id)) next.add(id);
      return next;
    });
  return (
    <table class="envt ci-table" aria-label={props.label}>
      <thead>
        <tr>
          <th class="ci-name">Name</th>
          <th class="ci-env">Environment</th>
          <th class="wide-col">Given to</th>
          <th class="ci-updated wide-col">Updated</th>
          <th class="ci-acts">
            <span class="sr-only">Actions</span>
          </th>
        </tr>
      </thead>
      <tbody>
        <For each={props.rows}>
          {(i) => (
            <IdentityRow
              identity={i}
              namesProject={props.namesProject}
              mayChange={mayChange(i, props.orgAdmin)}
              expanded={open().has(i.id)}
              onToggle={() => toggle(i.id)}
              onEdit={() => props.onEdit(i)}
              onDelete={() => props.onDelete(i)}
            />
          )}
        </For>
      </tbody>
    </table>
  );
}

function IdentityRow(props: {
  identity: CloudIdentity;
  namesProject: boolean;
  mayChange: boolean;
  expanded: boolean;
  onToggle: () => void;
  onEdit: () => void;
  onDelete: () => void;
}) {
  const i = () => props.identity;
  const targets = () => heldTargets(i());
  const detailId = createUniqueId();
  const onKey = (e: KeyboardEvent) => {
    // Only the row itself: Enter on Edit opens the dialog.
    if (e.target !== e.currentTarget) return;
    if (e.key === "Enter" || e.key === " ") {
      e.preventDefault();
      props.onToggle();
    }
  };
  const GivenTo = () => (
    <Show when={i().only_library} fallback="Any step">
      {(l) => (
        <span class="mono" title={`Only steps of this library, repository id ${l().repository_id}`}>
          {l().source}
        </span>
      )}
    </Show>
  );
  const Updated = () => <span title={absTime(i().updated_at)}>{relTime(i().updated_at)}</span>;
  return (
    <>
      <tr
        class="envt-row"
        tabindex="0"
        aria-expanded={props.expanded}
        aria-controls={props.expanded ? detailId : undefined}
        onClick={props.onToggle}
        onKeyDown={onKey}
      >
        <td>
          <div class="envt-who">
            <span class="envt-chev" aria-hidden="true">
              <Icon icon={props.expanded ? "chevron-down" : "chevron-right"} size={14} />
            </span>
            <span>
              <span class="tok-name">{i().name}</span>{" "}
              <Show when={i().usable_before_approval}>
                <Pill tone="warn" title="Steps get it before anyone approves the Run.">
                  before approval
                </Pill>{" "}
              </Show>
              <Show when={notUsedReason(i())}>
                {(why) => (
                  <Pill tone="warn" look="dotted" title={why()}>
                    not used
                  </Pill>
                )}
              </Show>
            </span>
          </div>
        </td>
        <td>
          <span classList={{ mono: !!i().environment }}>{identityEnvironment(i())}</span>
          <Show when={props.namesProject && onlyProject(i())}>
            {(only) => <div class="subtle">{only()}</div>}
          </Show>
        </td>
        <td class="wide-col">
          <GivenTo />
        </td>
        <td class="wide-col">
          <Updated />
        </td>
        {/* The actions do not open the row. */}
        <td onClick={(e) => e.stopPropagation()}>
          <span class="ci-actions">
            <Show when={props.mayChange} fallback={<span class="subtle">Org admins only</span>}>
              <RowAction aria-label={`Edit ${i().name}`} onClick={props.onEdit}>
                Edit
              </RowAction>
              <RowAction aria-label={`Delete ${i().name}`} onClick={props.onDelete}>
                Delete
              </RowAction>
            </Show>
          </span>
        </td>
      </tr>
      <Show when={props.expanded}>
        <tr class="envt-detail" id={detailId}>
          <td colspan="5">
            <Show when={notUsedReason(i())}>{(why) => <p class="envt-note">{why()}</p>}</Show>
            <dl class="kv">
              <dt>Id</dt>
              <dd>
                <span class="mono">{i().id}</span>{" "}
                <CopyButton text={i().id} aria-label={`Copy the id of ${i().name}`} />
              </dd>
              <Show when={i().environment}>
                <dt>Approval</dt>
                <dd>
                  {i().usable_before_approval
                    ? "Not needed: steps get it before anyone approves. Its credentials say so to the cloud."
                    : "Needed where the Environment has approvers."}
                </dd>
              </Show>
              <dt>Form</dt>
              <dd>{i().form}</dd>
              <Show when={i().form === "certificate" || targets().length === 0}>
                <dt>{i().form === "token" ? "Audience" : "Plugin"}</dt>
                <dd class="m">{i().form === "token" ? i().audience : i().plugin}</dd>
              </Show>
              <Show when={targets().length > 0}>
                <dt>Targets</dt>
                <dd>
                  <For each={targets()}>
                    {(t) => (
                      <div>
                        <span class="mono">{t.name}</span>
                        <Show when={t.audience}>
                          {" "}
                          · <span class="mono">{t.audience}</span>
                        </Show>
                      </div>
                    )}
                  </For>
                  <div class="subtle">A step gets credentials for the target its Pipeline names.</div>
                </dd>
              </Show>
              {/* The two columns a phone has no room for. */}
              <dt class="narrow-row">Given to</dt>
              <dd class="narrow-row">
                <GivenTo />
              </dd>
              <dt class="narrow-row">Updated</dt>
              <dd class="narrow-row">
                <Updated />
              </dd>
            </dl>
          </td>
        </tr>
      </Show>
    </>
  );
}

/** What a page says when the server has no signing keys. */
function OffNote() {
  return (
    <p class="empty">
      Cloud identities are off: this server has no signing keys. A Run whose Steps ask for one is
      refused. An operator mounts the keys from a Kubernetes Secret.{" "}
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
        <span class="subtle">Uploaded to the cloud once, for every identity</span>
      </div>
      <Show
        when={!trust.loading && !trust.error && trust()}
        fallback={
          <div class="secrets-body">
            <Show when={!trust.loading} fallback={<p class="empty">loading…</p>}>
              <Show when={trust.error} fallback={<p class="empty">None: this server has no signing keys.</p>}>
                <p class="error">Could not load the trust material.</p>
              </Show>
            </Show>
          </div>
        }
      >
        {(t) => (
          <DetailRows>
            <DetailRow label="Issuer" action={<CopyButton text={t().issuer} label="Copy issuer" />}>
              <span class="mono">{t().issuer}</span>
            </DetailRow>
            <DetailRow
              label="JWKS"
              note="A GCP workload identity provider, Vault"
              action={<CopyButton text={jwksText(t().jwks)} label="Copy JWKS" reveal />}
            >
              For clouds that take tokens
            </DetailRow>
            <DetailRow
              label="CA bundle"
              note="An AWS Roles Anywhere trust anchor"
              action={<CopyButton text={t().ca_bundle_pem} label="Copy CA bundle" reveal />}
            >
              For clouds that take certificates
            </DetailRow>
          </DetailRows>
        )}
      </Show>
    </div>
  );
}
