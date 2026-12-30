import {
  AppWindow,
  ArrowLeft,
  Check,
  ChevronRight,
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
} from "lucide-react";
import {
  useCallback,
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
import {
  clearThemeDraftPreview,
  setThemeDraftPreview,
  usePublishedEnvironmentThemes,
  type AppearanceTheme,
  type useAppearanceSettings,
} from "../lib/appearanceSettings";
import { focusAppWebview, focusBrowser } from "../lib/browserTauri";
import {
  buildPaletteSections,
  PALETTE_SCOPE_PREFIXES,
  parsePaletteQuery,
} from "../lib/commandPalette/buildItems";
import type {
  PaletteBadge,
  PaletteItem,
  PalettePromptSpec,
  PaletteScope,
  PaletteSubAction,
} from "../lib/commandPalette/types";
import { filterFuzzy, type FuzzyRange } from "../lib/fuzzy";
import {
  buildPaletteCommandsFromRegistry,
  isLayoutTransparent,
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
  /** Rich unified palette items supplied by DesktopCommandPalette; overrides legacy flat lists when set. */
  items?: readonly PaletteItem[];
  /** Ordered MRU keys for Recent section and search tie-breaking. */
  mruKeys?: readonly string[];
  /** MRU keys of the targets on screen, skipped in Recent so Enter bounces to the previous target. */
  activeKeys?: ReadonlySet<string>;
  /** Invoked whenever an item with an `mruKey` is activated. */
  onRecordMru?: (mruKey: string) => void;
  /** Live native browser tab id used to restore OS keyboard focus when cancelled over a page. */
  activeBrowserId?: string | null;
  /** Optional override for empty-query section order. */
  browseSectionOrder?: readonly string[];
  /** Optional custom search input placeholder. */
  placeholder?: string;
  onClose: () => void;
};

type PaletteMode = "default" | "themes" | "actions" | "prompt";

type PaletteRow = {
  id: string;
  enabled: boolean;
  primaryLabel?: string;
  secondaryLabel?: string;
  hasSubActions?: boolean;
  activate: () => void;
  split?: () => void;
  openActions?: () => void;
  preview?: () => void;
};

const SELF_COMMAND_IDS = new Set(["commandPalette.open"]);
const PAGE_STEP = 8;

const focusableSelector = 'button:not([disabled]), input:not([disabled]):not([type="hidden"]), select:not([disabled]), textarea:not([disabled]), a[href], [tabindex]:not([tabindex="-1"])';

const BUILT_IN_THEME_ENTRIES: ReadonlyArray<{ id: AppearanceTheme; label: string }> = [
  { id: "charcoal", label: "Charcoal (Default)" },
  { id: "dark", label: "Dark" },
  { id: "light", label: "Light" },
  { id: "system", label: "System (Follow OS)" },
];

function isImeComposing(event: ReactKeyboardEvent<HTMLInputElement>, composing: boolean): boolean {
  return composing || event.nativeEvent.isComposing || event.key === "Process" || event.keyCode === 229;
}

function invokeSafely(fn: () => Promise<unknown>): Promise<void> {
  try {
    return Promise.resolve(fn()).then(() => undefined, () => undefined);
  } catch {
    return Promise.resolve();
  }
}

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
  items: providedItems,
  mruKeys,
  activeKeys,
  onRecordMru,
  activeBrowserId,
  browseSectionOrder,
  placeholder,
  onClose,
}: CommandPaletteProps) {
  const [query, setQuery] = useState("");
  const [actionQuery, setActionQuery] = useState("");
  const [mode, setMode] = useState<PaletteMode>(initialMode);
  const [actionTargetId, setActionTargetId] = useState<string | null>(null);
  const [promptSpec, setPromptSpec] = useState<PalettePromptSpec | null>(null);
  const [promptValue, setPromptValue] = useState("");
  const [promptReturnMode, setPromptReturnMode] = useState<"default" | "actions">("default");
  const [selection, setSelection] = useState<{ index: number; id: string | null }>({ index: 0, id: null });
  const listId = useId();
  const inputRef = useRef<HTMLInputElement>(null);
  const dialogRef = useRef<HTMLDivElement>(null);
  const openerRef = useRef<HTMLElement | null>(null);
  const executedActionRef = useRef(false);
  const composingRef = useRef(false);
  const activeBrowserIdRef = useRef(activeBrowserId ?? null);
  activeBrowserIdRef.current = activeBrowserId ?? null;

  const publishedThemes = usePublishedEnvironmentThemes();
  const advancedFeatures = useAdvancedFeatures();
  const isMac = isMacShortcutPlatform();
  const { overrides: shortcutOverrides } = useShortcutOverrides();
  const { preset: shortcutPreset } = useShortcutPreset(isMac);
  const resolved = useMemo(
    () => resolvedShortcuts(shortcutOverrides, shortcutPreset, isMac),
    [isMac, shortcutOverrides, shortcutPreset],
  );

  const paletteChord = shortcutLabel("commandPalette.open", isMac, shortcutOverrides, shortcutPreset);
  const isRichMode = Boolean(providedItems);

  useEffect(() => {
    if (open) {
      setMode(initialMode);
      setActionTargetId(null);
      setPromptSpec(null);
      setActionQuery("");
      executedActionRef.current = false;
      composingRef.current = false;
    } else {
      setMode("default");
      setActionTargetId(null);
      setPromptSpec(null);
      setActionQuery("");
      composingRef.current = false;
      clearThemeDraftPreview();
    }
  }, [initialMode, open]);

  const enterThemesMode = useCallback(() => {
    setMode("themes");
    setQuery("");
  }, []);

  const enterActionsMode = useCallback((item: PaletteItem) => {
    if (!item.subActions || item.subActions.length === 0) return;
    setActionTargetId(item.id);
    setActionQuery("");
    setMode("actions");
    requestAnimationFrame(() => inputRef.current?.focus());
  }, []);

  const enterPromptMode = useCallback((spec: PalettePromptSpec, returnMode: "default" | "actions") => {
    setPromptSpec(spec);
    setPromptValue(spec.initialValue);
    setPromptReturnMode(returnMode);
    setMode("prompt");
    requestAnimationFrame(() => {
      inputRef.current?.focus();
      inputRef.current?.select();
    });
  }, []);

  const canSplitTab = useCallback(
    (tabId: string) => Boolean(onOpenTabInSplit) && canOpenTabInSplit?.(tabId) !== false,
    [canOpenTabInSplit, onOpenTabInSplit],
  );

  // Build legacy items when `items` prop is not provided so standalone callers & existing tests keep exact behavior.
  const legacyItems = useMemo<PaletteItem[]>(() => {
    if (providedItems) return [];
    const list: PaletteItem[] = [];
    const listedCommandIds = new Set<string>();

    const pushCommand = (item: Omit<PaletteItem, "kind" | "section"> & { commandId: string }) => {
      listedCommandIds.add(item.commandId);
      list.push({ ...item, kind: "command", section: "Commands" });
    };

    if (onNewWindow) {
      pushCommand({ id: "cmd:window.new", commandId: "window.new", title: "New Window", run: onNewWindow, icon: AppWindow });
    }
    if (onOpenMail) {
      pushCommand({ id: "cmd:mail.open", commandId: "mail.open", title: "Open Mail", run: onOpenMail, icon: Mail });
    }
    if (advancedFeatures && onSplitWithBrowser) {
      pushCommand({
        id: "cmd:pane.splitWithBrowser",
        commandId: "pane.splitWithBrowser",
        title: "Split right with browser",
        run: onSplitWithBrowser,
        icon: Globe,
      });
    }
    if (onSplitWithRemoteDesktop) {
      pushCommand({
        id: "cmd:pane.splitWithRemoteDesktop",
        commandId: "pane.splitWithRemoteDesktop",
        title: "Split right with remote desktop",
        run: onSplitWithRemoteDesktop,
        icon: Monitor,
      });
    }
    if (onSplitWithMail) {
      pushCommand({
        id: "cmd:pane.splitWithMail",
        commandId: "pane.splitWithMail",
        title: "Split right with mail",
        run: onSplitWithMail,
        icon: Mail,
      });
    }
    if (appearance) {
      pushCommand({
        id: "cmd:appearance.cycleTheme",
        commandId: "appearance.cycleTheme",
        title: "Cycle theme",
        keepsFocus: true,
        run: () => cycleAppearanceTheme(appearance.settings, appearance.updateSettings),
        icon: Palette,
        shortcut: shortcutLabel("appearance.cycleTheme", isMac, shortcutOverrides, shortcutPreset),
      });
      pushCommand({
        id: "cmd:appearance.openSettings",
        commandId: "appearance.openSettings",
        title: "Change appearance…",
        run: () => openAppearanceSurface(appearance.onOpen),
        icon: Palette,
        shortcut: shortcutLabel("appearance.openSettings", isMac, shortcutOverrides, shortcutPreset),
      });
      for (const theme of appearance.settings.customThemes) {
        pushCommand({
          id: `cmd:appearance.theme.${theme.id}`,
          commandId: `appearance.theme.${theme.id}`,
          title: `Theme: ${theme.name}`,
          keepsFocus: true,
          run: () => {
            clearThemeDraftPreview();
            appearance.updateSettings({ activeCustomThemeId: theme.id, themeHalves: undefined });
          },
          icon: Palette,
        });
      }
      pushCommand({
        id: "cmd:theme-picker.open",
        commandId: "theme-picker.open",
        title: "Browse & preview all themes…",
        icon: Sparkles,
        keepOpen: true,
        openThemesMode: true,
      });
    }
    if (shortcutHandlers) {
      for (const command of buildPaletteCommandsFromRegistry(resolved, { ...shortcutContext, isMac }, shortcutHandlers)) {
        if (listedCommandIds.has(command.id) || SELF_COMMAND_IDS.has(command.id)) continue;
        if (!appearance && command.id.startsWith("appearance.")) continue;
        pushCommand({
          id: `cmd:${command.id}`,
          commandId: command.id,
          title: command.title,
          keepsFocus: command.keepsFocus,
          run: command.execute,
          icon: Keyboard,
          enabled: command.enabled,
          shortcut: command.shortcut,
        });
      }
    }

    for (const worktree of worktrees) {
      const branch = branchName(worktree);
      list.push({
        id: `wt:${worktree.path}`,
        kind: "worktree",
        section: "Worktrees",
        title: worktreeName(worktree),
        subtitle: branch,
        aliases: [worktree.path],
        icon: GitBranch,
        run: () => onSelectWorktree(worktree),
      });
    }

    for (const tab of tabs) {
      const TabIcon = isTerminalTab(tab) ? TerminalSquare : AppWindow;
      list.push({
        id: `tab:${tab.id}`,
        kind: "tab",
        section: "Sessions / Tabs",
        title: staticTabLabel(tab),
        icon: TabIcon,
        run: () => onSelectTab(tab.id),
        secondaryAction: onOpenTabInSplit
          ? {
              label: "Split",
              ariaLabel: "Open in split",
              title: "Open in split (Alt+Enter)",
              enabled: canSplitTab(tab.id),
              run: () => onOpenTabInSplit(tab.id),
            }
          : undefined,
      });
    }

    return list;
  }, [
    advancedFeatures,
    appearance,
    canSplitTab,
    isMac,
    onNewWindow,
    onOpenMail,
    onOpenTabInSplit,
    onSelectTab,
    onSelectWorktree,
    onSplitWithBrowser,
    onSplitWithMail,
    onSplitWithRemoteDesktop,
    providedItems,
    resolved,
    shortcutContext,
    shortcutHandlers,
    shortcutOverrides,
    shortcutPreset,
    tabs,
    worktrees,
  ]);

  const allItems = providedItems ?? legacyItems;
  const parsedQuery = useMemo(() => parsePaletteQuery(query), [query]);

  const sections = useMemo(() => {
    const defaultOrder = providedItems
      ? browseSectionOrder
      : ["Commands", "Worktrees", "Sessions / Tabs"];
    return buildPaletteSections(allItems, {
      rawQuery: query,
      mruKeys: providedItems ? mruKeys : undefined,
      activeKeys: providedItems ? activeKeys : undefined,
      browseSectionOrder: defaultOrder,
      includeRecent: providedItems ? undefined : false,
    });
  }, [activeKeys, allItems, browseSectionOrder, mruKeys, providedItems, query]);

  const actionTarget = useMemo(
    () => (actionTargetId ? allItems.find((item) => item.id === actionTargetId) ?? null : null),
    [actionTargetId, allItems],
  );

  useEffect(() => {
    if (mode === "actions" && (!actionTarget || !actionTarget.subActions || actionTarget.subActions.length === 0)) {
      setActionTargetId(null);
      setActionQuery("");
      setMode("default");
    }
  }, [actionTarget, mode]);

  const filteredSubActions = useMemo(() => {
    if (mode !== "actions" || !actionTarget?.subActions) return [];
    const normalized = actionQuery.trim().toLowerCase();
    return filterFuzzy(
      actionTarget.subActions,
      normalized,
      (action) => action.title,
      (action) => (action.subtitle ? [action.subtitle] : []),
    );
  }, [actionQuery, actionTarget, mode]);

  const themePickerItems = useMemo(() => {
    if (mode !== "themes" || !appearance) return [];
    const normalized = query.trim().toLowerCase();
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

    return filterFuzzy(items, normalized, (item) => item.label, (item) => [item.subtitle]);
  }, [appearance, mode, publishedThemes, query]);

  const executeItem = useCallback(
    (item: PaletteItem) => {
      if (item.enabled === false) return;
      if (item.openThemesMode && appearance) {
        enterThemesMode();
        return;
      }
      if (item.prompt) {
        enterPromptMode(item.prompt, "default");
        return;
      }
      if (item.mruKey) onRecordMru?.(item.mruKey);
      if (!item.keepsFocus) executedActionRef.current = true;
      item.run?.();
      if (!item.keepOpen) onClose();
    },
    [appearance, enterPromptMode, enterThemesMode, onClose, onRecordMru],
  );

  const executeSubAction = useCallback(
    (action: PaletteSubAction) => {
      if (action.enabled === false) return;
      if (action.openThemesMode && appearance) {
        enterThemesMode();
        return;
      }
      if (action.prompt) {
        enterPromptMode(action.prompt, "actions");
        return;
      }
      if (actionTarget?.mruKey && !action.destructive) onRecordMru?.(actionTarget.mruKey);
      if (!action.keepsFocus) executedActionRef.current = true;
      action.run?.();
      if (!action.keepOpen) onClose();
    },
    [actionTarget, appearance, enterPromptMode, enterThemesMode, onClose, onRecordMru],
  );

  const rows = useMemo<PaletteRow[]>(() => {
    if (mode === "themes") {
      return themePickerItems.map(({ item }) => ({
        id: item.key,
        enabled: true,
        primaryLabel: "Apply",
        preview: item.onPreview,
        activate: () => {
          item.onSelect();
          onClose();
        },
      }));
    }
    if (mode === "actions") {
      return filteredSubActions.map(({ item: action }) => ({
        id: action.id,
        enabled: action.enabled !== false,
        primaryLabel: "Run",
        activate: () => executeSubAction(action),
      }));
    }
    if (mode === "prompt") {
      return [];
    }
    const flattened: PaletteRow[] = [];
    for (const section of sections) {
      for (const { item } of section.items) {
        const hasSubActions = Boolean(item.subActions && item.subActions.length > 0);
        flattened.push({
          id: item.id,
          enabled: item.enabled !== false,
          primaryLabel: isRichMode ? primaryVerbForKind(item.kind) : "Open",
          secondaryLabel: item.secondaryAction?.enabled ? item.secondaryAction.label : undefined,
          hasSubActions,
          activate: () => executeItem(item),
          split: item.secondaryAction
            ? () => {
                if (!item.secondaryAction?.enabled) return;
                if (item.mruKey) onRecordMru?.(item.mruKey);
                executedActionRef.current = true;
                item.secondaryAction.run();
                onClose();
              }
            : undefined,
          openActions: hasSubActions ? () => enterActionsMode(item) : undefined,
        });
      }
    }
    return flattened;
  }, [
    enterActionsMode,
    executeItem,
    executeSubAction,
    filteredSubActions,
    isRichMode,
    mode,
    onClose,
    onRecordMru,
    sections,
    themePickerItems,
  ]);

  // The selection follows its row: an attention item arriving above it must not leave Enter on a
  // neighbour. The remembered index is used only when that row is gone.
  const anchored = rows[selection.index]?.id === selection.id
    ? selection.index
    : rows.findIndex((row) => row.id === selection.id);
  const active = anchored >= 0 ? anchored : Math.min(selection.index, rows.length - 1);
  const activeRow = active >= 0 ? rows[active] : undefined;
  const rowId = (index: number) => `${listId}-row-${index}`;

  const activeRowId = activeRow?.id ?? null;
  useEffect(() => {
    if (activeRowId === null || (selection.index === active && selection.id === activeRowId)) return;
    setSelection({ index: active, id: activeRowId });
  }, [active, activeRowId, selection]);

  // Runs after the effect above, so a new query or mode starts at the first row.
  useEffect(() => {
    setSelection({ index: 0, id: null });
  }, [actionQuery, mode, query]);

  useEffect(() => {
    if (active < 0) return;
    const row = document.getElementById(`${listId}-row-${active}`);
    if (row && typeof row.scrollIntoView === "function") row.scrollIntoView({ block: "nearest" });
  }, [active, listId]);

  const selectRow = (index: number) => setSelection({ index, id: rows[index]?.id ?? null });

  const moveActive = (next: number, clamp = false) => {
    if (rows.length === 0) return;
    const index = clamp
      ? Math.max(0, Math.min(rows.length - 1, next))
      : ((next % rows.length) + rows.length) % rows.length;
    selectRow(index);
    rows[index]?.preview?.();
  };

  const applyScopePrefix = (scope: PaletteScope) => {
    const entry = PALETTE_SCOPE_PREFIXES.find((candidate) => candidate.scope === scope);
    if (!entry) return;
    const rest = parsedQuery.query;
    const next = entry.prefix ? `${entry.prefix}${rest ? ` ${rest}` : ""}` : rest;
    setQuery(next);
    requestAnimationFrame(() => inputRef.current?.focus());
  };

  const submitPrompt = () => {
    if (!promptSpec) return;
    const trimmed = promptValue.trim();
    if (!promptSpec.allowEmpty && trimmed.length === 0) return;
    if (!promptSpec.keepsFocus) executedActionRef.current = true;
    promptSpec.onSubmit(trimmed);
    onClose();
  };

  const popSubMode = useCallback(() => {
    clearThemeDraftPreview();
    if (mode === "prompt") {
      setPromptSpec(null);
      setMode(promptReturnMode);
      requestAnimationFrame(() => inputRef.current?.focus());
      return true;
    }
    if (mode === "actions") {
      setActionTargetId(null);
      setActionQuery("");
      setMode("default");
      requestAnimationFrame(() => inputRef.current?.focus());
      return true;
    }
    if (mode === "themes" && initialMode === "default") {
      setMode("default");
      setQuery("");
      requestAnimationFrame(() => inputRef.current?.focus());
      return true;
    }
    return false;
  }, [initialMode, mode, promptReturnMode]);

  const handleInputKeyDown = (event: ReactKeyboardEvent<HTMLInputElement>) => {
    if (isImeComposing(event, composingRef.current)) return;

    if (mode === "prompt") {
      if (event.key === "Enter") {
        event.preventDefault();
        submitPrompt();
      }
      return;
    }

    const inputValue = mode === "actions" ? actionQuery : query;
    const lowerKey = event.key.toLowerCase();
    const noModifiers = !event.metaKey && !event.ctrlKey && !event.altKey && !event.shiftKey;

    // Sub-mode pop on unmodified Backspace or ArrowLeft when input is empty.
    if (noModifiers && (event.key === "Backspace" || event.key === "ArrowLeft") && inputValue.length === 0) {
      if (mode === "actions" || (mode === "themes" && initialMode === "default")) {
        event.preventDefault();
        popSubMode();
        return;
      }
    }

    // Open sub-actions with Mod+. (layout-safe: never hijack Dvorak Cmd+V/Ctrl+V on physical Period)
    // or unmodified ArrowRight at end of input.
    const isModPeriod =
      (isMac ? event.metaKey : event.ctrlKey) &&
      !event.altKey &&
      !event.shiftKey &&
      (event.key === "." || (isLayoutTransparent(event.key) && event.code === "Period"));
    if (mode === "default" && isModPeriod && activeRow?.openActions) {
      event.preventDefault();
      activeRow.openActions();
      return;
    }
    if (mode === "default" && event.key === "ArrowRight" && noModifiers && activeRow?.openActions) {
      const target = event.currentTarget;
      const atEnd = target.selectionStart === inputValue.length && target.selectionEnd === inputValue.length;
      if (atEnd) {
        event.preventDefault();
        activeRow.openActions();
        return;
      }
    }

    if (rows.length === 0) return;

    // Emacs/Vim-friendly vertical navigation: Ctrl+N/P on macOS (IME code fallback only for non-Latin keys),
    // Alt+J/K cross-platform. Guarding `event.code` with `isLayoutTransparent` preserves Dvorak/Colemak.
    const layoutTransparent = isLayoutTransparent(event.key);
    const isCtrlNext =
      isMac &&
      event.ctrlKey &&
      !event.metaKey &&
      !event.altKey &&
      !event.shiftKey &&
      (lowerKey === "n" || (layoutTransparent && event.code === "KeyN"));
    const isCtrlPrev =
      isMac &&
      event.ctrlKey &&
      !event.metaKey &&
      !event.altKey &&
      !event.shiftKey &&
      (lowerKey === "p" || (layoutTransparent && event.code === "KeyP"));
    const isAltNext =
      event.altKey &&
      !event.metaKey &&
      !event.ctrlKey &&
      !event.shiftKey &&
      (lowerKey === "j" || (layoutTransparent && event.code === "KeyJ"));
    const isAltPrev =
      event.altKey &&
      !event.metaKey &&
      !event.ctrlKey &&
      !event.shiftKey &&
      (lowerKey === "k" || (layoutTransparent && event.code === "KeyK"));

    if (isCtrlNext || isAltNext) {
      event.preventDefault();
      moveActive(active + 1);
      return;
    }
    if (isCtrlPrev || isAltPrev) {
      event.preventDefault();
      moveActive(active - 1);
      return;
    }

    switch (event.key) {
      case "ArrowDown":
        event.preventDefault();
        moveActive(active + 1);
        return;
      case "ArrowUp":
        event.preventDefault();
        moveActive(active - 1);
        return;
      case "PageDown":
        event.preventDefault();
        moveActive(active + PAGE_STEP, true);
        return;
      case "PageUp":
        event.preventDefault();
        moveActive(active - PAGE_STEP, true);
        return;
      case "Home":
        if (!noModifiers) return;
        event.preventDefault();
        moveActive(0);
        return;
      case "End":
        if (!noModifiers) return;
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

  // Native focus handoff (mirrors MahoCommandBar): pull OS keyboard focus from any native browser
  // child webview on open, and restore it on cancel if no navigation occurred.
  useEffect(() => {
    if (!open) return;
    openerRef.current = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    const pageHadFocus = !document.hasFocus();
    const pageBrowserId = activeBrowserIdRef.current;
    let closed = false;
    const focusInput = () => inputRef.current?.focus();
    focusInput();
    void invokeSafely(() => focusAppWebview()).then(() => {
      if (!closed) focusInput();
    });
    return () => {
      closed = true;
      clearThemeDraftPreview();
      const opener = openerRef.current;
      openerRef.current = null;
      if (executedActionRef.current) return;
      if (pageHadFocus && pageBrowserId) {
        void invokeSafely(() => focusBrowser(pageBrowserId));
      } else if (opener?.isConnected && !opener.closest('[hidden], [aria-hidden="true"]')) {
        opener.focus();
      }
    };
  }, [open]);

  useEffect(() => {
    if (!open) {
      setQuery("");
      setActionQuery("");
      return;
    }
    const handleKeyDown = (event: KeyboardEvent) => {
      if (
        event.key !== "Escape" ||
        event.defaultPrevented ||
        event.isComposing ||
        composingRef.current ||
        event.keyCode === 229
      ) {
        return;
      }
      event.preventDefault();
      if (popSubMode()) return;
      onClose();
    };
    window.addEventListener("keydown", handleKeyDown);
    return () => window.removeEventListener("keydown", handleKeyDown);
  }, [onClose, open, popSubMode]);

  const handleDialogKeyDown = (event: ReactKeyboardEvent<HTMLDivElement>) => {
    if (event.key !== "Tab") return;
    const dialog = dialogRef.current;
    if (!dialog) return;
    const focusables = Array.from(dialog.querySelectorAll<HTMLElement>(focusableSelector));
    if (focusables.length === 0) return;
    const first = focusables[0];
    const last = focusables[focusables.length - 1];
    const focused = document.activeElement;
    if (event.shiftKey && focused === first) {
      event.preventDefault();
      last.focus();
    } else if (!event.shiftKey && focused === last) {
      event.preventDefault();
      first.focus();
    }
  };

  if (!open) return null;

  const currentInputValue = mode === "actions" ? actionQuery : mode === "prompt" ? promptValue : query;
  const defaultPlaceholder =
    placeholder ??
    (appearance ? "Search commands, themes, worktrees, and tabs…" : "Search commands, worktrees, and tabs…");
  const currentPlaceholder =
    mode === "themes"
      ? "Search themes (hover to live preview)..."
      : mode === "actions"
        ? `Actions for ${actionTarget?.title ?? ""}...`
        : mode === "prompt"
          ? promptSpec?.placeholder ?? ""
          : defaultPlaceholder;
  const currentInputAriaLabel =
    mode === "themes"
      ? "Search themes"
      : mode === "actions"
        ? `Search actions for ${actionTarget?.title ?? "item"}`
        : mode === "prompt"
          ? promptSpec?.title ?? "Prompt input"
          : "Search commands";

  const showFooterSplit = mode === "default" && Boolean(activeRow?.secondaryLabel || (!isRichMode && onOpenTabInSplit));
  const footerSplitLabel = activeRow?.secondaryLabel ?? "Split";

  let rowCursor = 0;

  const canGoBack = mode === "actions" || mode === "prompt" || (mode === "themes" && initialMode === "default");

  return (
    <div
      className="fixed inset-0 z-[60] flex items-start justify-center bg-black/60 px-4 pt-[10vh] backdrop-blur-sm"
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
          {canGoBack ? (
            <button
              type="button"
              aria-label="Back to commands"
              onClick={() => {
                popSubMode();
              }}
              className="rounded-md p-1 text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
            >
              <ArrowLeft className="size-4" />
            </button>
          ) : (
            <Search className="size-4 shrink-0 text-muted-foreground" />
          )}
          {mode === "actions" && actionTarget ? (
            <span className="max-w-[160px] shrink-0 truncate rounded bg-muted px-1.5 py-0.5 text-[11px] font-medium text-foreground">
              {actionTarget.title}
            </span>
          ) : null}
          {mode === "prompt" && promptSpec ? (
            <span className="shrink-0 text-xs font-medium text-muted-foreground">{promptSpec.title}</span>
          ) : null}
          <input
            ref={inputRef}
            value={currentInputValue}
            onCompositionStart={() => {
              composingRef.current = true;
            }}
            onCompositionEnd={() => {
              composingRef.current = false;
            }}
            onChange={(event) => {
              if (mode === "actions") setActionQuery(event.target.value);
              else if (mode === "prompt") setPromptValue(event.target.value);
              else setQuery(event.target.value);
            }}
            onKeyDown={handleInputKeyDown}
            role={mode === "prompt" ? "textbox" : "combobox"}
            aria-expanded={mode === "prompt" ? undefined : "true"}
            aria-autocomplete={mode === "prompt" ? undefined : "list"}
            aria-controls={mode === "prompt" ? undefined : listId}
            aria-activedescendant={mode !== "prompt" && active >= 0 ? rowId(active) : undefined}
            aria-label={currentInputAriaLabel}
            placeholder={currentPlaceholder}
            className="h-11 min-w-0 flex-1 bg-transparent text-sm text-foreground outline-none placeholder:text-muted-foreground"
          />
          {mode === "prompt" && promptSpec ? (
            <button
              type="button"
              onClick={submitPrompt}
              disabled={!promptSpec.allowEmpty && promptValue.trim().length === 0}
              className="shrink-0 rounded-md bg-primary px-2.5 py-1 text-xs font-medium text-primary-foreground transition-colors hover:bg-primary/90 disabled:cursor-not-allowed disabled:opacity-50"
            >
              {promptSpec.submitLabel ?? "Save"}
            </button>
          ) : null}
          <button
            type="button"
            onClick={() => {
              clearThemeDraftPreview();
              onClose();
            }}
            aria-label="Close command palette"
            className="rounded-md p-1 text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
          >
            <X className="size-4" />
          </button>
        </div>

        {mode === "default" && isRichMode ? (
          <div className="flex items-center gap-1 border-b border-border/60 px-3 py-1.5" role="group" aria-label="Filter scope">
            {PALETTE_SCOPE_PREFIXES.map((entry) => {
              const selected = parsedQuery.scope === entry.scope;
              return (
                <button
                  key={entry.scope}
                  type="button"
                  aria-pressed={selected}
                  onClick={() => applyScopePrefix(entry.scope)}
                  className={`inline-flex items-center gap-1 rounded-md px-2 py-0.5 text-[11px] transition-colors ${
                    selected
                      ? "bg-accent font-medium text-foreground"
                      : "text-muted-foreground hover:bg-accent/60 hover:text-foreground"
                  }`}
                >
                  {entry.prefix ? (
                    <span className="font-mono text-[10px] opacity-75">{entry.prefix}</span>
                  ) : null}
                  <span>{entry.label}</span>
                </button>
              );
            })}
          </div>
        ) : null}

        {mode === "prompt" ? (
          <div className="px-4 py-5 text-xs text-muted-foreground">
            Press <kbd className="rounded border border-border bg-muted px-1 py-px text-foreground">↵</kbd> to confirm or{" "}
            <kbd className="rounded border border-border bg-muted px-1 py-px text-foreground">Esc</kbd> to go back.
          </div>
        ) : (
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
                      selectRow(index);
                      item.onPreview();
                    }}
                    onFocus={item.onPreview}
                    onClick={() => rows[index]?.activate()}
                    className={rowClassName(index === active, "text-foreground")}
                  >
                    <Palette className="size-4 shrink-0 text-muted-foreground" />
                    <span className="min-w-0 flex-1 truncate">
                      <Highlighted text={item.label} ranges={ranges} />
                    </span>
                    <span className="text-[11px] text-muted-foreground">{item.subtitle}</span>
                    {item.active ? <Check className="size-3.5 text-primary" aria-hidden="true" /> : null}
                  </button>
                ))}
                {themePickerItems.length === 0 ? (
                  <div className="px-3 py-8 text-center text-xs text-muted-foreground">No matching themes.</div>
                ) : null}
              </section>
            ) : mode === "actions" && actionTarget ? (
              <section aria-label={`Actions for ${actionTarget.title}`} className="mb-2">
                <h2 className="px-2 py-1 text-[10px] font-semibold uppercase tracking-wider text-muted-foreground">
                  Actions · {actionTarget.title}
                </h2>
                {filteredSubActions.map(({ item: action, ranges }, index) => {
                  const Icon = action.icon ?? ChevronRight;
                  const disabled = action.enabled === false;
                  const tone = disabled
                    ? "cursor-default text-muted-foreground opacity-65"
                    : action.destructive
                      ? "text-destructive"
                      : "text-foreground";
                  return (
                    <button
                      key={action.id}
                      id={rowId(index)}
                      type="button"
                      data-action-id={action.id}
                      data-active={index === active ? "true" : undefined}
                      aria-disabled={disabled ? "true" : undefined}
                      onMouseEnter={() => selectRow(index)}
                      onClick={() => rows[index]?.activate()}
                      className={rowClassName(index === active, tone)}
                    >
                      <Icon className={`size-4 shrink-0 ${action.destructive && !disabled ? "text-destructive" : "text-muted-foreground"}`} />
                      <span className="min-w-0 flex-1">
                        <span className="block truncate">
                          <Highlighted text={action.title} ranges={ranges} />
                        </span>
                        {action.subtitle || (disabled && action.disabledReason) ? (
                          <span className="block truncate text-[11px] text-muted-foreground">
                            {disabled && action.disabledReason ? action.disabledReason : action.subtitle}
                          </span>
                        ) : null}
                      </span>
                      {action.shortcut ? (
                        <kbd className="rounded border border-border bg-muted px-1 py-px text-[10px] text-foreground">
                          {action.shortcut}
                        </kbd>
                      ) : null}
                    </button>
                  );
                })}
                {filteredSubActions.length === 0 ? (
                  <div className="px-3 py-8 text-center text-xs text-muted-foreground">No matching actions.</div>
                ) : null}
              </section>
            ) : (
              <>
                {sections.map((section) => (
                  <section key={section.id} aria-label={section.label} className="mb-2 last:mb-0">
                    <h2 className="px-2 py-1 text-[10px] font-semibold uppercase tracking-wider text-muted-foreground">
                      {section.label}
                    </h2>
                    {section.items.map(({ item, ranges, subtitleRanges }) => {
                      const index = rowCursor++;
                      const isActive = index === active;
                      const disabled = item.enabled === false;
                      const Icon = item.icon;
                      const hasInlineTrailing = Boolean(
                        (item.secondaryAction && isActive) || (item.subActions && item.subActions.length > 0 && isActive),
                      );

                      if (hasInlineTrailing) {
                        return (
                          <div
                            key={`${section.id}:${item.id}`}
                            data-active={isActive ? "true" : undefined}
                            onMouseEnter={() => selectRow(index)}
                            className={`flex items-center gap-1 rounded-md pr-1 transition-colors ${isActive ? "bg-accent" : "hover:bg-accent"}`}
                          >
                            <button
                              id={rowId(index)}
                              type="button"
                              data-command-id={item.commandId}
                              aria-disabled={disabled ? "true" : undefined}
                              onClick={() => rows[index]?.activate()}
                              className={`flex min-w-0 flex-1 items-center gap-2 px-2 py-2 text-left text-sm ${
                                disabled ? "cursor-default text-muted-foreground" : "text-foreground"
                              }`}
                            >
                              <Icon className="size-4 shrink-0 text-muted-foreground" />
                              <ItemLabel
                                title={item.title}
                                subtitle={disabled && item.disabledReason ? item.disabledReason : item.subtitle}
                                monoSubtitle={item.kind === "worktree" || item.kind === "browserTab"}
                                ranges={ranges}
                                subtitleRanges={subtitleRanges}
                              />
                              {item.badge ? <BadgePill badge={item.badge} /> : null}
                              {item.shortcut ? (
                                <kbd className="shrink-0 rounded border border-border bg-muted px-1 py-px text-[10px] text-foreground">
                                  {item.shortcut}
                                </kbd>
                              ) : null}
                            </button>
                            {item.secondaryAction ? (
                              <button
                                type="button"
                                aria-label={item.secondaryAction.ariaLabel ?? item.secondaryAction.title}
                                title={item.secondaryAction.title}
                                disabled={!item.secondaryAction.enabled}
                                onClick={() => rows[index]?.split?.()}
                                className="shrink-0 rounded border border-border px-1.5 py-0.5 text-[10px] text-muted-foreground transition-colors hover:bg-muted hover:text-foreground disabled:cursor-not-allowed disabled:opacity-50"
                              >
                                {item.secondaryAction.label}
                              </button>
                            ) : null}
                            {item.subActions && item.subActions.length > 0 ? (
                              <button
                                type="button"
                                aria-label="More actions"
                                title={isMac ? "More actions (→ or ⌘.)" : "More actions (→ or Ctrl+.)"}
                                onClick={() => rows[index]?.openActions?.()}
                                className="inline-flex shrink-0 items-center gap-0.5 rounded border border-border px-1.5 py-0.5 text-[10px] text-muted-foreground transition-colors hover:bg-muted hover:text-foreground"
                              >
                                <span>Actions</span>
                                <ChevronRight className="size-3" aria-hidden="true" />
                              </button>
                            ) : null}
                          </div>
                        );
                      }

                      return (
                        <button
                          key={`${section.id}:${item.id}`}
                          id={rowId(index)}
                          type="button"
                          data-command-id={item.commandId}
                          data-active={isActive ? "true" : undefined}
                          aria-disabled={disabled ? "true" : undefined}
                          onMouseEnter={() => selectRow(index)}
                          onClick={() => rows[index]?.activate()}
                          className={rowClassName(
                            isActive,
                            disabled ? "cursor-default text-muted-foreground" : "text-foreground",
                          )}
                        >
                          <Icon className="size-4 shrink-0 text-muted-foreground" />
                          <ItemLabel
                            title={item.title}
                            subtitle={disabled && item.disabledReason ? item.disabledReason : item.subtitle}
                            monoSubtitle={item.kind === "worktree" || item.kind === "browserTab"}
                            ranges={ranges}
                            subtitleRanges={subtitleRanges}
                          />
                          {item.badge ? <BadgePill badge={item.badge} /> : null}
                          {item.shortcut ? (
                            <kbd className="shrink-0 rounded border border-border bg-muted px-1 py-px text-[10px] text-foreground">
                              {item.shortcut}
                            </kbd>
                          ) : null}
                        </button>
                      );
                    })}
                  </section>
                ))}

                {sections.length === 0 ? (
                  <div className="px-3 py-8 text-center text-xs text-muted-foreground">
                    {isRichMode ? "No matching items or commands." : "No matching commands, worktrees, or tabs."}
                  </div>
                ) : null}
              </>
            )}
          </div>
        )}

        <div
          data-testid="command-palette-footer"
          className="flex flex-wrap items-center gap-x-3 gap-y-1 border-t border-border px-3 py-2 text-[10px] text-muted-foreground"
        >
          {mode === "prompt" ? (
            <>
              <FooterHint keys="↵" label={promptSpec?.submitLabel ?? "Confirm"} />
              <FooterHint keys="Esc" label="Back" />
            </>
          ) : mode === "actions" ? (
            <>
              <FooterHint keys="↑↓" label="Navigate" />
              <FooterHint keys="↵" label="Run" />
              <FooterHint keys="Esc" label="Back" />
            </>
          ) : mode === "themes" ? (
            <>
              <FooterHint keys="↑↓" label="Navigate" />
              <FooterHint keys="↵" label="Apply" />
              <FooterHint keys="Esc" label={initialMode === "default" ? "Back" : "Close"} />
            </>
          ) : (
            <>
              <FooterHint keys="↑↓" label="Navigate" />
              <FooterHint keys="↵" label={activeRow?.primaryLabel ?? "Open"} />
              {showFooterSplit ? (
                <FooterHint keys={isMac ? "⌥↵" : "Alt+↵"} label={footerSplitLabel} />
              ) : null}
              {activeRow?.hasSubActions ? (
                <FooterHint keys={isMac ? "→ / ⌘." : "→ / Ctrl+."} label="Actions" />
              ) : null}
              <FooterHint keys="Esc" label="Close" />
            </>
          )}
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

