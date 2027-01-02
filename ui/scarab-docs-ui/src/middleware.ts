import { defineMiddleware } from 'astro:middleware';
import type { StarlightRouteData } from '@astrojs/starlight/route-data';
import { DOCS_BASE } from './lib/docs-env.mjs';

// What the docs search (src/components/Search.astro) knows about a page: the
// tier, which is the heading its result is under, and the sidebar section, whose
// icon the result has. This runs on the finished page, because Starlight
// writes the element Pagefind reads and takes no option for its attributes.

const GUIDE = 1;
const ARTICLE = 2;
const REFERENCE = 3;
const DESIGN_RECORD = 4;

const holdsCurrentPage = (entry: StarlightRouteData['sidebar'][number]): boolean =>
  entry.type === 'link' ? entry.isCurrent : entry.entries.some(holdsCurrentPage);

function place(page: string, group: string | undefined): [section: string, tier: number] {
  if (page.startsWith('reference/')) return ['References', REFERENCE];
  if (page.startsWith('tech/adr/')) return ['References', DESIGN_RECORD];
  if (page.startsWith('tech/')) return ['References', REFERENCE];
  if (page.startsWith('articles/')) return ['Chronicle', ARTICLE];
  if (page.startsWith('compare/')) return ['Compare', ARTICLE];
  return [group ?? 'Get started', GUIDE];
}

export const onRequest = defineMiddleware(async (context, next) => {
  const response = await next();
  if (!response.headers.get('content-type')?.includes('text/html')) return response;
  const html = await response.text();
  const [section, tier] = place(
    context.url.pathname.slice(DOCS_BASE.length),
    context.locals.starlightRoute?.sidebar.find(holdsCurrentPage)?.label,
  );
  return new Response(
    html.replace(
      / data-pagefind-body(?:="[^"]*")?(?=[\s>])/,
      ` data-pagefind-body data-pagefind-meta="section:${section}" data-pagefind-filter="tier:${tier}"`,
    ),
    response,
  );
});
