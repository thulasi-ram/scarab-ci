// The org page (/orgs/<org>): a few counts for the org, and every repository
// its connections reach, each enabled or not.
//
// Enabling a repository is opt-in for every forge. Installing the GitHub App
// or adding a Forgejo connection makes repositories available; Enable binds
// one, which creates its project, and Disable unbinds it, so it stops running.
// Its overlays, grants, secrets and role bindings are kept and apply again if
// it is enabled later. Nothing the forge sends enables a repository again, so
// a disabled one stays disabled.
//
// The list is paged on the server: it asks each connection's forge for its
// repositories on every load and merges them with the enabled ones. Who may
// enable or disable each row comes from the server (`can_change`), the same
// rule the bind and unbind endpoints apply. `?connection=<id>` narrows it to
// one connection's repositories; Organization settings › Connections links
// each connection here that way.
import { For, Show, createResource, createSignal, onCleanup } from "solid-js";
import { A, useParams, useSearchParams } from "@solidjs/router";
import { bindRepo, isForbidden, listOrgRepos, listRuns, type OrgRepo } from "../api/client";
import {
  UNREACHABLE_NOTE,
  clampPage,
  enableNote,
  orgRunStats,
  pageCount,
  pageSpan,
  sharedEndpoint,
  webhookNote,
} from "../org-page";
import { decodeParam, groupHome, maintainedIn, orgHref } from "../settings-nav";
import { me } from "../session";
import { absTime } from "../fmt";
import BusyButton, { useBusy } from "../components/BusyButton";
import DisableRepository from "../components/DisableRepository";
import Doodle from "../components/Doodle";
import Icon from "../components/Icon";
import NoAccess from "../components/NoAccess";
import { HomeCrumb } from "../components/PageCrumbs";
import Pill from "../components/Pill";

/** Repositories per page. */
const PER_PAGE = 25;
/** How many of the org's most recent runs the counts are taken from (the server's cap). */
const RUNS_LIMIT = 200;
/** How long typing in the filter must pause before the list is asked again. */
const FILTER_DELAY_MS = 300;

