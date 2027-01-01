// Repo dashboard (tier 2) — tabs over one repository: Runs (default),
// Schedules, Environments, Settings. The header's button is the active tab's
// action (Run pipeline on Runs). Environments is a table of its own
// (components/RepoEnvironments.tsx), Settings has a menu
// (components/RepoSettings.tsx).
//
// The runs list is grouped by day; each row reads `pipeline / headline` over
// line 2 (the trigger, where the Run came from, its commit and its author),
// with its status and clock time on the right (see components/RunRow). A Run
// a newer one replaced sits under its replacer. Over the list: a status
// control with counts (All, Running, Waiting, Failed, Refused) and one Filter
// button whose panel holds pipeline, environment, author, branch, PR, deploys
// and scheduled; the filters that are on show as removable chips. Environment
// and deploys filter on the server (it is how a Project's older deploys are
// found), the rest over the loaded page. The list polls every 10 seconds
// while the page is visible; rows on screen update in place, and Runs that
// arrive wait behind a `N new Runs` pill so the list does not move (with no
// row on screen they are shown at once).
//
// The active tab, the Settings section and every filter live in the URL query
// (`?tab=settings&section=secrets`, `?pipeline=ci&env=production`), not in component signals — so a refresh, a
// shared link and the back button all land where you were. The defaults (Runs
// tab, no filter) are the absent params, which keeps the bare repo URL clean.
import {
  createComputed,
  createEffect,
  createMemo,
  createResource,
  createSignal,
  createUniqueId,
  For,
  Match,
  onCleanup,
  Show,
  Switch,
  untrack,
} from "solid-js";
import { A, useLocation, useParams, useNavigate, useSearchParams } from "@solidjs/router";
import { orgPageHref, UNREACHABLE_NOTE } from "../org-page";
import { recordVisit } from "../visited";
import { REPO_TABS, repoPlace, repoPlaceQuery, type RepoTab } from "../repo-settings-nav";
import {
  listRepoRuns,
  listProjects,
  repoForgeUrl,
  listEnvironments,
  type RunSummary,
  type ProjectEnvironment,
  listRefusedRuns,
  type RefusedRun,
  listSchedules,
  type Schedule,
  isForbidden,
} from "../api/client";
import { relTime, absTime, untilTime, duration } from "../fmt";
import { forgeCommitUrl, forgePrUrl } from "../forge";
import {
  arrivedLabel,
  arrivedView,
  authorSlot,
  clockBeside,
  clockTime,
  dayGroups,
  dayLabel,
  daySummary,
  deployTag,
  kindFirst,
  listEntries,
  placeReplaced,
  pullNumber,
  refusalDetail,
  replacedBy,
  replacedLabel,
  replacedNoun,
  replacedNumbers,
  replacedSpan,
  rowStatus,
  runBranch,
  splitArrived,
  type ListEntry,
  type Replaced,
  type ReplacedGroup,
} from "../run-row";
import { allowedFailuresText, statusWord } from "../run-page";
import { OriginLine, RowStatus, RowTitle, SkeletonRow, StatusMark } from "../components/RunRow";
import RunNumber from "../components/RunNumber";
import BusyButton, { useAction } from "../components/BusyButton";
import Icon from "../components/Icon";
import { HomeCrumb, RepoCrumb } from "../components/PageCrumbs";
import SearchSelect, { type SelectOption } from "../components/SearchSelect";
import RepoEnvironments from "../components/RepoEnvironments";
import RepoSettings from "../components/RepoSettings";
import Doodle from "../components/Doodle";
import NoAccess from "../components/NoAccess";
import AsciiScene from "../components/AsciiScene";
import {
  filterChips,
  noMatchSentence,
  parseSegment,
  runEnvironmentOptions,
  runListFilter,
  segmentCountLabel,
  segmentCounts,
  segmentRows,
  SEGMENTS,
  type PanelFilters,
  type RowFilter,
  type RunListRow,
  type StatusSegment,
} from "../runs-filter";
import { environmentLabel } from "../org-environments";
import { refusalSummary } from "../compile-errors";
import { fireOutcome, isScheduled, pipelineShortName, scheduledRunsHref } from "../schedules";
import ponderIdle from "../../../brand/ascii/generated/ponder-ponder.json";
import Pill from "../components/Pill";

/** One loaded list and when: `items` is null until a load succeeds, and
 *  a failed poll keeps the last items of the same request (`key`). */
type Feed<T> = {
  key: string;
  items: T[] | null;
  at: number | null;
  failedAt: number | null;
  /** The server refused it: the person may not read this repository. */
  refused?: boolean;
};
/** A row of the list: a Run, or a trigger that was refused. */
type Row = RunListRow<RunSummary, RefusedRun>;
/** One entry of the flattened list: a day header, a row, a strip of
 *  replaced Runs, or one of them while the strip is open. */
type Entry = ListEntry<Row>;
/** A row's key, stable across polls. */
const listKey = (row: Row): string => (row.kind === "run" ? `r:${row.run.id}` : `x:${row.refused.id}`);

/** How many Runs and refused triggers the list loads (the newest of each),
 *  and how often it polls. */
const RUNS_LIMIT = 50;
const REFUSED_LIMIT = 50;
const POLL_MS = 10_000;

/** The pipeline guide, and the smallest pipeline file, for a repo that has
 *  not run yet. */
const PIPELINE_GUIDE = "https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/";
const FIRST_PIPELINE = `.scarab/ci.yaml

on:
  push: {}
steps:
  - id: test
    image: rust:1-bookworm
    command: [cargo, test]`;

// A run is "live" (still accruing wall time) until it reaches a terminal status.
const TERMINAL = new Set(["succeeded", "failed", "cancelled", "dead_lettered"]);
const isLive = (status: string) => !TERMINAL.has(status);

// The branch the Branch filter lists and matches: the one line 2 shows (a
// pull request Run's head branch). `null` when there is none.
const branchLabel = (r: RunSummary): string | null =>
  runBranch({ kind: r.trigger_kind, ref: r.git_ref, head: r.origin_pr_head });

