// The order of the docs search's results: guides, then articles and
// comparisons, then the references, then the design records. The best few of
// each tier come first and the rest follow in the same order, so a word that is
// in thirty guides doesn't bury the API operation it names.
//
// Pagefind has one ranking for the whole site. It favours short pages whose
// title holds the word, so API operations and design records came before the
// guides, and its weights were too weak to change that. So this searches each
// tier (src/middleware.ts sets it on the page) and joins the lists. The search
// box loads pagefind.js by name and takes no option for this, so the build
// swaps the function that file exports.
import { readFile, writeFile } from 'node:fs/promises';

const TIERS = ['1', '2', '3', '4'];
const FIRST = 5; // what the search box shows at a time
const EXPORTS = /export\{([^}]*)\bfilters,([^}]*)\bsearch\};?\s*$/;

/** The source of pagefind.js with its `search` and `filters` replaced. */
export function orderByTier(source) {
  if (!EXPORTS.test(source)) {
    throw new Error('search-order: pagefind.js no longer ends with the exports this replaces');
  }
  return source.replace(
    EXPORTS,
    (_, before, between) => `
const searchByTier = async (term, options = {}) => {
  const tiers = await Promise.all(${JSON.stringify(TIERS)}.map((tier) =>
    search(term, { ...options, filters: { ...options.filters, tier } })));
  const results = [
    ...tiers.flatMap((t) => t.results.slice(0, ${FIRST})),
    ...tiers.flatMap((t) => t.results.slice(${FIRST})),
  ];
  return { ...tiers[0], results, filters: {}, totalFilters: {} };
};
// The tier is ours: without this the search box offers it as a filter.
const noFilters = async () => ({});
export{${before}noFilters as filters,${between}searchByTier as search};
`,
  );
}

/** Astro integration. List it after Starlight, which writes the index. */
export const searchOrder = () => ({
  name: 'search-order',
  hooks: {
    'astro:build:done': async ({ dir }) => {
      const file = new URL('pagefind/pagefind.js', dir);
      await writeFile(file, orderByTier(await readFile(file, 'utf8')));
    },
  },
});
