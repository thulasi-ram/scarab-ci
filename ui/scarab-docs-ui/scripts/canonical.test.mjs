import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { canonicalize } from './canonical.mjs';

const ROOT = 'https://thulasi-ram.github.io/scarab-ci/';

test('a release line points at the latest stable page, or at itself when that page is gone', async () => {
  const site = mkdtempSync(join(tmpdir(), 'canonical-'));
  const put = (page) => {
    const file = join(site, page, 'index.html');
    mkdirSync(dirname(file), { recursive: true });
    writeFileSync(file, `<head><link rel="canonical" href="${ROOT}${page}"/></head>`);
  };
  const canonical = (page) => /href="([^"]*)"/.exec(readFileSync(join(site, page, 'index.html'), 'utf8'))[1];
  try {
    for (const p of ['', 'usage/runs/', 'v0.2/', 'v0.2/usage/runs/', 'v0.2/usage/gone/', 'beta/usage/runs/', 'beta/usage/gone/']) put(p);

    assert.equal(await canonicalize(site), 2);
    assert.equal(canonical('v0.2/'), ROOT);
    assert.equal(canonical('v0.2/usage/runs/'), `${ROOT}usage/runs/`);
    // Only the old line and the beta have it, and the beta does not count.
    assert.equal(canonical('v0.2/usage/gone/'), `${ROOT}v0.2/usage/gone/`);
    // The root and the beta are left as they were built.
    assert.equal(canonical('usage/runs/'), `${ROOT}usage/runs/`);
    assert.equal(canonical('beta/usage/runs/'), `${ROOT}beta/usage/runs/`);

    assert.equal(await canonicalize(site), 0);

    // The latest release brings the page back, then drops it again.
    put('usage/gone/');
    assert.equal(await canonicalize(site), 1);
    assert.equal(canonical('v0.2/usage/gone/'), `${ROOT}usage/gone/`);
    rmSync(join(site, 'usage/gone'), { recursive: true });
    await canonicalize(site);
    assert.equal(canonical('v0.2/usage/gone/'), `${ROOT}v0.2/usage/gone/`);
  } finally {
    rmSync(site, { recursive: true });
  }
});