// Distinct, non-empty values a projection takes across the fetched rows — the
// option set for a filter dropdown. Sorted by the caller.
function distinct<T>(rows: RunSummary[], pick: (r: RunSummary) => T | null | undefined): T[] {
  const seen = new Set<T>();
  for (const r of rows) {
    const v = pick(r);
    if (v != null && v !== "") seen.add(v);
  }
  return [...seen];
}

// One search-param value as a string. The router types a param as possibly
// repeated (`?a=1&a=2`); a hand-edited URL like that just takes the first.
const one = (v: string | string[] | undefined): string =>
  (Array.isArray(v) ? v[0] : v) ?? "";

// Duration to show: a terminal run's total wall time (frozen `duration_ms`), or
// a live run's elapsed since creation against the ticking `now`.
function durationLabel(r: RunSummary, now: number): string {
  return isLive(r.status)
    ? duration(r.created_at, now)
    : duration(0, r.duration_ms);
}

export default function RepoView() {
  const params = useParams();
  const nav = useNavigate();
  const org = () => params.org!;
  const repo = () => params.repo!;

  // Remember this repo for the dashboard's "recently visited" row (browser-local).
  createEffect(() => recordVisit(org(), repo()));

  // The repo's forge web base (for commit/PR deep links); shared by all rows.
  const [repoUrl] = createResource(
    () => ({ org: org(), repo: repo() }),
    (k) => repoForgeUrl(k.org, k.repo).catch(() => null),
  );

  // This repo's Project, for whether its forge connection still reaches it.
  const [project, { refetch: refetchProject }] = createResource(
    () => ({ org: org(), repo: repo() }),
    (k) =>
      listProjects()
        .then((ps) => ps.find((p) => p.org === k.org && p.project === k.repo) ?? null)
        .catch(() => null),
  );
  const unreachable = () => project()?.unreachable_since != null;

  // Tab + filters are URL state (see the header comment).
  const location = useLocation();
  const [search, setSearch] = useSearchParams();
  const place = () => repoPlace({ tab: one(search.tab), section: one(search.section) }, location.hash);
  const tab = () => place().tab;
  // A tab switch is a navigation (pushes history, so Back returns to the
  // previous tab); a filter tweak replaces the entry so Back doesn't replay
  // every keystroke of a search. It leaves the section and the anchor behind,
  // which `setSearch` would keep: Settings opens at General again.
  const setTab = (t: RepoTab) =>
    nav(`${location.pathname}${repoPlaceQuery(location.search, { tab: t, section: "general" })}`, { scroll: false });
  const filterSetter = (key: string) => (v: string) => setSearch({ [key]: v }, { replace: true });
  const segment = (): StatusSegment => parseSegment(one(search.status));
  const setSegment = (f: StatusSegment) => filterSetter("status")(f === "all" ? "" : f);
  // Origin filters, client-side over the already-fetched rows (the Environment
  // and Deploys filters are sent to the server instead; see `rows`). `""` = "any";
  // `prFilter` holds the PR number stringified (search params are strings).
  const authorFilter = () => one(search.author);
  const setAuthorFilter = filterSetter("author");
  const branchFilter = () => one(search.branch);
  const setBranchFilter = filterSetter("branch");
  const prFilter = () => one(search.pr);
  const setPrFilter = filterSetter("pr");
  const pipelineFilter = () => one(search.pipeline);
  const setPipelineFilter = filterSetter("pipeline");
  const envFilter = () => one(search.env);
  const setEnvFilter = filterSetter("env");
  // Deploys toggle (`?deploy=1`): only deploy Runs — a pipeline or Step marked
  // `deploy: true`. Server-side, like the Environment.
  const deploysOnly = () => one(search.deploy) === "1";
  // The Environment picked in Settings › Secrets (`?secret_env=`); its own
  // key, so the Runs tab's Environment filter does not carry over.
  const secretEnv = () => one(search.secret_env);
  const setSecretEnv = filterSetter("secret_env");
  const setDeploysOnly = (on: boolean) => filterSetter("deploy")(on ? "1" : "");
  // Scheduled toggle (`?scheduled=1`): only Runs a schedule started (trigger
  // kind `cron`). Client-side, like the pipeline; a schedule on the Schedules
  // tab links here with its pipeline.
  const scheduledOnly = () => one(search.scheduled) === "1";
  const setScheduledOnly = (on: boolean) => filterSetter("scheduled")(on ? "1" : "");

  // Only this repo's tenanted runs, straight from the per-repo endpoint.
  // The Environment and Deploys filters are part of the request,
  // so they fetch the newest matching runs rather than filtering the newest
  // page. The fetch never fails the resource: a failed poll keeps the last
  // list that loaded (for the same request) and says when it loaded.
  const feedKey = (k: { org: string; repo: string; env: string; deploys: boolean }) =>
    `${k.org}/${k.repo}?env=${k.env}&deploy=${k.deploys}`;
  const runsRequest = () => ({ org: org(), repo: repo(), env: envFilter(), deploys: deploysOnly() });
  const [feed, { refetch }] = createResource(
    runsRequest,
    async (k, info): Promise<Feed<RunSummary>> => {
      const key = feedKey(k);
      try {
        const items = await listRepoRuns(k.org, k.repo, RUNS_LIMIT, runListFilter(k.env, k.deploys));
        return { key, items, at: Date.now(), failedAt: null };
      } catch (e) {
        if (isForbidden(e)) return { key, items: null, at: null, failedAt: null, refused: true };
        const prev = info.value?.key === key ? info.value : null;
        return { key, items: prev?.items ?? null, at: prev?.at ?? null, failedAt: Date.now() };
      }
    },
  );
  // Triggers that did not become a Run: a compile error, a yanked
  // library, a Policy. Shown between the Runs; an older server has none.
  // A failed poll keeps the last ones that loaded.
  const [refusedFeed, { refetch: refetchRefused }] = createResource(
    () => ({ org: org(), repo: repo() }),
    async (k, info): Promise<Feed<RefusedRun>> => {
      const key = `${k.org}/${k.repo}`;
      try {
        return { key, items: await listRefusedRuns(k.org, k.repo, REFUSED_LIMIT), at: Date.now(), failedAt: null };
      } catch {
        const prev = info.value?.key === key ? info.value : null;
        return { key, items: prev?.items ?? [], at: prev?.at ?? null, failedAt: Date.now() };
      }
    },
  );
  // `.latest`, never a read that suspends: a poll must not blank the list.
  // A list loaded for another request (the Environment just changed) is not
  // shown while the new one loads.
  const current = () => {
    const f = feed.latest;
    return f && f.key === feedKey(runsRequest()) ? f : null;
  };
  const rows = (): RunSummary[] | null => current()?.items ?? null;
  const refused = (): RefusedRun[] => {
    const f = refusedFeed.latest;
    return f && f.key === `${org()}/${repo()}` ? (f.items ?? []) : [];
  };

  // Runs and refused triggers that arrive while the list is read wait
  // behind the `N new Runs` pill. `seen` holds the keys on screen, per
  // request: a new request (another repo, Environment or Deploys) shows all
  // it loads.
  const [seenRuns, setSeenRuns] = createSignal<{ key: string; ids: Set<string> } | null>(null);
  const [seenRefused, setSeenRefused] = createSignal<{ key: string; ids: Set<string> } | null>(null);
  createEffect(() => {
    const f = feed.latest;
    if (!f?.items) return;
    if (untrack(seenRuns)?.key !== f.key) setSeenRuns({ key: f.key, ids: new Set(f.items.map((r) => r.id)) });
  });
  createEffect(() => {
    const f = refusedFeed.latest;
    if (!f) return;
    if (untrack(seenRefused)?.key !== f.key) setSeenRefused({ key: f.key, ids: new Set(f.items?.map((r) => String(r.id))) });
  });
  // Until `seen` catches up with a new request, every row is on screen.
  const shownRuns = () => {
    const s = seenRuns();
    return s && s.key === current()?.key ? splitArrived(rows() ?? [], (r) => r.id, s.ids).shown : (rows() ?? []);
  };
  const shownRefused = () => {
    const s = seenRefused();
    return s && s.key === `${org()}/${repo()}` ? splitArrived(refused(), (r) => String(r.id), s.ids).shown : refused();
  };
  /** Shows the rows that arrived: every loaded key is on screen. */
  const showArrived = () => {
    const f = feed.latest;
    if (f?.items) setSeenRuns({ key: f.key, ids: new Set(f.items.map((r) => r.id)) });
    const g = refusedFeed.latest;
    if (g) setSeenRefused({ key: g.key, ids: new Set(g.items?.map((r) => String(r.id))) });
  };

  // Live: poll both lists every 10s while the page is visible and on the
  // Runs tab, and once when it becomes visible again.
  const poll = () => {
    if (tab() !== "runs" || document.visibilityState !== "visible") return;
    if (!feed.loading) refetch();
    if (!refusedFeed.loading) refetchRefused();
  };
  const pollTimer = setInterval(poll, POLL_MS);
  const onVisible = () => {
    if (document.visibilityState === "visible") poll();
  };
  document.addEventListener("visibilitychange", onVisible);
  onCleanup(() => {
    clearInterval(pollTimer);
    document.removeEventListener("visibilitychange", onVisible);
  });
  // Try again waits for both lists, so its button shows the reads running.
  const retry = useAction(() => Promise.all([refetch(), refetchRefused()]));

  // The Project's Environments, for the Environment picker's options — the
  // loaded rows are already one Environment's once the filter is on. A caller
  // who can't read them still gets the Environments seen on runs.
  const [projectEnvRecords] = createResource(
    () => ({ org: org(), repo: repo() }),
    (k) => listEnvironments(k.org, k.repo).catch(() => [] as ProjectEnvironment[]),
  );
  const projectEnvs = () => (projectEnvRecords() ?? []).map((e) => e.name);
  /** The picker's label for an Environment name: its display name with the
   *  name beside it, or the name alone (an Environment seen only on runs). */
  const envLabel = (name: string) => {
    const env = (projectEnvRecords() ?? []).find((e) => e.name === name);
    return env ? environmentLabel(env) : name;
  };

  // A 1s heartbeat so in-flight runs show a live, ticking elapsed time, and
  // `updated Ns ago` counts. Terminal runs use their frozen `duration_ms`.
  const [now, setNow] = createSignal(Date.now());
  const tick = setInterval(() => setNow(Date.now()), 1000);
  onCleanup(() => clearInterval(tick));
  // The clock to the minute, for the day headers' names (`Today` becomes
  // `Yesterday` at midnight): a memo, so it changes once a minute.
  const minute = createMemo(() => Math.floor(now() / 60_000));

  // Option sets for the Filter panel's pickers, derived from whatever the
  // fetched rows carry — so you only ever pick a value that exists. A picker
  // with no values is left out unless it is set. Environments also take the
  // Project's own list, since the rows are filtered on the server.
  const authors = () => distinct(rows() ?? [], (r) => r.actor).sort();
  const branches = () => distinct(rows() ?? [], branchLabel).sort();
  const prNumbers = () => distinct(rows() ?? [], (r) => r.pr_number).sort((a, b) => b - a);
  const pipelines = () => distinct(rows() ?? [], (r) => r.pipeline).sort();
  const environments = () =>
    runEnvironmentOptions(projectEnvs() ?? [], rows() ?? [], envFilter());

  const panelFilters = (): PanelFilters => ({
    pipeline: pipelineFilter(),
    env: envFilter(),
    author: authorFilter(),
    branch: branchFilter(),
    pr: prFilter(),
    deploy: deploysOnly(),
    scheduled: scheduledOnly(),
  });
  const chips = () => filterChips(panelFilters());

  /** Clears the panel's filters; `status` too for the no-match state. */
  const clearFilters = (status = false) =>
    setSearch(
      {
        ...(status ? { status: "" } : {}),
        author: "", branch: "", pr: "", pipeline: "", env: "", deploy: "", scheduled: "",
      },
      { replace: true },
    );

  // Every filter but the status, ANDed. Each origin field is independently
  // nullable, so an engaged filter excludes any row that can't match it
  // (older runs predating origin-stamping fall out here), but a disengaged
  // one (`""`) never hides a row for lacking that field.
  const passes = (r: RunSummary) => {
    const author = authorFilter();
    const branch = branchFilter();
    const pr = prFilter();
    const pipeline = pipelineFilter();
    const env = envFilter();
    if (author && r.actor !== author) return false;
    if (branch && branchLabel(r) !== branch) return false;
    if (pr && String(r.pr_number ?? "") !== pr) return false;
    if (pipeline && r.pipeline !== pipeline) return false;
    // Already applied by the server; kept so a page still in flight from
    // the previous filter never shows under the new one.
    if (env && r.environment !== env) return false;
    if (deploysOnly() && !r.deploy) return false;
    if (scheduledOnly() && !isScheduled(r.trigger_kind)) return false;
    return true;
  };
  const rowFilter = (): RowFilter => ({
    author: authorFilter(),
    pipeline: pipelineFilter(),
    scheduled: scheduledOnly(),
    runOnly: !!branchFilter() || !!prFilter() || !!envFilter() || deploysOnly(),
  });

  // The rows on screen: the filtered Runs of the segment with refused
  // triggers between them. Counts are over the same rows.
  const listRows = createMemo(() => segmentRows(shownRuns().filter(passes), shownRefused(), segment(), rowFilter()));
  const counts = createMemo(() => segmentCounts(shownRuns().filter(passes), shownRefused(), rowFilter()));
  // A list that came back full may have older rows the server did not send:
  // a count over it is a lower bound (`50+`). A filter refusals cannot match
  // leaves them out, so a full refused list then counts for nothing.
  const fullLists = () => ({
    runs: (rows() ?? []).length >= RUNS_LIMIT,
    refused: !rowFilter().runOnly && refused().length >= REFUSED_LIMIT,
  });
  // How many rows of this view arrived since the list was last shown.
  const arrived = createMemo(() => {
    const all = segmentRows((rows() ?? []).filter(passes), refused(), segment(), rowFilter());
    const on = new Set(listRows().map(listKey));
    return all.filter((r) => !on.has(listKey(r))).length;
  });
  // With no row on screen (never ran, or no match) nothing would move, so
  // what arrives is shown at once; otherwise it waits behind the pill.
  // Computed, not an effect, so the empty state is never drawn for a list
  // that has rows to show.
  const arrivals = createMemo(() => arrivedView(listRows().length, arrived()));
  createComputed(() => {
    if (arrivals().showNow) untrack(showArrived);
  });

  // The rows in day groups, each replaced Run in a strip under the Run that
  // replaced it, flattened to keys: a row keeps its DOM across polls and
  // updates in place (a `<For>` over strings keys by value). Only a cancelled
  // Run is replaced. The groups depend on the rows only; a header's day name
  // reads the clock where it is drawn.
  const groups = createMemo(() =>
    dayGroups(
      placeReplaced(listRows(), (row) =>
        row.kind === "run" ? { ...row.run, replaced_by: replacedBy(row.run) } : null,
      ),
      (row) => (row.kind === "run" ? row.run.status : "refused"),
    ),
  );
  // The strips open on this page, by the key of the Run that replaced them.
  // Kept apart from the rows, so a poll does not close them; a strip that
  // moves to a newer replacer (its chain grew) opens closed.
  const [openStrips, setOpenStrips] = createSignal<ReadonlySet<string>>(new Set());
  const toggleStrip = (hostKey: string) =>
    setOpenStrips((s) => {
      const next = new Set(s);
      if (!next.delete(hostKey)) next.add(hostKey);
      return next;
    });
  // Drop the keys of Runs that no longer have a strip (a chain that grew
  // moved its strip to the newer replacer), so the set does not grow.
  createComputed(() => {
    const hosts = new Set<string>();
    for (const g of groups()) for (const item of g.items) if (item.group) hosts.add(listKey(item.row));
    const open = untrack(openStrips);
    if ([...open].some((k) => !hosts.has(k))) setOpenStrips(new Set([...open].filter((k) => hosts.has(k))));
  });
  const view = createMemo(() => listEntries(groups(), openStrips(), listKey));

  // The list's state: loading (nothing loaded yet), failed with nothing to
  // show, never ran, no match, or the list.
  const failedAt = () => current()?.failedAt ?? null;
  const loadedAt = () => current()?.at ?? null;
  // The server refused the Runs: then no tab of the repository can be read.
  const noAccess = () => current()?.refused === true;
  const shown = (t: RepoTab) => tab() === t && !noAccess();
  const loading = () => rows() === null && !failedAt();
  const neverRan = () =>
    (rows() ?? []).length === 0 && refused().length === 0 && !envFilter() && !deploysOnly();

  // The header CTA follows the tab: what you'd create in this context.
  const cta = () => {
    switch (tab()) {
      case "runs":
        return {
          label: "Run pipeline",
          icon: "play",
          onClick: () => nav(`/${org()}/${repo()}/run`),
        };
      default:
        return null;
    }
  };

  return (
    <section class="page">
      <Doodle icon="workflow" size={230} rotate={12} opacity={0.16} top="52px" right="48px" />

      {/* The heading row keeps the button's height on every tab, so the
          tabs never shift between tabs with and without it. */}
      <div class="page-head repo-head">
        <h1 class="crumb-head">
          <HomeCrumb size={20} sepClass="crumb-head-sep" />
          <RepoCrumb org={org()} repo={repo()} />
          <Show when={unreachable()}>
            <Pill tone="warn" look="dashed" class="repo-unreachable-tag" title={UNREACHABLE_NOTE}>
              unreachable
            </Pill>
          </Show>
        </h1>
        <Show when={cta()}>
          {(c) => (
            <button class="btn btn-primary repo-cta" aria-label={c().label} title={c().label} onClick={() => c().onClick()}>
              <Icon icon={c().icon} size={14} /> <span class="repo-cta-label">{c().label}</span>
            </button>
          )}
        </Show>
      </div>
      <Show when={unreachable()}>
        <p class="repo-unreachable-note">
          <Icon icon="alert-triangle" size={13} /> {UNREACHABLE_NOTE}{" "}
          <A href={orgPageHref(org())}>Organization page</A>
        </p>
      </Show>

      <div class="tabs repo-tabs">
        <For each={REPO_TABS}>
          {([key, label]) => (
            <button
              class={`tab ${tab() === key ? "on" : ""}`}
              data-label={label}
              onClick={() => setTab(key)}
            >
              {label}
            </button>
          )}
        </For>
      </div>

      <Show when={noAccess()}>
        <NoAccess refused={{ kind: "repo", org: org(), repo: repo() }} />
      </Show>

      {/* ---- Runs ---- */}
      <Show when={shown("runs")}>
        <div class="rl-bar">
          <div class="rl-segs" role="group" aria-label="Status">
            <For each={SEGMENTS}>
              {([key, label]) => (
                <button
                  type="button"
                  class="rl-seg"
                  classList={{ on: segment() === key }}
                  aria-pressed={segment() === key}
                  onClick={() => setSegment(key)}
                >
                  {label}
                  {/* No counts until the Runs load: the refused triggers
                      alone would count. */}
                  <Show when={rows() !== null}>
                    <span
                      class="rl-count"
                      classList={{ bad: (key === "failed" || key === "refused") && counts()[key] > 0 }}
                      title={
                        segmentCountLabel(key, counts()[key], fullLists()).endsWith("+")
                          ? "Counted over the newest rows loaded; older ones are not counted."
                          : undefined
                      }
                    >
                      {segmentCountLabel(key, counts()[key], fullLists())}
                    </span>
                  </Show>
                </button>
              )}
            </For>
          </div>
          <FilterPanel
            count={chips().length}
            pipeline={{ value: pipelineFilter(), set: setPipelineFilter, options: pipelines().map((p) => ({ value: p, label: p })) }}
            environment={{ value: envFilter(), set: setEnvFilter, options: environments().map((e) => ({ value: e, label: envLabel(e) })) }}
            author={{ value: authorFilter(), set: setAuthorFilter, options: authors().map((a) => ({ value: a, label: a })) }}
            branch={{ value: branchFilter(), set: setBranchFilter, options: branches().map((b) => ({ value: b, label: b })) }}
            pr={{ value: prFilter(), set: setPrFilter, options: prNumbers().map((p) => ({ value: String(p), label: `pr #${p}` })) }}
            deploys={deploysOnly()}
            onDeploys={setDeploysOnly}
            scheduled={scheduledOnly()}
            onScheduled={setScheduledOnly}
          />
          <span class="rl-spacer" />
          <Show when={loadedAt()}>
            {(at) => (
              <span
                class="rl-live"
                role="status"
                title="The list checks for new Runs every 10 seconds while this page is open"
              >
                <span class="rl-pulse" aria-hidden="true" />
                <span class="rl-live-text">Live · updated {(now(), relTime(at()))}</span>
              </span>
            )}
          </Show>
        </div>
        <Show when={chips().length > 0}>
          <div class="rl-chips">
            <For each={chips()}>
              {(c) => (
                <span class="rl-chip" title={c.full ?? undefined}>
                  <span class="rl-chip-k">{c.key}</span>
                  <Show when={c.value}>{(v) => <span class="rl-chip-v">{v()}</span>}</Show>
                  <button
                    type="button"
                    class="rl-chip-x"
                    aria-label={`Remove the ${c.key} filter`}
                    title="Remove"
                    onClick={() => filterSetter(c.param)("")}
                  >
                    <Icon icon="x" size={10} />
                  </button>
                </span>
              )}
            </For>
            <button type="button" class="rl-linkbtn" onClick={() => clearFilters()}>
              Clear all
            </button>
          </div>
        </Show>

        <Show when={failedAt()}>
          {(at) => (
            <div class="rl-errbar" role="alert">
              <Icon icon="alert-triangle" size={14} />
              <span>
                <Show when={rows() !== null} fallback="Could not load the Runs.">
                  Could not refresh the Runs. Showing what loaded at {clockTime(loadedAt() ?? at())}.
                </Show>
              </span>
              <span class="rl-spacer" />
              <BusyButton
                type="button"
                class="btn btn-ghost btn-sm"
                busy={retry.busy()}
                busyLabel="Trying again…"
                onClick={() => void retry.run()}
              >
                <Icon icon="rotate-cw" size={13} /> Try again
              </BusyButton>
            </div>
          )}
        </Show>

        <Show when={arrivals().pill > 0}>
          <div class="rl-newpill">
            <button type="button" onClick={showArrived}>
              <Icon icon="arrow-up" size={13} /> {arrivedLabel(arrivals().pill)}
            </button>
          </div>
        </Show>
        <Switch>
          <Match when={loading()}>
            <div class="runlist" aria-busy="true" aria-label="Loading the Runs">
              <For each={[0, 1, 2, 3, 4, 5]}>{(n) => <SkeletonRow n={n} />}</For>
            </div>
          </Match>
          <Match when={rows() === null}>{null}</Match>
          <Match when={neverRan()}>
            <div class="runlist">
              <div class="rl-empty rl-never">
                <div class="empty-land">
                  <AsciiScene scene={ponderIdle} fontSize={4} label="Beetle dozing with its back against its dung ball" />
                </div>
                <p class="rl-empty-title">This repo has not run yet</p>
                <p class="rl-empty-text">
                  Scarab starts a Run when a pipeline file in <span class="rl-mono">.scarab/</span> matches a push, a
                  pull request or a schedule.
                </p>
                <pre class="rl-code">{FIRST_PIPELINE}</pre>
                <div class="rl-empty-acts">
                  <a class="btn btn-ghost" href={PIPELINE_GUIDE} target="_blank" rel="noreferrer">
                    Read the pipeline guide
                  </a>
                  <button class="btn btn-primary" onClick={() => nav(`/${org()}/${repo()}/run`)}>
                    <Icon icon="play" size={14} /> Run pipeline
                  </button>
                </div>
              </div>
            </div>
          </Match>
          <Match when={listRows().length === 0}>
            <div class="runlist">
              <div class="rl-empty">
                <p class="rl-empty-title">No Runs match these filters</p>
                <p class="rl-empty-text">
                  <For each={noMatchSentence(panelFilters(), segment(), shownRuns().length)}>
                    {(p) => (p.t === "mono" ? <span class="rl-mono">{p.text}</span> : p.text)}
                  </For>
                </p>
                <div class="rl-empty-acts">
                  <button type="button" class="btn btn-ghost" onClick={() => clearFilters(true)}>
                    Clear filters
                  </button>
                </div>
              </div>
            </div>
          </Match>
          <Match when={true}>
            <div class="runlist">
              <For each={view().order}>
                {(k) => {
                  const entry = () => view().byKey.get(k);
                  // A key can change kind (a top row becomes a replaced Run when
                  // its replacer is shown), so the kind picks what is drawn.
                  const kind = createMemo(() => entry()?.t);
                  // The entry while it is of kind `t`, else the last one that
                  // was: a removed key reads its last entry until it goes.
                  const of = <K extends Entry["t"]>(t: K) => {
                    let last: Extract<Entry, { t: K }> | undefined;
                    return () => {
                      const e = entry();
                      if (e && e.t === t) last = e as Extract<Entry, { t: K }>;
                      return last!;
                    };
                  };
                  const day = of("day");
                  const row = of("row");
                  const strip = of("strip");
                  const kid = of("kid");
                  const runHref = (r: Row) => `/${org()}/${repo()}/runs/${(r as Extract<Row, { kind: "run" }>).run.id}`;
                  return (
                    <Switch>
                      <Match when={kind() === "day"}>
                        <DayHeader
                          label={dayLabel(day().g.at, minute() * 60_000)}
                          count={day().g.count}
                          failed={day().g.failed}
                        />
                      </Match>
                      <Match when={kind() === "row"}>
                        <Show
                          when={row().item.row.kind === "run"}
                          fallback={
                            <RefusedRow
                              r={(row().item.row as Extract<Row, { kind: "refused" }>).refused}
                              repoUrl={repoUrl()}
                            />
                          }
                        >
                          <RunListRow
                            r={(row().item.row as Extract<Row, { kind: "run" }>).run}
                            replaced={row().item.replaced}
                            host={!!row().item.group}
                            now={now()}
                            repoUrl={repoUrl()}
                            href={runHref(row().item.row)}
                          />
                        </Show>
                      </Match>
                      <Match when={kind() === "strip"}>
                        <ReplacedStrip
                          hostNumber={(strip().host.row as Extract<Row, { kind: "run" }>).run.run_number ?? null}
                          hostAt={strip().host.row.at}
                          group={strip().group}
                          open={strip().open}
                          onToggle={() => toggleStrip(strip().hostKey)}
                        />
                      </Match>
                      <Match when={kind() === "kid"}>
                        <RunListRow
                          r={(kid().item.row as Extract<Row, { kind: "run" }>).run}
                          replaced={kid().item.replaced}
                          kid={{ last: kid().last, hostAt: kid().host.row.at }}
                          id={stripRowId(kid().item.row)}
                          now={now()}
                          repoUrl={repoUrl()}
                          href={runHref(kid().item.row)}
                        />
                      </Match>
                    </Switch>
                  );
                }}
              </For>
            </div>
            <p class="rl-foot">
              Showing the latest {shownRuns().length} {shownRuns().length === 1 ? "Run" : "Runs"}
            </p>
          </Match>
        </Switch>
      </Show>

      {/* ---- Schedules ---- */}
      <Show when={shown("schedules")}>
        <RepoSchedules org={org()} repo={repo()} />
      </Show>

      {/* ---- Environments ---- */}
      <Show when={shown("environments")}>
        <RepoEnvironments org={org()} repo={repo()} />
      </Show>

      {/* ---- Settings ---- */}
      <Show when={shown("settings")}>
        <RepoSettings
          org={org()}
          repo={repo()}
          section={place().section}
          secretEnv={secretEnv()}
          onSecretEnv={setSecretEnv}
          project={project() ?? null}
          onProjectChanged={() => void refetchProject()}
        />
      </Show>
    </section>
  );
}

