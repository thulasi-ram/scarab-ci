// The page for an address no route matches, and the redirect for a guessed
// repository tab address. A repository's tabs live in the query
// (`/acme/web?tab=settings`), so `/acme/web/settings` moves there with the
// rest of its query; any other unmatched address says so instead of
// rendering nothing.
import { Show } from "solid-js";
import { A, Navigate, useLocation, useParams } from "@solidjs/router";
import { HomeCrumb } from "../components/PageCrumbs";
import { isRepoTab } from "../repo-settings-nav";
import { repoTabHref } from "../repo-tab-address";
import { decodeParam } from "../settings-nav";

/** `/:org/:repo/:tab`: a repository tab as a path segment. A tab the
 *  repository page has, or had, moves to its `?tab=` address (`runs` to the
 *  page itself), keeping the query and the anchor; anything else is not
 *  found. */
export function RepoTabRedirect() {
  const params = useParams<{ org: string; repo: string; tab: string }>();
  const location = useLocation();
  const tab = () => decodeParam(params.tab);
  const href = () =>
    `${repoTabHref(decodeParam(params.org), decodeParam(params.repo), tab(), location.search)}${location.hash}`;
  return (
    <Show when={isRepoTab(tab())} fallback={<NotFound />}>
      <Navigate href={href()} />
    </Show>
  );
}

/** No page at this address. */
export default function NotFound() {
  const location = useLocation();
  return (
    <section class="page">
      <div class="page-head">
        <h1 class="crumb-head">
          <HomeCrumb size={20} sepClass="crumb-head-sep" />
          <span>Page not found</span>
        </h1>
      </div>
      <p class="page-sub">
        There is no page at <span class="mono">{location.pathname}</span>. <A href="/">Go to the dashboard</A>.
      </p>
    </section>
  );
}