export default function OrgPage() {
  const params = useParams<{ org: string }>();
  const org = () => decodeParam(params.org);

  const [page, setPage] = createSignal(1);
  // What is typed, and what the list was last asked for: the list asks every
  // connection's forge, so it waits until typing pauses.
  const [typed, setTyped] = createSignal("");
  const [query, setQuery] = createSignal("");
  let filterTimer: ReturnType<typeof setTimeout> | undefined;
  onCleanup(() => clearTimeout(filterTimer));
  // One connection's repositories, when the address names one.
  const [search_, setSearch] = useSearchParams<{ connection?: string }>();
  const connection = () => search_.connection || undefined;
  const [repos, { refetch: refetchRepos }] = createResource(
    () => ({ org: org(), page: page(), q: query(), connection: connection() }),
    (k) =>
      listOrgRepos(k.org, { page: k.page, perPage: PER_PAGE, q: k.q, connection: k.connection }),
  );
  // The person may not read this org, or there is none of that name.
  const refused = () => isForbidden(repos.error);
  const [runs] = createResource(org, (o) => listRuns(RUNS_LIMIT, o));
  // Whether the shared Forgejo endpoint takes deliveries, and when it closes:
  // what each row's webhook note says.
  const shared = (page: { shared_webhook_open: boolean; shared_webhook_closes_at?: number | null }) =>
    sharedEndpoint(page.shared_webhook_open, page.shared_webhook_closes_at, Date.now(), absTime);
  const stats = () => orgRunStats(runs() ?? [], org(), Date.now(), RUNS_LIMIT);

  const total = () => repos()?.total ?? 0;
  const pages = () => pageCount(total(), PER_PAGE);
  const span = () => pageSpan(page(), PER_PAGE, total());
  const go = (p: number) => setPage(clampPage(p, total(), PER_PAGE));
  const search = (q: string) => {
    setTyped(q);
    clearTimeout(filterTimer);
    filterTimer = setTimeout(() => {
      setQuery(q);
      setPage(1);
    }, FILTER_DELAY_MS);
  };
  const administers = () =>
    (!repos.error && repos()?.can_administer === true) || (me()?.admin_orgs ?? []).includes(org());

  // Enable runs per row: one row's request leaves the other rows' buttons
  // alone. Each row's result shows in the row, where the click was; the
  // list is read again before the button stops, so it never offers Enable
  // for a repository that is already enabled.
  const enabling = useBusy();
  const [notes, setNotes] = createSignal<Record<string, string>>({});
  const setRowNote = (key: string, text: string | null) =>
    setNotes((n) => {
      const next = { ...n };
      if (text == null) delete next[key];
      else next[key] = text;
      return next;
    });
  const [disabling, setDisabling] = createSignal<OrgRepo | null>(null);

  const enable = (r: OrgRepo) => {
    const key = rowKey(r);
    void enabling.run(key, async () => {
      setRowNote(key, null);
      const res = await bindRepo(r.connection_id, { owner: r.owner, name: r.name });
      setRowNote(key, enableNote(res));
      await refetchRepos();
    });
  };

  return (
    <section class="page">
      <Doodle icon="boxes" size={230} rotate={10} opacity={0.16} top="52px" right="48px" />

      <div class="page-head">
        <h1 class="crumb-head">
          <HomeCrumb size={20} sepClass="crumb-head-sep" />
          <span>{org()}</span>
        </h1>
      </div>
      <div class="page-toolbar">
        <Show when={administers() || maintainedIn(me(), org()).length > 0}>
          <A href={administers() ? groupHome("org", org()) : groupHome("org", org(), me())} class="btn btn-ghost">
            <Icon icon="settings" size={14} /> Organization settings
          </A>
        </Show>
        {/* An admin has it among the settings. */}
        <Show when={!administers() && !repos.error && repos()}>
          <A href={orgHref(org(), "differences")} class="btn btn-ghost">
            Repository differences
          </A>
        </Show>
      </div>

      <Show when={!refused()} fallback={<NoAccess refused={{ kind: "org", org: org() }} />}>
        {/* ── A few counts ─────────────────────────────────────────────── */}
        <div class="dash-label">Overview</div>
        <div class="org-stats">
          <div class="org-stat">
            <span class="org-stat-n">
              <Show when={repos()} fallback="–">{(p) => p().enabled_total}</Show>
            </span>
            <span class="org-stat-label">enabled repositories</span>
          </div>
          <div class="org-stat">
            <span class="org-stat-n">
              <Show when={runs()} fallback="–">
                {stats().partial ? "≥" : ""}
                {stats().lastDay}
              </Show>
            </span>
            <span class="org-stat-label">runs, last 24 hours</span>
            <Show when={runs()}>
              <span class="org-stat-sub mono">
                {stats().partial ? "≥" : ""}
                {stats().lastWeek} in 7 days
              </span>
            </Show>
          </div>
          <div class="org-stat" classList={{ "org-stat-bad": stats().failedLastDay > 0 }}>
            <span class="org-stat-n">
              <Show when={runs()} fallback="–">{stats().failedLastDay}</Show>
            </span>
            <span class="org-stat-label">failed, last 24 hours</span>
          </div>
          <A href="/" class="org-stat org-stat-link" classList={{ "org-stat-warn": stats().waiting > 0 }}>
            <span class="org-stat-n">
              <Show when={runs()} fallback="–">{stats().waiting}</Show>
            </span>
            <span class="org-stat-label">waiting on a gate</span>
          </A>
        </div>
        <Show when={runs.error}>
          <p class="error">Could not load runs.</p>
        </Show>

        {/* ── Repositories ─────────────────────────────────────────────── */}
        <div class="dash-label repos-label">
          Repositories <span class="count">· {total()}</span>
          <div class="repo-search">
            <Icon icon="search" size={13} />
            <input
              type="text"
              placeholder="Filter by name…"
              aria-label="Filter repositories by name"
              value={typed()}
              onInput={(e) => search(e.currentTarget.value)}
            />
          </div>
        </div>
        <Show when={connection()}>
          {(id) => (
            <p class="subtle">
              <small>
                Only the repositories of connection <code class="mono">{id()}</code>.{" "}
                <button
                  class="btn btn-ghost btn-sm"
                  type="button"
                  onClick={() => {
                    setSearch({ connection: undefined });
                    setPage(1);
                  }}
                >
                  Show all
                </button>
              </small>
            </p>
          )}
        </Show>
        <p class="subtle org-repos-help">
          <small>
            Enabling a repository creates its project, so pushes to it start runs. Disabling stops
            its runs and keeps its settings, which apply again if it is enabled later; the forge
            does not enable it again.
          </small>
        </p>

        <Show when={repos.error}>
          <p class="error">
            {repos.error instanceof Error ? repos.error.message : "Could not load repositories."}
          </p>
        </Show>
        <For each={repos()?.unlisted ?? []}>
          {(u) => (
            <p class="subtle">
              <small>
                <Icon icon="alert-triangle" size={12} /> Connection{" "}
                <code class="mono">{u.connection_id}</code> could not list its repositories:{" "}
                {u.reason}
              </small>
            </p>
          )}
        </For>

        <Show when={repos()} fallback={<Show when={!repos.error}><p class="empty">loading…</p></Show>}>
          {(p) => (
            <Show
              when={p().repos.length > 0}
              fallback={
                <p class="empty">
                  <Show
                    when={query() || connection()}
                    fallback={
                      <>
                        No repositories yet. Connect a forge to <span class="mono">{org()}</span>{" "}
                        in{" "}
                        <A href={orgHref(org(), "connections")}>Connections</A>: for GitHub, install
                        the Scarab App on the account.
                      </>
                    }
                  >
                    No repositories match.
                  </Show>
                </p>
              }
            >
              <div class="repo-list">
                <For each={p().repos}>
                  {(r) => (
                    <div class="repo-row org-repo-row">
                      <Icon icon="git-branch" size={14} class="rr-ico" />
                      <Show
                        when={r.enabled && r.project}
                        fallback={<span class="repo-name org-repo-off">{r.name}</span>}
                      >
                        {(project) => (
                          <A href={`/${org()}/${project()}`} class="repo-name org-repo-link">
                            {r.name}
                          </A>
                        )}
                      </Show>
                      <Pill tone={r.enabled ? "ok" : "muted"}>
                        {r.enabled ? "Enabled" : "Not enabled"}
                      </Pill>
                      <Show when={r.unreachable_since != null}>
                        <Pill tone="warn" look="dashed" class="repo-unreachable-tag" title={UNREACHABLE_NOTE}>
                          unreachable
                        </Pill>
                      </Show>
                      <Show when={webhookNote(r, shared(p()))}>
                        {(w) => (
                          <Pill tone={w().exposure ? "danger" : "warn"} look="dashed" title={w().note}>
                            {w().tag}
                          </Pill>
                        )}
                      </Show>
                      <span class="rr-coord mono" title={`through connection ${r.connection_id}`}>
                        {r.kind}
                      </span>
                      <a
                        class="rr-coord mono org-repo-forge"
                        href={r.repo_url}
                        target="_blank"
                        rel="noreferrer"
                      >
                        {r.owner}/{r.name}
                      </a>
                      <span class="topbar-spacer" />
                      <Show when={r.can_change}>
                        <Show
                          when={r.enabled}
                          fallback={
                            <BusyButton
                              class="btn btn-primary btn-sm"
                              busy={enabling.busy(rowKey(r))}
                              busyLabel="Enabling…"
                              onClick={() => enable(r)}
                            >
                              Enable
                            </BusyButton>
                          }
                        >
                          <button
                            class="btn btn-danger btn-sm"
                            disabled={enabling.busy(rowKey(r))}
                            onClick={() => setDisabling(r)}
                          >
                            Disable
                          </button>
                        </Show>
                      </Show>
                      <Show when={r.unreachable_since != null}>
                        <span class="repo-unreachable-note org-repo-note">
                          <Icon icon="alert-triangle" size={12} /> {UNREACHABLE_NOTE}
                        </span>
                      </Show>
                      <Show when={webhookNote(r, shared(p()))}>
                        {(w) => (
                          <span
                            class="repo-unreachable-note org-repo-note"
                            role={w().exposure ? "alert" : undefined}
                          >
                            <Icon icon="alert-triangle" size={12} /> {w().note}
                          </span>
                        )}
                      </Show>
                      <Show when={notes()[rowKey(r)]}>
                        {(text) => (
                          <span class="subtle org-repo-note" role="status">
                            {text()}
                          </span>
                        )}
                      </Show>
                      <Show when={enabling.failure(rowKey(r))}>
                        {(text) => (
                          <span class="error org-repo-note" role="alert">
                            {text()}
                          </span>
                        )}
                      </Show>
                    </div>
                  )}
                </For>
              </div>
              <div class="org-pager">
                <span class="subtle mono">
                  {span().from}–{span().to} of {total()}
                </span>
                <span class="topbar-spacer" />
                <button
                  class="btn btn-ghost btn-sm"
                  disabled={page() <= 1 || repos.loading}
                  onClick={() => go(page() - 1)}
                >
                  Previous
                </button>
                <span class="subtle mono">
                  page {page()} of {pages()}
                </span>
                <button
                  class="btn btn-ghost btn-sm"
                  disabled={page() >= pages() || repos.loading}
                  onClick={() => go(page() + 1)}
                >
                  Next
                </button>
              </div>
            </Show>
          )}
        </Show>

        <Show when={disabling()}>
          {(r) => (
            <DisableRepository
              org={org()}
              repo={r()}
              onDisabled={async () => {
                setRowNote(rowKey(r()), `Disabled ${r().owner}/${r().name}.`);
                await refetchRepos();
              }}
              onClose={() => setDisabling(null)}
            />
          )}
        </Show>
      </Show>
    </section>
  );
}

/** A row's key: its connection and its coordinate on the forge, the same
 *  before and after the list is read again. */
function rowKey(r: OrgRepo): string {
  return `${r.connection_id}:${r.owner}/${r.name}`;
}
