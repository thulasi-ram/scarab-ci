// Settings (git-bug 734ffa1): one shell, an in-page sidebar, one URL per
// section.
//
// The sidebar (components/SettingsMenu.tsx, shared with a repository's
// Settings tab) sits inside the usual 1200px `.page` column, not beside the
// app: the top bar stays the only app-wide navigation. Two separate pages,
// each listing only its own sections: Account settings (`/settings/<section>`,
// everyone's) and Organization settings (`/orgs/<org>/settings/<section>`,
// admins of that org, with an org dropdown at the top of the sidebar; its
// Environments also for someone who maintains one). The
// user menu links each one. The org dropdown's last entry, for global admins,
// is New organization… (`/orgs/_new`): a new org's first forge connection, in
// the same frame, and the connections that serve no org yet, which the entry
// counts. Under ~900px the section list becomes a dropdown above
// the section, with the org dropdown above it. A page under a section (one
// Environment, a library review) renders in the same frame, with its parent
// section marked. The route table, the gating, which section a path sits in
// and the old-URL redirects are pure functions in `settings-nav.ts`.
//
// Gating here is presentation: the server enforces `Administer` on the org
// for every request an org section makes.
import { For, Match, Show, Switch, createEffect, createMemo, type JSX } from "solid-js";
import { A, Navigate, useLocation, useNavigate, useParams, useSearchParams } from "@solidjs/router";
import { me } from "../session";
import {
  activeSectionHref,
  administers,
  legacyRedirect,
  navGroup,
  decodeParam,
  groupHome,
  NEW_ORG_CHOICE,
  NEW_ORG_LABEL,
  newOrgEntryLabel,
  isReadersSection,
  opensOrgSection,
  orgPickHref,
  resolveSection,
  settingsHome,
  showsOrgPick,
  type OrgChoice,
  type SettingsGroupKind,
  type SettingsSection,
} from "../settings-nav";
import LinkedAccounts from "../components/LinkedAccounts";
import SecuritySettings from "../components/SecuritySettings";
import AppearanceSettings from "../components/AppearanceSettings";
import Connections from "../components/Connections";
import { NewOrgConnection, WaitingConnections } from "../components/NewOrgConnection";
import { waitingCount } from "../waiting-connections";
import Members from "../components/Members";
import Groups from "../components/Groups";
import ServiceAccounts from "../components/ServiceAccounts";
import OrgEnvironments from "../components/OrgEnvironments";
import Plugins from "../components/Plugins";
import Libraries from "../components/Libraries";
import SecretKeyList from "../components/SecretKeyList";
import OrphanedSecrets from "../components/OrphanedSecrets";
import CloudIdentities, { TrustMaterial } from "../components/CloudIdentities";
import { MyApiTokens, OrgApiTokens } from "../components/ApiTokens";
import { ConnectedApps } from "../components/ConnectedApps";
import OrgSecurity from "../components/OrgSecurity";
import OrgPolicies from "../components/OrgPolicies";
import RepositoryDifferences from "../components/RepositoryDifferences";
import DifferencesLine from "../components/DifferencesLine";
import Repairs from "../components/Repairs";
import PolicyLists from "../components/PolicyLists";
import {
  LIBRARY_KINDS,
  LIBRARY_POLICIES_ANCHOR,
  OLD_LIBRARY_POLICIES_ANCHOR,
  OLD_PLUGIN_POLICIES_ANCHOR,
  PLUGIN_KINDS,
  PLUGIN_POLICIES_ANCHOR,
} from "../policies";
import Icon from "../components/Icon";
import { HomeCrumb } from "../components/PageCrumbs";
import SearchSelect, { type SelectOption } from "../components/SearchSelect";
import SettingsMenu from "../components/SettingsMenu";
import { PageActions, PageActionSlot } from "../components/PageAction";
import { openRepairs, watchDiagnoses } from "../open-repairs";

const IDENTITY_ERROR = "Could not load your identity. Is the server up?";

/** `/settings/:section` — a section of Account settings. */
export function AccountSettings() {
  const params = useParams<{ section: string }>();
  return <SettingsShell kind="account" section={params.section} />;
}

