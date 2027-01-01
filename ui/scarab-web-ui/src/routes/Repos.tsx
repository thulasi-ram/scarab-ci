// Dashboard — the engineer's landing tier, driven by the real API:
// (1) an ACTION INBOX of the gates waiting for a decision, grouped by Run, and
// a line for the gates rejected in the last 7 days (components/GateInbox); (2) the
// repositories the viewer PINNED and the ones RECENTLY VISITED, two rows of
// status cards kept in this browser (src/visited.ts), each card with a
// pass/fail bar strip of its last runs; (3) the full repo list,
// most-recently-active first, with a search for orgs with many repos. The star
// on a card or a list row pins and unpins. Someone who holds no role sees whom
// to ask for one instead.
import { For, Show, createEffect, createMemo, createResource, createSignal } from "solid-js";
import { A } from "@solidjs/router";
import { listProjects, listRepoRuns, type Project } from "../api/client";
import { getPinned, getPlaces, getVisited, placeRecent, RECENT_PLACES, repoKey, savePlaces, togglePin } from "../visited";
import { me } from "../session";
import { addConnectionHref } from "../settings-nav";
import { orgPageHref } from "../org-page";
import { relTime, absTime } from "../fmt";
import Icon from "../components/Icon";
import RunBars from "../components/RunBars";
import AsciiScene from "../components/AsciiScene";
import dungroller from "../../../brand/ascii/generated/dungroller-bare.json";
import GateInbox from "../components/GateInbox";
import NoAccess from "../components/NoAccess";
import { HomeCrumb } from "../components/PageCrumbs";

// The empty repo list: where repositories come from. An org admin enables
// them on the org's page; with no org yet, a global admin connects a forge on
// New organization (the one place a first connection is added). So this links
// there and offers no form of its own.
function NoRepos() {
  const orgs = () => (me()?.can_administer ? me()!.admin_orgs : []);
  const connect = () => (me() ? addConnectionHref(me()!) : null);
  return (
    <>
      No repositories enabled yet.{" "}
      <Show
        when={orgs().length > 0}
        fallback={
          <Show
            when={connect()}
            fallback="An organization admin enables them on the organization's page."
          >
            {(h) => (
              <>
                <A href={h()}>Connect a forge</A> to bring them in.
              </>
            )}
          </Show>
        }
      >
        Enable them on the page of{" "}
        <For each={orgs()}>
          {(o, i) => (
            <>
              {i() > 0 ? ", " : ""}
              <A href={orgPageHref(o)} class="mono">
                {o}
              </A>
            </>
          )}
        </For>
        .
      </Show>
    </>
  );
}

// The star that pins a repository to the dashboard. It sits beside the card's
// or the row's link, not in it: a control in a link cannot be reached apart
// from the link. Its name stays the same and `aria-pressed` says the state.
function PinStar(props: { p: Project; pinned: boolean; onToggle: (p: Project) => void }) {
  return (
    <button
      type="button"
      class="pin-star"
      data-repo={repoKey(props.p)}
      aria-pressed={props.pinned}
      aria-label={`Pin ${repoKey(props.p)}`}
      title={props.pinned ? "Unpin from the dashboard" : "Pin to the dashboard"}
      onClick={() => props.onToggle(props.p)}
    >
      <Icon icon="star" size={15} />
    </button>
  );
}

// One status card: the repo's last runs as a pass/fail strip.
function RepoStatusCard(props: { p: Project }) {
  const [runs] = createResource(
    () => props.p,
    (p) => listRepoRuns(p.org, p.project, 14),
  );
  const settled = () =>
    (runs() ?? []).filter(
      (r) => r.status === "succeeded" || r.status === "failed" || r.status === "cancelled",
    );
  const passRate = () => {
    const s = settled();
    if (!s.length) return null;
    return Math.round((s.filter((r) => r.status === "succeeded").length / s.length) * 100);
  };
  return (
    <A href={`/${props.p.org}/${props.p.project}`} class="rcard">
      <div class="rcard-head">
        <span class="repo-name">
          <span class="repo-org">{props.p.org} /</span> {props.p.project}
        </span>
      </div>
      <RunBars runs={runs() ?? []} />
      <div class="rcard-foot mono">
        <Show when={passRate() !== null} fallback={<span class="subtle">no runs yet</span>}>
          <span class={passRate()! >= 90 ? "ok" : passRate()! >= 60 ? "warn" : "fail"}>
            {passRate()}% pass
          </span>
        </Show>
        <Show when={props.p.last_run_at}>
          <span class="dotsep">·</span>
          <span class="subtle" title={absTime(props.p.last_run_at!)}>
            {relTime(props.p.last_run_at!)}
          </span>
        </Show>
      </div>
    </A>
  );
}

// A labelled row of status cards; nothing without a card.
function CardRow(props: {
  label: string;
  repos: Project[];
  isPinned: (p: Project) => boolean;
  onTogglePin: (p: Project) => void;
}) {
  return (
    <Show when={props.repos.length > 0}>
      <div class="dash-label">
        {props.label}
        <span class="count">· {props.repos.length}</span>
      </div>
      <ul class="rcard-grid" aria-label={props.label}>
        <For each={props.repos}>
          {(p) => (
            <li class="rcard-cell">
              <RepoStatusCard p={p} />
              <PinStar p={p} pinned={props.isPinned(p)} onToggle={props.onTogglePin} />
            </li>
          )}
        </For>
      </ul>
    </Show>
  );
}

