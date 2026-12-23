// One installed library's page, `/orgs/<org>/settings/libraries/<id>/manage`,
// inside the settings frame with Libraries marked in the sidebar. The id is
// the installation's; an upgrade keeps it.
//
// It holds everything done to the installation: its version, the ref and
// commit it was fetched at, and its source,
// Upgrade (the install dialog with the source filled in, then the review
// page), what it asks the org for with Allow or Stop on each credential, its
// cloud identities with Change and Clear, yanking the installed version, the
// yanked versions of this library with Lift yank on each, and Remove, which
// asks for the name to be typed. Allowing, choosing an identity and lifting a
// yank ask for a step-up; stopping, clearing, yanking and removing tighten
// and ask for nothing. After an upgrade the review page sends the version it
// replaced along, and this page offers to yank it.
//
// The server keeps one version per installation and no history of earlier
// ones. A yank keeps its version, so the yanked versions table lists earlier
// versions too: every yank of this library's name, read from the org's
// yanks, the installed version's marked.
import { createMemo, createResource, createSignal, For, Match, Show, Switch, type JSX } from "solid-js";
import { A, useLocation, useNavigate, useParams } from "@solidjs/router";
import {
  chooseLibraryIdentity,
  clearLibraryIdentity,
  getLibraryInstallation,
  identitiesToPick,
  listLibraries,
  removeLibrary,
  trustLibrarySource,
  untrustLibrarySource,
  unyankLibrary,
  yankImpact,
  yankLibrary,
  type LibraryInstallation,
  type LibraryPermission,
  type OrgLibraries,
  type TrustGrant,
} from "../api/client";
import {
  fetchedAt,
  impactRunLabel,
  libraryChips,
  libraryId,
  libraryManageHref,
  shortHash,
  grantLabel,
  untrustEffect,
  trustCovers,
  trustKey,
  versionLabel,
  yankButtonLabel,
  yankImpactLine,
  yankReasonError,
  yanksOfLibrary,
} from "../libraries";
import { nameError } from "../cloud-identities";
import { grantOf } from "../library-permissions";
import { absTime, relTime } from "../fmt";
import { decodeParam, orgHref } from "../settings-nav";
import { SettingsCrumbs, SettingsFrame } from "./Settings";
import Chips from "../components/Chips";
import FetchedAt from "../components/FetchedAt";
import BusyButton, { useAction, useBusy } from "../components/BusyButton";
import Icon from "../components/Icon";
import InstallLibraryDialog from "../components/LibraryInstall";
import {
  IdentitiesPanel,
  IdentityPicker,
  InnerLibraries,
  PermissionsPanel,
} from "../components/LibraryPermissions";
import Modal, { ModalMessage } from "../components/Modal";
import ConfirmDestructive, { ConfirmAction } from "../components/ConfirmDestructive";
import { Checkbox, Field, Textarea } from "../components/Field";

/** `/orgs/:org/settings/libraries/:id/manage`. */
export default function LibraryManage() {
  const params = useParams<{ org: string; id: string }>();
  const org = () => decodeParam(params.org);
  const id = () => decodeParam(params.id);
  const key = createMemo(() => JSON.stringify([org(), id()]));
  return (
    <SettingsFrame kind="org" org={org()} section="libraries">
      {/* Keyed: another library in the URL is a new page. */}
      <Show when={key()} keyed>
        {(_key) => <ById org={org()} id={id()} />}
      </Show>
    </SettingsFrame>
  );
}