// ---- schedules (the Project's `on: cron:` triggers) -----------------------
// One table, a row per schedule: the pipeline, its expression (UTC, as read
// from the default branch), the next slot, how the last slot came out, and a
// link to the Runs tab showing that pipeline's scheduled Runs.

function RepoSchedules(props: { org: string; repo: string }) {
  // An older server has no schedules endpoint; it reads as none.
  const [schedules] = createResource(
    () => ({ org: props.org, repo: props.repo }),
    (k) => listSchedules(k.org, k.repo).catch(() => [] as Schedule[]),
  );
  const rows = () => schedules() ?? [];
  return (
    <Show when={!schedules.loading} fallback={<p class="empty">loading…</p>}>
      <Show
        when={rows().length > 0}
        fallback={
          <p class="empty">
            No schedules. Add <span class="mono">on: cron:</span> to a pipeline on the default
            branch and its schedule shows here.
          </p>
        }
      >
        <div class="panel">
          <table class="table lib-table sched-table fold" aria-label="Schedules">
            <thead>
              <tr>
                <th>Pipeline</th>
                <th>Schedule</th>
                <th>Next</th>
                <th>Last run</th>
                <th>Outcome</th>
                <th>
                  <span class="sr-only">Runs</span>
                </th>
              </tr>
            </thead>
            <tbody>
              <For each={rows()}>
                {(s) => <ScheduleRow org={props.org} repo={props.repo} s={s} />}
              </For>
            </tbody>
          </table>
        </div>
      </Show>
    </Show>
  );
}

