// Browser side of docs versioning: the site-wide manifest (see
// scripts/docs-version.mjs) and how to move between lines.

/** The folder of the build of main; `BETA` in docs-env.mjs, which reads the
 *  build's environment and so cannot be imported here. */
const BETA = 'beta';

export interface Manifest {
  /** The highest release line, which the root serves. */
  latest: string;
  versions: { version: string; tag: string }[];
  /** Whether the docs of main are published. */
  beta?: boolean;
}

/** What the version menu lists: the beta, then each release line, newest first. */
export function places(manifest: Manifest): { version: string; label: string }[] {
  const lines = manifest.versions.map(({ version }) => ({
    version,
    label: version === manifest.latest ? `${version} (stable)` : version,
  }));
  return manifest.beta ? [{ version: BETA, label: 'latest (beta)' }, ...lines] : lines;
}

let pending: Promise<Manifest | null> | undefined;

/** versions.json, fetched once per page; null when absent (local builds). */
export function loadManifest(root: string): Promise<Manifest | null> {
  pending ??= fetch(`${root}versions.json`, { cache: 'no-cache' })
    .then((r) => (r.ok ? (r.json() as Promise<Manifest>) : null))
    .catch(() => null);
  return pending;
}

/** The latest line is served from the root; every other line, and the beta,
 *  from its folder. */
export function baseOf(root: string, manifest: Manifest, version: string): string {
  return version === manifest.latest ? root : `${root}${version}/`;
}

/**
 * Go to the same page in another line, or to that line's home when the page
 * does not exist there (renamed, or newer than the line).
 */
export async function switchTo(root: string, base: string, manifest: Manifest, version: string) {
  const target = baseOf(root, manifest, version);
  const rest = location.pathname.startsWith(base) ? location.pathname.slice(base.length) : '';
  let dest = target;
  if (rest) {
    try {
      if ((await fetch(target + rest, { method: 'HEAD' })).ok) dest = target + rest;
    } catch {
      // Offline or blocked: the line's home is still a correct answer.
    }
  }
  location.assign(dest);
}
