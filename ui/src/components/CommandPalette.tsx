import {
  AppWindow,
  ArrowLeft,
  Check,
  GitBranch,
  Globe,
  Keyboard,
  Mail,
  Monitor,
  Palette,
  Search,
  Sparkles,
  TerminalSquare,
  X,
  type LucideIcon,
} from "lucide-react";
import {
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent as ReactKeyboardEvent,
  type ReactNode,
} from "react";

import { useAdvancedFeatures } from "../lib/advancedFeatures";
import { cycleAppearanceTheme, openAppearanceSurface } from "../lib/appearanceCommands";
import { focusAppWebview } from "../lib/browserTauri";
import {
  clearThemeDraftPreview,
  setThemeDraftPreview,
  usePublishedEnvironmentThemes,
  type AppearanceTheme,
  type useAppearanceSettings,
} from "../lib/appearanceSettings";
import { filterFuzzy, fuzzyScore, type FuzzyRange } from "../lib/fuzzy";
import {
  buildPaletteCommandsFromRegistry,
  isMacShortcutPlatform,
  resolvedShortcuts,
  shortcutLabel,
  type ShortcutCommandContext,
  type ShortcutHandlers,
} from "../lib/shortcuts";
import { useShortcutOverrides, useShortcutPreset } from "../lib/shortcutOverrides";
import { staticTabLabel } from "../lib/tabTitle";
import { CURATED_THEMES, themeDefinitionToDocument } from "../lib/themePalettes";
import { isTerminalTab, type WorkspaceTab, type Worktree } from "../lib/types";

export type CommandPaletteProps = {
  open: boolean;
  worktrees: Worktree[];
  tabs: WorkspaceTab[];
  onSelectWorktree: (worktree: Worktree) => void;
  onSelectTab: (tabId: string) => void;
  onNewWindow?: () => void;
  /** Splits the focused terminal pane and puts a fresh browser surface in the new pane. */
  onSplitWithBrowser?: () => void;
  /** Splits the focused terminal pane and puts a remote desktop surface in the new pane. */
  onSplitWithRemoteDesktop?: () => void;
  /** Splits the focused terminal pane and puts the mail client in the new pane. */
  onSplitWithMail?: () => void;
  /** Opens (or focuses) the mail client tab. */
  onOpenMail?: () => void;
  appearance?: Pick<ReturnType<typeof useAppearanceSettings>, "settings" | "updateSettings"> & { onOpen: () => void };
  initialMode?: "default" | "themes";
  /** Handlers for the shortcut registry; when set, every registry action is listed as a command. */
  shortcutHandlers?: ShortcutHandlers;
  /** Enablement context for registry commands; a disabled command is shown but never runs. */
  shortcutContext?: ShortcutCommandContext;
  /** Moves the chosen tab into a split beside the focused pane (Alt+Enter or the row's Split button). */
  onOpenTabInSplit?: (tabId: string) => void;
  /** Returns false when that split would be refused, e.g. `planPaletteOpenInSplit` reports it redundant. */
  canOpenTabInSplit?: (tabId: string) => boolean;
  onClose: () => void;
};

type PaletteCommand = {
  id: string;
  title: string;
  run: () => void;
  icon: LucideIcon;
  keepOpen?: boolean;
  enabled?: boolean;
  shortcut?: string;
};

type PaletteRow = { enabled: boolean; activate: () => void; split?: () => void; preview?: () => void };

const SELF_COMMAND_IDS = new Set(["commandPalette.open"]);

const focusableSelector = 'button:not([disabled]), input:not([disabled]):not([type="hidden"]), select:not([disabled]), textarea:not([disabled]), a[href], [tabindex]:not([tabindex="-1"])';

const BUILT_IN_THEME_ENTRIES: ReadonlyArray<{ id: AppearanceTheme; label: string }> = [
  { id: "charcoal", label: "Charcoal (Default)" },
  { id: "dark", label: "Dark" },
  { id: "light", label: "Light" },
  { id: "system", label: "System (Follow OS)" },
];