/** One `on: cron:` schedule as a table row. */
function ScheduleRow(props: { org: string; repo: string; s: Schedule }) {
  const s = () => props.s;
  return (
    <tr>
      <td title={s().pipeline}>
        <span class="mono">{pipelineShortName(s().pipeline)}</span>
      </td>
      <td class="nowrap" title={`read from ${s().source_sha.slice(0, 7)} on the default branch`}>
        <span class="mono">{s().schedule}</span> UTC
      </td>
      <td class="nowrap" data-th="Next" title={absTime(s().next_fire_at)}>
        {untilTime(s().next_fire_at)}
      </td>
      <Show when={s().last_fire} fallback={<td class="subtle" data-th="Last run">not fired yet</td>}>
        {(f) => (
          <td class="nowrap" data-th="Last run" title={absTime(f().slot_at)}>
            <Show when={f().run_id} fallback={relTime(f().slot_at)}>
              {(id) => (
                <A class="oenv-link" href={`/${props.org}/${props.repo}/runs/${id()}`}>
                  {relTime(f().slot_at)}
                </A>
              )}
            </Show>
            <Show when={f().schedule !== s().schedule}>
              {" "}
              <span class="mono" title="the schedule that fired">
                {f().schedule}
              </span>
            </Show>
          </td>
        )}
      </Show>
      <td class="nowrap">
        <Show when={s().last_fire}>
          {(f) => <span class={`rr-status ${fireOutcome(f().outcome).tone}`}>{fireOutcome(f().outcome).label}</span>}
        </Show>
      </td>
      <td class="acts keep">
        <A
          class="btn btn-ghost btn-sm"
          href={scheduledRunsHref(props.org, props.repo, s().pipeline)}
          title={`the scheduled runs of ${pipelineShortName(s().pipeline)}`}
        >
          Runs
        </A>
      </td>
    </tr>
  );
}