/** `/orgs/:org/settings/:section?` — a section of one org's settings. */
export function OrgSettings() {
  const params = useParams<{ org: string; section?: string }>();
  return <SettingsShell kind="org" org={decodeParam(params.org)} section={params.section} />;
}

/** `/orgs/_new` — a new org, made by its first forge connection (global
 *  admins), under the connections that wait for an org, which can make one
 *  too. It renders in the org settings frame, with New organization… picked
 *  in the org dropdown. */
export function NewOrgSettings() {
  return (
    <SettingsFrame kind="org">
      <div class="page-head">
        <h1>{NEW_ORG_LABEL}</h1>
      </div>
      <p class="page-sub">a forge account, created by its first connection</p>
      <WaitingConnections />
      <NewOrgConnection />
    </SettingsFrame>
  );
}

/** An old settings URL (`/settings`, `/account`, `/settings/server/…`, an
 *  org's former Event log, …): where it lives now. */
export function LegacySettings() {
  const location = useLocation();
  return (
    <Show
      when={me()}
      fallback={
        <Show when={me.error} fallback={<p class="empty page">loading…</p>}>
          <p class="error page">{IDENTITY_ERROR}</p>
        </Show>
      }
    >
      {(who) => (
        <Navigate
          href={legacyRedirect(location.pathname, location.search, who()) ?? settingsHome(who())}
        />
      )}
    </Show>
  );
}

function SettingsShell(props: { kind: SettingsGroupKind; org?: string; section?: string }) {
  const section = () => resolveSection(props.kind, props.section);
  return (
    // `/orgs/<org>/settings` alone opens the org's first section, or the one
    // the caller can open: known once `/v1/me` has answered.
    <Show
      when={props.section}
      fallback={
        <Show
          when={props.kind === "account" || me.error || me()}
          fallback={<p class="empty page">loading…</p>}
        >
          <Navigate href={groupHome(props.kind, props.org, me.error ? undefined : me())} />
        </Show>
      }
    >
      <SettingsFrame kind={props.kind} org={props.org} section={props.section}>
        <Show when={section()} fallback={<NotFound />}>
          {(s) => (
            <SectionPage
              kind={props.kind}
              org={props.org}
              handle={me.error ? undefined : me()?.handle}
              section={s()}
            />
          )}
        </Show>
      </SettingsFrame>
    </Show>
  );
}

/**
 * The settings page around `children`: the sidebar, the narrow-screen
 * section dropdown, and the main column. A section renders in it, and so does a
 * page under a section (one Environment, a library review), so the sidebar
 * stays in view and marks the section the page belongs to.
 *
 * On an org page the main column shows `children` only to an admin of that
 * org, in Environments to someone who maintains `env`, or in Repository
 * differences to whoever reads the org, and on the New organization page (`kind` org, no `org`) only to a
 * global admin; everyone else sees why not.
 */
export function SettingsFrame(props: {
  kind: SettingsGroupKind;
  /** The org in the URL; on an org page, undefined means New organization. */
  org?: string;
  /** The section id, so switching orgs lands on the same section. */
  section?: string;
  /** The environment the page is about. */
  env?: string;
  children: JSX.Element;
}) {
  const location = useLocation();
  const group = createMemo(() => (me() ? navGroup(me()!, props.kind, props.org) : undefined));
  const active = createMemo(() => activeSectionHref(location.pathname));
  createEffect(() => {
    if (props.kind === "org") watchDiagnoses(administers(me(), props.org) ? props.org! : null);
  });
  const items = () =>
    (group()?.items ?? []).map((i) => (i.id === "repairs" ? { ...i, count: openRepairs() } : i));

  return (
    <section class="page">
      <Show when={me.error}>
        <p class="error">{IDENTITY_ERROR}</p>
      </Show>
      <Show when={group()} fallback={<Show when={!me.error}><p class="empty">loading…</p></Show>}>
        {(g) => (
          <SettingsMenu
            label="Settings"
            heading={g().heading}
            items={items()}
            active={active()}
            top={
              <Show when={showsOrgPick(g())}>
                <OrgPick org={g().org} orgs={g().orgs ?? []} newOrg={!!g().newOrg} section={props.section} />
              </Show>
            }
          >
            <Switch fallback={props.children}>
              <Match when={props.kind === "org" && props.org === undefined && !me()?.global_admin}>
                <NotGlobalAdmin />
              </Match>
              <Match when={props.kind === "org" && props.org !== undefined && !isReadersSection(props.section) && !opensOrgSection(me(), props.org, props.section, props.env)}>
                <NotYours org={props.org!} />
              </Match>
            </Switch>
          </SettingsMenu>
        )}
      </Show>
    </section>
  );
}

