# Ferryx bounded UI contract

Existing-system extraction, 2026-09-05. This is not a redesign. Read alongside
`ui/DESIGN.md`; current source wins where that older document differs. Shape follows
the frontend `references/design/design-system-architecture.md` (eight sections,
existing-project extraction only). No new UI/dev dependencies, tokens, fonts, or
primitive library are authorized.

## 1. Atmosphere & Identity

Preserve the dense desktop workspace shell: compact project/worktree navigation,
tab chrome, terminal/browser panes, and restrained semantic status indicators.
The signature is quiet tonal separation around the working pane, not decorative
cards or a new mobile brand. `ui/src/main.tsx` selects `App` inside Tauri and
`RemoteApp` otherwise; browser-only rendering does not demonstrate desktop parity.

## 2. Color

Authority: `ui/src/index.css`, `settings-runtime.css`, `tailwind.config.js`, and
`lib/appearanceSettings.ts`. The runtime stylesheet overrides the bootstrap palette.

| Role / utility | Token | Runtime light | Runtime dark |
|---|---|---|---|
| Shell / `bg-background` | `--background` | `#f6f7f9` | `#0a0a0a` |
| Card / `bg-card` | `--card` | `#ffffff` | `#141414` |
| Popover / `bg-popover` | `--popover` | `#ffffff` | `#141414` |
| Primary text / `text-foreground` | `--foreground` | `#171717` | `#fafafa` |
| Secondary / `text-muted-foreground` | `--muted-foreground` | `#666b74` | `#a1a1a1` |
| Active / `bg-accent` | `--accent` | `#e0e3e8` | `#404040` |
| Border / `border-border` | `--border` | `#17171718` | `#ffffff12` |
| Focus / `ring-ring` | `--ring` | `#737373` | `#737373` |

Use the existing primary, secondary, destructive, sidebar, worktree-sidebar,
input, and status semantic utilities, including their foreground counterparts.
Do not copy hex values into components. Tailwind's translucent mapping multiplies
the token alpha; `border-border/40` is intentionally an internal divider, not a
replacement for a full border. Terminal colors remain terminal-preference-owned;
`bg-terminal` is never new application chrome. Preserve working/warning/success/
idle tokens and destructive errors; communicate status in text as well as color.

## 3. Typography

Keep self-hosted Geist variable, `font-sans` system fallbacks, and `font-mono` for
identifiers/code. Geist is a recorded brand decision for the phone too (V-03): the
phone differs by size and weight, not by family.

Desktop shell chrome (sidebar, tabs, toolbars) retains the compact 10–12px scale.
The full-window Settings surface (`settings/primitives.tsx`, `SettingsDialog.tsx`)
uses a 5-step integer scale: 11px uppercase nav category overlines, 12px meta/badges/
keycaps/nav subtitles, 13px descriptions and compact controls, 14px row labels, page
intros and nav items, 15px semibold group headings, and 20px semibold page headings.
No half-pixel sizes (`12.5px`) or sub-12px body text appear in settings sections.
Read-only history and paths use `selectable` because the application body otherwise
disables text selection.