export function CommandPalette({
  open,
  worktrees,
  tabs,
  onSelectWorktree,
  onSelectTab,
  onNewWindow,
  onSplitWithBrowser,
  onSplitWithRemoteDesktop,
  onSplitWithMail,
  onOpenMail,
  appearance,
  initialMode = "default",
  shortcutHandlers,
  shortcutContext,
  onOpenTabInSplit,
  canOpenTabInSplit,
  onClose,
}: CommandPaletteProps) {
  const [query, setQuery] = useState("");
  const [mode, setMode] = useState<"default" | "themes">(initialMode);
  const [activeIndex, setActiveIndex] = useState(0);
  const listId = useId();
  const inputRef = useRef<HTMLInputElement>(null);
  const dialogRef = useRef<HTMLDivElement>(null);
  const openerRef = useRef<HTMLElement | null>(null);
  const publishedThemes = usePublishedEnvironmentThemes();
  const advancedFeatures = useAdvancedFeatures();
  const isMac = isMacShortcutPlatform();
  const { overrides: shortcutOverrides } = useShortcutOverrides();
  const { preset: shortcutPreset } = useShortcutPreset(isMac);
  const normalizedQuery = query.trim().toLowerCase();
  const resolved = useMemo(
    () => resolvedShortcuts(shortcutOverrides, shortcutPreset, isMac),
    [isMac, shortcutOverrides, shortcutPreset],
  );

  useEffect(() => {
    if (open) setMode(initialMode);
    else {
      setMode("default");
      clearThemeDraftPreview();
    }
  }, [initialMode, open]);

  const filteredWorktrees = useMemo(
    () => filterFuzzy(worktrees, normalizedQuery, worktreeName, (worktree) => [branchName(worktree), worktree.path]),
    [normalizedQuery, worktrees],
  );

  const filteredCommands = useMemo(() => {
    const commands: PaletteCommand[] = [];
    if (onNewWindow) commands.push({ id: "window.new", title: "New Window", run: onNewWindow, icon: AppWindow });
    if (onOpenMail) commands.push({ id: "mail.open", title: "Open Mail", run: onOpenMail, icon: Mail });
    if (advancedFeatures && onSplitWithBrowser) {
      commands.push({ id: "pane.splitWithBrowser", title: "Split right with browser", run: onSplitWithBrowser, icon: Globe });
    }
    if (onSplitWithRemoteDesktop) {
      commands.push({
        id: "pane.splitWithRemoteDesktop",
        title: "Split right with remote desktop",
        run: onSplitWithRemoteDesktop,
        icon: Monitor,
      });
    }
    if (onSplitWithMail) {
      commands.push({ id: "pane.splitWithMail", title: "Split right with mail", run: onSplitWithMail, icon: Mail });
    }
    if (appearance) {
      commands.push(
        { id: "appearance.cycleTheme", title: "Cycle theme", run: () => cycleAppearanceTheme(appearance.settings, appearance.updateSettings), icon: Palette },
        { id: "appearance.openSettings", title: "Change appearance…", run: () => openAppearanceSurface(appearance.onOpen), icon: Palette },
        ...appearance.settings.customThemes.map((theme) => ({
          id: `appearance.theme.${theme.id}`,
          title: `Theme: ${theme.name}`,
          run: () => {
            clearThemeDraftPreview();
            appearance.updateSettings({ activeCustomThemeId: theme.id, themeHalves: undefined });
          },
          icon: Palette,
        })),
      );
      commands.push({
          id: "theme-picker.open",
          title: "Browse & preview all themes…",
          run: () => {
            setMode("themes");
            setQuery("");
          },
          icon: Sparkles,
          keepOpen: true,
      });
    }
    if (shortcutHandlers) {
      const listed = new Set(commands.map((command) => command.id));
      for (const command of buildPaletteCommandsFromRegistry(resolved, { ...shortcutContext, isMac }, shortcutHandlers)) {
        if (listed.has(command.id) || SELF_COMMAND_IDS.has(command.id)) continue;
        if (!appearance && command.id.startsWith("appearance.")) continue;
        commands.push({
          id: command.id,
          title: command.title,
          run: command.execute,
          icon: Keyboard,
          enabled: command.enabled,
          shortcut: command.shortcut,
        });
      }
    }
    return filterFuzzy(commands, normalizedQuery, (command) => command.title);
  }, [
    advancedFeatures,
    appearance,
    isMac,
    normalizedQuery,
    onNewWindow,
    onOpenMail,
    onSplitWithBrowser,
    onSplitWithRemoteDesktop,
    onSplitWithMail,
    resolved,
    shortcutContext,
    shortcutHandlers,
  ]);

  const filteredTabs = useMemo(() => filterFuzzy(tabs, normalizedQuery, staticTabLabel), [normalizedQuery, tabs]);

  const themePickerItems = useMemo(() => {
    if (!appearance) return [];
    const items: Array<{
      key: string;
      label: string;
      subtitle: string;
      active: boolean;
      onPreview: () => void;
      onSelect: () => void;
    }> = [];

    for (const builtin of BUILT_IN_THEME_ENTRIES) {
      items.push({
        key: `builtin:${builtin.id}`,
        label: builtin.label,
        subtitle: "Built-in",
        active: !appearance.settings.activeCustomThemeId && appearance.settings.theme === builtin.id,
        onPreview: () => clearThemeDraftPreview(),
        onSelect: () => {
          clearThemeDraftPreview();
          appearance.updateSettings({ theme: builtin.id, activeCustomThemeId: null, themeHalves: undefined });
        },
      });
    }

    for (const curated of CURATED_THEMES) {
      const doc = themeDefinitionToDocument(curated);
      items.push({
        key: `curated:${curated.id}`,
        label: curated.label,
        subtitle: "Curated T3 Code · Light & Dark",
        active: appearance.settings.activeCustomThemeId === curated.id,
        onPreview: () => setThemeDraftPreview(doc),
        onSelect: () => {
          clearThemeDraftPreview();
          appearance.updateSettings({ activeCustomThemeId: curated.id, themeHalves: undefined });
        },
      });
    }

    for (const { doc, hasBackground } of publishedThemes) {
      items.push({
        key: `env:${doc.id}`,
        label: doc.name,
        subtitle: `Environment · ${doc.appearance}${hasBackground ? " · Wallpaper" : ""}`,
        active: appearance.settings.activeCustomThemeId === doc.id,
        onPreview: () => setThemeDraftPreview(doc),
        onSelect: () => {
          clearThemeDraftPreview();
          appearance.updateSettings({ activeCustomThemeId: doc.id, themeHalves: undefined });
        },
      });
    }

    for (const custom of appearance.settings.customThemes) {
      items.push({
        key: `custom:${custom.id}`,
        label: custom.name,
        subtitle: `Custom · ${custom.appearance}`,
        active: appearance.settings.activeCustomThemeId === custom.id,
        onPreview: () => setThemeDraftPreview(custom),
        onSelect: () => {
          clearThemeDraftPreview();
          appearance.updateSettings({ activeCustomThemeId: custom.id, themeHalves: undefined });
        },
      });
    }

    return filterFuzzy(items, normalizedQuery, (item) => item.label, (item) => [item.subtitle]);
  }, [appearance, normalizedQuery, publishedThemes]);

  const canSplitTab = (tabId: string) => Boolean(onOpenTabInSplit) && canOpenTabInSplit?.(tabId) !== false;
  const splitTab = (tabId: string) => {
    if (!onOpenTabInSplit || !canSplitTab(tabId)) return;
    onOpenTabInSplit(tabId);
    onClose();
  };

  const rows: PaletteRow[] =
    mode === "themes"
      ? themePickerItems.map(({ item }) => ({
          enabled: true,
          preview: item.onPreview,
          activate: () => {
            item.onSelect();
            onClose();
          },
        }))
      : [
          ...filteredCommands.map(({ item: command }) => ({
            enabled: command.enabled !== false,
            activate: () => {
              if (command.enabled === false) return;
              command.run();
              if (!command.keepOpen) onClose();
            },
          })),
          ...filteredWorktrees.map(({ item: worktree }) => ({
            enabled: true,
            activate: () => {
              onSelectWorktree(worktree);
              onClose();
            },
          })),
          ...filteredTabs.map(({ item: tab }) => ({
            enabled: true,
            split: () => splitTab(tab.id),
            activate: () => {
              onSelectTab(tab.id);
              onClose();
            },
          })),
        ];
  const active = rows.length === 0 ? -1 : Math.min(activeIndex, rows.length - 1);
  const rowId = (index: number) => `${listId}-row-${index}`;

  useEffect(() => {
    setActiveIndex(0);
  }, [mode, normalizedQuery]);

  useEffect(() => {
    if (active < 0) return;
    const row = document.getElementById(`${listId}-row-${active}`);
    if (row && typeof row.scrollIntoView === "function") row.scrollIntoView({ block: "nearest" });
  }, [active, listId]);

  const moveActive = (next: number) => {
    if (rows.length === 0) return;
    const index = ((next % rows.length) + rows.length) % rows.length;
    setActiveIndex(index);
    rows[index].preview?.();
  };

  const handleInputKeyDown = (event: ReactKeyboardEvent<HTMLInputElement>) => {
    if (event.nativeEvent.isComposing || rows.length === 0) return;
    switch (event.key) {
      case "ArrowDown":
        event.preventDefault();
        moveActive(active + 1);
        return;
      case "ArrowUp":
        event.preventDefault();
        moveActive(active - 1);
        return;
      case "Home":
        event.preventDefault();
        moveActive(0);
        return;
      case "End":
        event.preventDefault();
        moveActive(rows.length - 1);
        return;
      case "Enter": {
        event.preventDefault();
        const row = rows[active];
        if (!row) return;
        if (event.altKey) row.split?.();
        else if (row.enabled) row.activate();
        return;
      }
    }
  };

  useEffect(() => {
    if (!open) return;
    openerRef.current = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    inputRef.current?.focus();
    // Opened by a chord a page view forwarded (a Chromium engine window or a child webview holds
    // OS keyboard focus), the field gets no key until the app webview takes the keyboard back.
    let closed = false;
    void focusAppWebview()
      .catch(() => undefined)
      .then(() => {
        if (!closed) inputRef.current?.focus();
      });
    return () => {
      closed = true;
      clearThemeDraftPreview();
      const opener = openerRef.current;
      openerRef.current = null;
      if (opener?.isConnected) opener.focus();
    };
  }, [open]);

  useEffect(() => {
    if (!open) {
      setQuery("");
      return;
    }
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      event.preventDefault();
      clearThemeDraftPreview();
      if (mode === "themes" && initialMode === "default") {
        setMode("default");
        setQuery("");
        return;
      }
      onClose();
    };
    window.addEventListener("keydown", handleKeyDown);
    return () => window.removeEventListener("keydown", handleKeyDown);
  }, [initialMode, mode, onClose, open]);

  const handleDialogKeyDown = (event: ReactKeyboardEvent<HTMLDivElement>) => {
    if (event.key !== "Tab") return;
    const dialog = dialogRef.current;
    if (!dialog) return;
    const focusables = Array.from(dialog.querySelectorAll<HTMLElement>(focusableSelector));
    if (focusables.length === 0) return;
    const first = focusables[0];
    const last = focusables[focusables.length - 1];
    const active = document.activeElement;
    if (event.shiftKey && active === first) {
      event.preventDefault();
      last.focus();
    } else if (!event.shiftKey && active === last) {
      event.preventDefault();
      first.focus();
    }
  };

  if (!open) return null;

  const paletteChord = shortcutLabel("commandPalette.open", isMac, shortcutOverrides, shortcutPreset);

  return (
    <div
      className="fixed inset-0 z-50 flex items-start justify-center bg-black/60 px-4 pt-[12vh] backdrop-blur-sm"
      onMouseDown={() => {
        clearThemeDraftPreview();
        onClose();
      }}
    >
      <div
        ref={dialogRef}
        role="dialog"
        aria-label="Command palette"
        aria-modal="true"
        className="w-full max-w-2xl animate-enter overflow-hidden rounded-xl border border-border bg-popover shadow-2xl"
        onMouseDown={(event) => event.stopPropagation()}
        onKeyDown={handleDialogKeyDown}
      >
        <div className="flex items-center gap-2 border-b border-border px-3">
          {mode === "themes" ? (
            <button
              type="button"
              aria-label="Back to commands"
              onClick={() => {
                clearThemeDraftPreview();
                setMode("default");
                setQuery("");
              }}
              className="rounded-md p-1 text-muted-foreground hover:bg-accent hover:text-foreground"
            >
              <ArrowLeft className="size-4" />
            </button>
          ) : (
            <Search className="size-4 shrink-0 text-muted-foreground" />
          )}
          <input
            ref={inputRef}
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            onKeyDown={handleInputKeyDown}
            role="combobox"
            aria-expanded="true"
            aria-autocomplete="list"
            aria-controls={listId}
            aria-activedescendant={active >= 0 ? rowId(active) : undefined}
            aria-label={mode === "themes" ? "Search themes" : "Search commands"}
            placeholder={
              mode === "themes"
                ? "Search themes (hover to live preview)..."
                : appearance
                  ? "Search commands, themes, worktrees, and tabs…"
                  : "Search commands, worktrees, and tabs…"
            }
            className="h-11 min-w-0 flex-1 bg-transparent text-sm text-foreground outline-none placeholder:text-muted-foreground"
          />
          <button
            type="button"
            onClick={() => {
              clearThemeDraftPreview();
              onClose();
            }}
            aria-label="Close command palette"
            className="rounded-md p-1 text-muted-foreground hover:bg-accent hover:text-foreground"
          >
            <X className="size-4" />
          </button>
        </div>

        <div id={listId} className="max-h-[55vh] overflow-y-auto p-2 scrollbar-sleek">
          {mode === "themes" ? (
            <section aria-label="Theme picker" className="mb-2">
              <h2 className="px-2 py-1 text-[10px] font-semibold uppercase tracking-wider text-muted-foreground">
                Themes (hover to preview)
              </h2>
              {themePickerItems.map(({ item, ranges }, index) => (
                <button
                  key={item.key}
                  id={rowId(index)}
                  type="button"
                  data-active={index === active ? "true" : undefined}
                  onMouseEnter={() => {
                    setActiveIndex(index);
                    item.onPreview();
                  }}
                  onFocus={item.onPreview}
                  onClick={() => rows[index].activate()}
                  className={rowClassName(index === active, "text-foreground")}
                >
                  <Palette className="size-4 shrink-0 text-muted-foreground" />
                  <span className="min-w-0 flex-1 truncate"><Highlighted text={item.label} ranges={ranges} /></span>
                  <span className="text-[11px] text-muted-foreground">{item.subtitle}</span>
                  {item.active ? <Check className="size-3.5 text-primary" aria-hidden="true" /> : null}
                </button>
              ))}
              {themePickerItems.length === 0 ? (
                <div className="px-3 py-8 text-center text-xs text-muted-foreground">No matching themes.</div>
              ) : null}
            </section>
          ) : (
            <>
              {filteredCommands.length > 0 ? (
                <section aria-label="Commands" className="mb-2">
                  <h2 className="px-2 py-1 text-[10px] font-semibold uppercase tracking-wider text-muted-foreground">Commands</h2>
                  {filteredCommands.map(({ item: command, ranges }, index) => (
                    <button
                      key={command.id}
                      id={rowId(index)}
                      type="button"
                      data-command-id={command.id}
                      data-active={index === active ? "true" : undefined}
                      aria-disabled={command.enabled === false ? "true" : undefined}
                      onMouseEnter={() => setActiveIndex(index)}
                      onClick={() => rows[index].activate()}
                      className={rowClassName(index === active, command.enabled === false ? "cursor-default text-muted-foreground" : "text-foreground")}
                    >
                      <command.icon className="size-4 shrink-0 text-muted-foreground" />
                      <span className="min-w-0 flex-1 truncate"><Highlighted text={command.title} ranges={ranges} /></span>
                      {command.id === "appearance.cycleTheme" || command.id === "appearance.openSettings" ? (
                        <kbd className="rounded border border-border bg-muted px-1 py-px text-[10px] text-foreground">
                          {shortcutLabel(command.id, isMac, shortcutOverrides, shortcutPreset)}
                        </kbd>
                      ) : command.shortcut ? (
                        <kbd className="rounded border border-border bg-muted px-1 py-px text-[10px] text-foreground">{command.shortcut}</kbd>
                      ) : null}
                    </button>
                  ))}
                </section>
              ) : null}

              {filteredWorktrees.length > 0 ? (
                <section aria-label="Worktrees" className="mb-2">
                  <h2 className="px-2 py-1 text-[10px] font-semibold uppercase tracking-wider text-muted-foreground">Worktrees</h2>
                  {filteredWorktrees.map(({ item: worktree, ranges }, worktreeIndex) => {
                    const index = filteredCommands.length + worktreeIndex;
                    const branch = branchName(worktree);
                    const branchRanges = ranges.length === 0 ? (fuzzyScore(normalizedQuery, branch)?.ranges ?? []) : [];
                    return (
                      <button
                        key={worktree.path}
                        id={rowId(index)}
                        type="button"
                        data-active={index === active ? "true" : undefined}
                        onMouseEnter={() => setActiveIndex(index)}
                        onClick={() => rows[index].activate()}
                        className={rowClassName(index === active)}
                      >
                        <GitBranch className="size-4 shrink-0 text-muted-foreground" />
                        <span className="min-w-0 flex-1">
                          <span className="block truncate text-foreground"><Highlighted text={worktreeName(worktree)} ranges={ranges} /></span>
                          <span className="block truncate font-mono text-[10px] text-muted-foreground"><Highlighted text={branch} ranges={branchRanges} /></span>
                        </span>
                      </button>
                    );
                  })}
                </section>
              ) : null}

              {filteredTabs.length > 0 ? (
                <section aria-label="Sessions / Tabs">
                  <h2 className="px-2 py-1 text-[10px] font-semibold uppercase tracking-wider text-muted-foreground">Sessions / Tabs</h2>
                  {filteredTabs.map(({ item: tab, ranges }, tabIndex) => {
                    const index = filteredCommands.length + filteredWorktrees.length + tabIndex;
                    const isActive = index === active;
                    const TabIcon = isTerminalTab(tab) ? TerminalSquare : AppWindow;
                    return (
                      <div
                        key={tab.id}
                        data-active={isActive ? "true" : undefined}
                        onMouseEnter={() => setActiveIndex(index)}
                        className={`flex items-center gap-1 rounded-md pr-1 ${isActive ? "bg-accent" : "hover:bg-accent"}`}
                      >
                        <button
                          id={rowId(index)}
                          type="button"
                          onClick={() => rows[index].activate()}
                          className="flex min-w-0 flex-1 items-center gap-2 px-2 py-2 text-left text-sm text-foreground"
                        >
                          <TabIcon className="size-4 shrink-0 text-muted-foreground" />
                          <span className="min-w-0 flex-1 truncate"><Highlighted text={staticTabLabel(tab)} ranges={ranges} /></span>
                        </button>
                        {onOpenTabInSplit && isActive ? (
                          <button
                            type="button"
                            aria-label="Open in split"
                            title="Open in split (Alt+Enter)"
                            disabled={!canSplitTab(tab.id)}
                            onClick={() => splitTab(tab.id)}
                            className="shrink-0 rounded border border-border px-1.5 py-0.5 text-[10px] text-muted-foreground hover:bg-muted hover:text-foreground disabled:cursor-not-allowed disabled:opacity-50"
                          >
                            Split
                          </button>
                        ) : null}
                      </div>
                    );
                  })}
                </section>
              ) : null}

              {filteredCommands.length === 0 && filteredWorktrees.length === 0 && filteredTabs.length === 0 ? (
                <div className="px-3 py-8 text-center text-xs text-muted-foreground">No matching commands, worktrees, or tabs.</div>
              ) : null}
            </>
          )}
        </div>

        <div
          data-testid="command-palette-footer"
          className="flex flex-wrap items-center gap-x-3 gap-y-1 border-t border-border px-3 py-2 text-[10px] text-muted-foreground"
        >
          <span className="inline-flex items-center gap-1">
            <kbd className="rounded border border-border bg-muted px-1 py-px text-foreground">↑↓</kbd>
            <span>Navigate</span>
          </span>
          <span className="inline-flex items-center gap-1">
            <kbd className="rounded border border-border bg-muted px-1 py-px text-foreground">↵</kbd>
            <span>{mode === "themes" ? "Apply" : "Open"}</span>
          </span>
          {mode === "default" && onOpenTabInSplit ? (
            <span className="inline-flex items-center gap-1">
              <kbd className="rounded border border-border bg-muted px-1 py-px text-foreground">{isMac ? "⌥↵" : "Alt+↵"}</kbd>
              <span>Split</span>
            </span>
          ) : null}
          <span className="inline-flex items-center gap-1">
            <kbd className="rounded border border-border bg-muted px-1 py-px text-foreground">Esc</kbd>
            <span>{mode === "themes" && initialMode === "default" ? "Back" : "Close"}</span>
          </span>
          {paletteChord ? (
            <span className="ml-auto inline-flex items-center gap-1">
              <span>Palette</span>
              <kbd className="rounded border border-border bg-muted px-1 py-px text-foreground">{paletteChord}</kbd>
            </span>
          ) : null}
        </div>
      </div>
    </div>
  );
}

function branchName(worktree: Worktree) {
  return worktree.branch ? worktree.branch.replace(/^refs\/heads\//, "") : "detached";
}

function worktreeName(worktree: Worktree) {
  return worktree.path.split(/[\\/]/).filter(Boolean).pop() ?? worktree.path;
}

function rowClassName(active: boolean, tone = "") {
  return `flex w-full items-center gap-2 rounded-md px-2 py-2 text-left text-sm ${tone} ${active ? "bg-accent" : "hover:bg-accent"}`;
}

function Highlighted({ text, ranges }: { text: string; ranges: readonly FuzzyRange[] }) {
  if (ranges.length === 0) return <>{text}</>;
  const parts: ReactNode[] = [];
  let cursor = 0;
  for (const [start, end] of ranges) {
    if (start > cursor) parts.push(text.slice(cursor, start));
    parts.push(
      <mark key={start} className="rounded-[2px] bg-primary/15 text-foreground">
        {text.slice(start, end)}
      </mark>,
    );
    cursor = end;
  }
  if (cursor < text.length) parts.push(text.slice(cursor));
  return <>{parts}</>;
}
