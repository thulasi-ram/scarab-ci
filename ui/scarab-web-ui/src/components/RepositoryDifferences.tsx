// Org settings › Repository differences: every setting of a repository that is
// not the org's, the weakest first. The server compares them; this lists its
// rows, filters them (the filters are in the URL), and names what the list
// does not have: parts the caller may not read, repositories that are not
// enabled, and what it does not compare.
//
// It is the one page of an org's settings its Readers open too. They see no
// names of secrets and cloud identities, and get no link to a page for admins.
import { createResource, createSignal, createUniqueId, For, Match, Show, Switch } from "solid-js";
import { A, useSearchParams } from "@solidjs/router";
import {
  isForbidden,
  repositoryDifferences,
  repositoryDifferencesCsv,
  type Difference,
  type RepositoryDifferences as Differences,
} from "../api/client";
import { absTime, relTime } from "../fmt";
import {
  DIFFERENCE_KINDS,
  historyHref,
  kindLabel,
  notShown,
  opens,
  settingsText,
  summaryText,
  VERDICTS,
  verdictTone,
} from "../repository-differences";
import { me } from "../session";
import { administers, orgHref } from "../settings-nav";
import BusyButton, { useAction } from "./BusyButton";
import CsvDownload from "./CsvDownload";
import { DetailRow, DetailRows } from "./DetailRows";
import { Select } from "./Field";
import Icon from "./Icon";
import PageAction from "./PageAction";
import Pill from "./Pill";

type Read = { page: Differences } | { refused: true } | { failed: string };

const one = (v: unknown) => (typeof v === "string" ? v : "");

export default function RepositoryDifferences(props: { org: string }) {
  const [search, setSearch] = useSearchParams();
  const verdict = () => VERDICTS.find((v) => v === search.verdict) ?? "";
  const kind = () => DIFFERENCE_KINDS.find((k) => k === search.kind) ?? "";
  const repository = () => one(search.repository);
  const filters = () => ({
    verdict: verdict() || undefined,
    kind: kind() || undefined,
    repository: repository() || undefined,
  });
  const filter = (f: Record<string, string>) =>
    setSearch(Object.fromEntries(Object.entries(f).map(([k, v]) => [k, v || undefined])), { replace: true });

  const [data, { refetch, mutate }] = createResource(
    () => ({ org: props.org, filters: filters() }),
    async (k): Promise<Read> => {
      try {
        return { page: await repositoryDifferences(k.org, k.filters) };
      } catch (e) {
        if (isForbidden(e)) return { refused: true };
        return { failed: e instanceof Error ? e.message : "the server did not answer" };
      }
    },
  );
  // `latest` keeps the list on screen while a filter reads it again.
  const page = () => {
    const r = data.latest;
    return r && "page" in r ? r.page : undefined;
  };
  const failed = () => {
    const r = data.latest;
    return r && "failed" in r ? r.failed : null;
  };
  const refused = () => {
    const r = data.latest;
    return !!r && "refused" in r;
  };
  const retry = useAction(async () => refetch());
  const more = useAction(async () => {
    const was = page();
    if (!was?.next_cursor) return;
    const next = await repositoryDifferences(props.org, { ...filters(), cursor: was.next_cursor });
    // A filter changed meanwhile: these rows are of another list.
    if (page() === was) mutate({ page: { ...next, rows: [...was.rows, ...next.rows] } });
  });
  const admin = () => administers(me(), props.org);
  const filtered = () => !!(verdict() || kind() || repository());

  return (
    <>
      <Show when={page()}>
        <PageAction>
          <CsvDownload
            read={() => repositoryDifferencesCsv(props.org)}
            label="Download CSV"
            title="Every row, those of repositories that are not enabled too, as a CSV file"
          />
        </PageAction>
      </Show>
      <Switch
        fallback={
          <div class="panel">
            <div class="secrets-body">
              <p class="empty" role="status">loading…</p>
            </div>
          </div>
        }
      >
        <Match when={refused()}>
          <div class="panel">
            <div class="secrets-body">
              <p class="empty">
                This page needs a role on the org <b class="mono">{props.org}</b>. What a repository of
                yours changes is on its own Environments and Settings tabs.
              </p>
            </div>
          </div>
        </Match>
        <Match when={failed()}>
          {(why) => (
            <div class="panel">
              <div class="secrets-body rdiff-failed">
                <span class="error" role="alert">Could not load the differences: {why()}</span>
                <BusyButton
                  class="btn btn-ghost btn-sm"
                  type="button"
                  busy={retry.busy()}
                  busyLabel="Loading…"
                  onClick={() => void retry.run()}
                >
                  Try again
                </BusyButton>
              </div>
            </div>
          )}
        </Match>
        <Match when={page()}>
          {(p) => (
            <>
              <For each={notShown(p(), props.org)}>{(text) => <p class="rdiff-line">{text}</p>}</For>
              <div class="panel" aria-busy={data.loading}>
                <div class="panel-h">
                  <span>{summaryText(p().summary)}</span>
                  <span class="subtle">Weaker first</span>
                </div>
                <Show when={p().summary.differing > 0}>
                  <Filters
                    page={p()}
                    verdict={verdict()}
                    kind={kind()}
                    repository={repository()}
                    onFilter={filter}
                  />
                </Show>
                <Show
                  when={p().rows.length > 0}
                  fallback={
                    <div class="secrets-body">
                      <p class="empty">
                        {filtered()
                          ? "No difference matches these filters."
                          : p().secrets === "read" && p().cloud_identities === "read"
                            ? `Every repository of ${props.org} uses the org's settings as they are.`
                            : "No difference in what this list has."}
                      </p>
                    </div>
                  }
                >
                  <DifferenceTable org={props.org} rows={p().rows} admin={admin()} label="Differences" />
                  <Show when={p().next_cursor}>
                    <div class="rdiff-more">
                      <BusyButton
                        class="btn btn-ghost btn-sm"
                        type="button"
                        busy={more.busy()}
                        busyLabel="Loading…"
                        onClick={() => void more.run()}
                      >
                        Show more
                      </BusyButton>
                      <Show when={more.failure()}>
                        <span class="error" role="alert">{more.failure()}</span>
                      </Show>
                    </div>
                  </Show>
                </Show>
              </div>
              <Show when={p().left.length > 0}>
                <LeftRepositories org={props.org} page={p()} admin={admin()} />
              </Show>
              <NotCompared org={props.org} admin={admin()} />
            </>
          )}
        </Match>
      </Switch>
    </>
  );
}