// ---- the runs list ---------------------------------------------------------

/** A day header: `Today  9 runs · 3 failed or refused`. */
function DayHeader(props: { label: string; count: number; failed: number }) {
  const sum = () => daySummary(props);
  return (
    <div class="rr-day">
      {props.label}
      <span class="sum">
        {sum().runs}
        <Show when={sum().failed}>
          {(f) => (
            <>
              {" · "}
              <span class="failed">{f()}</span>
            </>
          )}
        </Show>
      </span>
    </div>
  );
}

/** The DOM id of a replaced Run's row, which its strip's button controls. */
const stripRowId = (row: Row): string => `rr-replaced-${row.kind === "run" ? row.run.id : row.refused.id}`;

/** The strip under a Run that replaced others: `▸ 3 replaced Runs #148 #146
 *  #144` and when they started (`09:10 – 14:05`). The words are the button
 *  that opens the replaced Runs as rows under it, on the rail that joins
 *  them to the replacer. */
function ReplacedStrip(props: {
  hostNumber: number | null;
  hostAt: number;
  group: ReplacedGroup<Row>;
  open: boolean;
  onToggle: () => void;
}) {
  const n = () => props.group.kids.length;
  const nums = () =>
    replacedNumbers(props.group.kids, (row) => (row.kind === "run" ? row.run.run_number : null));
  const of = () => (props.hostNumber != null ? ` of #${props.hostNumber}` : "");
  return (
    <div class="rr-strip" classList={{ open: props.open }}>
      <span />
      <button
        type="button"
        class="rr-disc"
        aria-expanded={props.open}
        aria-controls={props.open ? props.group.kids.map((k) => stripRowId(k.row)).join(" ") : undefined}
        aria-label={`${replacedLabel(n())}${of()}${props.open || !nums() ? "" : `: ${nums()}`}`}
        onClick={() => props.onToggle()}
      >
        <Icon icon="chevron-right" size={12} class="rr-chev" />
        <span>
          <span class="rr-disc-n">{n()}</span> {replacedNoun(n())}
          <Show when={!props.open && nums()}>
            <span class="rr-strip-nums">{nums()}</span>
          </Show>
        </span>
      </button>
      <span class="rr-strip-span" title="when they started">
        {replacedSpan(props.group, props.hostAt)}
      </span>
    </div>
  );
}

