import { readFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { defineConfig } from 'astro/config';
import starlight from '@astrojs/starlight';
import sitemap from '@astrojs/sitemap';
import react from '@astrojs/react';
import tailwind from '@astrojs/tailwind';
import { reliabilityDataPlugin } from './src/lib/reliability.mjs';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const baseUrl = process.env.BASE_URL
  ? `${process.env.BASE_URL.replace(/\/$/, '')}/`
  : undefined;
// Absolute origin, required so canonical/og:url resolve instead of emitting empty attributes.
// Defaults to the production domain so a plain `astro build` never publishes canonicals
// pointing at the legacy GitHub Pages host; SITE_URL still overrides for that deployment.
const siteOrigin = process.env.SITE_URL ?? 'https://ferryx.dev';
// Raise v when the picture changes: chat apps keep the old picture for an address they have seen.
const socialImage = `${siteOrigin.replace(/\/$/, '')}${baseUrl ?? '/'}og-image.png?v=2`;

// Astro does not rewrite root-relative links or images written inside markdown, so
// `/compare/warp/` would 404 and `/images/...` would break on a base-path deployment.
// Prefixing here keeps the prose portable: the same source builds correctly under
// /ferryx and at a domain root.
function rehypeBasePath() {
  const base = (baseUrl ?? '/').replace(/\/$/, '');
  return (tree) => {
    const walk = (node) => {
      const apply = (prop) => {
        const value = node.properties?.[prop];
        if (typeof value === 'string' && value.startsWith('/') && !value.startsWith('//')) {
          if (base && !value.startsWith(`${base}/`)) node.properties[prop] = `${base}${value}`;
        }
      };
      if (node.tagName === 'a') apply('href');
      if (node.tagName === 'img') apply('src');
      for (const child of node.children ?? []) walk(child);
    };
    walk(tree);
  };
}

// ui/src imports its own modules as `@/...`. The site's `@` is site/src, which shims a few of them
// (`@/lib/cn`); anything site/src does not provide resolves to ui/src, so a new ui module does not
// break the site build.
function uiAtFallback() {
  const siteSrc = path.resolve(__dirname, './src');
  const uiSrc = path.resolve(__dirname, '../ui/src');
  return {
    name: 'ferryx-ui-at-fallback',
    enforce: 'pre',
    async resolveId(source, importer, options) {
      if (!source.startsWith('@/')) return null;
      const rest = source.slice(2);
      const opts = { ...options, skipSelf: true };
      const site = await this.resolve(path.join(siteSrc, rest), importer, opts);
      if (site || !importer) return site;
      // Vite importer ids use `/` even on Windows; path.relative normalizes both separators.
      const fromUi = path.relative(uiSrc, path.normalize(importer));
      if (!fromUi || fromUi.startsWith('..') || path.isAbsolute(fromUi)) return site;
      return this.resolve(path.join(uiSrc, rest), importer, opts);
    },
  };
}

export default defineConfig({
  ...(baseUrl ? { base: baseUrl } : {}),
  markdown: { rehypePlugins: [rehypeBasePath] },
  site: siteOrigin,
  server: { port: 14173 },
  integrations: [
    starlight({
      title: 'Ferryx Docs',
      logo: { src: './src/assets/ferryx-icon.png' },
      favicon: '/favicon.ico',
      disable404Route: true,
      components: { Head: './src/components/StarlightHead.astro' },
      head: [
        { tag: 'meta', attrs: { property: 'og:image', content: socialImage } },
        { tag: 'meta', attrs: { property: 'og:image:width', content: '1200' } },
        { tag: 'meta', attrs: { property: 'og:image:height', content: '630' } },
        { tag: 'meta', attrs: { property: 'og:image:type', content: 'image/png' } },
        {
          tag: 'meta',
          attrs: { property: 'og:image:alt', content: 'One window for your coding agents: Claude Code beside the browser in Ferryx' },
        },
        { tag: 'meta', attrs: { name: 'twitter:image', content: socialImage } },
      ],
      social: { github: 'https://github.com/Indosaram/ferryx' },
      sidebar: [
        {
          label: 'Getting Started',
          items: [
            { label: 'Introduction', slug: 'docs/introduction' },
            { label: 'User Guide', slug: 'docs/guide' },
            { label: 'Troubleshooting', slug: 'docs/troubleshooting' },
            { label: 'Pricing & Plans', slug: 'docs/pricing' },
            { label: 'License FAQ', slug: 'docs/license' },
            { label: 'Self-hosted relay', slug: 'docs/self-hosted-relay' },
            { label: 'Security & operations', slug: 'docs/security' },
            { label: 'Reliability results', slug: 'docs/reliability' },
            { label: 'Privacy', slug: 'privacy' },
            { label: 'Terms of Service', slug: 'terms' },
            {
              label: 'Security policy',
              link: 'https://github.com/Indosaram/ferryx/blob/main/SECURITY.md',
              attrs: { target: '_blank', rel: 'noopener' },
            },
            {
              label: 'Contributing',
              link: 'https://github.com/Indosaram/ferryx/blob/main/CONTRIBUTING.md',
              attrs: { target: '_blank', rel: 'noopener' },
            },
            {
              label: 'Changelog',
              link: 'https://github.com/Indosaram/ferryx/blob/main/CHANGELOG.md',
              attrs: { target: '_blank', rel: 'noopener' },
            },
          ],
        },
        {
          label: 'Reference',
          items: [
            { label: 'Keyboard Shortcuts', slug: 'docs/shortcuts' },
            { label: 'Product facts', slug: 'docs/facts' },
            { label: 'Agent control', slug: 'docs/agent-control' },
          ],
        },
        {
          label: 'Architecture',
          items: [{ label: 'Technical Architecture', slug: 'docs/architecture' }],
        },
        {
          label: 'Use cases',
          items: [
            { label: 'Running agents in parallel', slug: 'use-cases/parallel-ai-agents' },
            { label: 'Git worktree workflow', slug: 'use-cases/git-worktree-workflow' },
            { label: 'Remote terminal access', slug: 'use-cases/remote-terminal-access' },
          ],
        },
        {
          label: 'Blog',
          autogenerate: { directory: 'blog' },
        },
        {
          label: 'Compare',
          items: [
            { label: 'All comparisons', slug: 'compare' },
            { label: 'Ferryx vs Orca', slug: 'compare/orca' },
            { label: 'Ferryx vs T3 Code', slug: 'compare/t3-code' },
            { label: 'Ferryx vs Paseo', slug: 'compare/paseo' },
            { label: 'Ferryx vs Zeron', slug: 'compare/zeron' },
            { label: 'Ferryx vs MonoCode', slug: 'compare/monocode' },
            { label: 'Ferryx vs Emdash', slug: 'compare/emdash' },
            { label: 'Ferryx vs Capy', slug: 'compare/capy' },
            { label: 'Ferryx vs cmux', slug: 'compare/cmux' },
            { label: 'Ferryx vs Conductor', slug: 'compare/conductor' },
            { label: 'Ferryx vs Tern', slug: 'compare/tern' },
            { label: 'Ferryx vs Rex', slug: 'compare/rex' },
            { label: 'Ferryx vs Ovis', slug: 'compare/ovis' },
            { label: 'Ferryx vs Doriterm', slug: 'compare/doriterm' },
            { label: 'Ferryx vs Herdr', slug: 'compare/herdr' },
            { label: 'Ferryx vs GOAT 2', slug: 'compare/goat-2' },
            { label: 'Ferryx vs Warp', slug: 'compare/warp' },
            { label: 'Ferryx vs Wave Terminal', slug: 'compare/wave-terminal' },
            { label: 'Ferryx vs Crystal', slug: 'compare/crystal' },
            { label: 'Ferryx vs tmux + worktree', slug: 'compare/tmux-git-worktree' },
            { label: 'Ferryx and Ghostty', slug: 'compare/ghostty' },
          ],
        },
      ],
    }),
    sitemap({ filter: (page) => !page.includes('/demo/'), lastmod: new Date(), changefreq: 'weekly', priority: 0.7 }),
    react(),
    tailwind({ applyBaseStyles: false }),
  ],
  vite: {
    // site/src/data/reliability is written at release time by scripts/release-local.mjs.
    plugins: [uiAtFallback(), reliabilityDataPlugin(path.resolve(__dirname, './src/data/reliability'))],
    define: {
      __FERRYX_BUILD__: JSON.stringify(JSON.parse(readFileSync(path.resolve(__dirname, '../src-tauri/tauri.conf.json'), 'utf8')).version),
    },
    resolve: {
      alias: {
        '@tauri-apps/api/core': path.resolve(__dirname, './src/mock/core.ts'),
        '@tauri-apps/api/app': path.resolve(__dirname, './src/mock/app.ts'),
        '@tauri-apps/api/event': path.resolve(__dirname, './src/mock/events.ts'),
        '@tauri-apps/plugin-dialog': path.resolve(__dirname, './src/mock/dialog.ts'),
        '@ui': path.resolve(__dirname, '../ui/src'),
        // ui/src imports the shared client core by this name.
        '@ferryx/remote-core': path.resolve(__dirname, '../packages/remote-core/src'),
      },
    },
    server: {
      // Native fsevents watcher silently misses edits in this repo; poll instead.
      watch: { usePolling: true, interval: 300 },
    },
  },
});