export default function Repos() {
  const [projects] = createResource(listProjects);
  const [query, setQuery] = createSignal("");

  // The stored lists name repositories; the project list has the rest. A
  // stored repository that is not in it shows nowhere and stays stored.
  const byKey = createMemo(() => new Map((projects() ?? []).map((p) => [repoKey(p), p])));
  const known = (refs: { org: string; project: string }[]) =>
    refs.map((r) => byKey().get(repoKey(r))).filter((p): p is Project => p !== undefined);

  const [pins, setPins] = createSignal(getPinned() ?? []);
  const isPinned = (p: Project) => pins().some((r) => repoKey(r) === repoKey(p));
  const pinned = createMemo(() => known(pins()));

  // Recently visited, less the pinned ones: each card keeps its place.
  const visited = getVisited();
  const recent = createMemo<Project[]>(
    (places) => placeRecent(places.length > 0 ? places : getPlaces(), known(visited).filter((p) => !isPinned(p))),
    [],
  );
  createEffect(() => recent().length > 0 && savePlaces(recent()));

  // With nothing visited, the most active repositories, so the row is not
  // empty in a new browser.
  const usingFallback = () => recent().length === 0;
  const cards = createMemo(() =>
    usingFallback() ? (projects() ?? []).filter((p) => !isPinned(p)).slice(0, RECENT_PLACES) : recent(),
  );

  // The pins are read again first: another tab may have changed them. With
  // storage off, the ones on this page are all there are. A card that changes
  // rows is drawn anew, so focus goes to the same repository's star where it
  // now is.
  const onTogglePin = (p: Project) => {
    const star = document.activeElement;
    setPins(togglePin(getPinned() ?? pins(), p));
    if (star?.isConnected) return;
    document.querySelector<HTMLElement>(`.pin-star[data-repo="${CSS.escape(repoKey(p))}"]`)?.focus();
  };

  // The full list, most-recently-active first (server-sorted), client-filtered.
  const filtered = createMemo<Project[]>(() => {
    const q = query().trim().toLowerCase();
    const projs = projects() ?? [];
    if (!q) return projs;
    return projs.filter((p) =>
      `${p.org}/${p.project} ${p.owner}/${p.name}`.toLowerCase().includes(q),
    );
  });

  return (
    <>
      <section class="page">
        <div class="page-head">
          <h1 class="crumb-head">
            <HomeCrumb size={20} sepClass="crumb-head-sep" />
            <span>Dashboard</span>
          </h1>
        </div>
        {/* Empty, like a repository's when it has no action: the row keeps the
            first block at the height of the tabs on the other pages. */}
        <div class="page-toolbar" />

        {/* Someone with no role anywhere has nothing below to read. */}
        <Show when={!me()?.no_role} fallback={<NoAccess refused={{ kind: "nothing" }} />}>
          {/* ── Waiting on you: the gates waiting for a decision, and the
              gates rejected in the last 7 days. It polls on its own, so the
              repo list's loading never hides it. ── */}
          <GateInbox />

          <Show when={projects.error}>
            <p class="error">Could not load repositories. Is the server up?</p>
          </Show>

          <Show when={!projects.loading} fallback={<p class="empty">loading…</p>}>
            {/* ── Pinned, then recently visited (status cards) ─────────────────── */}
            <CardRow label="Pinned" repos={pinned()} isPinned={isPinned} onTogglePin={onTogglePin} />
            <CardRow
              label={usingFallback() ? "Most active" : "Recently visited"}
              repos={cards()}
              isPinned={isPinned}
              onTogglePin={onTogglePin}
            />

            {/* ── All repos (recency-sorted, searchable) ───────────────────────── */}
            <div class="dash-label repos-label">
              Repos <span class="count">· {projects()?.length ?? 0}</span>
              <Show when={(projects()?.length ?? 0) > 6}>
                <div class="repo-search">
                  <Icon icon="search" size={13} />
                  <input
                    type="text"
                    placeholder="Filter repos…"
                    value={query()}
                    onInput={(e) => setQuery(e.currentTarget.value)}
                  />
                </div>
              </Show>
            </div>
            <Show
              when={filtered().length > 0}
              fallback={<p class="empty">{query() ? "No repos match." : <NoRepos />}</p>}
            >
              <div class="repo-list">
                <For each={filtered()}>
                  {(p) => (
                    <div class="repo-item">
                      <A href={`/${p.org}/${p.project}`} class="repo-row">
                        <Icon icon="git-branch" size={14} class="rr-ico" />
                        <span class="repo-name">
                          <span class="repo-org">{p.org} /</span> {p.project}
                        </span>
                        {/* The forge repo the project is bound to; only worth a
                            second line when it is not named like the project. */}
                        <Show
                          when={
                            `${p.owner}/${p.name}`.toLowerCase() !==
                            `${p.org}/${p.project}`.toLowerCase()
                          }
                        >
                          <span class="rr-coord mono">
                            {p.owner}/{p.name}
                          </span>
                        </Show>
                        <span class="rr-when mono">
                          {p.last_run_at ? relTime(p.last_run_at) : "never run"}
                        </span>
                        <Icon icon="chevron-right" size={15} class="repo-go" />
                      </A>
                      <PinStar p={p} pinned={isPinned(p)} onToggle={onTogglePin} />
                    </div>
                  )}
                </For>
              </div>
            </Show>
          </Show>
        </Show>
      </section>

      <footer class="dash-footer rolling" aria-hidden="true">
        <div class="roller">
          <AsciiScene scene={dungroller} fontSize={3.33} playing={true} />
        </div>
      </footer>
    </>
  );
}
