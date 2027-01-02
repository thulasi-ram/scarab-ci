import { defineRouteMiddleware, type StarlightRouteData } from '@astrojs/starlight/route-data';
import { chapter } from './lib/chronicle';
import { DOCS_BASE } from './lib/docs-env.mjs';

const API = `${DOCS_BASE}reference/api/`;

function markCurrent(entries: StarlightRouteData['sidebar'], href: string) {
  for (const entry of entries) {
    if (entry.type === 'group') markCurrent(entry.entries, href);
    else if (entry.href === href) entry.isCurrent = true;
  }
}

// The chronicle's articles are for reading through, so they have no docs
// sidebar. Their layout is in src/components/PageTitle.astro.
export const onRequest = defineRouteMiddleware((context) => {
  const route = context.locals.starlightRoute;
  if (chapter(route.entry.id)) route.hasSidebar = false;
  // An operation's page is not in the sidebar: mark the API link there.
  if (context.url.pathname.startsWith(`${API}operations/`)) markCurrent(route.sidebar, API);
});
