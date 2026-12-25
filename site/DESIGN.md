# Ferryx landing - DESIGN.md

Scope: the `site/` landing page (`src/layouts/LandingPage.astro`, used by `/` and `/zh-cn/`) and its section components. Docs pages are styled by Starlight and are out of scope. The demo page `/demo/app/` runs the desktop app's own components on the app's own Tailwind theme (`tailwind.app.config.js`), so none of the tokens below apply to it.
Section order: Hero (product film), Features (workbench, persistence, remote, supervisor), live preview, agents, footer. English and Simplified Chinese share one design.

## 1. Atmosphere
baystyle: warm paper pages with near-black ink, and bands that are ink in both themes (`band-ink`: navbar, hero, persistence, footer). The product carries the page: a film in the hero, then staged scenes redrawn from the app. The one accent in landing chrome is `action`, for the download buttons and link hover.

## 2. Color tokens (src/index.css, light + .dark/.band-ink)
| Token | Tailwind | Use |
|---|---|---|
| --page-rgb | bg-page | page background |
| --page-raised-rgb | bg-page-raised | alternating section band |
| --surface-rgb | bg-surface | menus, panels, controls |
| --ink-rgb / --ink-hover-rgb | text-ink, bg-ink | headings, primary fill inside menus |
| --ink-soft-rgb | text-ink-soft | body copy |
| --ink-faint-rgb | text-ink-faint | captions, meta |
| --line-rgb / --line-strong-rgb | border-line(-strong) | hairlines, scene frames |
| --action-rgb / --action-hover-rgb | bg-action, hover:text-action | download buttons, agent link hover |
| --status-success-rgb | text-status-success | done and connected marks, on ink bands only |
| literal in `tailwind.config.js` | text-bay-paper | text on `action` (same in both themes) |
| --bay-focus-ring | ring-bay-focus | keyboard focus ring |
| --bay-key-top | bg-bay-key | `keycap` button face |
| --bay-row-active | bg-bay-row | active row or pane title inside a scene |

The `--bay-*` tokens come from `baystyle/tokens.css`. Shadows are `shadow-menu` (download menu) and `shadow-window` (film, scenes, preview); nothing else casts one, except the `keycap` edge.
--ink-faint is tuned to >= 4.5:1 on page, page-raised and surface in both themes (light 106 98 94, dark 170 165 163); never lower its contrast.
Never write raw hex in landing chrome. Scenes may use the real colors of what they depict (window dots, the Windows desktop, Slack in `film/slack.css`).

## 3. Typography
Inter (sans) + JetBrains Mono (mono). Body letter-spacing -0.015em.
The pre-font body fallback is local Arial sized to 107.31%, measured against the
48px medium sentence in Google Chrome. The loaded Inter face remains the
visual contract; fallback alignment reduces line-wrap changes during font swap.
- Headings: `section-title` (src/index.css) for the hero h1 and every section h2; it carries size, weight, tracking and the Chinese line height.
- Closing line: `display` (Archivo Black, src/index.css), only for the footer's closing heading.
- Point name (`dt`): `text-[17px] font-semibold tracking-[-0.015em] text-ink`
- Body: `text-[17px] leading-relaxed text-ink-soft`, max ~65ch (`max-w-2xl`)
- No eyebrow labels above headings, and never uppercase plus wide tracking.
- Meta: `text-[13px] text-ink-faint`; code/paths: `font-mono text-[12px]-[13px]`
- text-[12px] is the floor for anything a visitor has to read at 390px. Smaller text is allowed only in the shrunken page inside a scene's remote desktop, which is `aria-hidden`.