function ById(props: { org: string; id: string }) {
  const nav = useNavigate();
  const back = () => orgHref(props.org, "libraries");
  const [installed, { refetch: refetchOne }] = createResource(() => getLibraryInstallation(props.org, props.id));
  // The org's trusted sources and yanks, for the tags and the trust panel.
  const [libs, { refetch: refetchAll }] = createResource(() => listLibraries(props.org));
  const lib = () => (installed.error ? undefined : (installed() ?? undefined));
  // While the installation loads the crumb holds a placeholder, not the
  // id; once loading ends without one, the id (the not-found line names it).
  const title = () => {
    const l = lib();
    if (l) return libraryId(l);
    return installed.loading ? "…" : props.id;
  };

  const [notice, setNotice] = createSignal<string | null>(null);
  const [error, setError] = createSignal<string | null>(null);
  const done = (msg: string) => {
    setError(null);
    setNotice(msg);
    void refetchOne();
    void refetchAll();
  };

  return (
    <>
      <SettingsCrumbs
        trail={[{ label: "Libraries", href: back() }, { label: title(), mono: true }]}
        sub={
          <>
            <span class="mono">{props.org}</span> · manage a library
          </>
        }
      />
      <Show when={notice()}>
        <p class="notice-ok">{notice()}</p>
      </Show>
      <Show when={error()}>
        <p class="error">{error()}</p>
      </Show>
      <Show
        when={!installed.error && !libs.error}
        fallback={<p class="error">Could not load the org's libraries.</p>}
      >
        <Show when={(!installed.loading && !libs.loading) || (lib() && libs())} fallback={<p class="empty">loading…</p>}>
          <Show
            when={lib() && libs() ? { l: lib()!, all: libs()! } : undefined}
            fallback={
              <p class="empty">
                There is no library <b class="mono">{props.id}</b> installed in {props.org}.{" "}
                <A href={back()}>All libraries</A>
              </p>
            }
          >
            {(x) => (
              <Installation
                org={props.org}
                lib={x().l}
                libs={x().all}
                onDone={done}
                onError={setError}
                onRemoved={() => nav(back())}
              />
            )}
          </Show>
        </Show>
      </Show>
    </>
  );
}

function Installation(props: {
  org: string;
  lib: LibraryInstallation;
  libs: OrgLibraries;
  onDone: (msg: string) => void;
  onError: (msg: string) => void;
  onRemoved: () => void;
}) {
  const l = () => props.lib;
  const trustOf = (grant: TrustGrant) =>
    props.libs.trusted_sources.find((t) => trustCovers(t, l()) && t.grant === grant);
  /** What the source holds that this version does not ask for. */
  const unasked = () =>
    props.libs.trusted_sources.filter(
      (t) => trustCovers(t, l()) && !l().permissions?.entries.some((e) => e.kind === t.grant),
    );
  /** The grant's entry in the library's list, when it has one. */
  const listed = (grant: TrustGrant) =>
    l().permissions?.declared ? l().permissions?.entries.find((e) => e.kind === grant) : undefined;
  const [upgrading, setUpgrading] = createSignal(false);
  const [trusting, setTrusting] = createSignal<TrustGrant | null>(null);
  const [untrusting, setUntrusting] = createSignal<TrustGrant | null>(null);
  const [choosing, setChoosing] = createSignal<LibraryPermission | null>(null);
  const [clearing, setClearing] = createSignal<LibraryPermission | null>(null);
  const [yanking, setYanking] = createSignal<string | null>(null);
  // The version an upgrade just replaced, until it is yanked or left.
  const location = useLocation<{ replaced?: string }>();
  const [replaced, setReplaced] = createSignal(
    location.state?.replaced !== l().content_hash ? location.state?.replaced : undefined,
  );
  const [removing, setRemoving] = createSignal(false);

  const yanks = () => yanksOfLibrary(props.libs.yanks, l());
  // One request per version; the other versions' buttons stay usable.
  const unyanking = useBusy();
  const unyank = (hash: string) =>
    void unyanking.run(hash, async () => {
      try {
        await unyankLibrary(props.org, hash);
        props.onDone(`Version ${shortHash(hash)} can run again.`);
      } catch (e) {
        props.onError(e instanceof Error ? e.message : "Could not lift the yank.");
      }
    });

  return (
    <>
      <div class="run-toolbar">
        <button class="btn btn-primary btn-sm" onClick={() => setUpgrading(true)}>
          <Icon icon="arrow-up" size={14} /> Upgrade
        </button>
      </div>

      <Section title="Library" aside={<Chips chips={libraryChips(l(), props.libs.trusted_sources)} />}>
        <dl class="kv">
          <dt>Name</dt>
          <dd class="m">{libraryId(l())}</dd>
          <dt>Version</dt>
          <dd>
            <span class="lib-hash" title={l().content_hash}>
              {shortHash(l().content_hash)}
            </span>
          </dd>
          <dt>Ref</dt>
          <dd>
            <FetchedAt v={l()} />
          </dd>
          <dt>Source</dt>
          <dd class="m">{l().source}</dd>
          <dt>Repository id</dt>
          <dd>
            {l().repository_id ??
              "Not recorded. Fetch the library again to record it. If it is still missing after that, remove the library, then fetch and install it again. Pipelines that invoke it do not compile in between."}
          </dd>
          <dt>Installed</dt>
          <dd title={absTime(l().installed_at)}>
            by <span class="mono">{l().installed_by}</span> · {relTime(l().installed_at)}
          </dd>
        </dl>
      </Section>

      <Show when={props.libs.yanks.some((y) => y.content_hash === replaced()) ? undefined : replaced()}>
        {(hash) => (
          <Section
            title="The version it replaced"
            foot={
              <>
                <button class="btn btn-danger btn-sm" onClick={() => setYanking(hash())}>
                  <Icon icon="ban" size={14} /> Yank the replaced version
                </button>
                <button class="btn btn-ghost btn-sm" onClick={() => setReplaced(undefined)}>
                  Leave it
                </button>
              </>
            }
          >
            <p class="kv-note kv-lead">
              Yank <span class="lib-hash">{shortHash(hash())}</span>? Reruns of older Runs still use it, with the
              permissions this source holds.
            </p>
          </Section>
        )}
      </Show>

      <Show
        when={l().permissions}
        fallback={
          <Section title="Permissions">
            <p class="kv-note kv-lead">
              This server cannot read the installed file, so what it asks for is not shown.
            </p>
            <Unasked grants={unasked()} unread onStop={setUntrusting} />
          </Section>
        }
      >
        {(p) => (
          <>
            <PermissionsPanel
              p={p()}
              control={(e) => (
                <Show when={grantOf(e)} fallback={<span class="subtle">Read when the step starts</span>}>
                  {(grant) => (
                    <Show
                      when={trustOf(grant())}
                      fallback={
                        <button
                          class="btn btn-ghost btn-sm"
                          aria-label={`Allow ${grantLabel(grant())}`}
                          onClick={() => setTrusting(grant())}
                        >
                          <Icon icon="key-round" size={14} /> Allow
                        </button>
                      }
                    >
                      {(t) => (
                        <>
                          <span title={absTime(t().trusted_at)}>
                            Allowed by <span class="mono">{t().trusted_by}</span> · {relTime(t().trusted_at)}
                          </span>{" "}
                          <button
                            class="btn btn-ghost btn-sm"
                            aria-label={`Stop ${grantLabel(grant())}`}
                            onClick={() => setUntrusting(grant())}
                          >
                            Stop
                          </button>
                        </>
                      )}
                    </Show>
                  )}
                </Show>
              )}
            >
              <Unasked grants={unasked()} onStop={setUntrusting} />
            </PermissionsPanel>
            <IdentitiesPanel
              p={p()}
              control={(e) => (
                <div class="chips">
                  <Show when={e.identity} fallback={<span>None chosen</span>}>
                    <span class="mono">{e.identity}</span>
                  </Show>
                  <button
                    class="btn btn-ghost btn-sm"
                    aria-label={`${e.identity ? "Change" : "Choose"} the identity for ${e.name}`}
                    onClick={() => setChoosing(e)}
                  >
                    {e.identity ? "Change" : "Choose"}
                  </button>
                  <Show when={e.identity}>
                    <button
                      class="btn btn-ghost btn-sm"
                      aria-label={`Clear the identity for ${e.name}`}
                      onClick={() => setClearing(e)}
                    >
                      Clear
                    </button>
                  </Show>
                </div>
              )}
            />
            <InnerLibraries
              p={p()}
              href={(name) => {
                const inner = props.libs.installations.find((x) => x.name === name);
                return inner ? libraryManageHref(props.org, inner) : null;
              }}
            />
          </>
        )}
      </Show>

      <Section
        title="Yanked versions"
        aside={
          <Show when={yanks().length > 0}>
            <span class="tok-count">{yanks().length}</span>
          </Show>
        }
        foot={
          <Show when={!l().yanked}>
            <button class="btn btn-danger btn-sm" onClick={() => setYanking(l().content_hash)}>
              <Icon icon="ban" size={14} /> Yank this version
            </button>
          </Show>
        }
      >
        <p class="kv-note kv-lead">
          {l().yanked
            ? `The installed version is yanked: it does not run in ${props.org}.`
            : `The installed version is not yanked. Yanking stops it from running in ${props.org}.`}
        </p>
        <Show when={yanks().length > 0}>
          <div class="table-scroll">
            <table class="table lib-table" aria-label="Yanked versions">
              <thead>
                <tr>
                  <th>Version</th>
                  <th>Reason</th>
                  <th class="nowrap">Yanked by</th>
                  <th>When</th>
                  <th />
                </tr>
              </thead>
              <tbody>
                <For each={yanks()}>
                  {(y) => (
                    <tr>
                      <td class="lib-src" title={`${y.source}\n${y.content_hash}`}>
                        {versionLabel(y.source)}
                        <Show when={y.installed}>
                          {" "}
                          <Chips
                            chips={[
                              { label: "installed", tone: "muted", title: "The version installed now" },
                            ]}
                          />
                        </Show>
                      </td>
                      <td>{y.reason}</td>
                      <td class="nowrap">
                        <span class="mono">{y.yanked_by}</span>
                      </td>
                      <td class="nowrap" title={absTime(y.yanked_at)}>
                        {relTime(y.yanked_at)}
                      </td>
                      <td class="acts">
                        <BusyButton
                          class="btn btn-ghost btn-sm"
                          busy={unyanking.busy(y.content_hash)}
                          busyLabel="Lifting yank…"
                          onClick={() => unyank(y.content_hash)}
                        >
                          Lift yank
                        </BusyButton>
                      </td>
                    </tr>
                  )}
                </For>
              </tbody>
            </table>
          </div>
        </Show>
      </Section>

      <Section
        title="Remove"
        danger
        foot={
          <button class="btn btn-danger btn-sm" onClick={() => setRemoving(true)}>
            Remove library
          </button>
        }
      >
        <p class="kv-note kv-lead">Pipelines that invoke it stop compiling until it is installed again.</p>
      </Section>

      <Show when={upgrading()}>
        <InstallLibraryDialog
          org={props.org}
          upgrade
          initial={{ source: l().source, ref: fetchedAt(l()).ref ?? l().resolved_commit, name: l().name }}
          onClose={() => setUpgrading(false)}
        />
      </Show>
      <Show when={yanking()}>
        {(hash) => (
          <YankDialog
            org={props.org}
            library={l()}
            hash={hash()}
            onClose={() => setYanking(null)}
            onYanked={(msg) => {
              if (hash() === replaced()) setReplaced(undefined);
              setYanking(null);
              props.onDone(msg);
            }}
          />
        )}
      </Show>
      <Show when={choosing()}>
        {(entry) => (
          <ChooseIdentityDialog
            org={props.org}
            library={l()}
            entry={entry()}
            onClose={() => setChoosing(null)}
            onChosen={props.onDone}
          />
        )}
      </Show>
      <Show when={clearing()}>
        {(entry) => (
          <ConfirmAction
            eyebrow={`${props.org} · libraries`}
            title={`Clear the cloud identity for ${entry().name}?`}
            purpose={<span class="mono">{trustKey(l().source)}</span>}
            confirmLabel="Clear"
            busyLabel="Clearing…"
            danger
            onConfirm={async () => {
              await clearLibraryIdentity(props.org, trustKey(l().source), entry().name ?? "");
              props.onDone(`${libraryId(l())} has no cloud identity for ${entry().name}.`);
            }}
            onClose={() => setClearing(null)}
          >
            <p>
              {entry().optional
                ? "Its Steps run without a cloud identity from now on, in new Runs and at each launch of a Run created before."
                : "Runs that use this library are refused until you choose one, and so is each launch of a Run created before."}{" "}
              A credential a running Step holds already ends with its own time.
            </p>
          </ConfirmAction>
        )}
      </Show>
      <Show when={removing()}>
        <ConfirmDestructive
          eyebrow={`${props.org} · libraries`}
          title={`Remove ${libraryId(l())}?`}
          purpose="Pipelines that invoke it stop compiling until it is installed again."
          name={libraryId(l())}
          confirmLabel="Remove library"
          busyLabel="Removing library…"
          onConfirm={async () => {
            await removeLibrary(props.org, l());
            props.onRemoved();
          }}
          onClose={() => setRemoving(false)}
        >
          <p>Runs already created keep the Steps they were compiled with.</p>
        </ConfirmDestructive>
      </Show>
      <Show when={trusting()}>
        {(grant) => (
          <ConfirmAction
            eyebrow={`${props.org} · libraries`}
            title={`Allow this source ${grantLabel(grant())}?`}
            purpose={<span class="mono">{trustKey(l().source)}</span>}
            confirmLabel="Allow"
            busyLabel="Allowing…"
            onConfirm={async () => {
              await trustLibrarySource(props.org, trustKey(l().source), grant(), l().repository_id);
              props.onDone(`${trustKey(l().source)} is allowed ${grantLabel(grant())}.`);
            }}
            onClose={() => setTrusting(null)}
          >
            <Switch>
              <Match when={grant() === "build_sandbox"}>
                <p>
                  A Step from any version installed from this file may run with{" "}
                  <span class="mono">security.sandbox</span>: seccomp and AppArmor off, as rootless
                  BuildKit needs. It allows the source nothing else. It holds across upgrades from the
                  same file; review each upgrade's diff. This asks you to confirm
                  with your passkey.
                </p>
              </Match>
              <Match when={grant() === "registry_credential"}>
                <p>
                  A Step from any version installed from this file with{" "}
                  <span class="mono">registry_auth</span> may receive the org's or repository's{" "}
                  <span class="mono">REGISTRY_AUTH</span> secret, and the forge's registry credential
                  if the source is also allowed forge credentials. It holds across upgrades from the
                  same file; review each upgrade's diff. This asks you to confirm with your
                  passkey.
                </p>
              </Match>
              <Match when={grant() === "forge_credentials"}>
                <p>
                  A Step from any version installed from this file that asks for{" "}
                  <span class="mono">forge_token</span> may receive a long-lived token of a Forgejo or
                  GitHub PAT connection, and, if the source is also allowed the registry
                  credential, a Step with <span class="mono">registry_auth</span> the forge's registry
                  credential. It holds across upgrades from the same file; review each upgrade's
                  diff. This asks you to confirm with your passkey.
                </p>
              </Match>
            </Switch>
          </ConfirmAction>
        )}
      </Show>
      <Show when={untrusting()}>
        {(grant) => (
          <ConfirmAction
            eyebrow={`${props.org} · libraries`}
            title={`Stop allowing this source ${grantLabel(grant())}?`}
            purpose={<span class="mono">{trustKey(l().source)}</span>}
            confirmLabel="Stop"
            busyLabel="Stopping…"
            danger
            onConfirm={async () => {
              await untrustLibrarySource(props.org, trustKey(l().source), grant());
              props.onDone(`${trustKey(l().source)} is no longer allowed ${grantLabel(grant())}.`);
            }}
            onClose={() => setUntrusting(null)}
          >
            <p>{untrustEffect(grant(), listed(grant()))}</p>
          </ConfirmAction>
        )}
      </Show>
    </>
  );
}

/** The credentials the source keeps that the version does not ask for, or all
 *  of them when what it asks for could not be read. */
function Unasked(props: {
  grants: readonly { grant: TrustGrant }[];
  /** What the version asks for is not known. */
  unread?: boolean;
  onStop: (g: TrustGrant) => void;
}) {
  return (
    <For each={props.grants}>
      {(t) => (
        <p class="kv-note kv-lead">
          The source keeps {grantLabel(t.grant)}
          {props.unread ? "." : ", which this version does not ask for."}{" "}
          <button
            class="btn btn-ghost btn-sm"
            aria-label={`Stop ${grantLabel(t.grant)}`}
            onClick={() => props.onStop(t.grant)}
          >
            Stop
          </button>
        </p>
      )}
    </For>
  );
}

/** Choose the cloud identity one entry of the library gets. */
function ChooseIdentityDialog(props: {
  org: string;
  library: LibraryInstallation;
  entry: LibraryPermission;
  onClose: () => void;
  onChosen: (msg: string) => void;
}) {
  const [identities] = createResource(() => identitiesToPick(props.org));
  const [name, setName] = createSignal(props.entry.identity ?? "");
  const chosen = () => name().trim();
  const source = () => trustKey(props.library.source);
  const saving = useAction(async () => {
    await chooseLibraryIdentity(props.org, source(), props.entry.name ?? "", chosen(), props.library.repository_id);
    props.onChosen(`${libraryId(props.library)} gets ${chosen()} for ${props.entry.name}.`);
    props.onClose();
  });
  return (
    <Modal
      size="narrow"
      eyebrow={`${props.org} · libraries`}
      title={`Cloud identity for ${props.entry.name}`}
      purpose={<span class="mono">{source()}</span>}
      busy={saving.busy()}
      onClose={props.onClose}
      footer={
        <>
          <Show when={saving.failure()}>
            <ModalMessage>{saving.failure()}</ModalMessage>
          </Show>
          <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={saving.busy()}>
            Cancel
          </button>
          <BusyButton
            class="btn btn-primary"
            type="button"
            busy={saving.busy()}
            busyLabel="Choosing…"
            disabled={chosen() === "" || chosen() === props.entry.identity || nameError(chosen()) !== null}
            onClick={() => void saving.run()}
          >
            Choose
          </BusyButton>
        </>
      }
    >
      <IdentityPicker
        org={props.org}
        entry={props.entry}
        value={name()}
        onValue={setName}
        identities={identities()?.list}
        failure={identities()?.failure}
        library={props.library}
      />
      <div class="dlg-text">
        <p>
          Every library installed from this file gets it, for Runs created from now on. A Run created with another
          identity does not take this one. This asks you to confirm with your passkey.
        </p>
      </div>
    </Modal>
  );
}

/** A panel of the manage page: a heading with an optional tag on the right,
 *  a label and value grid, and an optional footer row of actions. */
export function Section(props: {
  title: string;
  aside?: JSX.Element;
  foot?: JSX.Element;
  /** Marks a panel whose action cannot be undone. */
  danger?: boolean;
  children: JSX.Element;
}) {
  return (
    <div class="panel" classList={{ "env-danger": !!props.danger }}>
      <div class="panel-h">
        <span>{props.title}</span>
        <Show when={props.aside}>{props.aside}</Show>
      </div>
      {props.children}
      <Show when={props.foot}>
        <div class="panel-foot">{props.foot}</div>
      </Show>
    </div>
  );
}

/** Yank a version: the Runs in progress that use it, what happens, a
 *  required reason, and an opt-in cancel of those Runs. */
function YankDialog(props: {
  org: string;
  library: LibraryInstallation;
  /** The version to yank: the installed one, or one it replaced. */
  hash: string;
  onClose: () => void;
  onYanked: (msg: string) => void;
}) {
  const l = () => props.library;
  const [impact] = createResource(() => yankImpact(props.org, props.hash));
  const [reason, setReason] = createSignal("");
  const [cancel, setCancel] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);
  const [reasonError, setReasonError] = createSignal<string | null>(null);
  const runs = () => impact()?.runs ?? [];

  const yanking = useAction(async () => {
    const problem = yankReasonError(reason());
    setReasonError(problem);
    if (problem) return;
    setError(null);
    try {
      const y = await yankLibrary(props.org, props.hash, reason().trim(), cancel() && runs().length > 0);
      const cancelled = y.cancelled_runs?.length ?? 0;
      props.onYanked(
        `Version ${shortHash(props.hash)} is yanked in ${props.org}.` +
          (cancelled ? ` ${cancelled} ${cancelled === 1 ? "Run was" : "Runs were"} cancelled.` : ""),
      );
    } catch (e) {
      setError(e instanceof Error ? e.message : "Could not yank the version.");
    }
  });
  const busy = yanking.busy;

  return (
    <Modal
      size="wide"
      icon="ban"
      eyebrow={`${props.org} · libraries`}
      title={
        <>
          Yank {libraryId(l())} <span class="mono">{shortHash(props.hash)}</span>
        </>
      }
      purpose="Stop this version from running in this org."
      busy={busy()}
      onClose={props.onClose}
      footer={
        <>
          <Show when={error()}>
            <ModalMessage>{error()}</ModalMessage>
          </Show>
          <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={busy()}>
            Cancel
          </button>
          <BusyButton
            class="btn btn-danger"
            type="button"
            busy={busy()}
            busyLabel="Yanking…"
            disabled={reason().trim() === ""}
            onClick={() => void yanking.run()}
          >
            <Icon icon="ban" size={14} /> {yankButtonLabel(cancel(), runs().length)}
          </BusyButton>
        </>
      }
    >
      <div class="yk-impact">
        <Show when={!impact.loading} fallback={<div class="yk-count subtle">Counting the Runs that use it…</div>}>
          <Show when={impact()} fallback={<div class="yk-count subtle">Could not count the Runs that use it.</div>}>
            {(i) => (
              <div class="yk-count">
                {yankImpactLine(i())}
                <Show when={runs().length > 0}>
                  <span class="runs">
                    <For each={runs()}>
                      {(r, k) => (
                        <>
                          {k() > 0 ? " · " : ""}
                          <A href={`/${props.org}/${r.project}/runs/${r.id}`}>{impactRunLabel(r)}</A>
                          {r.running_steps.length > 0 ? ` (${r.running_steps.join(", ")} running)` : ""}
                        </>
                      )}
                    </For>
                  </span>
                </Show>
              </div>
            )}
          </Show>
        </Show>
        <ul class="yk-lines">
          <li>
            <span>
              {cancel() && runs().length > 0
                ? "The Runs above are cancelled, and their running Steps stop."
                : "A Step that is running finishes."}
            </span>
          </li>
          <li>
            <span>
              A later Step from this version fails as a config error, and Steps that need it do not
              run. Gates from this version cannot be approved; a timer gate fails.
            </span>
          </li>
          <li>
            <span>New Runs and Reruns that use this version are refused.</span>
          </li>
        </ul>
        <Show when={runs().length > 0}>
          <Checkbox
            checked={cancel()}
            onChecked={setCancel}
            label={`Cancel ${runs().length === 1 ? "this Run" : `these ${runs().length} Runs`} now`}
          />
        </Show>
      </div>
      <Field
        label="Reason"
        required
        help="Shown with every refusal. Other orgs on this server are not affected. Yanking asks for no passkey; lifting a yank does."
        error={reasonError()}
      >
        <Textarea rows={3} autofocus value={reason()} onValue={setReason} />
      </Field>
    </Modal>
  );
}
