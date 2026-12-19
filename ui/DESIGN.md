# Orca Lite: UI Design System

Extracted from the shipped Tailwind theme (`tailwind.config.js`) and token layer (`src/index.css`).
This file is the implementation contract: no color, size, spacing, or motion value may appear in a
component unless it traces back to a token named here.

## 1. Tokens

All colors are CSS custom properties in `:root` (`src/index.css`), exposed to Tailwind as semantic
utilities. Components reference the **Tailwind semantic name**, never a hex value.

### Surfaces
| Token | Utility | Use |
|---|---|---|
| `--background` `#23262d` | `bg-background` | App shell behind panes |
| `--card` `#171717` | `bg-card` | Chrome: titlebars, inactive tabs, tab strips. Never a floating surface |
| `--accent` `#404040` | `bg-accent` | Active tab and interactive hover surfaces |
| `--terminal` `#282c34` | `bg-terminal` | Terminal viewport only; never application chrome |
| `--terminal-divider` `#5c6068` | `var(--terminal-divider)` | Opaque 1px separator between split terminal panes |
| `--worktree-sidebar` `#2a2a2a` | `bg-worktree-sidebar` | Sidebar surface (the project tree lives here) |
| `--worktree-sidebar-accent` `#353535` | `bg-worktree-sidebar-accent` | Selected / active row fill |
| `--popover` `#2e323b` | `bg-popover` | Floating surfaces: dialogs, sheets, menus, command palette. One step above `--terminal`, clearly above chrome. Compose it with `floatingSurface()` (`src/lib/surface.ts`), which adds `border-border` + `shadow-elevation-4` |

### Text
| Token | Utility | Use |
|---|---|---|
| `--foreground` `#fafafa` | `text-foreground` | Primary labels (project + worktree names) |
| `--muted-foreground` `#a1a1a1` | `text-muted-foreground` | Secondary lines, branch names, icons at rest |
| `--worktree-sidebar-foreground` | `text-worktree-sidebar-foreground` | Sidebar-local text; `/45` to `/65` alpha for de-emphasis |

### Lines and focus
| Token | Utility | Use |
|---|---|---|
| `--worktree-sidebar-border` (white @ 7.06%) | `border-worktree-sidebar-border` | Section rules, tree guide rails |
| `--worktree-sidebar-ring` `#737373` | `border-worktree-sidebar-ring` | Active worktree rail accent |
| `--ring` `#737373` | `ring-ring` | Keyboard focus ring (`focus-visible:ring-1`) |

### Status
| Token | Utility | Meaning |
|---|---|---|
| `--status-working` `#60a5fa` | `bg-status-working` | Agent running |
| `--status-warning` `#fbbf24` | `text-status-warning` | Dirty tree, locked worktree, starting |
| `--status-success` `#86efac` | `bg-status-success` | Healthy / exited cleanly |
| `--status-idle` `#737373` | `bg-status-idle` | No agent attached |

`StatusDot` encodes state by shape as well as colour: starting is a hollow `--status-warning` ring (pulsing, `motion-reduce:animate-none`), waiting a filled `--status-warning` dot, working a spinner. No halo rings.

### Radius and spacing
- `--radius: 0.5rem` -> `rounded-lg` / `rounded-md` (`calc(radius - 2px)`) / `rounded-sm`.
  Sidebar rows use `rounded-md`.
- Named spacing: `sidebar: 14.75rem`, `titlebar: 2.25rem`, `tabbar: 2rem`.
- Grid: Tailwind's 0.25rem scale. Sidebar rows are `h-7` (1.75rem); dense sub-rows use `py-1.5`.

### Typography
Single family: **Geist** variable (`font-sans`), self-hosted, weights 100 to 900.
Sidebar scale, smallest to largest:
| Size | Use |
|---|---|
| `text-[10px]` | Sidebar state slot labels, footer status line |
| `text-[11px]` | Tree guide labels, empty states |
| `text-[12px]` | Worktree name, project name, search field |
| `text-[13px]` | Workspace switcher row |
Branch names and other git identifiers always render `font-mono`.

### Mobile chat surface tokens
These are the remote phone client's only palette. Chat components reference the **Tailwind semantic name**, never a hex value. Chat surfaces may additionally use the shared semantic tokens --status-working / --status-warning / --status-success (agent status), --ring (focus rings) and --terminal (the embedded terminal viewport); no other colour value may appear in a chat component.