The compact scale is desktop-only. The remote phone client (below 768px) follows
`ui/DESIGN.md` §6 "Phone touch density": 14px body minimum, nothing below 12px,
16px inputs, rem sizes only (`text-phone-*` or Tailwind's scale) so density and
text scaling apply, and reading content inside `.remote-app-root` stays selectable.

## 4. Spacing & Layout

Keep Tailwind's 4px scale and named `sidebar: 14.75rem`, `titlebar: 2.25rem`,
`tabbar: 2rem`; radius is `0.5rem` with existing md/sm derivatives. Desktop's
configured initial window is 1280x850, minimum 800x600. Settings is the existing
full-window `z-50` shell, 280px navigation, independently scrolling main content,
896px maximum inner width, `px-8 pt-10 pb-16`; not a new centered modal.
Compose within existing panes and remote layout. Narrow rows truncate names and
retain actions; mobile QA must exercise wrapping, scroll, and keyboard visibility
without transplanting desktop fixed navigation into the phone layout.

Terminal surfaces fill their pane slots without permanent top or bottom insets.
The 12px pane handle overlays terminal content only while hovering within the
top 16px hotspot; showing it must not change terminal bounds or row count.
Keep the handle a sibling of the terminal input host so drag presses do not
reach terminal mouse handling. Bottom attention accents overlay the full-height
surface; their 20px corner height is decoration, not reserved layout space.

## 5. Components

All paths below are under `ui/src/components/`; compose these existing controls.

| Primitive / structure | Variants and states | Layout / accessibility |
|---|---|---|
| `ui/button.tsx`: `Button` (button or Radix Slot) | default, destructive, outline, secondary, ghost, link; default/sm/lg/icon sizes; hover and disabled styles | Inline cluster; visible focus ring; supply button type in forms. Loading is caller-owned, not a built-in variant. |
| `ui/IconButton.tsx`: native button | sm 24px / md 28px; hover, focus, disabled | `label` supplies both title and accessible name; compact sizes are desktop-only, phone use needs a 44px hit area. |
| `ui/input`, `label`, `select`, `switch`, `slider` | Existing text/selection/boolean/range controls and Radix states | Associate labels, retain keyboard semantics; no hand-built replacements. |
| `ui/alert`, `badge`, `card`, `progress`, `separator`, `sonner` | Existing callouts, metadata, containers, progress, rules, toast wrapper; toasts are bottom-right on desktop and top-center below the safe area on phones | Error/empty/loading content belongs to the consuming feature; actionable failures must remain visible, not only transient toasts. Phone error copy goes through `remote/userFacingError.ts`. |
| `ui/SectionHeader`, `ui/StatusDot` | Header/count/actions; working spinner, starting hollow pulsing ring, waiting filled warning dot, unread primary dot, done/exited success, fallback failure | Status glyphs are aria-hidden; parent supplies status text. Do not assume unknown states render idle. |
| `settings/primitives.tsx`: `SettingsHeading`, `SettingsGroup`, `SettingRow` | Heading/description; group/action slot; row label/description/control slot | Vertical stacks, row `gap-4 py-3`, internal `border-border/40`; scroll owned by SettingsDialog main. |

Bounded feature placement and acceptance contract (required behavior, not a claim
that these features already ship):

| Included feature | Reuse / boundary | Required visible states |
|---|---|---|
| Waiting inbox | Existing Sidebar/TabBar activity and `StatusDot`; target exact workspace/worktree/tab/pane | Empty, waiting, unread, acknowledged; navigation alone must not erase another target's attention. |
| SSH / Run on | Existing agent launch surface (`AgentCards`, App), SSH command model; existing settings controls | Local versus named host, connecting, connected, actionable failure; never silently run locally after remote failure. |
| Conversation history | Existing shell navigation and selectable content, not terminal screenshot history | Loading, empty, readable result, unavailable provider/file, resume target; distinguish browser URL history. |
| Browser Design Mode | Existing `BrowserPane`/`BrowserToolbar` and native webview lifecycle | Off/on, selected element/context, unavailable page, cancel; ordinary browsing and pane/tab drag remain intact. |
| Mobile public API / chat / approvals / independent remote / push | Existing `RemoteApp`, settings Remote Access and shared controls | Pairing/auth failure, connection loss, selected context, chat pending/error, pending/resolved/stale approval, notification permission/subscription/error. Remote selection must not require changing desktop focus. |

Explicitly excluded: PR/GitHub/Linear integrations, editors/Git GUI, schedules,
dev service, usage, hibernation, plugins, voice, CloudVM, and relay. Do not add
navigation or placeholder screens for those domains.

## 6. Motion & Interaction

Retain existing color transitions, disclosure transforms, and `animate-enter`
(140ms ease-out, 2px translation plus fade). `StatusDot` uses reduced-motion-safe
spin/pulse; no new motion system. Animate only transform, opacity and filter; every
looping or transform animation has a reduced-motion guard. No gradient text.

Phone navigation history: a tab switch replaces the entry, a pushed screen or an
overlay pushes one, and back closes the topmost overlay before leaving a screen. Preserve focus on return from settings, Escape
behavior, native-surface masking during overlays/drag, and stable terminal sessions
across pane movement. Subscribe to exact async state changes before actions in QA;
do not use fixed sleeps to make assertions pass.

Phone header controls (back, terminal/chat switch, overflow, context picker)
have 44x44px hit areas like every other phone target; the 28px header size is a
desktop-only density and is never used on a phone header.

### Terminal overlay and disconnected presentation

On macOS, native terminal surfaces sit below WebKit. Keep their last complete
frame visible behind DOM dialogs, search, and pane drop feedback, but disable
terminal input while a covering overlay owns interaction. Windows and Linux
retain native-surface yielding. Explicitly hidden owners remain hidden everywhere.
An exited macOS pane may display its already-presented final frame without reconnecting
to a dead PTY. Cold exited panes and panes awaiting their first presentation use
the existing opaque `--terminal` backing. Genuine unmount/replacement releases
the retained surface; no new color, spacing, or motion tokens are introduced.

## 7. Depth & Surface

Existing mixed strategy: tonal shell/card/active surfaces, semantic 1px borders,
and the shipped button shadow variants. Keep these recipes rather than declaring
the app shadow-free. Native terminal split separators remain opaque 1px
`--terminal-divider`, independent of transparent resize hit areas. New feature
content does not justify changing terminal compositing or app-level z-index rules.

## 8. Accessibility Constraints & Accepted Debt

Require semantic labels, keyboard reachability, visible focus, non-color status,
selectable conversation content, reduced-motion support, and recoverable error
states. Verify light/dark, desktop minimum width, and a narrow phone viewport.
The phone client is held to 44px targets, 4.5:1 text and 3:1 non-text contrast in
both themes (`ui/DESIGN.md` §6); `MobileChatTheme.contract.test.ts` pins the
token contrast.

Existing discrepancies (recorded, not permission for new debt): `ui/DESIGN.md`
still lists old sidebar colors and describes working as a pulse; source now uses
runtime theme overrides and a spinner. Settings is full-window with
`aria-modal={false}` rather than a conventional modal. Compact typography and
icon controls are desktop behavior only; they are not accepted debt on the phone,
where any remaining sub-44px control or sub-12px text is a defect to fix. LSP is globally unreachable per task context; symbols were verified
by direct source reads/searches. No product behavior or styling changed here.
