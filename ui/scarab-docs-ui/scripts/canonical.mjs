// Point search engines at the latest stable docs.
//
// Every release line has its own copy of the site, and each page names itself
// as the canonical one, so a search engine sees some thirty copies of the same
// page and may list an old one. This rewrites the `<link rel="canonical">` of
// each `/vX.Y/` page to the same page at the root, which is the latest stable
// release (never the beta, which is `noindex`). A page the latest release does
// not have keeps naming itself.
//
// Old lines are never rebuilt, so docs.yml runs this over the whole published
// site at each publish. It works each link out from the page's path, so a
// second run changes nothing and a page that returns is pointed at again.
//
//   node scripts/canonical.mjs <site dir>
import { existsSync } from 'node:fs';
import { readdir, readFile, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT_URL = 'https://thulasi-ram.github.io/scarab-ci/';
const LINE = /^v\d+\.\d+$/;
const CANONICAL = /(<link rel="canonical" href=")[^"]*(")/;

/** The canonical URL of `page` (`usage/runs/`, or '' for the home page) in the
 *  line `version`. */
export function canonicalUrl(version, page, inLatest) {
  return ROOT_URL + (inLatest ? '' : `${version}/`) + page;
}

/** Rewrites every line's pages under `site`; returns how many files changed. */
export async function canonicalize(site) {
  let changed = 0;
  const lines = (await readdir(site, { withFileTypes: true })).filter((e) => e.isDirectory() && LINE.test(e.name));
  for (const { name: version } of lines) {
    for (const file of await readdir(join(site, version), { recursive: true })) {
      // Pages only: `404.html` has no address of its own.
      if (!/(^|\/)index\.html$/.test(file)) continue;
      const path = join(site, version, file);
      const html = await readFile(path, 'utf8');
      const url = canonicalUrl(version, file.slice(0, -'index.html'.length), existsSync(join(site, file)));
      const out = html.replace(CANONICAL, `$1${url}$2`);
      if (out !== html) {
        await writeFile(path, out);
        changed++;
      }
    }
  }
  return changed;
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const site = process.argv[2];
  if (!site) {
    console.error('usage: canonical.mjs <site dir>');
    process.exit(2);
  }
  console.log(`canonical links changed in ${await canonicalize(site)} page(s)`);
}
