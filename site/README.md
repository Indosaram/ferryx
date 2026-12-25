# Ferryx Web & Documentation Architecture

This repository hosts the unified Ferryx public web presence and documentation engine under `site/`.

## Architecture Overview

- **Host & Framework**: [Astro v5](https://astro.build/)
- **Documentation Engine**: [@astrojs/starlight](https://starlight.astro.build/)
- **Interactive Components**: [@astrojs/react](https://docs.astro.build/en/guides/integrations-guide/react/) (React 18)
- **Styling**: Tailwind CSS with desktop token bridging (`../ui/src`)
- **Port**: `14173` for the local dev server (`bun run dev`)

## Deployment

Production is `https://ferryx.dev`, served by Cloudflare Workers Static Assets.
Run `bun run --cwd site deploy` after checking the production build. The command
sets the production origin and deploys both the apex site and the `www` redirect.
Local development keeps the site at `http://localhost:14173/`.

See [the hosting runbook](../docs/SITE_DOMAIN_MIGRATION.md) for routing and
[the measurement runbook](../docs/SITE_MEASUREMENT.md) for analytics and search registration.

## Route Structure

- `/` : Custom Ferryx Landing Page
  - Hero with the product film (`src/components/landing/ProductFilm.tsx`), rendered from `film/` with `bun run film`.
  - Feature sections with staged scenes in `src/components/landing/`: `WorkbenchStage`, `PersistenceStage` and `SlackStage`.
  - A live preview that embeds `/demo/app/`, then the supported agents and the footer.
  - Zero fabricated benchmarks or unverifiable numeric claims.
- `/zh-cn/` : the same landing page in Simplified Chinese
- `/demo/app/` : the desktop app's own components (`src/demo/`) running on a mocked Tauri layer (`src/mock/`), not indexed
- `/docs/introduction/` : Starlight Documentation Intro
- `/docs/shortcuts/` : In-app verified keyboard shortcuts matching `ui/src/lib/shortcuts.ts`.

## Content Authoring

Documentation pages live in `site/src/content/docs/docs/*.md`.
Adding new Markdown/MDX files automatically integrates them into:
1. Starlight left sidebar navigation
2. Full-text search (Pagefind)
3. Table of Contents (TOC)
4. Expressive Code syntax highlighting
