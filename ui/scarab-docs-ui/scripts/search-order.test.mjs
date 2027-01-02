import assert from 'node:assert/strict';
import test from 'node:test';
import { orderByTier } from '../src/lib/search-order.mjs';

const load = (source) => import(`data:text/javascript,${encodeURIComponent(source)}`);

test('the best five of each tier come first, then the rest, tier by tier', async () => {
  const { search, filters } = await load(
    orderByTier(`
      const found = { 1: ['g1', 'g2', 'g3', 'g4', 'g5', 'g6'], 2: [], 3: ['operation', 'another'], 4: ['record'] };
      const search = async (term, { filters }) => ({ results: found[filters.tier], filters: { tier: {} } });
      const filters = async () => ({ tier: {} });
      const init = 0;
      export{filters,init,search};`),
  );
  const answer = await search('gate', {});
  assert.deepEqual(answer.results, ['g1', 'g2', 'g3', 'g4', 'g5', 'operation', 'another', 'record', 'g6']);
  assert.deepEqual(answer.filters, {});
  assert.deepEqual(await filters(), {});
});

test('a pagefind.js of another shape fails the build', () => {
  assert.throws(() => orderByTier('export default 1;'), /no longer ends with/);
});
