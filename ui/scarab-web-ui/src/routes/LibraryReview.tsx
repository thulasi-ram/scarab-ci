// Install or upgrade a library: a page of its own inside the settings frame
// (Libraries marked in the sidebar), so a second reviewer can be sent its
// URL. The URL's query names the source (the Install library dialog builds
// it); the page fetches it (the server reads it at its commit, or at the
// commit a branch or tag points to now, checks it
// compiles as a closed library and stores it) and shows what it is: the
// facts and checks on one label and value grid (the ref asked for and the
// commit it resolved to among them, and for an upgrade the installed
// version's too), then what the library asks the org for, then the file, or
// the side-by-side diff from the installed version. What the source holds
// already is filled in. On an upgrade each new or changed permission the
// version would get has a box to tick first, and so does each grant the
// source holds that the list does not ask for (trust is kept per source).
// Install, in the footer row, installs exactly the version shown, naming the
// version it replaces and what it gives, and asks for a step-up; a refusal or
// a cancelled passkey leaves every box and choice as it was. When the file is
// the same as the installed one at another ref or commit, there is no diff:
// the page says so, and Move to this commit moves the installed library to
// the fetch's ref and commit.
//
// Every library takes this one path, whoever publishes it.
import { createEffect, createMemo, createResource, createSignal, For, Match, on, Show, Switch } from "solid-js";
import { useNavigate, useParams, useSearchParams } from "@solidjs/router";
import {
  fetchLibrary,
  installLibrary,
  identitiesToPick,
  listConnections,
  listLibraries,
  type LibraryPermission,
} from "../api/client";
import {
  askedOtherRef,
  carriedGrantBox,
  diffLines,
  diffSides,
  foldDiff,
  grantLabel,
  inputsChange,
  libraryManageHref,
  numberDiff,
  reviewAction,
  reviewActionLabel,
  repositoryLines,
  reviewChecks,
  isFullCommit,
  shortHash,
  sideBySide,
  defaultLibraryName,
  splitSource,
  toFetchBody,
  trustKey,
  type FetchForm,
  type ReviewAction,
  type SideCell,
} from "../libraries";
import {
  carriedToTick,
  innerHasIdentity,
  installGives,
  isOffered,
  kindLabel,
  needsTick,
  openReview,
  type Review as ReviewState,
} from "../library-permissions";
import { Checkbox } from "../components/Field";
import {
  IdentitiesPanel,
  IdentityPicker,
  InnerLibraries,
  PermissionsPanel,
} from "../components/LibraryPermissions";
import FetchedAt from "../components/FetchedAt";
import BusyButton, { useAction } from "../components/BusyButton";
import Icon from "../components/Icon";
import InstallLibraryDialog from "../components/LibraryInstall";
import { decodeParam, orgHref } from "../settings-nav";
import { me } from "../session";
import { SettingsCrumbs, SettingsFrame } from "./Settings";

const one = (v: string | string[] | undefined) => (Array.isArray(v) ? v[0] ?? "" : v ?? "");

/** The name a review link names. A link from before libraries had one
 *  name carries `publisher` and `name` (empty = the file name): the
 *  installation they named is `<publisher>/<name>` now. */
function legacyName(publisher: string, name: string, source: string): string {
  if (!publisher) return name;
  const stem = defaultLibraryName(splitSource(source).source)?.split("::").pop() ?? "";
  return `${publisher}/${name || stem}`;
}

/** `/orgs/:org/settings/libraries/review`, in the settings frame, which shows
 *  it only to an admin of the org. */
export default function LibraryReview() {
  const params = useParams<{ org: string }>();
  const org = () => decodeParam(params.org);
  return (
    <SettingsFrame kind="org" org={org()} section="libraries">
      {/* Keyed: the review holds what it fetched for one org, so another org
          in the URL starts a new review rather than installing into it. */}
      <Show when={org()} keyed>
        {(o) => <Review org={o} />}
      </Show>
    </SettingsFrame>
  );
}