| Token | Tailwind utility | Use |
|---|---|---|
| `--chat-screen` `#0a0a0a` | `bg-chat-screen` / `text-chat-screen` | Root viewport/screen background |
| `--chat-surface` `#111111` | `bg-chat-surface` / `text-chat-surface` | Default surface / card background |
| `--chat-surface-raised` `#1a1b1b` | `bg-chat-surface-raised` | Elevated card / modal background |
| `--chat-surface-hover` `#141414` | `bg-chat-surface-hover` | Hover state for interactive chat rows/buttons |
| `--chat-user-bubble` `#161616` | `bg-chat-user-bubble` | User message bubble fill |
| `--chat-foreground` `#f5f5f5` | `text-chat-foreground` | Primary text and headings |
| `--chat-foreground-secondary` `#a1a1a1` (light `#52525b`) | `text-chat-foreground-secondary` | Secondary labels, timestamps, metadata (>= 6.6:1 on every chat surface) |
| `--chat-foreground-tertiary` `#858585` (light `#63636d`) | `text-chat-foreground-tertiary` | Tertiary/de-emphasized text and icons; >= 4.5:1 on screen and surface, at least 15% luminance away from secondary |
| `--chat-border` `#363636` (light `#bdbdc3`) | `border-chat-border` | Card, sheet and separator boundary (>= 1.5:1 on the screen); not for input outlines |
| `--chat-primary` `#346bf1` | `bg-chat-primary` / `text-chat-primary` | Primary action buttons and focus accents |
| `--chat-primary-foreground` `#ffffff` | `text-chat-primary-foreground` | Text and icons on `chat-primary` fills (white on #346bf1 = 4.65:1) |
| `--chat-link` `#4a7cf5` | `text-chat-link` | Markdown links in chat prose (5.18:1 on the chat screen; the primary blue is 4.26:1 and fails AA at text size) |
| `--chat-code` `#4bb8f0` | `text-chat-code` / `bg-chat-code` | Code block highlighting and inline code text |
| `--chat-danger` `#ff6467` | `text-chat-danger` / `bg-chat-danger` | Destructive actions, errors, cancellation |
| `--chat-row-hover` `rgba(255,255,255,0.04)` | `bg-chat-row-hover` | Subtle white-alpha hover on chat rows |
| `--chat-composer-panel` `rgba(10,10,10,0.92)` | `bg-chat-composer-panel` | Backdrop panel for mobile composer |
| `--chat-composer-surface` `rgba(26,27,27,0.9)` | `bg-chat-composer-surface` | Translucent input editor surface |
| `--chat-composer-border` `#6b6b6b` (light `#85858e`) | `border-chat-composer-border` | Composer and text-input outline (>= 3:1 on the screen, WCAG 1.4.11) |

Inside `.remote-app-root` the shared `--border` follows `--chat-border`, `--input` is `#6b6b6b` / light `#85858e` (3:1 for input outlines) and `--muted-foreground` is `#a1a1a1`. The light remote root also overrides `--status-working/-warning/-success/-idle` so every status colour reaches 4.5:1 on white (status used as text needs 4.5:1, as a glyph 3:1).

**Font (V-03, brand decision).** Geist stays the single family on the phone as well as the desktop. It is the shipped brand face, self-hosted and variable; the phone gets its own decisions through size, weight and the rem phone scale (§6), not a second family. Revisit only with a brand brief, never as a drive-by swap.

## 2. Primitives

Reusable, already shipped. Compose these; don't hand-roll equivalents.

### App Primitives
- `ui/IconButton` (`ui/src/components/ui/IconButton.tsx`): Square icon control (`size-6` sm / `size-7` md for desktop; `size-11` `touch` for phone surfaces, per §6), `aria-label` and `title` required.
- `ui/SectionHeader` (`ui/src/components/ui/SectionHeader.tsx`): `h-8` section title with optional count pill and trailing actions.
- `ui/StatusDot` (`ui/src/components/ui/StatusDot.tsx`): Maps `AgentState` to a status glyph; `working` pulses, `motion-reduce` safe.
- `ui/SegmentedControl` (`ui/src/components/ui/SegmentedControl.tsx`): `role="tablist"` of equal-width `role="tab"` buttons with `aria-selected` and arrow-key roving. Track `bg-card rounded-md p-0.5`; segment `text-[11px] rounded-sm text-muted-foreground`; selected segment `bg-worktree-sidebar-accent text-foreground`. An optional count renders `text-status-warning` beside the label. Selection is a fill, never a border.
- `sidebar/SidebarStateSlot` (`ui/src/components/sidebar/SidebarStateSlot.tsx`): The single trailing status region of a sidebar row. Local `waiting` renders "needs input" + `StatusDot`; local `working` renders "running" (or "N running") + `StatusDot`; `unread` and `done` render a dot or outcome. Remote rows retain `RemoteMachineBadge` beside the activity glyph, outcome, or icon-only `supervisorTyping`, omitting busy-state prose to fit the 220px floor. The badge uses `MachinePlatformMark` (`Laptop` for macOS, `Monitor` for Windows, `Terminal` for Linux, `Server` for unknown; `data-platform`) and host text truncated at `max-w-[88px]`. `text-[10px] text-muted-foreground shrink-0`. A `button` only when it has an action, otherwise a non-interactive `span`. Idle local rows render nothing. `SidebarHoverCard` replaces native `title`: a `role="tooltip"`, `pointer-events-none` card clamped inside `[data-sidebar-boundary="true"]`, showing full worktree name, OS + full machine name + connectivity, explicit activity state, and full path / stale reason.
- `lib/cn` (`ui/src/lib/cn.ts`): `twMerge(clsx(...))` for conditional classes. All conditional styling goes through it.

### shadcn Base Primitives (`ui/src/components/ui/`)
- `alert` (`alert.tsx`): Status banners and inline callouts with `default` and `destructive` variants.
- `badge` (`badge.tsx`): Metadata tags and status pills.
- `button` (`button.tsx`): CVA button component supporting `default`, `destructive`, `outline`, `secondary`, `ghost`, and `link` variants.
- `card` (`card.tsx`): Structured container with `CardHeader`, `CardTitle`, `CardDescription`, and `CardContent`.
- `input` (`input.tsx`): Accessible text, number, and search field.
- `label` (`label.tsx`): Radix-backed form label.
- `progress` (`progress.tsx`): Radix-backed progress indicator bar.
- `select` (`select.tsx`): Accessible Radix select menu with custom trigger, popover viewport, and items.
- `separator` (`separator.tsx`): Full-alpha horizontal or vertical divider.
- `slider` (`slider.tsx`): Radix-backed range slider for numeric inputs.
- `switch` (`switch.tsx`): Accessible Radix toggle (`button[role="switch"]`).

### Settings Layout Primitives (`ui/src/components/settings/primitives.tsx`)
- `SettingsHeading`: Section header with icon, title, and description.
- `SettingRow`: Standard configuration row with label, secondary description, and right-aligned control slot.
- Compact controls, the only sanctioned way to size settings controls: `FieldSelectTrigger` (`h-8 w-[180px] text-[11px]`), `MicroButton` (`h-7 px-2 text-[11px]`), `FieldLabel` (`text-[12px] font-medium`), `AlertText` (`role="alert"`, `text-[11px] text-destructive`), `SubsectionHeading` (`h4`, `text-[12px] font-semibold`). Do not hand-roll these sizes in a section.

### Appearance scope
Appearance offers t3code ThemeFile v1 compatibility only: the scheme (Theme mode: Charcoal default, Dark, Light, System), the theme library, the t3code theme store, ThemeFile import and the theme editor. Ferryx's own accent colour, interface density, pasted theme JSON, free-form custom CSS and the OpenVSX theme search were removed (owner decision 2026-12-03); a ThemeFile's own `css` field still applies, app-wide, through the fail-closed sanitizer in `lib/themeCss.ts`. Render math in chat lives in Chat settings. Old stored `accentColor`, `density` and `customCss` keys are dropped on load; the original value is kept once under `ferryx.settings.appearance.legacyBackup`.
- Note: Legacy paths `ui/src/components/ui/SettingsPrimitives.tsx` and `ui/src/components/BrowserSettingsPanel.tsx` have been deleted.

### Keycap styling recipe
Keycap pills in `ShortcutsSection` retain muted background tones (`rounded border border-border bg-muted/70 px-1.5 py-0.5 font-mono text-[10px]`, `border-border/60 bg-muted/40`).

### Agent tab identity
- A terminal tab with an agent type in `SUPPORTED_AGENT_LOGOS` displays that local brand SVG at `size-4`.
- Brand SVGs are decorative (`alt=""`) because the tab label supplies the accessible name.
- Any unknown, unsupported, or terminal-only type uses `TerminalSquare`; never substitute a generic bot or a guessed logo.
- The separate `StatusDot` remains adjacent to the identity icon, so working/waiting/done is not encoded by the logo.

### Tab chrome states
- The tab strip and inactive tabs use `bg-card`.
- The active tab uses `bg-accent text-foreground`, so it follows light/dark appearance settings.
- `bg-terminal` is reserved for the terminal viewport and its pixel-filling wrappers. A tab must never inherit the terminal theme background.

### Terminal split separators
- Horizontal and vertical terminal splits use the opaque `--terminal-divider` color directly on a line exactly 1px thick.
- The visible line remains 1px; a separate transparent hit area extends 4px around it for resizing.
- Do not reuse translucent application `border` tokens here: their built-in alpha makes a 1px line disappear against terminal backgrounds.

### Native terminal scrollbar
- Native terminal panes reserve a `w-3` (12px) right-side strip outside the compositor viewport so the DOM scrollbar remains visible above the native surface.
- The track uses `bg-terminal`; its narrow thumb uses `bg-muted-foreground/45` and only changes color on hover. It has no decorative motion beyond the existing `transition-colors` contract.
- The scrollbar is rendered only when Ghostty reports retained scrollback (`total > len`) and exposes the semantic vertical `scrollbar` role for assistive technology.

## 3. shadcn/ui Adoption

The settings system uses shadcn/ui components built on Radix UI primitives and Tailwind CSS.

### Configuration (`components.json`)
The project configures shadcn with the following settings:
- Schema: `https://ui.shadcn.com/schema.json`
- Style: `default`
- Base color: `neutral`
- CSS variables: enabled (`true`)
- Aliases: `@/components` for components, `@/lib/cn` for utils, and `@/components/ui` for primitives.
- Icon library: `lucide`

### Dependencies
The adoption added Radix UI packages, styling helpers, and animation plugins:
- Radix primitives: `@radix-ui/react-label`, `@radix-ui/react-progress`, `@radix-ui/react-select`, `@radix-ui/react-separator`, `@radix-ui/react-slider`, `@radix-ui/react-slot`, `@radix-ui/react-switch`.
- Utility packages: `class-variance-authority` (CVA) and `tailwindcss-animate`.

### Token Alignment
Zero CSS token changes were needed during shadcn adoption. The existing `:root` variables in `src/index.css` and color mappings in `tailwind.config.js` already supply the standard shadcn convention set (`--background`, `--foreground`, `--card`, `--popover`, `--primary`, `--secondary`, `--muted`, `--accent`, `--destructive`, `--border`, `--input`, `--ring`). Custom hex values and the Geist font family remain fully preserved.

### Settings Composition Rules
- **Standalone Section Modules**: Each settings tab is an isolated component in `ui/src/components/settings/` (`GeneralSection`, `AppearanceSection`, `TerminalSection`, `ShortcutsSection`, `WorkspaceSection`, `AgentsSection`, `BrowserSection`, `NotificationsSection`, `RemoteAccessSection`).
- **Dialog Shell**: `SettingsDialog.tsx` hosts tab navigation and renders the active section inside its content viewport.
- **Toggles**: Boolean settings use shadcn `<Switch>` (`button[role="switch"]`). Native checkboxes are no longer the settings standard.
- **Selects**: Radix `<Select>` controls replace native `<select>` dropdowns across all panels.
- **Sliders**: Radix `<Slider>` handles numeric ranges (such as volume levels and scale settings).
- **Density Overrides**: Desktop settings rows require compact controls. Actions inside `SettingRow` use `size="sm"` or explicit `h-7` button height overrides with `text-[11px]` typography.

### Historical Design Rules & Superseded Patterns
The settings redesign originated from the audit documented in `ui/docs/settings-panel-redesign.md` (rules S1 through S8). The shadcn implementation supersedes older manual recipes where they conflict:
- **S1 (Headings & Accessibility)**: Standard preserved. Each section provides `SettingsHeading`, an accessible `sr-only` heading, and an enclosing `section` with `aria-labelledby`.
- **S2 (Boolean Controls)**: Superseded. shadcn `<Switch>` replaces the legacy native checkbox standard.
- **S3 (SettingRow API)**: Standard preserved. `SettingRow` expects a `label` prop (with fallback to `title`).
- **S4 (Shared Primitive Location)**: Updated. `SettingsHeading` and `SettingRow` now live at `ui/src/components/settings/primitives.tsx`.
- **S5 (Button Hierarchy)**: Updated. Standardized on shadcn `<Button>` variants with `h-7` / `size="sm"` density adjustments inside settings rows.
- **S6 (Border Alpha Discipline)**: Standard preserved. Section wrappers and cards use full-alpha `border-border`. Internal row dividers use `border-border/40`.
- **S7 (Layout & Surfaces)**: Standard preserved. Preference rows live inside `border-y border-border` groups via `SettingRow`; management blocks live inside `Card` containers (`rounded-lg border border-border bg-card`).
- **S8 (Inputs, Selects & Sliders)**: Superseded by shadcn primitives. Native inputs, selects, and range sliders are replaced by shadcn `<Input>`, `<Select>`, and `<Slider>`.

## 4. Sidebar Information Architecture

The sidebar presents **one nested tree**, not two disjoint lists:

```
[ Supervisor | Worktrees ]               <- SegmentedControl (Supervisor panel is the default)
[ Filter worktrees      ]                <- Input
Projects 4                               <- SectionHeader, count = project groups
+- v ferryx                    [+] [...] <- project row; + and ... on hover only
|  |  main                  running o   <- worktree row, one 28px line
|  |# sidebar-redesign      running o   <- active row: accent fill + bright rail
|  |  relay-latency     needs input o   <- state slot
|  |  daemon-lifetime                    <- idle: nothing after the name
|  |  omarchy               [] omarchy  <- remote host slot
+- > maho-ws                    [] daas  <- collapsed project row with status slot
+- > piratetalk                      o   <- unread
\- > site
2 running · 1 needs input                <- footer
```

Rules:
1. **Every registered project renders as a project row.** Rows are disclosure controls
   (`aria-expanded`), not plain links.
2. **Worktrees nest under their owning project.** Only the active project has loaded worktrees.
   `useWorkspaceStore` and `useWorkspaceRuntime` are scoped to a single `workspaceId`, so only the
   active project expands. This is an honest reflection of loaded state, not a limitation to hide.
3. **Selecting a collapsed project switches the active project**, which loads its worktrees and
   expands it. Selecting a worktree activates that worktree, switching project first if needed.
4. **Depth is expressed with a guide rail**, not indentation alone. Nested worktrees sit behind a
   1px `border-worktree-sidebar-border` vertical rail. Indentation step is `pl-3`.
5. **Active worktree = fill + rail, never a border.** The active row is
   `bg-worktree-sidebar-accent text-foreground`, and its 1px rail segment brightens to
   `worktree-sidebar-ring`. No raw hex classes; no state borders on rows.
6. **A worktree row is one `h-7` (28px) line**: name (`text-[12px] font-semibold truncate`), then
   at most one `SidebarStateSlot`. No git data: no branch, dirty count, `primary` badge, or remote
   path line. Root-worktree status is logic only (no delete action), never display.
7. **State-slot priority** (one trailing region per row, highest activity wins): needs input >
   running > unread > done. Idle local rows show nothing; no grey idle dot. Remote rows always
   keep `RemoteMachineBadge` visible beside `StatusDot`, outcome, or icon-only `supervisorTyping`.
   Busy remote compact rows omit "running", "needs input", and "supervisor typing" prose so the
   220px floor holds; local rows keep prose. The badge uses `MachinePlatformMark` (`Laptop` /
   `Monitor` / `Terminal` / `Server`, with `data-platform`) and `max-w-[88px]` truncated host text.
   A project row uses the same slot; a listing failure ("Unavailable") outranks activity, and
   paired machine state ranks last, with text from the shared remote status vocabulary (see
   Remote settings). A not-connected paired slot opens Settings > Remote on that machine.
   `SidebarHoverCard` replaces native `title`, showing full worktree name, OS + full machine name
   + connectivity, explicit activity state, and full path / stale reason. It has `role="tooltip"`,
   `pointer-events-none`, and is clamped inside `[data-sidebar-boundary="true"]`.
8. **Project name click selects and expands; it never collapses.** Only the chevron collapses.
9. **Project hover actions are exactly `+` and `...`** (`IconButton` sm). `...` opens the native
   project menu (Past conversations, Remove Project); no DOM dropdown in the sidebar.
10. **Anatomy, top to bottom**: `SegmentedControl` Supervisor / Worktrees (the Supervisor panel
    opens by default; there is no Inbox view), a filter `Input` ("Filter worktrees", Escape clears, not persisted), `SectionHeader`
    "Projects N", the tree, and a footer reading `<n> running · <m> needs input` in
    `text-[10px] text-muted-foreground`. Each footer part is omitted at zero; both zero = empty footer.
    A non-empty filter forces projects with a matching worktree expanded.

## 5. Motion

- Only `transition-colors` on hover/active state changes (GPU-composited; no layout animation).
- Disclosure chevrons rotate via `transition-transform` (`rotate-90` when expanded).
- `animate-enter` (140ms `translateY(2px)` + fade) is available for newly revealed groups.
- `StatusDot`'s ping/pulse and pending SSH connection spinners are the only looping motion;
  both are disabled under `motion-reduce`.
- SSH initialization replaces the empty workspace with a centered `Loader2` (`size-5`),
  a `text-sm` phase label and `text-xs` host label on `bg-background`. Use muted foreground,
  `gap-3`, `p-6`, wrapping text, and a polite status region with `aria-busy`.
  Failed connections stop the spinner and show the structured error plus a small retry button.
  Ready workspaces with no tabs retain the existing empty state.
- No hover state may change anything other than color/opacity on a non-interactive element.
- The chat's looping motion (animate-ping, animate-spin, animate-pulse) carries `motion-reduce:animate-none`; the scroll-to-latest affordance has no looping animation; no hover transform on non-interactive elements.
- The "working" label (`.work-shimmer-text`) is solid `--chat-foreground-secondary` text with a 1.6s opacity pulse that only runs under `prefers-reduced-motion: no-preference`. Gradient text is banned.
- `.pane-inbox-flash` uses `--status-warning`; under reduced motion it holds and then disappears without a fade.
- Buttons animate colour only (`transition-colors`); `transition-all` and press `scale` are not used on phone controls. Every `animate-*` or `transition-transform` carries a `motion-reduce:` guard.

## 6. Responsive Behavior

The sidebar is user-resizable and persisted (`orca.sidebar.width`), clamped 220-420px, default 236px.
Every row must survive the 220px floor: names `truncate`; the state slot and action icons are
`shrink-0`; the host label truncates at `max-w-[88px]`.

### Mobile chat surface constants
- There is no chat terminal drawer: the chat and the terminal are two modes of the Session screen, switched from the top bar.
- Corner radii: `20px` user-bubble radius, `12px` card radius.
- Safe-area rule: `ui/index.html` sets `viewport-fit=cover`, because `env(safe-area-inset-*)` is 0 without it. Bottom-anchored bars use `.pb-safe`, headers `.pt-safe-header`, sheets `.pb-safe-sheet`; full-width roots and bottom bars also use `.px-safe` (or `.px-safe-4` where they already pad 1rem) so landscape notches never cover content.

### Phone touch density (all remote surfaces below 768px)
These rules override every compact desktop size in this file for the phone. The desktop keeps its
compact scale; phone changes are gated on the remote root or the existing touch/mobile prop.
- **Targets.** Every interactive control has a hit area of at least 44x44 CSS px (`min-h-11`,
  `size-11`, or an invisible hit-slop covering 44x44 on both axes), with at least 8px between
  neighbouring targets. Glyphs may stay `size-4`/`size-5`; the hit area grows, never the icon.
  `IconButton` `sm`/`md` (24/28px) are desktop sizes and are not used bare on a phone.
- **Header controls.** Phone header and top-bar controls (back, terminal/chat switch, overflow,
  context picker) follow the same 44x44 rule (`size-11` / `min-h-11`); the compact `size-7` (28px)
  header buttons are desktop-only and never ship on a phone header.
- **Text.** Body text is at least 14px (`text-sm` / `text-phone-body`); nothing is smaller than
  12px (`text-xs` / `text-phone-meta`). `text-[10px]`, `text-[11px]` and `text-[10.5px]` are
  banned on phone surfaces. Use rem sizes (Tailwind's scale or `text-phone-*`), never `text-[Npx]`,
  so 200% text scaling reaches every label.
- **Inputs.** Inputs and textareas render at 16px (`text-base` / `text-phone-input`) so iOS does
  not zoom on focus; their outline uses `border-input` / `border-chat-composer-border` (3:1).
- **Contrast.** Body text >= 4.5:1, non-text UI (outlines, icons that carry meaning, focus) >= 3:1,
  in dark and light. Only semantic tokens: no hex, no `bg-white/x`, no `bg-black/x`, no palette
  colours (`rose-`, `amber-`).
- **No generated-UI tells.** No coloured side stripes (`border-l-*` accents, `before:w-[3px]`
  bars), no decorative `ring-2` halos (status uses shape: hollow vs filled), no accent outline on a
  rounded card, no gradient text, no sparkles icon, no icon-in-tinted-tile alerts, no
  `backdrop-blur` on opaque surfaces, no decorative shadows on the dark opaque UI.
- **Copy.** Sentence case. Plain language; machines are "computer". No raw codes, enums, session
  ids or CLI commands on screen. Every user-visible error goes through
  `ui/src/remote/userFacingError.ts`. An empty state always offers its next action as a button.
  Actionable failures stay visible inline; a toast is a confirmation, never the only record.
- **Toasts.** On phones the Toaster sits top-center below `safe-area-inset-top`, clear of the tab
  bar, composer and keyboard.
- **History.** Switching a tab *replaces* the history entry; opening a pushed screen (a session)
  or an overlay (sheet, drawer, dialog) *pushes* one; the platform back gesture closes the topmost
  overlay first, then returns from a pushed screen, then leaves the app. Back never walks through
  tab taps.

### Phone type tokens and radii
Phone branches use the rem `text-phone-*` scale (`phone-meta` 12px, `phone-label` 13px, `phone-body` 14px, `phone-input` 16px for every input/select/textarea, `phone-title` 17px, `phone-display` 28px) or Tailwind `text-xs/sm/base/xl`, never `text-[Npx]`. Radii come from the ramp (`rounded-md` 6px, `rounded-lg` 8px, `rounded-xl` 12px); the only literal is the documented `rounded-[20px]` phone card. Hover fills use tokens (`hover:bg-accent`, `hover:bg-worktree-sidebar-accent/60`, `hover:bg-chat-row-hover`), never `bg-white/x`.

## 7. Accessibility Constraints

- The tree uses semantic disclosure: project rows expose `aria-expanded`; the worktree group is
  labelled by its project row via `aria-label`.
- Active worktree is announced with `aria-current="true"`, not color alone.
- Status is never encoded by color alone; a running/needs-input slot always carries its text label
  next to the dot, and dots without text (unread/done) carry an accessible name.
- All icon-only controls carry `aria-label` (enforced by `IconButton`).
- Focus is visible on every control: `focus-visible:ring-1 focus-visible:ring-ring`.
- Nested action buttons must not be DOM descendants of the row button (no nested interactives).
- Every icon-only chat control carries `aria-label` (which includes any visible label text), every chat control carries `focus-visible:ring-1 focus-visible:ring-ring`, decorative icons are `aria-hidden`, the running activity indicator is `role="status"`, and one message is announced by one live region only.
- Reading content inside `.remote-app-root` (paragraphs, list items, code, alerts, status text) is selectable; the desktop shell's `user-select: none` applies to controls only.

## 8. Accepted Debt

- **Inactive projects show no worktree count.** The client only holds the active workspace's
  worktrees, so a count for collapsed projects would require a backend fan-out (`cmd_worktree_list`
  per project). Deferred; the collapsed chevron communicates "expandable" without promising a number.
- Worktree rows re-derive display names from branch strings on each render. Cheap at realistic
  worktree counts; revisit only if a project exceeds a few hundred worktrees.
- **The sidebar filter only matches loaded worktrees.** Inactive projects match by project label
  only, because their worktrees are not loaded (same constraint as the missing count above).
- **Mobile composer attachment staging:** The mobile composer can stage attachments but sending is blocked until remote upload exists, so the composer states the block in a polite status region.

## 9. Onboarding wizard

Added for the first-run Welcome onboarding modal (`ui/src/components/onboarding/`).

### Primitives (`WizardPrimitives.tsx`)
- `WizardRowList`: Bordered list container (`border-y border-border divide-y divide-border/40`) grouping wizard items.
- `WizardRow`: Flexible item row with title (`text-[13px] font-medium text-foreground`), optional description (`text-[12px] text-muted-foreground`), status glyph/label, and trailing action slot (`shrink-0`).
- `WizardStatus`: Compact status indicator (`text-[11px] font-medium`) pairing semantic tokens (`text-status-success`, `text-status-warning`, `text-muted-foreground`) with a non-color glyph (`Check`, `AlertCircle`, `Minus`).
- `Keycap`: Standard keyboard shortcut badge (`rounded border border-border bg-muted/70 px-1.5 py-0.5 font-mono text-[10px] text-foreground`).

### Dialog & Step States
- Dialog shell: Two-column desktop grid (`sm:grid-cols-[13rem_1fr]`) with left linear step rail and right content viewport.
- Step transitions: Step content bodies mount with `animate-enter motion-reduce:animate-none`.
- Event-driven sync: Hardware and OS permission statuses refresh on window `focus` and `visibilitychange` rather than periodic polling intervals.
- Action hierarchy: Single primary action in footer ("Continue" / "Done") with secondary actions ("Skip setup", "Back"); per-row interactions use compact controls (`size="sm" h-7 text-[11px]`).

### Surface patterns (round 2)
- **Empty workspace (`GettingStartedChecklist`)**: no `Card` boxes. A centered `max-w-md w-full px-4` column holds a left-aligned header, then full-width choice rows that reuse the `FirstProjectStep` anatomy (icon tile + `text-[13px]` title + `text-[12px]` description + `ChevronRight`), then one quiet setup row (`border-t border-border pt-4`) pairing the permissions line with a ghost `Open Welcome Setup` action.
- **`WhatsNewDialog`**: same shell as the wizard — `bg-background/80 backdrop-blur-sm` scrim, `rounded-lg border border-border bg-card shadow-lg` panel, `Updated` eyebrow + `text-[17px]` heading named by `aria-labelledby`, `IconButton` close, footer `border-t` with a focused-on-mount `Got it` primary action. Escape is handled on the panel, never a window listener. Markdown renders at the `text-[13px]` scale; links stay `text-foreground` with `decoration-border` (never `text-primary`).
- **`DaemonConnectionBanner`**: a calm inline notice — `border-b border-border bg-card`, one `text-status-warning` `AlertCircle` glyph, `text-[13px]`/`text-[12px]`/`font-mono text-[11px]` text block, compact `h-7 text-[11px]` secondary retry. No amber slabs, tinted borders, or state colours beyond the status token.
- **Default agent picker (Agents step)**: a `role="radiogroup"` of choice-row buttons (`rounded-md`, `hover:bg-accent`, `focus-visible:ring-1`); selection reads as `bg-accent` plus a trailing `Check`, never a coloured border. Options carry the brand icon from `lib/agentIcon` (`agent-tab-logo--monochrome` when monochrome, `TerminalSquare` when unknown) and the resolved command in `font-mono`. Roving tabindex, arrow-key selection, immediate `saveAgentSettings` persistence; agents that are not installed collapse into one muted `Not installed: …` line, and an all-empty PATH renders the `WizardRow` empty message instead of the group.

### Round 3 patterns
- **Intro step (`IntroStep`)**: a setup overview, not a feature pitch. One `text-[13px]` sentence on what Ferryx is, then a `WizardRowList` of what this setup covers, driven by the wizard's actual `steps` (System access appears only when the permissions step is present). Product explanations live only in the Features step.
- **Features step (`FeaturesStep`)**: a `grid gap-3 sm:grid-cols-2` of `<figure>` cards (`rounded-md border border-border bg-card/40 p-3`). Each opens with an `aria-hidden` illustration panel (`h-24`, `rounded-md bg-background/60`, no border of its own, so a card carries at most two framed levels: the card and the miniature's own chips) holding a token-only UI miniature (panes, tabs, status dots, a command palette row built from `bg-card`, `bg-accent`, `bg-muted`, `--terminal-divider`, status tokens; `bg-terminal` only where the miniature depicts a terminal pane; no images, no raw colours), then a `<figcaption>` with a plain muted icon glyph + `text-[13px]` title and a `text-[12px]` muted description. Keycaps appear once, in the keyboard card's caption, never repeated in its illustration.
- **Permissions all-set line**: when every visible permission is granted, one `text-[13px] font-medium` line with a `text-status-success` `Check` sits above the rows. No banner, no tinted slab.
- **Inline custom agent (Agents step)**: "Add custom agent" expands an inline `<form>` (Name, Command, optional Arguments inputs, ghost Cancel, primary Add) inside the step; it never navigates out of the wizard. Command is a bare program name looked up on PATH; flags go in Arguments, matching Settings > Agents. Opening it focuses Name, Enter submits, Escape cancels the draft without closing the wizard, and closing the form (Escape, Cancel, Add) returns focus to the "Add custom agent" button. Input ids come from `useId()`. A validation error renders as `role="alert"` referenced by the inputs' `aria-describedby`. The new agent and the default are saved in one settings write.
- **Rail done rule**: a rail row shows the `Check` when its step is before the current one or already satisfied (`doneSteps`); the current step always shows its number and `aria-current="step"`, never the check.
- **Command-line step (`CliStep`)**: an optional step of its own after Agents, dropped from the wizard when the launcher is unsupported on the platform. A `text-[13px]` sentence on what `ferryx` does, then example commands as `font-mono text-[11px]` code lines on `bg-muted` with a `text-[12px]` muted caption each (only subcommands the launcher routes), then one `WizardRow` for the launcher: `WizardStatus` Installed / Not installed, the launcher path in the description, and a compact secondary `Install CLI` action. An install failure is a `role="alert"` `text-status-warning` line; an unsupported or unknown status is one neutral `text-muted-foreground` line, never an error. Continue works whether or not it is installed.

- **Settings (`PermissionsSection`)**: the onboarding shortcut is a `SettingRow` (label + description + `h-7 text-[11px]` secondary control), not a floating ghost button.

## 10. Remote Account Login Surface

Added for web/mobile remote authentication (`ui/src/remote/AccountLoginPage.tsx`).

### Design Contract & Pattern Lineage
- **Layout Pattern**: Adopts the StyleGallery `cover` viewport-shell pattern (`https://raw.githubusercontent.com/changeroa/StyleGallery/main/patterns/viewport-shell/cover.md` via `every-layout.dev`).
- **Spatial Structure**: The root viewport shell uses `grid grid-rows-[1fr_auto] min-h-dvh w-full p-4 sm:p-6 lg:p-8 bg-background text-foreground`.
  - Main: Centered `w-full max-w-sm` container hosting the unified brand lockup and authentication card without artificial scroll traps.
  - Footer: Quiet bottom metadata anchor (`text-xs text-muted-foreground`) providing authentic application identification without monospace costume or arbitrary opacity filters.
- **Scroll Ownership**: Strict zero internal scroll container (`overflow-visible` on card; document root owns all natural viewport overflow). No nested scrolling or height-capped containers (`min-h-dvh` instead of fixed viewport clamps).

### Brand Lockup & Visual Anatomy
- **Unified Lockup Placement**: The 64px app icon sits directly inside the central main column above the heading, forming an integrated brand unit with the card rather than floating disconnected at the top of the viewport.
- **App Logo**: Actual Ferryx app icon asset `/icon-192.png` rendered with explicit `width={64} height={64}` (`size-16 rounded-2xl shadow-lg`) for crisp multi-DPI display.
- **Brand Typography**:
  - Heading: Strong `text-[28px] font-semibold tracking-tight text-foreground leading-tight` using standard copy `Sign In to Ferryx` (preserving contract and avoiding prose-pinned test breakages).
  - Subheading/Description: Calm `text-sm text-muted-foreground leading-relaxed mt-2`.
- **Card Container**: `rounded-2xl border border-border bg-card p-6 sm:p-8 shadow-xl space-y-6`.
  - Restrained tonal depth: charcoal dark palette with clean solid card background (`bg-card`), strictly avoiding unnecessary `backdrop-blur` on solid backgrounds, glowing halos, or decorative clutter.

### Controls & Input Ergonomics
- **Touch Target & Font Sizing**: Spacious `h-11` (44px) inputs and primary actions. Inputs explicitly use `text-base` (16px) to eliminate iOS Safari viewport auto-zoom on focus while remaining visually compact via controlled vertical padding.
- **Input Attributes & Ergonomics**: Form field carries `autoComplete="email"`, `autoCapitalize="none"`, and `spellCheck={false}` for mobile and desktop browser ergonomics.
- **Placeholder Contrast**: `placeholder:text-muted-foreground` without opacity division (`/60`), maintaining clean readability and WCAG AA contrast.
- **Focus Rings**: Standard visible focus rings on all interactive elements: `focus-visible:ring-1 focus-visible:ring-ring focus-visible:outline-none` on inputs and buttons.
- **Interactive Feedback**:
  - Primary button: `bg-primary text-primary-foreground hover:bg-primary/90 transition-colors disabled:opacity-50 disabled:pointer-events-none`.
  - Input field: `bg-background border border-input text-foreground transition-colors focus:border-border`.

### State Handling Discipline
- **Error State**:
  - Per frontend design discipline and skill directives, errors must NEVER use colored borders (`border-destructive` is forbidden).
  - Clean calm callout: `p-3.5 text-xs text-destructive bg-destructive/10 rounded-lg space-y-1` without tinted borders, referencing `role="alert"` and preserving `data-testid="account-login-error"`.
- **Magic Link Waiting State**:
  - Clean, unnested status presentation without decorative nested bordered boxes or pulsating animations.
  - Features the static Lucide `MailCheck` icon (`size-5 text-muted-foreground shrink-0`) paired with clear informational copy.
  - Email highlight: `<strong className="font-medium text-foreground break-all">{email}</strong>`.
  - Secondary reset action: `h-10 text-xs font-medium text-muted-foreground hover:text-foreground transition-colors rounded-lg flex items-center justify-center focus-visible:ring-1 focus-visible:ring-ring focus-visible:outline-none` to change target email.

## 11. Remote Account Direct Worktree Selection Architecture

Updated for post-magic-link unified top picker selection (`ui/src/remote/useAccountWorktrees.ts`, `ui/src/remote/RemoteApp.tsx`).

### Design Contract & Architecture
- **Elimination of Intermediate Machine and Selection Screens**: After magic-link authentication, users are not forced into any separate intermediate page (no machine connect screen and no standalone centered worktrees card list).
- **Direct Fallthrough to Main Remote Shell**:
  - Authenticated account sessions fall directly through to the common `RemoteApp` shell.
  - The content area is initially empty (no premature terminal, chat messages, or browser view mounted).
  - The existing top header trigger (`aria-label="Change workspace context"`) is present in its collapsed state, displaying the default context text.
- **Top Picker Inventory Integration (`RemoteWorkspaceMirror`)**:
  - Enrolled online machines are discovered in the background via `useAccountWorktrees`.
  - Machine inventories are loaded over read-only tunnels (`GET /api/v1/workspace/state` on declared `projects[].worktrees`), strictly excluding synthetic fallback context options to prevent phantom "default worktree" entries.
  - Worktrees from every machine populate the existing desktop-style worktree list, grouped by `workspaceId` exactly like the desktop sidebar. No machine name, machine group, machine status row, or machine choice is ever rendered. The option keeps the raw desktop `workspaceId`; the owning machine travels in a hidden `machineId` used only for row keys, active-row matching, and dispatch, so identical workspaces on two machines stay two distinct rows.
  - Only aggregate inventory state renders inside the opened picker ("Loading worktrees...", a relay error alert, and one "Retry loading worktrees" action for failed probes); offline machines simply contribute no rows. Before a choice the body is blank and the header shows only the collapsed trigger.
  - In account mode the picker footer omits the "Machines" (host drawer) action entirely; its left slot is a neutral "Sign out" icon action instead. Paired-device mode keeps "Machines".
- **Explicit User Selection & Context Gate**:
  - The client NEVER issues `POST /api/v1/workspace/select` or manipulates desktop focus during discovery.
  - When the user opens the top picker and explicitly clicks an option:
    1. The target machine's connection and token are committed to `RemoteApp`.
    2. All unselected exploratory tunnels are cleanly closed.
    3. The selection request is sent to the daemon over the target tunnel.
    4. Upon confirmation matching the target workspace and worktree slug, the gate opens and the active surface mounts.
  - Subsequent cross-machine switches from the top picker reuse this same connection acquisition and tunnel lifecycle discipline.
- **Failure Isolation & Non-blocking Degraded States**:
  - Offline machines and partial host discovery failures only remove rows from the worktree list, without failing online machines or blocking the UI shell.
  - Inflight selection failures provide explicit "Retry Selection" and "Back to Worktrees" recovery actions without leaving the interface stalled.

## 12. Remote settings

Desktop Settings > Remote (`ui/src/components/settings/RemoteSection.tsx`). Machine-centric, not a
flat stack of panels.

### Information architecture
Sections render in this order, each with `SettingsHeading` semantics (S1):
1. **Account bar**: one row. Signed-in email or a Sign in action, plus account actions.
2. **My machines**: paired and SSH machines in one list, one row per machine. Never merged
   automatically.
3. **Discovered**: machines found but not yet set up (for example Tailscale peers). Their only
   primary action is "Set up". They never appear under My machines until set up.
4. **This machine**: this device's enrollment code, devices, gateway and relay settings.
5. **Advanced**: collapsed by default. Native inventory, credential migration, account server URL
   and other diagnostics live only here.

### Status vocabulary
Paired and SSH machines share one vocabulary, produced by one pure status function that the
sidebar slot also uses. The label is always text; color never carries status alone.
| Label | Token | Meaning |
|---|---|---|
| Connected | `text-status-success` | Reachable and usable |
| Offline | `text-muted-foreground` | Probe says unreachable |
| Checking… | `text-muted-foreground` | Not probed yet; never shown as Connected |
| Needs access | `text-status-warning` | Grant, re-pair or credentials required |
| Setting up | `text-status-working` | Provisioning or preparing in progress |
| Error | `text-destructive` | Last action failed; reason shown |
| Disabled | `text-muted-foreground` | Turned off by the user |

### Row rules
- A machine row is name, status label, and **exactly one primary action** (`Button size="sm" h-7
  text-[11px]`); every other action lives in the row's overflow menu.
- **A disabled primary action shows its reason as visible text** in the row
  (`text-[11px] text-muted-foreground`), never in `title` alone.
- **Details and edit open in a right-side Sheet** (`bg-popover`, `border-l border-border`) with a
  focus trap and Escape to close. Opening it never reflows the list; no inline expand.
- Rows follow S6/S7: `border-y border-border` groups with `border-border/40` dividers, no
  tinted borders for state.
- No new tokens. `--destructive` and `--border` are the existing shadcn set (§3 Token
  Alignment); every other value is a §1 token.

## 13. Phone home (supervisor-first)

Applies to the remote web client below 768px when signed in to an account
(`ui/src/remote/home/`). Desktop (>= 768px) and paired-host mode are unchanged.

### Navigation

- Bottom tab bar with two tabs: **Supervisor** (carrying the "needs you" badge when > 0: decision
  cards plus waiting or failed sessions, the same number the header and the desktop rail show)
  and **Worktrees** (the project -> worktree -> session inventory with New worktree and New
  terminal). There is no Inbox tab and no Home/Chat split inside Supervisor.
- Inside **Supervisor**, the root screen shows one pending decision card at a time (pager with
  "Question n of m", prev/next buttons and a horizontal swipe), waiting sessions no card covers, a
  **Running now** preview (3 rows, then `See all`), and grouped iOS inset rows: **All sessions**,
  **Done automatically today** (count = finished actions; "n in progress" below), **Conversation**
  (when a transcript exists) and **Rules**. Each row pushes an in-tab subview with a
  `< Supervisor` back control; a subview owns a history entry (`useOverlayHistory`), so the back
  gesture returns to the root, slides in from the right (still under reduced motion) and starts
  scrolled to the top.
- A composer is pinned above the tab bar on the root and Conversation screens (`@` mentions, the
  supervisor's reply under it, and the talk button when the host offers voice). The header Call
  button still opens the **Supervisor call** surface.
- Opening a session from a Supervisor decision card, **All sessions**, or **Worktrees** opens the
  single shared **Session screen** (the existing `MobileTopBar`, `SupervisorSessionStrip`, and
  chat/terminal body unchanged). `MobileTopBar` carries a back control (`mobile-session-back`).
- `usePhoneNavigation` *replaces* the history entry when switching tabs and *pushes* one only on
  entering a session or opening an overlay (§6 History). `popstate` closes the topmost overlay,
  then returns from a session to the tab it came from.

### Surfaces

- **Supervisor tab**: single-column iOS grouped-list layout on `--chat-screen` (`#0a0a0a`) with
  `--chat-surface-raised` (`#1a1b1b`) grouped cells and `--chat-border` (`#363636`) hairline
  separators. Large title (`Supervisor`), one-line status subtitle, top-right Call (`--chat-primary`
  tinted), `⋯` with only supervisor actions (Pause/Resume, New session) and a separate profile
  button for the app's own settings (Appearance, Account).
- **Loading / error**: loading shows skeleton cells; an error is a `bg-status-warning-container`
  callout with a `Try again` button (pull to refresh still works).
- **All sessions subview**: segmented filter (`All`, `Waiting`, `Running`) over status-grouped
  sessions (`Waiting for you`, `Running`, `Finished`).
- **Done automatically today subview**: live retrying entries with the shared `Stop` control (3 s
  countdown with `Cancel` / `Now`), followed by today's
  completed automatic actions with basis always visible, grey `Unverified` chip when unverified,
  and pill `Undo` when reversible.
- **Rules subview**: iOS toggle switches (`bg-status-success` active track, `bg-input` off track,
  white thumb) for the four standing rules (`upstreamRetry`, `stallRestart`, `quotaResume`,
  `askBeforeIrreversible`), plus scoped rules and a plain-language rule input. A switch moves at
  once and returns with the reason when the change is refused; turning a rule back on keeps the
  owner's own interval/threshold, and those two values are edited in place (minutes, 1-1440). The
  desktop shows the same three groups.
- **Worktrees tab**: the drawer's inventory rendered inline (`RemoteWorkspaceMirror inline`) with
  New terminal and New worktree, plus an Account button. Sign out lives only in the Account sheet
  (one place, confirmed, out of the thumb zone); the sheet holds the email, Sign out and Delete
  account.
- **Session strip** (`SupervisorSessionStrip`): sits under `MobileTopBar` only for a supervised
  session; unchanged.

### Test ids

`mobile-home` (`data-home`: `panel` or `panel-start`), `phone-home-nav`,
`phone-home-nav-supervisor`, `phone-panel-start-session`, `phone-supervisor-home`,
`phone-supervisor-subview`, `mobile-home-resume`, `phone-supervisor-more`, `phone-profile-menu`,
`phone-panel-composer`, `phone-running-preview`, `decision-swipe-area`, `waiting-row`,
`remote-worktrees-inline`, `account-open`, `account-delete-open`, `account-delete-email`,
`account-delete-confirm`, `account-delete-error` (`data-code`), `supervisor-session-strip`
(`data-state`), `supervisor-take-over`, `supervisor-resume`, `mobile-session-back`.

## 14. Supervisor workspace & call surface

Applies to `ui/src/components/supervisorPanel/` (desktop separate Supervisor rail tab, wide remote
panel, and phone Supervisor home) and `ui/src/components/supervisor/VoiceCallSurface.tsx`.

### Desktop Supervisor tab layout (v11, chat-first)

Brief. The person here runs several coding agents across their own machines (This Mac, a Windows
box, a Linux box) and opens Supervisor for one of four reasons, in this order: an agent is stuck
on a question (the rail badge said so); they want to tell the supervisor to do something; they
want to know what it did while they were away; they want to find an earlier conversation.
- **Primary action**: answer or instruct in the chat composer (decision buttons are the same act
  for a question the supervisor relays).
- **Priorities**: 1. questions waiting on the person (decision cards in the conversation), 2. the
  conversation itself, 3. what the supervisor did on its own (action lines with `Why` / `Undo`).
- **Left out on purpose**: the session list and filter pills (Worktrees owns sessions; a waiting
  session shows up as a card in the chat), a permanent right column, section headings over the
  feed, a second global composer.
- **Required content**: threads (title, age, `New chat`), supervisor status
  (summary line, connection, holder machine), decision cards with every option, waiting sessions
  without a card (`Open terminal`), live handling with `Stop`, action log lines with `Why` and
  `Undo`, harness selector, memory, call, pause/resume, rules, work goals, pull requests,
  transcript export, paused / read-only / standby banners, setup card, loading and error states.

Layout: [threads 264px fixed | chat flex-1 (top bar 48px, feed scroll owner, content max 672px
(GOAT `--chat-content-max-width` 42rem) centered, composer pinned)] + optional details sheet 360px on the right (closed by default);
the feed column is the only scroll container besides the thread list.

- Left: `Supervisor` with the status dot and summary line, `New chat`, then the thread list (most
  recent first). Nothing else lives there.
- Center top bar: thread title, `Call supervisor`, `Details` (opens the sheet with Work, Pull
  requests, Rules, project memory and the transcript), `Memory`, `⋯` (Pause/Resume, host items).
- Feed: turns, decision cards, live handling and action lines merged by time. A read-only view
  shows every card with its controls disabled. The supervisor
  speaks with its mark and name; the person's messages are right-aligned bubbles. Open questions
  render in every thread because they are about the fleet, not the topic.
- Composer (`SupervisorComposer`, after GOAT's V1ThreadComposer): one 14px-radius box as wide as
  the feed column. Staged images sit as chips inside the box above the text (`Message Supervisor`).
  Footer, left to right: `+` attach, access mode (`Supervised` / `Full access`, shield icon), a
  flexible spacer, the model chip (`∞ <model>`) with its effort label (`Max`), dictation mic, and one
  round primary button that morphs Live (voice conversation, empty draft) -> Send (text present) ->
  sending. The model chip opens a popover: provider rail, search, model rows (name, context size,
  `Img`, star) and a vertical effort slider; the choice is the next reply's `modelOverride` only. The
  harness is not chosen here: new threads run on Settings > Agents > Supervisor. Below 560px of box
  width the mode and effort controls go icon-only; below 420px the model label hides. Enter sends,
  Shift+Enter breaks the line, an IME composition never sends. Sending with no thread open starts one.
- The pre-chat layout below remains only for a host that passes no chat client.

#### Legacy layout (v10, no chat client)
- Separate left-rail Activity Bar tab (`Supervisor` | `Worktrees` | `Browser` | `Remote Desktop`).
  When `Supervisor` is active on desktop, the existing terminal workspace stays mounted (`hidden`)
  so PTYs and native surfaces never tear down; selecting any session focuses its terminal tab and
  switches the rail to `Worktrees`.
- **Left session list (`256px`)**: `All sessions` header, filter pills (`All`, `Waiting`,
  `Running`), and status-grouped rows (`Waiting for you`, `Running`, `Finished`). It is navigation:
  a click selects the session and shows its details (status, its question, its live handling with
  `Stop`, `Open terminal`) at the top of the main column; a double-click opens the terminal.
  Hidden with the header toggle or `⌘\` / `Ctrl+\`, and hidden by default below 860px.
- **Main header (`44px`)**: list toggle, `Supervisor` title, the shared summary line, a
  connection line (`Updated just now` / `Updated n min ago`, or `Can't reach the supervisor` with
  `Try again`), `Call supervisor`, and `⋯` (Pause/Resume).
- **Main body**:
  - **Center (`flex-1`)**: feedback line, paused banner, selected-session details, silent sessions
    (stalled only), `Needs you` (decision cards, then waiting sessions no card covers with
    `Open terminal`), `Work`, `In progress` with `Stop`, and `Pull requests`. A composer is pinned
    under the column.
  - **Right (`368px`)**: `Done automatically today` (the shared `ActionLog`: 2 lines then
    `All n`, `Why` shows the basis, `Undo`), `Conversation` (transcript), `Rules` and
    `ProjectMemorySwitches`. Below 1180px it folds under the center column.
- One type scale: 13px for what a row is, `text-xs` for everything about it.
- Loading is a skeleton; a failed first read shows the error with `Try again`.

### Shared supervisor vocabulary and controls
- Words come from `components/supervisorPanel/copy.ts` (`Needs you`, `In progress`,
  `Done automatically today`, `All sessions`, ...); the summary is `supervisorSummary` and the one
  count is `needsYouCount` (`lib/supervisorPanel/model.ts`).
- `components/supervisorPanel/controls.tsx` holds the in-place `OverflowMenu`, the feedback line
  (`supervisor-panel-notice` / `supervisor-panel-error`: "Supervisor paused", "Undone: ...",
  "Stopped ..."), and the 3 s grace window (`ACTION_GRACE_MS`) every answer and stop goes through.
- Times are `clockTime` (owner's locale and hour cycle) and `elapsedLabel` ("5 min", "2 h").
- The supervisor mark is the `Bot` icon everywhere (`SupervisorMark`, phone tab).

### Unified Supervisor Call Surface (`VoiceCallSurface`)
- Identical 4-band layout on mobile (full-screen `#0b0d10`) and desktop (`540px` centered `#0b0d10`
  dialog over `#0000009e` scrim):
  1. **Header**: Phone icon (`--status-working`), `Supervisor call`, and right-aligned mono elapsed
     timer (`MM:SS`) with a 6px square dot. No phase switcher chips and no visible state word labels.
  2. **Pixel Canvas Stage (`#070809`)**: 60fps 2D canvas running the single **Speaking** pixel-matrix
     animation (4x4 Bayer ordered dithering, 2-3.5px crisp square pixels, ramp `#111a2e` ->
     `#1c315e` -> `#2650a8` -> `#346bf1` -> `#60a5fa` -> `#dbeafe`; single static frame under
     `prefers-reduced-motion`). Tapping the canvas toggles listening / interrupts playback.
  3. **Transcript Caption Strip (`#0b0d10`, top hairline `#171a20`)**: left-aligned owner utterance
     and supervisor reply lines (plus alert error when speech/backend fails).
  4. **Bottom Control Bar (`#101216`, top hairline `#1b1e24`)**: inline `Type instead of speaking…`
     input, `Send` button, `Mute` button, and red `End` button (`#e5484d`). All mobile controls
     clear 44px height.

### State glyphs (D12)
Shape carries the state, colour only repeats it; every glyph is `role="img"` with the state word as
its `aria-label` and sits at `size-4` (`size-5` is not used; the hit area grows, not the glyph).
| State | Word | Shape | Token |
|---|---|---|---|
| needs | Needs you | filled triangle with an exclamation cut-out | `text-status-warning` |
| working | Working | open ring with a gap, turning once every 3 s (still under `prefers-reduced-motion`) | `text-status-working` |
| done | Finished | filled disc with a check cut-out | `text-status-success` |
| failed | Failed | filled disc with a cross cut-out | `text-destructive` |
| idle | Idle | small filled dot | `text-status-idle` |
Cut-outs use `stroke-background`. Unknown state renders idle with the detail "Status unknown".

### Decision card
- Surface `rounded-xl border border-border bg-card p-3` (desktop) / `rounded-[20px] bg-chat-surface-raised p-4` (phone), `gap-2.5` between parts. No accent border or coloured edge bar.
- Header row (one button, opens the existing terminal/session): needs glyph, session name `font-medium`, `· computer`, trailing chevron.
- Question `font-semibold` (`text-[15px]` desktop, `text-xl` phone). Command: one `font-mono` line when present; pressing it shows the whole command (wrapped), with a copy button.
- Recommendation line: `Recommended: n.` + reason in `text-muted-foreground`.
- Buttons keep the prompt's own order and carry its number (`1`, `2`, ... decoration, not part of the accessible name), so they match the terminal. The recommended option is the only primary (`bg-primary text-primary-foreground`); the rest are neutral filled (`bg-secondary`). `min-h-8` desktop, `min-h-12 flex-1` phone.
- Keyboard (desktop): the card is focusable; only while it has focus, `Enter` picks the recommended option and `1`-`9` the numbered one. There is no page-level answer shortcut.
- Every answer is held for 3 s ("Sending n. Label in 3s" with `Cancel` and `Send now`; `Esc` cancels) before it is sent.
- A card without a recommended option and reason is never rendered.

### Floating surfaces, elevation and motion

A floating surface (dialog, sheet, menu, command palette) is `bg-popover` plus
`border-border` plus an elevation shadow - never `bg-card`. `bg-card` is chrome:
titlebars, inactive tabs, tab strips. The reason is measured, not stylistic: a modal
sits on a 45-80% black scrim, and charcoal's old `#171717` popover measured **1.01:1**
against that scrim, i.e. the dialog had no visible shape. `#2e323b` measures 1.38:1 on
the same scrim (dark `#333333` measures 1.41:1).

| Token | Utility | Use |
|---|---|---|
| `--surface-hover` `#40454f` | `bg-surface-hover` | Hover inside a floating surface. Deliberately lighter than `--popover` (1.33:1); `--accent` `#404040` measures only 1.24:1 there and reads as a dead pixel |
| elevation 1-4 | `shadow-elevation-1`..`-4` | One hairline + one ambient step per level. Dialogs use 4, menus/selects 2, inline alerts 3. Light mode separates layers by shadow; dark themes lean on tone |
| `--radius-xs` `0.125rem` | `rounded-xs` | Dense chips. `md`/`lg` derive from `--radius`; `xl`/`2xl`/`3xl` keep Tailwind's 12/16/24px |
| `--ease-out-quart` / `--ease-out-expo` / `--spring` | `ease-out-quart` / `ease-out-expo` / `ease-spring` | Decelerating surfaces; `--spring` is for a control that springs back on release |
| `--surface-hairline` `#00000012` / `--surface-highlight` `#ffffffbf` | - | The 1px edge and top highlight that make a raised layer read on light and dark fills |

Focus rings must clear 3:1 against both `--card` and `--background` **and**
differ from `--primary`; `button.tsx` draws `ring-1` with no offset, so a
ring equal to the fill shows no focus indicator.

`--status-X` stays a literal hex used as flat text/fill. `--status-X-solid` repeats that
hex, and `--status-X-container` / `-border` / `-on-container` are the tinted container
layer: container is `mix(solid, canvas, 0.14)` in dark and `0.08` in light. Both
`.remote-app-root` blocks carry the same set so the remote client cannot diverge.

Container-shaped status surfaces -- badges, banners, alert panels, notice rows -- use
`bg-status-X-container` with `border-status-X-border` and `text-status-X-on`, never a
translucent `bg-status-X/NN`. The alpha form survives only where the surface is a
single-pixel marker or a line of text: the active search match in `FilePreviewText`, the
`+`/`-` lines of a diff body, a hover ground under an existing container button, a count
pill nested inside one, and the voice orb's own tone (`VoiceCallSurface`). Everything else
has been migrated; add no new `bg-status-X/NN`.

### Session row facts
The sidebar panel, the desktop Supervisor workspace and the phone render the same per-session triage chips (`SnoozedPill`, `DeliveryPill`, `HeldDraftIndicator`) from `lib/supervisorPanel/triageChips.ts`, and the workspace waiting rows are `SessionRow`s (`testId="waiting-row"`, trailing Open terminal). The composer is a growing `textbox` (capped at 8 lines), selecting a session moves focus to the `Selected session` region, and Cmd/Ctrl+Backslash acts only while the workspace is visible.

## 15. System Resources Dialog

Applies to `ui/src/components/SystemResourcesDialog.tsx` (`ui/resources-qa.html`).

### 0. Research Log
- **Embedded references**: Shortlisted `linear.app.md`, `sentry.md`, `vercel.md`. Loaded `linear.app.md` and `sentry.md` in full for luminance-stepped dark elevation, hairline structural dividers, and tabular telemetry typography while keeping Ferryx's own §1 semantic tokens.
- **Lazyweb & shipped product references**: Queried Lazyweb (`server monitoring infrastructure dashboard host cpu memory`, `infrastructure machines list sidebar telemetry processes` — `netdata`, `signoz`, `grafana-labs`, `sematext`, `better-stack`; vision analysis temporarily throttled on downloaded refs) and reviewed shipped multi-host monitor architectures (**Beszel** fleet table + per-machine container/service drill-down, **Datadog Infrastructure** host list + per-host process inspector, **OrbStack** machine rail + detail pane, and Ferryx's own `SettingsDialog` two-pane layout).
- **StyleGallery**: Adopted `fixed-sidenav-shell` (`https://raw.githubusercontent.com/changeroa/StyleGallery/main/patterns/viewport-shell/fixed-sidenav-shell.md`) for the machine rail + inspector split and `scroll-body-shell` (`https://raw.githubusercontent.com/changeroa/StyleGallery/main/patterns/viewport-shell/scroll-body-shell.md`) for the fixed dialog header and scrolling inspector body.

### Brief
- **Primary action**: Inspect a machine's live load and isolate or terminate runaway local sessions.
- **Information priorities**:
  1. Machine identity, connection health, and host-level CPU/Memory/Swap/Disk pressure (Level 1).
  2. Worktree-grouped session totals with sortable CPU/Memory attribution (Level 2).
  3. Individual terminal sessions (monospace ID, PID, process count, per-session CPU/Memory, and Kill action for local sessions) (Level 3).
- **Left out on purpose**: Global detached `NAME | CPU | MEMORY` bar above all machines (moved session column headers inside each machine's sessions table and turned sort controls into an explicit inspector toolbar control); nested bordered metric boxes inside machine cards (replaced with a hairline-divided 4-column telemetry strip); `backdrop-blur` on the modal scrim; always-green progress bars on high-utilization meters.
- **Required content**: Machine count, Refresh now, Close, machine list with local/paired/SSH status, per-machine collapse/expand, platform/cores/uptime metadata, CPU & Mem sparklines, CPU/Memory/Swap/Disk meters, unavailable-metrics note, per-host process count, worktree groups with collapse/expand and Name/CPU/Memory sorting, session rows with ID/PID/procs/CPU/Memory, local session Kill confirmation `alertdialog`.
- **Layout**: `Layout: SystemResourcesDialog - separate 19-machine fleet navigation from nested worktree/session telemetry -> fixed-sidenav-shell (https://raw.githubusercontent.com/changeroa/StyleGallery/main/patterns/viewport-shell/fixed-sidenav-shell.md) + scroll-body-shell (https://raw.githubusercontent.com/changeroa/StyleGallery/main/patterns/viewport-shell/scroll-body-shell.md); scroll owner: [data-testid="resource-machine-rail"] and [data-testid="resource-inspector-body"]; anti-patterns: never let the modal root scroll as one flat stream mixing machine headers and session rows, and never omit min-h-0 on either grid/flex scroll pane.`

### 3-Tier Visual Hierarchy Contract
1. **Level 1 — Machine (`[data-testid="resource-machine"]`)**:
   - Elevated card (`rounded-xl border border-border bg-panel shadow-elevation-1 overflow-hidden`) on the `bg-background` inspector canvas with `space-y-4` (`16px`) vertical separation between machines.
   - Header band (`bg-muted/35 border-b border-border px-4 py-3`): disclosure chevron, `Laptop`/`Server` hardware icon inside a `size-7 rounded-md bg-background` well, `text-sm font-semibold` (14px) title, neutral origin tag (`Local`/`Paired`/`SSH`), status text when degraded, `text-[11px]` platform/cores/uptime subtitle, and right-aligned CPU/Mem sparklines with live `%` readout.
   - Attached 4-column hairline-divided telemetry strip (`divide-x divide-border/60 border-b border-border bg-background/40`) with threshold-aware bars (`<70%` `bg-status-success`, `70-89%` `bg-status-warning`, `>=90%` `bg-destructive`) animated via compositor-only `scaleX`.
2. **Level 2 — Worktree Group (`[data-testid="resource-worktree-group"]`)**:
   - Lives inside the recessed `bg-background/60` sessions section below the telemetry strip, headed by a local `Sessions (N)` + `CPU` / `MEMORY` column header bar.
   - `FolderGit2` icon + disclosure chevron + `text-xs font-medium` (12px) worktree label + `· N` session count + summed tabular CPU and Memory aligned under the local column headers.
3. **Level 3 — Session Row (`[data-testid="resource-session-row"]`)**:
   - Nested inside a 1px vertical tree guide rail (`ml-[22px] border-l border-border/75 pl-2.5`), matching §4's tree guide grammar.
   - Leading `Terminal` icon, `font-mono text-[11px]` session identifier, muted `text-[10.5px] tabular-nums` PID and process count, right-aligned tabular CPU and Memory, and a `size-6` (`24x24px`, WCAG 2.5.8) hover/focus-visible Kill control for local sessions.

### Gap Ledger
| ID | Screen / state | Gap | Principle or rule broken | Evidence | Fix | Proof | Status |
|---|---|---|---|---|---|---|---|
| G1 | System resources / 19 machines | Machine headers, `Sessions (N)`, and worktree rows shared the same left edge, 11–12px size, and hairline borders | Hierarchy & 2:1 group separation (`craft-floor`) | User screenshot `/tmp/ferryx-user-img1.png` | Two-pane `fixed-sidenav-shell` rail + distinct `bg-panel` Machine Cards + recessed Sessions table + `border-l` guide rail | `dark-fleet-1440.png` visual audit + `14px/12px/11px` type step & `rgb(38,42,50)` card elevation verified | closed |
| G2 | System resources / header | Global `NAME \| CPU \| MEMORY` bar sat detached above all 19 machines | Proximity & table structure (`layout-skill`) | User screenshot `/tmp/ferryx-user-img1.png` | Explicit sort controls in inspector toolbar + local `CPU` / `MEMORY` column headers inside each machine's sessions table | `cpuRights: [1078,1078,1078]`, `memRights: [1166,1166,1166]` (1440px) & `[236,236,236]` / `[308,308,308]` (390px) + 19/19 tests | closed |
| G3 | System resources / 19 machines | All 19 machines stacked in one `max-w-2xl` scroller with no fleet index or search | Fleet scannability (Beszel/Datadog/OrbStack) | User screenshot `/tmp/ferryx-user-img1.png` | `max-w-5xl` shell with left machine rail (`All machines` + filter + per-machine CPU/Mem summary & focus) + `<select>` on `< md` | Rail focus, filter & Escape tests pass; 390/320px `overflowX: false` | closed |
| G4 | System resources / meters | Meter bars always rendered green (`bg-status-success`) and animated `width` | Status feedback & compositor-only motion | `SystemResourcesDialog.tsx` L58 | Threshold colors (`success`/`warning`/`destructive`) + GPU `scaleX` transform | Unit test + `dark-fleet-1440.png` amber/green bars verified | closed |
| G5 | System resources / session rows | Session UUIDs ran inline with PID/procs in one sans span without tree guide rail | Typography & scannability (`ui/DESIGN.md` §1/§4) | User screenshot `/tmp/ferryx-user-img1.png` | `border-l` tree guide rail, `Terminal` icon, `font-mono` ID separated from tabular `pid · procs` (stacks on `< sm`) | `sessionOverlap: false` at 1440/390/320px | closed |
| G6 | System resources / controls | Kill button was `size-5` (20px < 24px WCAG 2.5.8); disclosure/sort buttons lacked `focus-visible` ring; header lacked close button; scrim used `backdrop-blur-sm` | WCAG 2.5.8, 2.4.7, §6 surface rules | `SystemResourcesDialog.tsx` L214, L439 | `size-6` Kill button, `focus-visible:ring-1 focus-visible:ring-ring` on all controls, header `X` close button, plain scrim | `smallTargets: []`, `sortStable: true`, `check-accent-stripes` & `check-draft-guard` exit 0 | closed |

## 16. Remote Desktop Surface

Applies to `ui/src/components/remoteDesktop/RemoteDesktopActivitySidebar.tsx`, `ui/src/components/remoteDesktop/GlobalRemoteDesktopCanvas.tsx`, `ui/src/components/RemoteDesktopPane.tsx`, `ui/src/components/RemoteDesktopToolbar.tsx`, `ui/src/components/RemoteDesktopStatsOverlay.tsx`, and `ui/src/components/settings/remote/RemoteDesktopHostSection.tsx` (`ui/remote-desktop-qa.html`).

### Brief
- **Primary action**: Connect to a paired or SSH computer from the Computers library (or switch to an active session) and control its live desktop with low-friction floating session tools.
- **Information priorities**:
  1. Available computers ready to connect (status dot, human transport label, latency, single primary `Connect` button) and active live sessions in the top tab strip and sidebar.
  2. Offline computers (with `Wake` action) and `Direct connect` pairing entry.
  3. `This Computer (Host)` sharing controls (screen sharing toggles, one-time Pairing PIN, pending guest approvals, active viewers, trusted devices).
- **Left out on purpose**: Double headings (`This Computer (Host)` wrapping `Remote desktop host`), nested bordered cards inside cards, heavy bordered cards with `border-t` footers inside the narrow left sidebar, raw transport enum tokens (`sshTunnel`, `tailscale`, `relay`), redundant `"Remote desktop granted"` prose on every ready card, and unstyled native `<select>`/`<input type="checkbox">` controls in the session details drawer.
- **Required content**: `Computers` tab + open session tabs with close buttons, search box, `Available only` filter toggle, `Direct connect` dialog (host/relay address, 6-digit PIN, optional display name), Available & Offline computer regions, empty state with pairing guidance, per-host status/grant/latency/last-seen/error/disabled-reason/Connect/Disconnect/Reconnect/Wake controls, sidebar resize separator & collapsible `This Computer (Host)` footer summary, `RemoteDesktopHostSection` toggles (`Allow remote desktop`, `Allow input`, `Allow clipboard`), Pairing PIN generator, pending guest requests (`Allow`/`Deny`), active sessions, trusted devices (`Revoke`), live session floating control bar (`Details`, `Display`, `Keys` with Unicode/IME text input, `Quality`, `Clipboard` with text + PNG image send/preview/copy, `Files` upload/download + canvas drag-and-drop overlay, `Audio`, `Fullscreen`, `Reconnect`, `Disconnect` with confirmation dialog), touch 1-finger click/drag and 2-finger scroll on canvas, expandable `Session details` (`RemoteDesktopToolbar` playout/scale/audio/stats/lock + cursor/scroll/codec/clipboard/audio output), `RemoteDesktopStatsOverlay`, connecting/first-frame stepper with `Cancel`, and error/ended overlay with `Reconnect`. Gamepad controls remain explicitly excluded until requested.
- **Layout**: `Layout: RemoteDesktopWorkspace - keep the machine drawer and top session tab strip fixed while only the Computers library scrolls and live remote canvases stay full-bleed -> fixed-sidenav-shell (https://raw.githubusercontent.com/changeroa/StyleGallery/main/patterns/viewport-shell/fixed-sidenav-shell.md) + scroll-body-shell (https://raw.githubusercontent.com/changeroa/StyleGallery/main/patterns/viewport-shell/scroll-body-shell.md); scroll owner: [data-testid="remote-desktop-sidebar-scroll"] and [data-testid="remote-desktop-library"]; anti-patterns: never push the primary computer grid below an expanded host-sharing card stack, never expand session details upward so the toolbar moves away from the cursor, and never let the stats HUD overlap the top floating session bar.`

### Surface, Hierarchy & Motion Contract
- **Tab Strip (`GlobalRemoteDesktopCanvas`)**: Chrome surface `bg-card border-b border-border h-titlebar`, matching §2 Tab chrome states. Uniform `h-7` tabs; active tab uses `bg-accent text-foreground`; session tabs display a leading status dot (`bg-status-success` / `bg-status-warning` / `bg-destructive`) outside the tab's text label.
- **Computers Library**: Two-column layout on wide viewports (`xl:grid-cols-[minmax(0,1fr)_340px]`) collapsing to one column below `xl` (Computers first, This Computer Host second). Machine cards use `rounded-xl border border-border bg-panel shadow-elevation-1` (matching §15 Machine Cards) with a `size-8 rounded-lg bg-background/70` icon well, human transport badges (`Tailscale`, `Relay`, `SSH`), tabular latency (`tabular-nums`), and one clear action button.
- **Sidebar (`RemoteDesktopActivitySidebar`)**: Compact Ferryx-native rows (`rounded-lg`, active fill `bg-worktree-sidebar-accent`, subtle `hover:bg-surface-hover/80`, no heavy card border box or `border-t` button footer) grouped cleanly under an aligned `h-titlebar` header.
- **Host Sharing (`RemoteDesktopHostSection`)**: Single cohesive container (`rounded-xl border border-border bg-panel divide-y divide-border/50`) when standalone, or borderless `divide-y divide-border/50` when embedded inside the Computers Host card (`embedded` prop). Live hosting state shown via status container pill (`bg-status-success-container text-status-success-on` / neutral muted pill).
- **Floating Session Dock (`RemoteDesktopPane`)**: Uses `bg-popover/95 border border-border shadow-elevation-4` (`floatingSurface` tone; translucent blur justified over arbitrary live video per E5). Main control bar stays anchored at the top of the dock; `Session details` expands **below** it so controls never shift under the pointer. All dropdown menus (`Display`, `Keys`, `Quality`, `Clipboard`) share `floatingSurface` geometry (`rounded-lg border border-border bg-popover shadow-elevation-4`). Native `<select>` controls inside `Session details` use `appearance-none` with custom chevron and Ferryx input tokens (`h-7 rounded-md border border-input bg-background`).
- **Connection Overlay & Stats HUD**: Connecting/error/ended states render a centered `max-w-sm rounded-2xl border border-border bg-panel/95 p-6 shadow-elevation-3` status card over `bg-background/95` with a connected 2-step stepper (`Connect` → `First frame`). `RemoteDesktopStatsOverlay` anchors at `bottom-3 right-3` clear of the top floating dock, using translucent `bg-background/85 backdrop-blur-sm` over live video.
- **Motion**: `transition-colors` on controls, `transition-transform` on disclosure chevrons (`motion-reduce:transition-none`), `animate-enter motion-reduce:animate-none` on revealed popovers/details, and `motion-reduce:animate-none` on loading spinner.

### Gap Ledger
| ID | Screen / state | Gap | Principle or rule broken | Evidence | Fix | Proof | Status |
|---|---|---|---|---|---|---|---|
| G1 | Computers library / desktop | `This Computer (Host)` stacked above Computers list with double heading and nested bordered cards | Hierarchy (B4), Nested cards (F9) | `before/library-1440-dark-before.png` | Two-column layout (`xl:grid-cols-[minmax(0,1fr)_340px]`), Computers first, single non-nested `bg-panel` Host panel (`embedded` prop) | `after/library-1440-{dark,light}-after.png`, `after/library-390-{dark,light}-after.png`, `detect` 0 errors | closed |
| G2 | RD sidebar / desktop | Sidebar duplicated heavy library cards with `border-t` button footers and empty titlebar bloat | Sibling sidebar unity (§4/§14), Density | `before/library-1440-dark-before.png` | Compact Ferryx-native sidebar rows + aligned `h-titlebar` header + live status dot (`rd-host-sharing-indicator`) on Host footer | `after/library-1440-{dark,light}-after.png`, `hasHostIndicator: true` | closed |
| G3 | Machine cards / library | Cards used sunken `bg-card`, raw transport enums (`sshTunnel`), verbose grant text, robotic `"Not observed on this client"` | Elevation (§1 `--panel`), Copy (C2) | `RemoteDesktopActivitySidebar.tsx` L290-335 | `bg-panel shadow-elevation-1` cards, `size-8` icon well, human transport labels (`Tailscale`/`Relay`/`SSH`), concise status & last-seen copy | `after/library-1440-{dark,light}-after.png`, `RemoteDesktopActivityMode.test.tsx` 14/14 | closed |
| G4 | RD tab bar / session | Tab strip used `bg-background` instead of `bg-card`, mismatched tab heights/borders, lacked status dots & arrow-key roving | Tab chrome states (§2), WCAG 2.1.1 | `before/session-1440-dark-before.png` | Unified `bg-card` tab strip, uniform `h-7` tabs, status dots on session tabs, Left/Right/Home/End arrow-key roving | `after/session-1440-{dark,light}-after.png`, `ArrowRight` probe PASS | closed |
| G5 | Session viewer / floating bar + details | Floating bar used `bg-card` chrome token; `Details` expanded upward pushing the bar down; unstyled native `<select>`/`<checkbox>`; nested toolbar box | Floating surface (§14), Spatial continuity (G2), Craft | `before/session-details-1440-dark-before.png` | `bg-popover/95` floating dock, `Details` expands below anchored bar, flattened inner toolbar with hairline divider, styled controls in structured grid, sleek collapsed pill | `after/session-details-1440-dark-after.png`, Y-anchor `49 -> 49` (`toolbarAnchorStable: true`, `detailsBelowToolbar: true`) | closed |
| G6 | Session overlay & stats HUD | Loose overlay elements competed with disabled top bar; stats HUD at `top-2 right-2` collided with top bar | Hierarchy (B1/B4), Non-overlap (A9) | `before/session-1440-dark-before.png`, `RemoteDesktopStatsOverlay.tsx` | Centered `bg-panel/95` status card with connected 2-step stepper; stats HUD moved to `bottom-3 right-3` | `after/session-1440-dark-after.png`, `after/error-1440-dark-after.png`, `RemoteDesktopStatsOverlay.test.tsx` 8/8 | closed |
| G7 | Host sharing section | 4 stacked bordered boxes created heavy visual noise in Computers and Settings | Hairline discipline (S6/S7), Nested cards (F9) | `RemoteDesktopHostSection.tsx` | Cohesive `divide-y divide-border/50` layout with status pill, monospace PIN + copy action, clean device rows | `after/library-1440-{dark,light}-after.png`, `RemoteDesktopHostSection.test.tsx` 3/3 | closed |
| G8 | Global browser surfaces & QA harness | Missing `::selection`/`caret-color` palette rules; `remoteDesktopQaMain.tsx` omitted `settings-runtime.css` breaking light mode QA | Craft floor (F8), Theme pair (E1) | `before/library-1440-light-before.png` | Add palette `::selection`/`caret-color` in `index.css`; import `settings-runtime.css` & add `session`/`connecting`/`error` QA states | `after/library-1440-light-after.png` (`rgb(246,247,249)`), 6-state `detect` 0 errors | closed |


## 17. Vault approvals and Passwords & secrets

Grounding source: the shipped operational chrome and settings surfaces in this file. No new Layer A/B brand direction; the task specifies an extension inside the existing Ferryx shell. The design lanes that would normally run for greenfield work are not dispatched in this child session; that skip is recorded here rather than hidden. Concrete reference: the existing `BrowserAgentApprovalCard` (fixed app-chrome approval card) and `BrowserPasswordsGroup` (settings management group) are the pixel and structural contract for the new surfaces.

### Brief
- **Primary action**: Resolve the single pending vault request; in settings, add a secret or save the current policy in the active panel. A request's Approve action is the only primary action on the card; Reject is an outline peer.
- **Information priorities** (approval card): 1. principal + item title, 2. purpose and its pinned execution/HTTP details, 3. interpreter warning (when present) and the TTL choice. In settings: 1. saved credentials/secrets, 2. policy and audit integrity, 3. devices and agent MCP registration.
- **Left out on purpose**: no decorative badge over each section, no repeated subtitle under every heading, no generic stat tile, no fabricated verification proof, no value-returning reveal in the approval flow, no persisted secret draft.
- **Required content**: principal, item title, purpose, exec canonical path/short sha256/argv, interpreter warning with explicit confirmation, HTTP allowed hosts and injected header name, TTL selector (5m/15m/1h/4h/24h), Approve and Reject; settings: secrets list with kind/title/username/origin/tags and masked add form, policy TOML with integrity warning, audit entries with Verify chain, devices with SAS confirmation and rotate list, per-agent MCP switches with unsupported agents listed.
- **Layout**: `Layout: Vault approval card and Passwords & secrets - resolve a broker request above app chrome and manage related vault objects inside one settings group -> fixed overlay card (existing BrowserAgentApprovalCard contract) + scroll-body-shell with SegmentedControl tabs (https://raw.githubusercontent.com/changeroa/StyleGallery/main/patterns/viewport-shell/scroll-body-shell.md); scroll owner: the SettingsDialog's existing body, plus each vault section's natural flow; anti-patterns: never nest a scrolling panel inside the settings body, never hide the card behind a native browser pane, never make one tab's long secret list push another tab's controls off screen.`

### Primitives and states
- `ui/src/components/VaultApprovalCard.tsx`: fixed `role="alertdialog"` card matching `BrowserAgentApprovalCard` (`bg-popover`, `border-border`, `shadow-lg`, `rounded-lg`, compact `text-[11px]`/`text-[13px]` scale). `data-testid="vault-approval"`. It uses the same `useNativeTerminalVisibility()` occlusion contract as the browser approval card. `role="status"`/`role="alert"` for busy/error, `aria-live="polite"`.
- `ui/src/components/settings/vault/`: section components rendered as `SettingsGroup` children with existing `Input`, `Button`, `Switch`, `SegmentedControl`, and `Badge` primitives. Destructive confirmation is inline; an interpreter warning is a `bg-status-warning-container text-status-warning-on` banner carrying a glyph, not a coloured edge stripe.
- Secrets add form: masked `type="password"` input with `autoComplete="off"`. The draft value is cleared in `finally` after the add promise settles and on unmount. Reveal is a separate presence-gated owner operation whose result is never persisted into React state or storage.
- Device SAS: six digits displayed as `XXX-XXX`; the join Approve button stays disabled until `Codes match on both screens` is checked. Device Remove reports the broker's `rotatedItems` as visible text.
- MCP switches: `claude`, `codex`, `opencode`, `mhc` are the supported set; every other known agent type is listed as unsupported with no switch.
- Motion: CSS `transition-colors` only; no new animation keyframes. Reduced-motion inherits the existing global rule. No new raw colour, radius, spacing, or font-size tokens are introduced.

### Gap ledger
| ID | Screen / state | Gap | Principle or rule broken | Evidence | Fix | Proof | Status |
|---|---|---|---|---|---|---|---|
| G1 | Vault approval / interpreter | Approve could be clicked without an explicit interpreter acknowledgement; warning was not high-contrast | IS-3, error prevention, contrast | Spec todo 18 | Warning banner + required checkbox before Approve | `VaultApprovalCard.test.tsx` blocks unresolved approve, visual QA banner | open |
| G2 | Secrets add form | Secret value can linger in React state/DOM after IPC settles or on unmount | Never keep secret values after submit | Spec todo 18 | Clear draft in `finally` and on unmount | Test asserts empty input after resolve/reject and after unmount | open |
| G3 | Devices / SAS | Enrollment could be approved without verifying both screens | IS-9 | Spec todo 18 | Required matching-code checkbox gates Approve | Test asserts disabled until checked | open |
| G4 | Backend errors | Regex/prose matching would misclassify structured IPC errors | Structured error contract | Spec todo 18 | `extractVaultError` reads `{code,message,details}` only | Test with `PRESENCE_DENIED` object | open |

## 18. Machine Approval Surface

Applies to `ui/src/remote/ApprovePage.tsx`, `ui/src/remote/approveStage.css`, `ui/src/components/settings/remote/MachineApprovalCard.tsx`, and the server-rendered emailed approval response in `src-tauri/src/account/service.rs` (`approval_document`, `approval_success_page`, `approval_error_page`).

### Reference Extraction & Routing
- **Concrete live reference**: `https://xenobox.dev/login?code=CNMW-XLHZ&done=1` (and active code state `https://xenobox.dev/login?code=CNMW-XLHZ`), inspected via Aside browser `getComputedStyle` + DOM + hover/focus + desktop/mobile sweep.
- **Extracted design grammar** (applied to Ferryx's own brand mark, tokens, and security contract; zero copied logos or brand copy):
  - Cardless full-viewport centered stage (`min-h-dvh`, `display: grid; place-items: center`, `max-w-[360px]` centered column, `gap: 28px` desktop / `24px` mobile, generous safe-area top/bottom padding `88px / 72px` desktop, `76px / 56px` mobile).
  - Atmospheric dot-matrix canvas (26px pitch, subtle dots) with a soft radial vignette (`radial-gradient(closest-side at 50% 44%, transparent 42%, canvas-88%)`) fading the outer edges into the background, and a calm concentric ripple wave pulsing outward from the focal mark (implemented with a 5-node SVG `<pattern>` + GPU-composited `<mask>` transform/opacity ring — avoiding thousands of circle DOM nodes).
  - Focal brand mark centered above the title (Ferryx's real dimensional brushed-metal `/icon-192.png` on the SPA, and a matching self-contained faceted geometric Ferryx crown SVG medallion on the server-rendered HTML page), removing the uppercase `■ FERRYX` kicker and flat icon tiles.
  - Centered title (`22px` desktop / `21px` mobile, `font-semibold`, `tracking-[-0.025em]`, `leading-[1.35]`), calm secondary subtitle (`14px`, `leading-[1.65]`), prominent centered monospace code pill (`22px`, `font-semibold`, `tracking-[0.14em]`, `rounded-[11px]`, hairline border), and `h-11` (`44px`) `rounded-[11px]` action buttons.
  - Serene completion state (`approved` / `denied`): replaces the review details instead of stacking a second box beneath the approval card (one fact, one place).
- **StyleGallery**: Adopted `cover` (`https://raw.githubusercontent.com/changeroa/StyleGallery/main/patterns/viewport-shell/cover.md`).
- **Ambience retrofit**: Consulted `DotField` / `ShapeGrid` (`https://reactbits.dev/r/ShapeGrid-TS-TW.json`) pause and reduced-motion rules: concentric ripple runs at `6.8s` idle / `1.6s` busy (avoiding `0.2 Hz` peripheral discomfort), renders static under `prefers-reduced-motion: reduce`, pauses under `:root[data-page-hidden]`, uses `aria-hidden="true"` and `pointer-events: none`, and animates only GPU-composited `transform` and `opacity`.

### Brief
- **Primary action**: Review the requesting computer's code and details and make a deliberate `Deny` (focused default) or `Approve` decision; when entering without a code, submit the 8-character approval code via `Find computer`.
- **Information priorities**:
  1. Focal Ferryx brand mark + state heading (`Approve a computer` / `Computer approved` / `Request denied`) and the matching verification code (`XXXX-XXXX`).
  2. Requesting computer identity and verification metadata (`displayName`, `OS`, `App version`, `IP address`, live `tabular-nums` `Expires` countdown) and the single verification instruction.
  3. Primary decision controls (`Deny` focused by default, `Approve` deliberate peer), followed by quiet secondary exits (`Enter a different code` / `Approve another computer`, `Not your account? Sign out`).
- **Left out on purpose**: Uppercase `■ FERRYX` kicker above the heading; outer card box wrapping the whole page; nested bordered `<dl>` card inside `MachineApprovalCard`; icon-in-tinted-tile header and server-HTML badge square; translucent `bg-status-warning/10` warning slab; colored `border-destructive` error borders; duplicated completion card stacked underneath `MachineApprovalCard`; any link funneling the browser into the remote web app (`/`).
- **Required content**: Approval code input and `Find computer` action; loading status and structured code-mapped error alerts; normalized code display when reviewing; computer name, OS, app version, IP address, live expiry countdown (`data-testid="approval-*"`, `data-expired`, `data-remaining-seconds`); verification warning copy; `Deny` (default focus) and `Approve` buttons; completion confirmation (`data-testid="approve-page-done"`, `"You are not signed in here"` / `"was not added to your account"`); `"Enter a different code"` / `"Approve another computer"`; `"Not your account? Sign out"` (`data-testid="approve-page-sign-out"`); server-rendered success (`"Computer approved"`) and error (`"This link is incomplete"` / `"This link has expired"`) pages with zero `href="/"` links.
- **Layout**: `Layout: ApprovePage and server approval document - center a focused single-column machine approval flow on an atmospheric viewport canvas with safe-area breathing room and zero card clutter -> cover (https://raw.githubusercontent.com/changeroa/StyleGallery/main/patterns/viewport-shell/cover.md); scroll owner: document root (body/html, no internal scroll container); anti-patterns: never clamp the viewport to height:100% without overflow growth, never nest bordered cards inside cards, and never duplicate the decided status in two stacked panels.`

### Tokens & Variants
- Uses existing §1 / `.remote-app-root` semantic RGB tokens (`--background-rgb`, `--foreground-rgb`, `--card-rgb`, `--muted-foreground-rgb`, `--border-rgb`, `--input-rgb`, `--primary-rgb`, `--primary-foreground-rgb`, `--destructive-rgb`, `--status-success-rgb`, `--status-warning-rgb`, `--ring-rgb`) in `ui/src/remote/approveStage.css`, adapting cleanly to both dark (`#0a0a0a`) and light (`#ffffff`) themes.
- `MachineApprovalCard` exposes `variant?: "embedded" | "stage"` (default `"embedded"` for `AddMachineModal` and `RemoteSection` compact desktop rows; `"stage"` for `ApprovePage` centered 360px column with `>= 12px` labels, `14px` values, and full-width `h-11` state-stable controls).
- Focus rings on stage controls use a 2px outline (`outline-offset: 3px`) visible in both dark and light themes; `::selection` and `caret-color` inherit §1 palette rules; countdown uses `tabular-nums`.

### Gap Ledger
| ID | Screen / state | Gap | Principle or rule broken | Evidence | Fix | Proof | Status |
|---|---|---|---|---|---|---|---|
| G1 | `/approve` (all states) | Flat `#0a0a0a` void with left-aligned uppercase `■ FERRYX` kicker and zero brand focal anchor | Reference grammar (`xenobox.dev/login`), Draft guard (no kicker), Focal object doctrine | `before/entryDesk.png`, `before/reviewDesk.png` | Cardless `cover` stage (`approveStage.css`), 26px SVG dot-matrix + vignette + concentric wave, centered Ferryx `/icon-192.png` focal mark | `after-v2/entryDesk{Dark,Light}.png`, `after-v2/reviewDeskDark.png`, `after/reviewDeskLight.png`, `after/reviewMobDark.png` | closed |
| G2 | `/approve` (review) | Did not display the matched verification code (`XXXX-XXXX`); `MachineApprovalCard` nested a bordered `<dl>` inside a bordered card, used a tinted icon tile, `bg-status-warning/10`, `text-[11.5px]`, `border-destructive/40`, and raw rgba shadow | Craft floor (F9 nested cards), `DESIGN.md` §6/§10/§14, reference `.box-code` | `before/reviewDesk.png` | Centered monospace code pill above `MachineApprovalCard variant="stage"`, flattened hairline metadata strip (`>= 12px`/`14px`, `tabular-nums`), borderless alert, state-stable `h-11` equal-width actions | `after-v2/reviewDeskDark.png`, `after/reviewDeskLight.png`, `after/embeddedCardDark.png`, `stateStable: true`, `smallTargets: 0`, `reflowAndSpacing.overflowX: false`, lints exit 0 | closed |
| G3 | `/approve` (done) | Stacked full `MachineApprovalCard` (with warning + status) above a second bordered `approve-page-done` card repeating the same message | One fact, one place (`SKILL.md`), reference `?done=1` serenity | `before/doneDesk.png` | Dedicated centered completion view replacing `MachineApprovalCard`, showing focal mark with state halo, heading, computer summary, single instruction copy, and quiet secondary actions | `after-v2/doneDeskDark.png`, `after/doneDeskLight.png`, `after/doneMobDark.png`, `ApprovePage.test.tsx` | closed |
| G4 | Server `/api/account/v1/device/approve` | Card hugged top of viewport (`min-height: 100%` without `100dvh`), flat void, boxed card, uppercase kicker, tinted icon tile | Viewport centering (`cover`), reference `?done=1` consistency | `before/serverDesk.png` | Unified cardless `min-height: 100dvh` atmospheric dot-matrix stage with self-contained inline faceted Ferryx crown medallion, centered typography, light+dark `prefers-color-scheme`, zero `href="/"` | `after-v2/server{Success,Error}Dark.png`, `after/serverSuccessLight.png`, `h1Y: 442/900`, `overflowX: false` | closed |
