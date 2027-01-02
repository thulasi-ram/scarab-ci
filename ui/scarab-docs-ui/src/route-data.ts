import { defineRouteMiddleware } from '@astrojs/starlight/route-data';
import { chapter } from './lib/chronicle';

// The chronicle's articles are for reading through, so they have no docs
// sidebar. Their layout is in src/components/PageTitle.astro.
export const onRequest = defineRouteMiddleware((context) => {
  const route = context.locals.starlightRoute;
  if (chapter(route.entry.id)) route.hasSidebar = false;
});
