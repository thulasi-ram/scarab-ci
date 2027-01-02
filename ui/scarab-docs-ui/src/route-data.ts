import { defineRouteMiddleware, type StarlightRouteData } from '@astrojs/starlight/route-data';
import { chapter } from './lib/chronicle';
import { DOCS_BASE } from './lib/docs-env.mjs';
import { RECORDS, records } from './lib/records';

const API = `${DOCS_BASE}reference/api/`;

function markCurrent(entries: StarlightRouteData['sidebar'], href: string) {
  for (const entry of entries) {
    if (entry.type === 'group') markCurrent(entry.entries, href);
    else if (entry.href === href) entry.isCurrent = true;
  }
}

export const onRequest = defineRouteMiddleware((context) => {
  const route = context.locals.starlightRoute;
  const page = context.url.pathname;

  // The chronicle's articles are for reading through, so they have no docs
  // sidebar. Their layout is in src/components/PageTitle.astro.
  if (chapter(route.entry.id)) route.hasSidebar = false;

  // The pages of the operations and of the records are not in the sidebar, so
  // the link to their list is marked there.
  if (page.startsWith(`${API}operations/`)) markCurrent(route.sidebar, API);
  const at = records.findIndex((record) => record.href === page);
  if (at >= 0) {
    markCurrent(route.sidebar, RECORDS);
    const link = (to?: (typeof records)[number]) =>
      to && { type: 'link' as const, href: to.href, label: to.label, isCurrent: false, badge: undefined, attrs: {} };
    route.pagination = { prev: link(records[at - 1]), next: link(records[at + 1]) };
  }
});
