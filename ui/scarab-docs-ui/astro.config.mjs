// @ts-check
import { defineConfig } from 'astro/config';
import starlight from '@astrojs/starlight';
import starlightOpenAPI from 'starlight-openapi';
import lucode from 'lucode-starlight';
import { baseLinks } from './scripts/base-links.mjs';
import { BETA, DOCS_BASE, DOCS_ROOT, DOCS_VERSION } from './src/lib/docs-env.mjs';

// Scarab documentation site — ADR-0040.
// - Operator-primary IA, published honestly (stubs are explicit).
// - Sources the API reference from the repo's canonical ../../openapi.json in
//   place (starlight-openapi, build time). ADRs + CONTEXT.md are synced from
//   ../../docs by scripts/sync-content.mjs (a gitignored prebuild step — the
//   canonical source stays in docs/; nothing is committed twice).
// - GitHub Pages project subpath: base '/scarab-ci/' — or, for a release line's
//   own copy, '/scarab-ci/vX.Y/', and for main '/scarab-ci/beta/' (SCARAB_DOCS_BASE; see scripts/docs-version.mjs
//   for how the versioned site is laid out).
export default defineConfig({
  site: 'https://thulasi-ram.github.io',
  base: DOCS_BASE,
  vite: {
    // AsciiScene imports baked frames from ui/brand/ascii/generated (the
    // canonical committed output — not copied per-app). Dev server needs the
    // parent allowed; production builds import statically regardless.
    server: { fs: { allow: ['../..'] } },
  },
  integrations: [
    starlight({
      title: 'Scarab',
      tagline: 'A CI engine for Kubernetes — forge-native, on a durable core.',
      // The beetle mark (ui/brand): ink and gold on light, cream and gold on dark.
      logo: {
        light: './src/assets/brand/scarab.svg',
        dark: './src/assets/brand/scarab-dark.svg',
        alt: 'Scarab',
      },
      // Brand favicon (ui/brand/favicon): theme-aware one-colour SVG (ink on
      // light, cream on dark) with .ico + apple-touch fallbacks. Starlight
      // renders the `head` links first and its own `favicon` link last, and
      // browsers that read SVG favicons use the last matching link. So the
      // SVG is the `favicon` and the .ico goes in `head` with a fixed size
      // (an `any` size would win over the SVG in Chrome). Starlight prepends
      // `base` to `favicon`; the `head` hrefs are written with the build's
      // base inline.
      favicon: '/favicon.svg',
      head: [
        { tag: 'link', attrs: { rel: 'icon', href: `${DOCS_BASE}favicon.ico`, sizes: '32x32' } },
        { tag: 'link', attrs: { rel: 'apple-touch-icon', href: `${DOCS_BASE}apple-touch-icon.png` } },
        // Search engines list the released docs, not the beta.
        ...(DOCS_VERSION === BETA
          ? [{ tag: /** @type {const} */ ('meta'), attrs: { name: 'robots', content: 'noindex' } }]
          : []),
      ],
      // Docs versioning: the version dropdown rides in the header, the
      // "not the latest" notice in the banner (see the components for why
      // Header rather than ThemeSelect).
      components: {
        Header: './src/components/VersionedHeader.astro',
        Banner: './src/components/VersionBanner.astro',
        PageTitle: './src/components/PageTitle.astro',
        Sidebar: './src/components/Sidebar.astro',
      },
      customCss: [
        // Geist is the face shadcn/ui (and thus the Lucode base) is drawn with —
        // JetBrains Mono stays for machine tokens (ids, logs, durations) and is
        // also the grid the ASCII beetle scenes are baked against.
        '@fontsource-variable/geist/index.css',
        '@fontsource/jetbrains-mono/400.css',
        '@fontsource/jetbrains-mono/500.css',
        // Display voice: Space Grotesk (headings + wordmark).
        '@fontsource/space-grotesk/500.css',
        '@fontsource/space-grotesk/700.css',
        './src/styles/scarab.css',
      ],
      social: [
        { icon: 'github', label: 'GitHub', href: 'https://github.com/thulasi-ram/scarab-ci' },
      ],
      plugins: [
        // Lucode: shadcn/ui-inspired Starlight theme — light-default, restrained
        // typography, a subtle active-nav rail (no solid fill). Scarab identity
        // (emerald links, copper fence-bracket edge) is layered in scarab.css.
        lucode({
          // Links are relative to the site root; Starlight prepends `base`
          // (/scarab-ci/) itself — including it here would double it.
          // The Docs menu beside them is src/components/DocsMenu.astro; on a
          // phone the theme's drawer lists these links and the whole sidebar.
          navLinks: [
            { label: 'Chronicle', link: '/articles/' },
            // The public demo. Absolute URLs are passed through untouched by
            // the theme (it only rewrites relative links), so no base here.
            {
              label: 'Demo',
              link: 'https://demo-scarab.ahiravan.dev/',
              attrs: { target: '_blank', rel: 'noopener' },
            },
          ],
          footerText:
            'Scarab — a CI engine for Kubernetes: forge-native, on a durable core. Themed with [Lucode Starlight](https://github.com/lucas-labs/lucode-starlight-theme).',
        }),
        // API reference generated from the canonical spec, in place.
        starlightOpenAPI([
          // The canonical spec, read in place. It now carries its own curated
          // operation groups (scarab-server's `TagGroups` modifier), which is
          // what starlight-openapi needs to render per-operation pages — so
          // there is no derived/tagged copy in between.
          { base: 'reference/api', label: 'API', schema: '../../openapi.json' },
        ]),
      ],
      sidebar: [
        {
          label: 'Get Started',
          items: [
            { label: 'Overview', slug: 'get-started/overview' },
            { label: 'Installation', slug: 'get-started/deploy-helm' },
            { label: 'Run locally', slug: 'get-started/run-locally' },
            { label: 'Local Development', slug: 'get-started/local-development' },
          ],
        },
        {
          label: 'Usage',
          items: [
            { label: 'Pipeline Syntax', slug: 'usage/pipeline-syntax' },
            { label: 'Libraries', slug: 'usage/libraries' },
            { label: 'Secrets', slug: 'usage/secrets' },
            { label: 'API tokens', slug: 'usage/api-tokens' },
            { label: 'Connected apps', slug: 'usage/connected-apps' },
            { label: 'Service accounts', slug: 'usage/service-accounts' },
            { label: 'Security and audits', slug: 'usage/security-and-audits' },
            { label: 'Access reviews and leavers', slug: 'usage/access-reviews' },
            { label: 'Repository differences', slug: 'usage/repository-differences' },
            { label: 'Runs', slug: 'usage/runs' },
            { label: 'File parameters', slug: 'usage/file-parameters' },
            { label: 'Run logs', slug: 'usage/run-logs' },
            { label: 'Environments', slug: 'usage/environments' },
            { label: 'Groups', slug: 'usage/groups' },
            { label: 'Cloud identities', slug: 'usage/cloud-identities' },
            { label: 'Policies', slug: 'usage/policies' },
            { label: 'Fork Run approval', slug: 'usage/fork-run-approval' },
            { label: 'Exporting settings', slug: 'usage/config-export' },
            { label: 'Org settings from Helm', slug: 'usage/org-settings-from-helm' },
            { label: 'Sending events', slug: 'usage/sending-events' },
            { label: 'Metrics and alerts', slug: 'usage/metrics' },
            { label: 'Repairs', slug: 'usage/repairs' },
            { label: 'Your own GitHub App', slug: 'usage/github-apps' },
            { label: 'Deploying with Argo CD', slug: 'usage/deploying-with-argo-cd' },
            { label: 'Using Scarab from Claude', slug: 'usage/mcp-plugin' },
            { label: 'Plugin UI (framed)', slug: 'usage/plugin-ui' },
            { label: 'Pushing to Amazon ECR', slug: 'usage/pushing-to-ecr' },
            { label: 'Environment Variables', slug: 'usage/environment-variables' },
          ],
        },
        {
          label: 'Compare',
          items: [
            { slug: 'compare' },
            { slug: 'compare/jenkins' },
            { slug: 'compare/tekton' },
            { slug: 'compare/argo-workflows' },
            { slug: 'compare/drone' },
            { slug: 'compare/woodpecker' },
            { slug: 'compare/hatchet' },
          ],
        },
        {
          label: 'Chronicle',
          items: [
            { slug: 'articles' },
            // In the order things happened; the page footer's previous and next
            // links follow it.
            { slug: 'articles/sharing-files-between-pods' },
            { slug: 'articles/the-cache-rule' },
            { slug: 'articles/deleting-the-deployment-tracker' },
            { slug: 'articles/the-leader-that-came-back' },
            { slug: 'articles/half-delivered-webhooks' },
            { slug: 'articles/four-bugs-from-a-model-checker' },
            { slug: 'articles/model-checking-a-race' },
            { slug: 'articles/ci-server-restart' },
            { slug: 'articles/forgejo-ci-on-kubernetes' },
          ],
        },
        {
          label: 'References',
          items: [
            // The API page (/reference/api/) is the full reference: it indexes
            // every operation grouped by tag, each linking to its operation
            // page. Link straight to it — no separate "Overview" node.
            { label: 'API', link: '/reference/api/' },
            { label: 'ADR', items: [{ autogenerate: { directory: 'tech/adr' } }] },
            { label: 'Thesis & language (CONTEXT)', slug: 'tech/context' },
          ],
        },
      ],
    }),
    // Last, so it sees the finished pages: point hand-written /scarab-ci/
    // links at this build's base.
    baseLinks(DOCS_ROOT, DOCS_BASE),
  ],
});