function Review(props: { org: string }) {
  const nav = useNavigate();
  const [search] = useSearchParams();
  const back = () => orgHref(props.org, "libraries");
  const [libs] = createResource(() => props.org, (o) => listLibraries(o));
  const [connections] = createResource(
    () => props.org,
    (o) => listConnections(o).catch(() => []),
  );
  // What the URL asks to review. The fetch follows it: a changed source
  // (Change source, a shared link) fetches again.
  const form = createMemo<FetchForm>(() => ({
    source: one(search.source),
    ref: one(search.ref),
    connection: one(search.connection),
    name: legacyName(one(search.publisher), one(search.name), one(search.source)),
  }));
  const request = createMemo(() => {
    const body = toFetchBody(form()).body;
    return body ? JSON.stringify(body) : false;
  });
  const [fetching, { refetch }] = createResource(request, (b) => fetchLibrary(props.org, JSON.parse(b)));
  // Only a finished fetch of the source in the URL: while another source is
  // being fetched, the last one's version must not be installable.
  const fetched = () => (fetching.state === "ready" ? fetching() : undefined);
  const [changing, setChanging] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);
  const [identities] = createResource(
    // Only when the library asks for one, or one it invokes has one.
    () => {
      const p = fetched()?.permissions;
      return !!p?.entries.some((e) => e.kind === "cloud_identity") || innerHasIdentity(p);
    },
    () => identitiesToPick(props.org),
  );
  /** Whether the version is compared with an installed one. */
  const upgrade = () => !!fetched()?.current;
  // What is ticked and chosen: started again for each fetch, so nothing
  // ticked for one version is carried to another.
  const [review, setReview] = createSignal<ReviewState>({
    accepted: new Set(),
    given: new Set(),
    chosen: {},
    carried: new Set(),
  });
  createEffect(
    on(fetched, (f) => {
      if (f) setReview(openReview(f.permissions, !!f.current));
    }),
  );
  const tick = (set: "accepted" | "given" | "carried", key: string, checked: boolean) => {
    const next = new Set(review()[set]);
    if (checked) next.add(key);
    else next.delete(key);
    setReview({ ...review(), [set]: next });
  };
  const choose = (entry: string, identity: string) =>
    setReview({ ...review(), chosen: { ...review().chosen, [entry]: identity } });
  /** What the install gives, or how many boxes are left; `null` before the
   *  fetch. */
  const gives = () => {
    const f = fetched();
    return f ? installGives(f.permissions, f.carried_grants, review(), upgrade()) : null;
  };
  const held = () => {
    const f = fetched();
    return f ? carriedToTick(f.permissions, f.carried_grants) : [];
  };

  const installing = useAction(async () => {
    const f = fetched();
    const given = gives()?.body;
    if (!f || !given) return;
    setError(null);
    try {
      const done = await installLibrary(props.org, {
        name: f.name,
        content_hash: f.content_hash,
        replaces: f.current?.content_hash ?? null,
        ...given,
        // The fetch shown: refused if the version was fetched again since.
        requested_ref: f.requested_ref ?? null,
        resolved_commit: f.resolved_commit,
      });
      // The library's page offers to yank the version this one replaced.
      nav(libraryManageHref(props.org, done), {
        state: f.current && !f.content_unchanged ? { replaced: f.current.content_hash } : undefined,
      });
    } catch (e) {
      setError(e instanceof Error ? e.message : "Could not install the library.");
    }
  });

  /** Fetch the same source again, after a refusal: what the source holds, or
   *  the installed version, may have moved since. */
  const reload = async () => {
    setError(null);
    await refetch();
  };

  const lines = () => diffLines(fetched()?.diff ?? "");
  const sides = () => sideBySide(foldDiff(numberDiff(lines()), 2));
  const counts = () => ({
    add: lines().filter((l) => l.sign === "+").length,
    del: lines().filter((l) => l.sign === "-").length,
  });
  /** What Install does for the fetch shown; `null` before it is fetched. */
  const action = () => {
    const f = fetched();
    return f ? reviewAction(f) : null;
  };
  /** The same file as the installed one: no diff to show. */
  const unchanged = () => action() === "move" || action() === "installed";
  const checks = () => {
    const f = fetched();
    return f ? reviewChecks(f.content, libs()?.installations ?? []) : [];
  };
  const title = () => {
    const f = fetched();
    const n = f?.name || form().name;
    return n ? `lib:${n}` : "Review a library";
  };
  /** The branch, tag or commit the URL asks for. */
  const askedRef = () => form().ref.trim() || splitSource(form().source).ref;
  const connectionLabel = () => {
    const c = form().connection;
    if (!c) return "none: read anonymously";
    const conn = (connections() ?? []).find((x) => x.id === c);
    return conn ? `${conn.id} (${conn.kind}, ${conn.base_url})` : c;
  };

  return (
    <>
      <SettingsCrumbs
        trail={[
          { label: "Libraries", href: back() },
          { label: title(), mono: title().startsWith("lib:") },
        ]}
        sub={
          <>
            <span class="mono">{props.org}</span> ·{" "}
            {unchanged()
              ? "review a move to another commit"
              : fetched()?.current
                ? "review an upgrade"
                : "review a library before installing it"}
            <Show when={fetched()}> · fetched by {me()?.handle}</Show>
          </>
        }
      />

      <Show
        when={request()}
        fallback={
          <div class="panel">
            <div class="panel-h">
              <span>Nothing to review</span>
            </div>
            <p class="kv-note kv-lead">Give a library's source to fetch it and read it here before installing it.</p>
            <div class="panel-foot">
              <button class="btn btn-primary btn-sm" onClick={() => setChanging(true)}>
                <Icon icon="plus" size={14} /> Install library
              </button>
            </div>
          </div>
        }
      >
        <div class="rv">
          <div class="panel">
            <div class="panel-h">
              <span>{unchanged() ? "Move to another commit" : fetched()?.current ? "Upgrade" : "Install"}</span>
              <button class="btn btn-ghost btn-sm" onClick={() => setChanging(true)}>
                Change source
              </button>
            </div>
            <dl class="kv">
              <dt>Library</dt>
              <dd class="m">{title().startsWith("lib:") ? title() : "<owner>::<repo>::<file name>"}</dd>
              <dt>Source</dt>
              <dd class="m">{fetched()?.source ?? form().source}</dd>
              <Show
                when={fetched()}
                fallback={
                  <Show when={askedRef() && !isFullCommit(askedRef())}>
                    <dt>Ref</dt>
                    <dd class="m">{askedRef()}</dd>
                  </Show>
                }
              >
                {(f) => (
                  <>
                    <dt>Ref</dt>
                    <dd data-testid="review-ref">
                      <Show when={f().current} fallback={<FetchedAt v={f()} />}>
                        {(cur) => (
                          <>
                            from <FetchedAt v={cur()} /> to <FetchedAt v={f()} />
                          </>
                        )}
                      </Show>
                      <Show when={askedOtherRef(askedRef(), f())}>
                        <p class="subtle" style={{ margin: "6px 0 0" }} data-testid="review-ref-other">
                          You asked for <span class="mono">{askedRef()}</span>. Scarab stored this content
                          before, from <span class="mono">{trustKey(f().source)}</span>, and installing it
                          records that fetch's ref and commit.
                        </p>
                      </Show>
                    </dd>
                  </>
                )}
              </Show>
              <Show when={fetched()}>
                {(f) => (
                  <>
                    <dt>Repository</dt>
                    <dd data-testid="review-repository">
                      {repositoryLines(f()).facts}
                      <ul class="lib-checks">
                        <For each={repositoryLines(f()).notes}>
                          {(n) => (
                            <li class={n.warn ? "warn" : "info"}>
                              <Icon icon={n.warn ? "alert-triangle" : "search"} size={12} />
                              <span>{n.text}</span>
                            </li>
                          )}
                        </For>
                      </ul>
                    </dd>
                  </>
                )}
              </Show>
              <dt>Connection</dt>
              <dd>{connectionLabel()}</dd>
              <Show when={fetched()}>
                {(f) => (
                  <>
                    <dt>Version</dt>
                    <dd>
                      <Show
                        when={f().current && !unchanged() ? f().current : null}
                        fallback={
                          <>
                            <span class="lib-hash">{shortHash(f().content_hash)}</span>
                            <Show when={unchanged()}> · the same as installed</Show>
                          </>
                        }
                      >
                        {(cur) => (
                          <>
                            <span class="lib-hash">{shortHash(cur().content_hash)}</span> →{" "}
                            <span class="lib-hash">{shortHash(f().content_hash)}</span>
                          </>
                        )}
                      </Show>
                    </dd>
                    <dt>Inputs</dt>
                    <dd>
                      {f().current ? inputsChange(diffSides(lines()).old, f().content) : inputsChange("", f().content)}
                    </dd>
                    <dt>Runs</dt>
                    <dd>Runs already created keep the Steps they were compiled with.</dd>
                    <Show when={held().length > 0}>
                      <dt>Trust</dt>
                      <dd role="group" aria-label="Trust this version gets">
                        <p style={{ margin: "0 0 8px" }}>
                          The org trusts <span class="mono">{trustKey(f().source)}</span> with these. Trust is kept
                          for the source, not the commit, so{" "}
                          {unchanged() ? "the version at this commit" : f().current ? "the new version" : "this version"} gets
                          them too. Tick each one to install it.
                        </p>
                        <For each={held()}>
                          {(g) => (
                            <Checkbox
                              checked={review().carried.has(g)}
                              onChecked={(v) => tick("carried", g, v)}
                              label={carriedGrantBox(g).label}
                              help={carriedGrantBox(g).help}
                            />
                          )}
                        </For>
                      </dd>
                    </Show>
                    <dt>Checks</dt>
                    <dd>
                      <ul class="lib-checks">
                        <For each={checks()}>
                          {(c) => (
                            <li class={c.tone}>
                              <Icon
                                icon={c.tone === "ok" ? "check" : c.tone === "warn" ? "alert-triangle" : "search"}
                                size={12}
                              />
                              <span>{c.text}</span>
                            </li>
                          )}
                        </For>
                      </ul>
                    </dd>
                  </>
                )}
              </Show>
            </dl>
            <Show when={fetching.loading}>
              <p class="kv-note">Fetching…</p>
            </Show>
            <Show when={fetching.error}>
              <p class="kv-note error">
                {fetching.error instanceof Error ? fetching.error.message : "Could not fetch the library."}
              </p>
            </Show>
          </div>

          <Show when={fetched()}>
            {(f) => (
              <>
                <PermissionsPanel
                  p={f().permissions}
                  control={(e) => (
                    <Control
                      e={e}
                      offered={isOffered(f().permissions, e)}
                      declared={f().permissions.declared}
                      box={needsTick(f().permissions, e, review(), upgrade())}
                      review={review()}
                      onTick={(set, v) => tick(set, e.key, v)}
                    />
                  )}
                >
                  <Show when={f().permissions.gone.length > 0}>
                    <p class="kv-note kv-lead">
                      This version no longer asks for{" "}
                      <For each={f().permissions.gone}>
                        {(g, k) => (
                          <>
                            {k() > 0 ? "; " : ""}
                            {kindLabel(g.kind).toLowerCase()}
                            <Show when={g.name}>
                              {" "}
                              <span class="mono">{g.name}</span>
                            </Show>
                            {g.held ? ", which its source keeps until you take it back on the library's page" : ""}
                          </>
                        )}
                      </For>
                      .
                    </p>
                  </Show>
                </PermissionsPanel>
                <IdentitiesPanel
                  p={f().permissions}
                  control={(e) => (
                    <>
                      <IdentityPicker
                        org={props.org}
                        entry={e}
                        value={review().chosen[e.name ?? ""] ?? ""}
                        onValue={(v) => choose(e.name ?? "", v)}
                        identities={identities()?.list}
                        failure={identities()?.failure}
                        library={f()}
                      />
                      <Show when={needsTick(f().permissions, e, review(), upgrade())}>
                        <Checkbox
                          checked={review().accepted.has(e.key)}
                          onChecked={(v) => tick("accepted", e.key, v)}
                          label={`Keep ${e.identity} for this version`}
                          help="Kept from an earlier install."
                        />
                      </Show>
                    </>
                  )}
                />
                <InnerLibraries
                  p={f().permissions}
                  identities={identities()?.list}
                  href={(name) => {
                    const l = libs()?.installations.find((x) => x.name === name);
                    return l ? libraryManageHref(props.org, l) : null;
                  }}
                />
                <Show
                  when={f().current}
                  fallback={
                    <div class="panel">
                      <div class="panel-h">
                        <span>Content · {f().content.split("\n").length} lines</span>
                      </div>
                      <div class="ud rv-code">
                        <For each={f().content.split("\n")}>
                          {(t, k) => (
                            <div class="ud-row" style={{ "grid-template-columns": "34px 1fr" }}>
                              <span class="ln">{k() + 1}</span>
                              <span class="tx">{t}</span>
                            </div>
                          )}
                        </For>
                      </div>
                    </div>
                  }
                >
                  {(cur) => (
                    <Switch>
                      <Match when={action() === "installed"}>
                        <p class="empty" data-testid="review-installed">
                          This version is installed already, at <FetchedAt v={cur()} />. Nothing would change.
                        </p>
                      </Match>
                      <Match when={action() === "move"}>
                        <div class="panel">
                          <div class="panel-h">
                            <span>Content · {f().content.split("\n").length} lines, the same as installed</span>
                          </div>
                          <p class="kv-note kv-lead" data-testid="review-move">
                            The file is the same at this commit; installing moves{" "}
                            <span class="mono">lib:{f().name}</span> from <FetchedAt v={cur()} /> to{" "}
                            <FetchedAt v={f()} />.
                          </p>
                        </div>
                      </Match>
                      <Match when={action() === "upgrade"}>
                        <div class="panel">
                          <div class="panel-h">
                            <span>
                              Diff · {counts().add} lines added, {counts().del} removed · unchanged lines folded
                            </span>
                          </div>
                          <div class="sbs rv-code">
                            <div>
                              <div class="sbs-h">
                                installed <span class="lib-hash">{shortHash(cur().content_hash)}</span> ·{" "}
                                <FetchedAt v={cur()} />
                              </div>
                              <div class="ud">
                                <For each={sides().left}>{(c) => <Cell c={c} side="old" />}</For>
                              </div>
                            </div>
                            <div>
                              <div class="sbs-h">
                                fetched <span class="lib-hash">{shortHash(f().content_hash)}</span> ·{" "}
                                <FetchedAt v={f()} />
                              </div>
                              <div class="ud">
                                <For each={sides().right}>{(c) => <Cell c={c} side="new" />}</For>
                              </div>
                            </div>
                          </div>
                        </div>
                      </Match>
                    </Switch>
                  )}
                </Show>
              </>
            )}
          </Show>

          <div class="rv-foot">
            <BusyButton
              class="btn btn-primary btn-sm"
              busy={installing.busy()}
              busyLabel={reviewActionBusyLabel(action() ?? "install")}
              disabled={action() === "installed" || !gives()?.body}
              onClick={() => void installing.run()}
            >
              <Icon
                icon={unchanged() ? "git-commit-horizontal" : fetched()?.current ? "arrow-up" : "plus"}
                size={14}
              />{" "}
              {reviewActionLabel(action() ?? "install", !!fetched()?.permissions.declared)}
            </BusyButton>
            <button class="btn btn-ghost btn-sm" disabled={installing.busy()} onClick={() => nav(back())}>
              Discard
            </button>
            <span class="rv-foot-note">
              <Show
                when={error()}
                fallback={
                  <>
                    <Icon icon="shield-check" size={12} />{" "}
                    <Show
                      when={gives()?.left}
                      fallback="Installing asks you to confirm with your passkey. The fetched version is stored for review; nothing is installed until you confirm."
                    >
                      {(left) => <>Tick {left() === 1 ? "the box" : `the ${left()} boxes`} left above to install it.</>}
                    </Show>
                  </>
                }
              >
                <span class="error">{error()}</span>
                <button class="btn btn-ghost btn-sm" disabled={fetching.loading} onClick={() => void reload()}>
                  Fetch again
                </button>
              </Show>
            </span>
          </div>
        </div>
      </Show>

      <Show when={changing()}>
        <InstallLibraryDialog org={props.org} initial={form()} onClose={() => setChanging(false)} />
      </Show>
    </>
  );
}