## 4. Spacing & layout
Container `mx-auto max-w-7xl px-4 sm:px-8` (the live preview uses `max-w-[100rem]`; the hero is sized by the film's height). Section rhythm `py-24 sm:py-36`, separated by alternating `bg-page` / `bg-page-raised` and ink bands rather than borders. Section headers are left-aligned, with the copy beside the heading on a 12-column grid from `lg`. Radius: film and scenes `rounded-xl sm:rounded-[20px]`, menus `rounded-2xl`, controls `rounded-full`.

## 5. Primitives (and states)
- Download button: `DownloadMenu` (`rounded-full bg-action text-bay-paper hover:bg-action-hover`, `h-12` in the hero and footer, `h-11` in the navbar); its panel is `rounded-2xl border border-line bg-surface shadow-menu`.
- Keycap: `keycap rounded-xl bg-bay-key text-ink h-12 px-5`, for an action on the page itself (copy the install command, quit Ferryx in the persistence scene).
- PlaybackButton (`src/components/landing/PlaybackButton.tsx`): `h-11 w-11 rounded-full bg-page/90`, with an `aria-label` that names the next action.
- ProductFilm: the hero video with its PlaybackButton.
- Scenes (`src/components/landing/`): `WorkbenchStage`, `PersistenceStage`, `SlackStage`, framed with `shadow-window`. Panes, windows and Slack are drawn in markup, never screenshots. The scene itself is `aria-hidden`; its controls stay outside.
- Live preview: `/demo/app/` in a lazy `<iframe>` with a `title`.
- TextLink: `inline-flex min-h-11 items-center underline underline-offset-4 hover:text-ink` in meta lines; `MoreLink` in `Features.tsx` (`min-h-11 gap-2 text-[15px] font-medium text-ink hover:underline`) with a trailing Lucide `ArrowRight` icon (aria-hidden, h-4 w-4) for section CTAs. The label text never ends in an arrow glyph.
- Touch targets: every link or button visible at 390px meets the 44px floor (`min-h-11` / `h-11`): footer links `min-h-11`, agent links `min-h-11`, hero meta links `min-h-11`, navbar controls `h-11`.
- Command: `font-mono text-[15px]` `<code class="select-all break-all">` inside a `band-ink rounded-xl border border-line-strong bg-page` panel.
- SkipLink: sr-only until focus-visible; on focus becomes a `rounded-full bg-surface` link at the top-left of the section it skips (focus-visible:not-sr-only focus-visible:absolute focus-visible:z-30).
States: hover = a background, text color or underline change only; never colored accent borders for selection; keyboard focus-visible ring is the only colored edge.

## 6. Motion
- What moves: the film, the three scenes (`useSteps` for the workbench and Slack, its own timers for persistence), `scene-in` for something arriving in a scene, `scene-window` for the app window, the `keycap` press and the download menu's `menu-in` / `menu-out`. Everything else in landing chrome is a 150-200ms color, shadow or transform transition.
- Anything that starts by itself and runs for more than five seconds beside other content needs a control that stops it: a PlaybackButton, or in `PersistenceStage` the button that takes the scene over and ends the loop. A visitor's pause holds until the visitor presses play, also after scrolling away and back.
- Film and scenes run only while they are on screen.
- `prefers-reduced-motion`: the film shows its poster, a scene shows its finished last step, and play still works. Use `motion-reduce:` on any new transform.

## 7. Responsive
Mobile-first; verify 375 / 768 / 1280. Grids collapse to one column below `sm`/`lg`. No horizontal overflow at 320px (navbar has a geometry test). Tables become stacked cards or scroll inside `overflow-x-auto`.

## 8. Accessibility constraints & accepted debt
- One h1 (hero). Each section is labelled by its h2; `#features`, `#preview` and `#agents` are the in-page targets. Landmark `<main>`.
- Contrast: body uses ink-soft (passes AA on page/surface in both themes); ink-faint only for meta text >= 12px.
- `LandingPage.astro` sets the theme-color meta to the literal hex `#22182e` because the meta tag cannot read CSS; keep it equal to `.hero-sky`.
- Inline arrows in text links are an aria-hidden Lucide `ArrowRight` icon or the → glyph inside <span aria-hidden="true">, never ASCII "->" and never part of the label text.
- Decorative separators are drawn shapes (`h-4 w-px bg-line-strong`), not text glyphs, so they never count as low-contrast text.
- Inter and JetBrains Mono retain the existing brand typography and asynchronous Google Fonts loading. Self-hosting was measured and rejected after mobile FCP/LCP regressed; retain the original loading contract.
- The live preview is an iframe, so its keyboard handling stays inside it; the skip link before it goes to the agents section. The demo ignores focus calls until the visitor first clicks or presses a key in it.

## 9. Locale behavior
- English is the root landing page; Simplified Chinese is `/zh-cn/`.
- Both routes share the same landing layout and components. Landing labels, descriptions, headings, footer, and metadata are localized.
- The compact reciprocal language link stays visible at all widths. Keep stable `data-ferryx-language` and `data-ferryx-theme` selectors for geometry probes.
- Canonical and reciprocal `hreflang` links resolve against the deployed site origin and configured Astro base path.
- Embedded product mock/demo and technical identifiers remain English because they represent product UI and machine names.