function FooterHint({ keys, label }: { keys: string; label: string }) {
  return (
    <span className="inline-flex items-center gap-1">
      <kbd className="rounded border border-border bg-muted px-1 py-px text-foreground">{keys}</kbd>
      <span>{label}</span>
    </span>
  );
}

function ItemLabel({
  title,
  subtitle,
  monoSubtitle,
  ranges,
  subtitleRanges,
}: {
  title: string;
  subtitle?: string;
  monoSubtitle?: boolean;
  ranges: readonly FuzzyRange[];
  subtitleRanges: readonly FuzzyRange[];
}) {
  return (
    <span className="min-w-0 flex-1">
      <span className="block truncate">
        <Highlighted text={title} ranges={ranges} />
      </span>
      {subtitle ? (
        <span className={`block truncate text-[10px] text-muted-foreground ${monoSubtitle ? "font-mono" : ""}`}>
          <Highlighted text={subtitle} ranges={subtitleRanges} />
        </span>
      ) : null}
    </span>
  );
}

function BadgePill({ badge }: { badge: PaletteBadge }) {
  const toneClass =
    badge.tone === "warning"
      ? "text-status-warning"
      : badge.tone === "working"
        ? "text-status-working"
        : badge.tone === "success"
          ? "text-status-success"
          : badge.tone === "destructive"
            ? "text-destructive"
            : "text-muted-foreground";
  const dotClass =
    badge.dot === "waiting"
      ? "bg-status-warning"
      : badge.dot === "working"
        ? "bg-status-working"
        : badge.dot === "done"
          ? "bg-status-success"
          : badge.dot === "unread"
            ? "bg-primary"
            : null;
  return (
    <span className={`inline-flex shrink-0 items-center gap-1 text-[10px] ${toneClass}`}>
      {dotClass ? <span className={`size-1.5 rounded-full ${dotClass}`} aria-hidden="true" /> : null}
      <span>{badge.label}</span>
    </span>
  );
}

function primaryVerbForKind(kind: PaletteItem["kind"]): string {
  switch (kind) {
    case "attention":
      return "Jump";
    case "command":
    case "mailCommand":
      return "Run";
    case "remoteMachine":
      return "Connect";
    default:
      return "Open";
  }
}

function branchName(worktree: Worktree) {
  return worktree.branch ? worktree.branch.replace(/^refs\/heads\//, "") : "detached";
}

function worktreeName(worktree: Worktree) {
  return worktree.path.split(/[\\/]/).filter(Boolean).pop() ?? worktree.path;
}

function rowClassName(active: boolean, tone = "") {
  return `flex w-full items-center gap-2 rounded-md px-2 py-2 text-left text-sm transition-colors ${tone} ${active ? "bg-accent" : "hover:bg-accent"}`;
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