/** One step of a page's trail; the last is the page itself (no `href`). */
export interface Crumb {
  label: string;
  href?: string;
  mono?: boolean;
}

/**
 * The heading of a page under a section, inside the settings main column:
 * the trail from the section down to this page, e.g.
 * Environments › production › Edit.
 */
export function SettingsCrumbs(props: {
  trail: Crumb[];
  sub: JSX.Element;
  /** Actions beside the title. */
  actions?: JSX.Element;
}) {
  return (
    <>
      <div class="page-head">
        <h1 class="settings-crumb">
          <HomeCrumb size={16} sepClass="settings-crumb-sep" />
          <For each={props.trail}>
            {(c, i) => (
              <>
                <Show when={i() > 0}>
                  <Icon icon="chevron-right" size={16} class="settings-crumb-sep" />
                </Show>
                <Show
                  when={c.href}
                  fallback={
                    <span class="settings-crumb-here" classList={{ mono: !!c.mono }} aria-current="page">
                      {c.label}
                    </span>
                  }
                >
                  {(href) => (
                    <A href={href()} class="settings-crumb-link" classList={{ mono: !!c.mono }}>
                      {c.label}
                    </A>
                  )}
                </Show>
              </>
            )}
          </For>
        </h1>
        <Show when={props.actions}>
          <div class="page-actions">{props.actions}</div>
        </Show>
      </div>
      <p class="page-sub">{props.sub}</p>
    </>
  );
}

/**
 * The org dropdown at the top of an org page's sidebar, shown even for one
 * org so it is always in the same place. Picking an org keeps the section in
 * view. For a global admin its last entry is New organization…, picked on
 * that page (`org` undefined), with the count of connections that wait for an
 * org there. Under ~900px it stays above the section dropdown. An org listed
 * that you do not administer (the one in the URL) shows but cannot be picked.
 */
function OrgPick(props: { org?: string; orgs: OrgChoice[]; newOrg: boolean; section?: string }) {
  const nav = useNavigate();
  const options = (): SelectOption[] => [
    ...props.orgs.map((c) => ({ value: c.org, label: c.org, disabled: !c.pickable })),
    ...(props.newOrg
      ? [
          {
            value: NEW_ORG_CHOICE,
            label: newOrgEntryLabel(waitingCount(), true),
            icon: "plus",
            separator: true,
          },
        ]
      : []),
  ];
  return (
    <div class="settings-nav-orgpick">
      <SearchSelect
        class="ss-block ss-compact"
        mono
        aria-label="Organization"
        value={props.org ?? NEW_ORG_CHOICE}
        onChange={(v) => nav(orgPickHref(v, props.section, me()))}
        options={options()}
        searchPlaceholder="Search organizations…"
      />
    </div>
  );
}

function SectionPage(props: {
  kind: SettingsGroupKind;
  org?: string;
  /** Your handle: the id grants and approver lists name, matched exactly. */
  handle?: string;
  section: SettingsSection;
}) {
  // The body is built once per org and section: a body reads the org when it
  // is built, so switching org on the same section (the org picker, ⌘K) must
  // build it again, not only switching section. The child keeps its
  // parameter: Show calls a child function only when it takes one.
  const key = createMemo(() => `${props.kind}:${props.org ?? ""}:${props.section.id}`);
  return (
    <PageActions>
      <div class="page-head">
        <h1>{props.section.label}</h1>
        <PageActionSlot />
      </div>
      <p class="page-sub">
        <Show when={props.kind === "org" || props.handle} fallback="your account">
          <span class="mono">{props.kind === "org" ? props.org : props.handle}</span>
        </Show>{" "}
        · {props.section.sub}
      </p>
      <Show when={key()} keyed>
        {(_key) =>
          props.kind === "account" ? accountBody(props.section.id) : orgBody(props.section.id, props.org!)
        }
      </Show>
    </PageActions>
  );
}