function Filters(props: {
  page: Differences;
  verdict: string;
  kind: string;
  repository: string;
  onFilter: (f: Record<string, string>) => void;
}) {
  const kinds = () =>
    DIFFERENCE_KINDS.filter((k) => k === props.kind || (props.page.summary.by_kind[k] ?? 0) > 0);
  // The picked one stays in the list after its last difference goes.
  const repositories = () => {
    const names = props.page.repositories;
    return !props.repository || names.includes(props.repository) ? names : [props.repository, ...names];
  };
  return (
    <div class="rt-filters rdiff-filters">
      <div class="rdiff-chips" role="group" aria-label="Compared with the org">
        <For each={VERDICTS}>
          {(v) => (
            <button
              class="chip"
              type="button"
              aria-pressed={props.verdict === v}
              onClick={() => props.onFilter({ verdict: props.verdict === v ? "" : v })}
            >
              {v[0]!.toUpperCase() + v.slice(1)} <span class="mono">{props.page.summary[v]}</span>
            </button>
          )}
        </For>
      </div>
      <Select
        aria-label="Repository"
        value={props.repository}
        onValue={(v) => props.onFilter({ repository: v })}
      >
        <option value="">All repositories</option>
        <For each={repositories()}>{(r) => <option value={r}>{r}</option>}</For>
      </Select>
      <Select aria-label="Setting" value={props.kind} onValue={(v) => props.onFilter({ kind: v })}>
        <option value="">All settings</option>
        <For each={kinds()}>{(k) => <option value={k}>{kindLabel(k)}</option>}</For>
      </Select>
    </div>
  );
}

function DifferenceTable(props: { org: string; rows: Difference[]; admin: boolean; label: string }) {
  return (
    <table class="envt rdiff-table" aria-label={props.label}>
      <thead>
        <tr>
          <th class="rdiff-repo">Repository</th>
          <th class="rdiff-verdict">
            <span class="sr-only">Compared with the org</span>
          </th>
          <th>Setting</th>
          <th>Org</th>
          <th>This repository</th>
          <th class="rdiff-when">Last change</th>
        </tr>
      </thead>
      <tbody>
        <For each={props.rows}>{(d) => <DifferenceRow org={props.org} d={d} admin={props.admin} />}</For>
      </tbody>
    </table>
  );
}