/** One Run's row. Its props are read where they are drawn, so a poll that
 *  changes a Run updates this row in place. `host` marks a Run with a strip
 *  under it; `kid` a replaced Run shown under its strip, `hostAt` being when
 *  the Run that replaced it started. */
function RunListRow(props: {
  r: RunSummary;
  replaced: Replaced | null;
  host?: boolean;
  kid?: { last: boolean; hostAt: number };
  id?: string;
  now: number;
  repoUrl?: string | null;
  href: string;
}) {
  const nav = useNavigate();
  const r = () => props.r;
  const ok = () => r().status === "succeeded";
  const st = () => rowStatus(r(), props.replaced);
  return (
    <div
      class="runrow"
      id={props.id}
      classList={{ ok: ok(), "rr-host": !!props.host, "rr-kid": !!props.kid, last: !!props.kid?.last }}
      onClick={() => nav(props.href)}
    >
      {/* The status word's tone: a Run a person stopped at a gate gets the
          Rejected mark. */}
      <StatusMark status={st().tone} />
      <div class="rr-num">
        <RunNumber n={r().run_number} id={r().id} />
      </div>
      <div class="rr-main">
        <RowTitle pipeline={r().pipeline} kind={r().trigger_kind} title={r().trigger_title} />
        <OriginLine
          kind={r().trigger_kind}
          line={kindFirst({
            kind: r().trigger_kind,
            ref: r().git_ref,
            pr: r().pr_number,
            // A server that sends a pull request's head branch names it here.
            head: r().origin_pr_head,
            base: r().origin_pr_base,
            title: r().trigger_title,
          })}
          sha={r().sha}
          author={authorSlot(r().trigger_kind, r().actor)}
          commitUrl={forgeCommitUrl(props.repoUrl, r().sha)}
          prUrl={forgePrUrl(props.repoUrl, r().pr_number)}
          deploy={deployTag(r().deploy, r().environment)}
        />
      </div>
      <RowStatus
        word={st().word}
        tone={st().tone}
        detail={st().detail}
        quiet={ok()}
        clock={props.kid ? clockBeside(r().created_at, props.kid.hostAt) : clockTime(r().created_at)}
        when={`${relTime(r().created_at)} · ${absTime(r().created_at)}`}
        duration={durationLabel(r(), props.now)}
        live={isLive(r().status)}
        allowed={allowedFailuresText(r().allowed_failures ?? 0, true)}
      />
    </div>
  );
}