function accountBody(id: string): JSX.Element {
  switch (id) {
    case "profile":
      return <LinkedAccounts />;
    case "security":
      return <SecuritySettings />;
    case "tokens":
      return <MyApiTokens />;
    case "connected-apps":
      return <ConnectedApps />;
    case "appearance":
      return <AppearanceSettings />;
    default:
      return <NotFound />;
  }
}

function orgBody(id: string, org: string): JSX.Element {
  switch (id) {
    case "connections":
      return <Connections org={org} />;
    case "members":
      return <Members org={org} />;
    case "groups":
      return <Groups org={org} />;
    case "service-accounts":
      return <ServiceAccounts org={org} />;
    case "environments":
      return (
        <>
          <OrgEnvironments org={org} />
          <DifferencesLine org={org} kinds={["environment_rules", "privilege_grant"]} />
        </>
      );
    case "plugins":
      return (
        <>
          <Plugins org={org} />
          <PolicyLists
            org={org}
            kinds={PLUGIN_KINDS}
            anchor={PLUGIN_POLICIES_ANCHOR}
            oldAnchor={OLD_PLUGIN_POLICIES_ANCHOR}
            title="Plugin policies"
          />
        </>
      );
    case "libraries":
      return (
        <>
          <Libraries org={org} />
          <PolicyLists
            org={org}
            kinds={LIBRARY_KINDS}
            anchor={LIBRARY_POLICIES_ANCHOR}
            oldAnchor={OLD_LIBRARY_POLICIES_ANCHOR}
            title="Library policies"
          />
        </>
      );
    case "secrets":
      return <OrgSecrets org={org} />;
    case "cloud-identities":
      return (
        <>
          <CloudIdentities org={org} />
          <DifferencesLine org={org} kinds={["cloud_identity"]} />
          <TrustMaterial />
        </>
      );
    case "policies":
      return (
        <>
          <OrgPolicies org={org} />
          <DifferencesLine org={org} kinds={["policy_exception", "policy"]} />
        </>
      );
    case "differences":
      return <RepositoryDifferences org={org} />;
    case "repairs":
      return <Repairs org={org} />;
    case "tokens":
      return <OrgApiTokens org={org} />;
    case "security":
      return <OrgSecurity org={org} />;
    default:
      return <NotFound />;
  }
}

/**
 * Org settings › Secrets: the org's key list, the Org default and the org's
 * value for each Environment. The picked Environment is in the URL
 * (`?secret_env=`), as on a repository's Settings › Secrets.
 */
function OrgSecrets(props: { org: string }) {
  const [search, setSearch] = useSearchParams();
  const env = () => (typeof search.secret_env === "string" ? search.secret_env : "");
  return (
    <>
      <SecretKeyList
        org={props.org}
        environment={env()}
        onEnvironment={(e) => setSearch({ secret_env: e || undefined }, { replace: true })}
      />
      <DifferencesLine org={props.org} kinds={["secret"]} />
      <OrphanedSecrets org={props.org} />
    </>
  );
}

function NotYours(props: { org: string }) {
  return (
    <div class="panel">
      <div class="panel-h"><span>Organization settings</span></div>
      <div class="secrets-body">
        <p class="empty">
          You do not administer <b class="mono">{props.org}</b>. These settings need the{" "}
          <b>Administer</b> capability on the organization; ask an owner if you need access.
        </p>
      </div>
    </div>
  );
}

function NotGlobalAdmin() {
  return (
    <div class="panel">
      <div class="panel-h"><span>{NEW_ORG_LABEL}</span></div>
      <div class="secrets-body">
        <p class="empty">
          A new organization needs a global <b>Administer</b> role. Ask a server administrator if
          you need one connected.
        </p>
      </div>
    </div>
  );
}

function NotFound() {
  return <p class="empty">There is no such settings section.</p>;
}