/** A permission row's last cell: what the install does with it, or the box
 *  that decides it. */
function Control(props: {
  e: LibraryPermission;
  /** The library has a list. */
  declared: boolean;
  offered: boolean;
  /** The row must be ticked first. */
  box: boolean;
  review: ReviewState;
  onTick: (set: "accepted" | "given", checked: boolean) => void;
}) {
  const what = () => grantLabel(props.e.kind);
  return (
    <Switch
      fallback={
        <span class="subtle">
          {props.e.kind === "secret"
            ? "Read when the step starts"
            : props.e.held
              ? "Kept from an earlier install"
              : props.declared
                ? "Allowed by installing"
                : "Not allowed yet: allow it on the library's page"}
        </span>
      }
    >
      <Match when={props.offered}>
        <Checkbox
          checked={props.review.given.has(props.e.key)}
          onChecked={(v) => props.onTick("given", v)}
          label={`Allow ${what()}`}
          help={props.review.given.has(props.e.key) ? undefined : "The library works without it."}
        />
      </Match>
      <Match when={props.box}>
        <Checkbox
          checked={props.review.accepted.has(props.e.key)}
          onChecked={(v) => props.onTick("accepted", v)}
          label={
            props.e.kind === "secret"
              ? `Let it read ${props.e.name}`
              : props.e.held
                ? `Keep ${what()} for this version`
                : `Allow ${what()}`
          }
        />
      </Match>
    </Switch>
  );
}

/** The install button's label while it runs. */
function reviewActionBusyLabel(a: ReviewAction): string {
  return a === "move" ? "Moving…" : a === "upgrade" ? "Upgrading…" : "Installing…";
}

/** One side-by-side diff cell. */
function Cell(props: { c: SideCell; side: "old" | "new" }) {
  const c = props.c;
  if ("fold" in c) return <div class="ud-row fold">⋯ {c.fold} unchanged {c.fold === 1 ? "line" : "lines"}</div>;
  if ("blank" in c) {
    return (
      <div class="ud-row blank">
        <span class="ln" />
        <span class="tx"> </span>
      </div>
    );
  }
  return (
    <div class={`ud-row ${c.sign === "+" ? "add" : c.sign === "-" ? "del" : ""}`}>
      <span class="ln">{props.side === "old" ? c.old : c.new}</span>
      <span class="tx">{c.text}</span>
    </div>
  );
}
