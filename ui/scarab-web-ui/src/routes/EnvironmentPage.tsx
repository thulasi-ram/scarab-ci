// One org Environment's manage page,
// `/orgs/<org>/settings/environments/<name>/manage` (git-bug c11abc5).
//
// It answers "what does a deploy need here" first, in one sentence, and then
// lists what makes it so: the rules (components/EnvironmentRules.tsx, a row
// each, opened in place to edit, one Save), the projects that differ from them
// (EnvironmentExceptions.tsx), the cloud identities and the maintainers. The
// More menu beside the title holds what is rare: the name and description,
// Duplicate and Delete (EnvironmentDialogs.tsx). The addresses the read-only
// page and the edit screen had (`…/<name>` and `…/<name>/edit`) redirect here.
//
// The name cannot be changed: it is the key every pipeline's `environment:`
// uses. The display name can: headings show it, with the name under it in
// mono. To move to another name, Duplicate copies the Environment, its rules,
// eligibility, overlays, grants and secrets under the new name, and lists what
// it did not copy.
//
// An Environment the Helm chart owns is shown the same way, with what the
// chart sets greyed. The approvers that were not found can still be settled,
// its cloud identities changed, and the Environment duplicated.
//
// Someone who maintains the Environment without administering the org changes
// its approvers and the other rules here. Projects is greyed for them, the
// rest is left out, and they add a person by handle, not from a search.
//
// It renders inside the settings frame, with Environments marked in the
// sidebar. The frame shows it only to an admin of the org and to the
// Environment's maintainers; the server decides on every request.
import { Show, createMemo, createResource, createSignal, type JSX } from "solid-js";
import { Navigate, useLocation, useParams, A } from "@solidjs/router";
import { getOrgEnvironment, type OrgEnvironment, type Tagged } from "../api/client";
import { environmentSentence } from "../environment-rules";
import { environmentHref, environmentsHref, nameBeside, shownName } from "../org-environments";
import { me } from "../session";
import { administers, decodeParam, environmentAccess } from "../settings-nav";
import CloudIdentities from "../components/CloudIdentities";
import { DetailRow, DetailRows } from "../components/DetailRows";
import { DeleteDialog, DetailsDialog, DuplicateDialog } from "../components/EnvironmentDialogs";
import EnvironmentExceptions from "../components/EnvironmentExceptions";
import EnvironmentMaintainers from "../components/EnvironmentMaintainers";
import EnvironmentRules, { Segments } from "../components/EnvironmentRules";
import RowMenu, { type RowMenuItem } from "../components/RowMenu";
import { SettingsCrumbs, SettingsFrame } from "./Settings";

/**
 * The settings frame around one Environment's page, with the org and name
 * from the route, decoded. The page is built again for each org and name:
 * what it loads and edits belongs to the ones it was built with.
 */
function EnvironmentFrame(props: { children: (org: string, name: string) => JSX.Element }) {
  const params = useParams<{ org: string; env: string }>();
  const org = () => decodeParam(params.org);
  const name = () => decodeParam(params.env);
  const key = createMemo(() => JSON.stringify([org(), name()]));
  return (
    <SettingsFrame kind="org" org={org()} section="environments" env={name()}>
      {/* The child keeps its parameter: Show calls a child function only
          when it takes one. */}
      <Show when={key()} keyed>
        {(_key) => props.children(org(), name())}
      </Show>
    </SettingsFrame>
  );
}

/** `…/environments/:env` and `…/:env/edit`, the addresses of the former
 *  read-only page and edit screen: the manage page, query and hash kept. */
export function EnvironmentRedirect() {
  const params = useParams<{ org: string; env: string }>();
  const location = useLocation();
  return (
    <Navigate
      href={`${environmentHref(decodeParam(params.org), decodeParam(params.env))}${location.search}${location.hash}`}
    />
  );
}

/** The Environment by name (`GET …/environments/{env}`). `undefined` while
 *  loading; `null` when there is none of that name. */
function useEnvironment(org: string, name: string) {
  const [env, { refetch, mutate }] = createResource(() => getOrgEnvironment(org, name));
  return [env, refetch, mutate] as const;
}

/** Load errors, loading and not-found, around `children`. Signing in and
 *  administering the org are the frame's to check. */
function Guard(props: {
  org: string;
  name: string;
  env: Tagged<OrgEnvironment> | null | undefined;
  loading: boolean;
  error: unknown;
  children: (env: Tagged<OrgEnvironment>) => JSX.Element;
}) {
  return (
    <Show when={!props.error} fallback={<p class="error">Could not load this environment.</p>}>
      <Show when={!props.loading || props.env} fallback={<p class="empty">loading…</p>}>
        {/* Keyed: another Environment (or a reload) renders afresh, so
            the edit form starts from what is stored. */}
        <Show
          when={props.env}
          keyed
          fallback={
            <p class="empty">
              There is no environment named <b class="mono">{props.name}</b> in {props.org}.{" "}
              <A href={environmentsHref(props.org)}>All environments</A>
            </p>
          }
        >
          {(env) => props.children(env)}
        </Show>
      </Show>
    </Show>
  );
}

// ── Manage ───────────────────────────────────────────────────────────────────

/** `/orgs/:org/settings/environments/:env/manage` — the Environment and every
 *  change to it. */
export function EnvironmentManage() {
  return <EnvironmentFrame>{(org, name) => <Manage org={org} name={name} />}</EnvironmentFrame>;
}

type Dialog = "details" | "duplicate" | "delete";