/** One picker of the Filter panel. */
type PanelPick = { value: string; set: (v: string) => void; options: SelectOption[] };

/** The Filter button and its panel: the pickers for pipeline, Environment,
 *  author, branch and PR, and the Deploys only and Scheduled only switches.
 *  A popover under the button; a sheet at the bottom of the screen on a
 *  phone. Closes on Escape (focus returns to the button) and on a click
 *  outside it. A picker's list is portalled to <body>, so a click in it is
 *  not outside. */
function FilterPanel(props: {
  count: number;
  pipeline: PanelPick;
  environment: PanelPick;
  author: PanelPick;
  branch: PanelPick;
  pr: PanelPick;
  deploys: boolean;
  onDeploys: (on: boolean) => void;
  scheduled: boolean;
  onScheduled: (on: boolean) => void;
}) {
  const [open, setOpen] = createSignal(false);
  const id = createUniqueId();
  let button: HTMLButtonElement | undefined;
  let panel: HTMLDivElement | undefined;
  const close = (refocus: boolean) => {
    setOpen(false);
    if (refocus) button?.focus();
  };
  const onKey = (e: KeyboardEvent) => {
    if (e.key === "Escape" && open()) close(true);
  };
  const onDown = (e: PointerEvent) => {
    const t = e.target as Node | null;
    if (!open() || !t) return;
    if (panel?.contains(t) || button?.contains(t)) return;
    if (t instanceof Element && t.closest(".ss-pop")) return;
    close(false);
  };
  document.addEventListener("keydown", onKey);
  document.addEventListener("pointerdown", onDown);
  onCleanup(() => {
    document.removeEventListener("keydown", onKey);
    document.removeEventListener("pointerdown", onDown);
  });
  const toggle = () => {
    if (open()) return close(false);
    setOpen(true);
    queueMicrotask(() => panel?.querySelector<HTMLElement>("button, [tabindex]")?.focus());
  };
  // Label, icon, placeholder, the picker, and whether its values are
  // machine values (set in Mono).
  const picks: [string, string, string, () => PanelPick, boolean][] = [
    ["Pipeline", "workflow", "any pipeline", () => props.pipeline, true],
    ["Environment", "shield-check", "any environment", () => props.environment, false],
    ["Author", "user", "any author", () => props.author, true],
    ["Branch", "git-branch", "any branch", () => props.branch, true],
    ["Pull request", "git-pull-request", "any PR", () => props.pr, false],
  ];
  return (
    <span class="rl-pop">
      <button
        type="button"
        class="rl-fbtn"
        classList={{ on: open() }}
        ref={button}
        aria-expanded={open()}
        aria-controls={id}
        onClick={toggle}
      >
        <Icon icon="filter" size={13} /> Filter
        <Show when={props.count > 0}>
          <span class="rl-badge" aria-label={`${props.count} on`}>
            {props.count}
          </span>
        </Show>
      </button>
      <Show when={open()}>
        <div class="rl-sheet-backdrop" aria-hidden="true" />
        <div class="rl-panel" id={id} role="dialog" aria-label="Filter the Runs" ref={panel}>
          <For each={picks}>
            {([label, icon, placeholder, pick, mono]) => (
              <Show when={pick().options.length > 0 || pick().value}>
                <div class="rl-prow">
                  <span class="rl-pk">
                    <Icon icon={icon} size={13} /> {label}
                  </span>
                  <SearchSelect
                    class="ss-block"
                    mono={mono}
                    clearable
                    placeholder={placeholder}
                    searchPlaceholder={`Search ${label.toLowerCase()}s…`}
                    aria-label={label}
                    value={pick().value}
                    onChange={pick().set}
                    options={pick().options}
                  />
                </div>
              </Show>
            )}
          </For>
          <div class="rl-switches">
            <button
              type="button"
              role="switch"
              class="rl-switch"
              aria-checked={props.deploys}
              title="only deploy runs: a pipeline or step marked `deploy: true`"
              onClick={() => props.onDeploys(!props.deploys)}
            >
              <span class="rl-track" aria-hidden="true" />
              Deploys only
            </button>
            <button
              type="button"
              role="switch"
              class="rl-switch"
              aria-checked={props.scheduled}
              title="only runs a schedule started: a pipeline's `on: cron:`"
              onClick={() => props.onScheduled(!props.scheduled)}
            >
              <span class="rl-track" aria-hidden="true" />
              Scheduled only
            </button>
          </div>
        </div>
      </Show>
    </span>
  );
}