function DifferenceRow(props: { org: string; d: Difference; admin: boolean }) {
  const d = () => props.d;
  const detailId = createUniqueId();
  const [open, setOpen] = createSignal(false);
  const toggle = () => setOpen((o) => !o);
  const onKey = (e: KeyboardEvent) => {
    if (e.target !== e.currentTarget || (e.key !== "Enter" && e.key !== " ")) return;
    e.preventDefault();
    toggle();
  };
  return (
    <>
      <tr
        class="envt-row"
        tabindex="0"
        aria-expanded={open()}
        aria-controls={open() ? detailId : undefined}
        onClick={toggle}
        onKeyDown={onKey}
      >
        <td>
          <div class="envt-who">
            <span class="envt-chev" aria-hidden="true">
              <Icon icon={open() ? "chevron-down" : "chevron-right"} size={14} />
            </span>
            <span class="mono rdiff-name">{d().repository}</span>
          </div>
        </td>
        <td>
          <Pill tone={verdictTone(d().verdict)}>{d().verdict}</Pill>
        </td>
        <td>
          {kindLabel(d().kind)} <span class="mono rdiff-name">{d().name}</span>
          <Show when={d().environment && d().environment !== d().name}>
            {" "}
            in {d().environment}
          </Show>
        </td>
        <td data-th="Org:">{d().org}</td>
        <td data-th="Here:" class="rdiff-here">{d().here}</td>
        <td data-th="Last change:">
          <Show when={d().changed_at} fallback={<span class="subtle">Not recorded</span>}>
            {(at) => <span title={absTime(at())}>{relTime(at())}</span>}
          </Show>
          <Show when={d().changed_at}>
            <div class="subtle">
              <Show when={d().changed_by} fallback="by: not recorded">
                <span class="mono">{d().changed_by}</span>
              </Show>
            </div>
          </Show>
        </td>
      </tr>
      <Show when={open()}>
        <tr class="envt-detail" id={detailId}>
          <td colspan="6">
            <p class="rdiff-why">{d().explanation}</p>
            <span class="rdiff-acts">
              <Show when={opens(props.org, d(), props.admin)}>
                {(to) => (
                  <A class="row-act" href={to().href}>
                    {to().label}
                  </A>
                )}
              </Show>
              <Show when={props.admin}>
                <A class="row-act" href={historyHref(props.org, d())}>
                  History
                </A>
              </Show>
            </span>
          </td>
        </tr>
      </Show>
    </>
  );
}

function LeftRepositories(props: { org: string; page: Differences; admin: boolean }) {
  const rest = () => props.page.left_total - props.page.left.length;
  return (
    <div class="panel">
      <div class="panel-h">
        <span>Left by repositories that are not enabled</span>
        <span class="subtle">Applies again if one is enabled</span>
      </div>
      <DetailRows>
        <For each={props.page.left}>
          {(l) => (
            <LeftRepository org={props.org} repository={l.repository} settings={l.settings} admin={props.admin} />
          )}
        </For>
        <Show when={rest() > 0}>
          <DetailRow label="And others">{rest()} more: the CSV has them all.</DetailRow>
        </Show>
      </DetailRows>
    </div>
  );
}

function LeftRepository(props: { org: string; repository: string; settings: number; admin: boolean }) {
  const [rows, setRows] = createSignal<Difference[] | null>(null);
  const show = useAction(async () => {
    const all: Difference[] = [];
    let cursor: string | undefined;
    do {
      const page = await repositoryDifferences(props.org, { left: true, repository: props.repository, cursor });
      all.push(...page.rows);
      cursor = page.next_cursor ?? undefined;
    } while (cursor);
    setRows(all);
  });
  return (
    <div class="drow-item">
      <DetailRow
        label={<span class="mono">{props.repository}</span>}
        note={<Show when={show.failure()}><span class="error" role="alert">{show.failure()}</span></Show>}
        action={
          <Show
            when={!rows()}
            fallback={
              <button
                class="row-act"
                type="button"
                aria-label={`Hide the settings of ${props.repository}`}
                aria-expanded="true"
                onClick={() => setRows(null)}
              >
                Hide
              </button>
            }
          >
            <BusyButton
              class="row-act"
              type="button"
              aria-label={`Show the settings of ${props.repository}`}
              aria-expanded="false"
              busy={show.busy()}
              busyLabel="Loading…"
              onClick={() => void show.run()}
            >
              Show
            </BusyButton>
          </Show>
        }
      >
        {settingsText(props.settings)}
      </DetailRow>
      <Show when={rows()}>
        {(found) => (
          <DifferenceTable
            org={props.org}
            rows={found()}
            admin={props.admin}
            label={`Settings of ${props.repository}`}
          />
        )}
      </Show>
    </div>
  );
}

function NotCompared(props: { org: string; admin: boolean }) {
  const open = (section: string) =>
    props.admin ? (
      <A class="row-act" href={orgHref(props.org, section)}>
        Open {section}
      </A>
    ) : undefined;
  return (
    <div class="panel">
      <div class="panel-h">
        <span>Not in this list</span>
      </div>
      <DetailRows>
        <DetailRow label="Pipeline files">
          A repository's pipeline file decides which Environment a Run uses and which secrets a Step asks
          for. Its history is in Git.
        </DetailRow>
        <DetailRow label="Policy rules" action={open("policies")}>
          A rule of the org can name a repository in its condition. Scarab compares only which
          repositories a Policy is for, so read the rules for this.
        </DetailRow>
        <DetailRow label="Forks">
          A Run of a fork's pull request gets no secrets, cloud identities or privilege grants, so those
          rows are not about it. Whether it waits for an approval is one setting for the whole org.
        </DetailRow>
        <DetailRow label="Roles and tokens" action={open("members")}>
          Who has a role or a token for one repository is in the access review.
        </DetailRow>
      </DetailRows>
    </div>
  );
}