function Manage(props: { org: string; name: string }) {
  const [env, refetch, mutate] = useEnvironment(props.org, props.name);
  const [notice, setNotice] = createSignal<string | null>(null);
  const [dialog, setDialog] = createSignal<Dialog | null>(null);
  // A rule has an edit not saved yet: saving the name reads the Environment
  // again, which would drop it.
  const [pending, setPending] = createSignal(false);
  const [fixing, setFixing] = createSignal(false);
  const admin = () => administers(me(), props.org);
  const saved = (e: OrgEnvironment) => {
    setPending(false);
    setNotice(`${shownName(e)} is saved.`);
    void refetch();
  };
  return (
    <>
      <Head
        org={props.org}
        name={props.name}
        env={env.error ? null : env.latest}
        actions={
          <Show when={admin() && !env.error && env.latest}>
            {(e) => <MoreMenu env={e()} pending={pending()} onPick={setDialog} />}
          </Show>
        }
      />
      <Show when={notice()}>
        <p class="notice-ok" role="status">{notice()}</p>
      </Show>
      <Guard org={props.org} name={props.name} env={env()} loading={env.loading} error={env.error}>
        {(e) => (
          <div class="env-edit">
            <Needs env={e} />
            <EnvironmentRules
              org={props.org}
              env={e}
              access={environmentAccess(me(), props.org, e.name, !!e.managed_by_chart)}
              onPending={(on) => {
                setPending(on);
                // A "saved" notice no longer describes the page.
                if (on) setNotice(null);
              }}
              fixing={fixing()}
              onFixing={setFixing}
              onApproversFixed={() => void refetch()}
              // Read again, so the form and its tag are what is stored now:
              // a part of a Save, or another admin, may have changed it since
              // the page read it. The new record renders the page afresh.
              onDiscard={async () => {
                const now = await getOrgEnvironment(props.org, props.name);
                setPending(false);
                mutate(now);
              }}
              onSaved={() => saved(e)}
            />
            <Show when={admin()} fallback={<IdentitiesOfAdmins />}>
              <EnvironmentExceptions org={props.org} env={e.name} readOnly={!!e.managed_by_chart} />
              <CloudIdentities org={props.org} environment={e.name} />
              <Show when={!e.managed_by_chart}>
                <EnvironmentMaintainers org={props.org} env={e.name} />
              </Show>
            </Show>
            <Show when={dialog() === "details"}>
              <DetailsDialog
                org={props.org}
                env={e}
                onClose={() => setDialog(null)}
                onSaved={() => {
                  setDialog(null);
                  saved(e);
                }}
              />
            </Show>
            <Show when={dialog() === "duplicate"}>
              <DuplicateDialog org={props.org} env={e} onClose={() => setDialog(null)} />
            </Show>
            <Show when={dialog() === "delete"}>
              <DeleteDialog org={props.org} name={e.name} onClose={() => setDialog(null)} />
            </Show>
          </div>
        )}
      </Guard>
    </>
  );
}

/** The trail at the top of the settings main column. It shows the display
 *  name once the Environment has loaded, and under it the name pipelines use
 *  and the description. */
function Head(props: { org: string; name: string; env?: OrgEnvironment | null; actions: JSX.Element }) {
  const record = () => ({ name: props.name, display_name: props.env?.display_name });
  return (
    <SettingsCrumbs
      trail={[
        { label: "Environments", href: environmentsHref(props.org) },
        { label: shownName(record()), mono: nameBeside(record()) === null },
      ]}
      sub={
        <>
          <span class="mono">{props.org}</span>
          <Show when={nameBeside(record())}>
            {(name) => (
              <>
                {" · "}
                <span class="mono" title="The name pipelines use">
                  {name()}
                </span>
              </>
            )}
          </Show>
          <Show when={props.env?.description}>{(d) => <> · {d()}</>}</Show>
          <Show when={props.env?.managed_by_chart}>
            <br />
            Managed by Helm, under <span class="mono">scarab.orgSettings</span>
          </Show>
        </>
      }
      actions={props.actions}
    />
  );
}

function MoreMenu(props: { env: OrgEnvironment; pending: boolean; onPick: (d: Dialog) => void }) {
  const helm = () => (props.env.managed_by_chart ? "Set by Helm" : undefined);
  const items = (): RowMenuItem[] => [
    {
      label: "Edit name and description",
      icon: "pencil",
      off: helm() ?? (props.pending ? "Save or discard the rules first" : undefined),
      run: () => props.onPick("details"),
    },
    {
      label: "Duplicate",
      icon: "copy",
      note: "Copies rules, secrets and grants",
      run: () => props.onPick("duplicate"),
    },
    {
      label: "Delete",
      icon: "trash-2",
      danger: true,
      rule: true,
      off: helm(),
      run: () => props.onPick("delete"),
    },
  ];
  return <RowMenu text="More" label="More actions" items={items()} />;
}

/** What a deploy needs here, in a sentence, and what stops every deploy. */
function Needs(props: { env: OrgEnvironment }) {
  const needs = createMemo(() => environmentSentence(props.env));
  return (
    <p class="env-needs" classList={{ warn: needs().open }}>
      <Segments of={needs().text} />
      <Show when={needs().problem}>{(why) => <span class="env-needs-why"> {why()}</span>}</Show>
    </p>
  );
}

/** In place of the cloud identities, for someone who only maintains the
 *  Environment: who has them. */
function IdentitiesOfAdmins() {
  return (
    <div class="panel">
      <div class="panel-h">
        <span>Cloud identities</span>
      </div>
      <DetailRows>
        <DetailRow label="Org admins only" locked>
          An org admin manages this environment's cloud identities.
        </DetailRow>
      </DetailRows>
    </div>
  );
}