/** A trigger that did not become a Run: where a Run would be. Why it was
 *  refused, its fix and any other errors are in the status word's card. */
function RefusedRow(props: { r: RefusedRun; repoUrl?: string | null }) {
  const r = () => props.r;
  const pr = () => pullNumber(r().git_ref);
  const card = () => {
    const sum = refusalSummary(r().errors, r().message);
    const fixes = [sum.fix, r().reason_kind === "yanked" ? "an org admin upgrades the installation, then push again" : null].filter(
      (f): f is string => !!f,
    );
    const others = r()
      .errors.slice(1)
      .map((e) => refusalSummary([e], e.message).what);
    return refusalDetail(sum.what, fixes, others);
  };
  return (
    <div class="runrow refused">
      <StatusMark status="refused" />
      <div class="rr-num">
        <span class="rr-nonum" title="no Run: the trigger was refused">
          –
        </span>
      </div>
      <div class="rr-main">
        <RowTitle pipeline={pipelineShortName(r().pipeline)} kind={r().trigger_kind} title={r().title} />
        <OriginLine
          kind={r().trigger_kind}
          line={kindFirst({ kind: r().trigger_kind, ref: r().git_ref, title: r().title })}
          sha={r().sha}
          author={authorSlot(r().trigger_kind, r().actor)}
          commitUrl={forgeCommitUrl(props.repoUrl, r().sha)}
          prUrl={forgePrUrl(props.repoUrl, pr())}
        />
      </div>
      <RowStatus
        word={statusWord("refused")}
        tone="refused"
        detail={card()}
        clock={clockTime(r().created_at)}
        when={`${relTime(r().created_at)} · ${absTime(r().created_at)}`}
      />
    </div>
  );
}
