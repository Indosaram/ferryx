import { useEffect } from "react";
import { isTauri } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { isDesktopShell } from "./clientRuntime";
import { currentWindowLabel } from "./windowIdentity";
import { classifyNavigatorPlatform, getRuntimeProcessPlatform } from "./platform";
import { switchDebug } from "./switchDebug";
import { shortcutChord, shortcutContext, traceShortcutAction } from "./shortcutDiagnostics";

// TEMPORARY-DIAGNOSTIC: distinguish concurrent hooks and StrictMode remounts.
let shortcutRegistration = 0;

export type ShortcutActionId =
  | "tab.newTerminal"
  | "tab.newTerminalAtCwd"
  | "tab.newChat"
  | "tab.newBrowser"
  | "tab.duplicate"
  | "tab.reopenClosed"
  | "tab.close"
  | "tab.next"
  | "tab.previous"
  | "tab.moveLeft"
  | "tab.moveRight"
  | "tab.select1"
  | "tab.select2"
  | "tab.select3"
  | "tab.select4"
  | "tab.select5"
  | "tab.select6"
  | "tab.select7"
  | "tab.select8"
  | "tab.select9"
  | "workspace.select1"
  | "workspace.select2"
  | "workspace.select3"
  | "workspace.select4"
  | "workspace.select5"
  | "workspace.select6"
  | "workspace.select7"
  | "workspace.select8"
  | "workspace.select9"
  | "browser.focusAddress"
  | "browser.reload"
  | "browser.hardReload"
  | "browser.back"
  | "browser.forward"
  | "browser.find"
  | "browser.bookmarkPage"
  | "browser.showHistory"
  | "browser.pickElement"
  | "browser.searchSuggestions"
  | "browser.print"
  | "browser.readerMode"
  | "browser.zoomIn"
  | "browser.zoomOut"
  | "browser.zoomReset"
  | "terminal.splitRight"
  | "terminal.splitDown"
  | "terminal.unsplit"
  | "terminal.togglePaneExpanded"
  | "terminal.focusNext"
  | "terminal.focusPrevious"
  | "terminal.focusLeft"
  | "terminal.focusRight"
  | "terminal.focusUp"
  | "terminal.focusDown"
  | "terminal.resizeLeft"
  | "terminal.resizeRight"
  | "terminal.resizeUp"
  | "terminal.resizeDown"
  | "terminal.search"
  | "terminal.copyMode"
  | "terminal.previousPrompt"
  | "terminal.nextPrompt"
  | "terminal.restart"
  | "pane.toggleChatView"
  | "voice.dictate"
  | "sidebar.left.toggle"
  | "project.add"
  | "commandPalette.open"
  | "window.new"
  | "settings.toggle"
  | "appearance.cycleTheme"
  | "appearance.openSettings"
  | "notifications.toggle"
  | "zoom.in"
  | "zoom.out"
  | "zoom.reset"
  | "activity.mode1"
  | "activity.mode2"
  | "activity.mode3"
  | "activity.mode4"
  | "activity.mode5"
  | "global.summonFerryx"
  | "help.showShortcuts";

export type ShortcutBinding = {
  key: string;
  mod?: boolean;
  control?: boolean;
  alt?: boolean;
  shift?: boolean;
  readonly nonMac?: Partial<Omit<ShortcutBinding, "nonMac">>;
};

export type ShortcutDefinition = {
  id: ShortcutActionId;
  title: string;
  group: "Tabs" | "Terminal Panes" | "Global" | "Workspaces" | "View" | "Appearance";
  binding: ShortcutBinding;
  aliases?: readonly ShortcutBinding[];
  source: "original" | "ferryx";
  menu?: { section: MenuSection; order: number; label?: string; role?: string };
  /** False for a chord text fields use for caret movement: a menu accelerator would take it from them. */
  menuAccelerator?: false;
  /** `keepsFocus`: running it from the palette leaves focus where it was. */
  palette?: { include: boolean; group?: string; keepsFocus?: boolean };
  webBinding?: ShortcutBinding;
  when?: ShortcutEnableKey;
  handledByNativeMenu?: boolean;
  overridden?: boolean;
};

export type MenuSection = "File" | "Edit" | "View" | "Session" | "Worktree" | "Window" | "Help";
export type ShortcutEnableKey = "hasActiveTab" | "hasBrowserTarget" | "hasActiveWorktree" | "canSplitActiveLeaf" | "hasRemoteConnection" | "isDesktop" | "hasMultipleTabs";
export type ShortcutCommandContext = Partial<Record<ShortcutEnableKey, boolean>> & { readonly isMac?: boolean };
export type ShortcutHandlers = Partial<Record<ShortcutActionId, () => void>>;

export const SHORTCUTS: readonly ShortcutDefinition[] = ([
  {
    id: "tab.newTerminal",
    title: "New terminal tab",
    group: "Tabs",
    binding: { key: "t", mod: true },
    source: "original",
  },
  {
    id: "tab.newTerminalAtCwd",
    title: "New terminal tab in current directory",
    group: "Tabs",
    binding: { key: "c", mod: true, alt: true },
    source: "ferryx",
  },
  {
    id: "tab.newChat",
    title: "New chat tab (last used agent)",
    group: "Tabs",
    binding: { key: "t", mod: true, alt: true },
    source: "ferryx",
  },
  {
    id: "tab.newBrowser",
    title: "New browser tab",
    group: "Tabs",
    binding: { key: "b", mod: true, shift: true },
    source: "original",
  },
  {
    id: "tab.duplicate",
    title: "Duplicate tab",
    group: "Tabs",
    binding: { key: "k", mod: true, shift: true },
    source: "ferryx",
  },
  {
    id: "tab.reopenClosed",
    title: "Reopen closed tab",
    group: "Tabs",
    binding: { key: "t", mod: true, shift: true },
    source: "ferryx",
  },
  {
    id: "tab.close",
    title: "Close active tab",
    group: "Tabs",
    binding: { key: "w", mod: true },
    source: "original",
  },
  {
    id: "browser.focusAddress",
    title: "Focus browser address bar",
    group: "Tabs",
    binding: { key: "l", mod: true },
    source: "ferryx",
  },
  {
    id: "browser.reload",
    title: "Reload browser tab",
    group: "Tabs",
    binding: { key: "r", mod: true },
    palette: { include: true, keepsFocus: true },
    source: "ferryx",
  },
  {
    id: "browser.hardReload",
    title: "Reload browser tab bypassing the cache",
    group: "Tabs",
    binding: { key: "r", mod: true, shift: true },
    palette: { include: true, keepsFocus: true },
    source: "ferryx",
  },
  {
    id: "browser.back",
    title: "Browser back",
    group: "Tabs",
    binding: { key: "[", mod: true },
    aliases: [{ key: "ArrowLeft", alt: true }],
    source: "ferryx",
  },
  {
    id: "browser.forward",
    title: "Browser forward",
    group: "Tabs",
    binding: { key: "]", mod: true },
    aliases: [{ key: "ArrowRight", alt: true }],
    source: "ferryx",
  },
  {
    id: "browser.find",
    title: "Find in browser page",
    group: "Tabs",
    binding: { key: "f", mod: true },
    source: "ferryx",
  },
  {
    id: "browser.bookmarkPage",
    title: "Bookmark this page",
    group: "Tabs",
    binding: { key: "d", mod: true },
    palette: { include: true, keepsFocus: true },
    source: "ferryx",
  },
  {
    // The history, element-pick and search-suggestion chords also reach a Chromium tab, whose
    // engine draws its own toolbar in place of Ferryx's (BrowserEngineChromeTools).
    id: "browser.showHistory",
    title: "Show browsing history",
    group: "Tabs",
    binding: { key: "h", mod: true, shift: true },
    source: "ferryx",
  },
  {
    id: "browser.pickElement",
    title: "Select element on the page",
    group: "Tabs",
    binding: { key: "e", mod: true, shift: true },
    source: "ferryx",
  },
  {
    id: "browser.searchSuggestions",
    title: "Search with suggestions",
    group: "Tabs",
    binding: { key: "l", mod: true, shift: true },
    source: "ferryx",
  },
  {
    // Listed before commandPalette.open, whose Mod+P alias it takes over in a browser tab.
    id: "browser.print",
    title: "Print browser page",
    group: "Tabs",
    binding: { key: "p", mod: true },
    source: "ferryx",
  },
  {
    // Mod+Alt+R: Mod+Shift+R is the hard reload. Reaches a Chromium tab too (keys.rs).
    id: "browser.readerMode",
    title: "Toggle reader view",
    group: "Tabs",
    binding: { key: "r", mod: true, alt: true },
    source: "ferryx",
  },
  {
    // The browser.zoom* actions are listed before the terminal font zoom (zoom.*) whose chords
    // they take over while a browser tab owns shortcuts.
    id: "browser.zoomIn",
    title: "Zoom in browser page",
    group: "View",
    binding: { key: "=", mod: true },
    aliases: [{ key: "+", mod: true, shift: true }],
    palette: { include: true, keepsFocus: true },
    source: "ferryx",
  },
  {
    id: "browser.zoomOut",
    title: "Zoom out browser page",
    group: "View",
    binding: { key: "-", mod: true },
    palette: { include: true, keepsFocus: true },
    source: "ferryx",
  },
  {
    id: "browser.zoomReset",
    title: "Reset browser page zoom",
    group: "View",
    binding: { key: "0", mod: true },
    palette: { include: true, keepsFocus: true },
    source: "ferryx",
  },
  {
    id: "tab.next",
    title: "Next terminal tab",
    group: "Tabs",
    binding: { key: "]", mod: true, shift: true },
    aliases: [
      { key: "PageDown", control: true },
      { key: "Tab", control: true },
    ],
    source: "original",
  },
  {
    id: "tab.previous",
    title: "Previous terminal tab",
    group: "Tabs",
    binding: { key: "[", mod: true, shift: true },
    aliases: [
      { key: "PageUp", control: true },
      { key: "Tab", control: true, shift: true },
    ],
    source: "original",
  },
  {
    id: "tab.moveLeft",
    title: "Move tab left",
    group: "Tabs",
    binding: { key: "[", mod: true, alt: true, shift: true },
    aliases: [{ key: "PageUp", control: true, shift: true }],
    source: "ferryx",
  },
  {
    id: "tab.moveRight",
    title: "Move tab right",
    group: "Tabs",
    binding: { key: "]", mod: true, alt: true, shift: true },
    aliases: [{ key: "PageDown", control: true, shift: true }],
    source: "ferryx",
  },
  {
    id: "tab.select1",
    title: "Select terminal tab 1",
    group: "Tabs",
    binding: { key: "1", control: true },
    source: "ferryx",
  },
  {
    id: "tab.select2",
    title: "Select terminal tab 2",
    group: "Tabs",
    binding: { key: "2", control: true },
    source: "ferryx",
  },
  {
    id: "tab.select3",
    title: "Select terminal tab 3",
    group: "Tabs",
    binding: { key: "3", control: true },
    source: "ferryx",
  },
  {
    id: "tab.select4",
    title: "Select terminal tab 4",
    group: "Tabs",
    binding: { key: "4", control: true },
    source: "ferryx",
  },
  {
    id: "tab.select5",
    title: "Select terminal tab 5",
    group: "Tabs",
    binding: { key: "5", control: true },
    source: "ferryx",
  },
  {
    id: "tab.select6",
    title: "Select terminal tab 6",
    group: "Tabs",
    binding: { key: "6", control: true },
    source: "ferryx",
  },
  {
    id: "tab.select7",
    title: "Select terminal tab 7",
    group: "Tabs",
    binding: { key: "7", control: true },
    source: "ferryx",
  },
  {
    id: "tab.select8",
    title: "Select terminal tab 8",
    group: "Tabs",
    binding: { key: "8", control: true },
    source: "ferryx",
  },
  {
    id: "tab.select9",
    title: "Select terminal tab 9",
    group: "Tabs",
    binding: { key: "9", control: true },
    source: "ferryx",
  },
  {
    id: "workspace.select1",
    title: "Select workspace 1",
    group: "Workspaces",
    binding: { key: "1", mod: true, nonMac: { mod: false, alt: true } },
    source: "ferryx",
  },
  {
    id: "workspace.select2",
    title: "Select workspace 2",
    group: "Workspaces",
    binding: { key: "2", mod: true, nonMac: { mod: false, alt: true } },
    source: "ferryx",
  },
  {
    id: "workspace.select3",
    title: "Select workspace 3",
    group: "Workspaces",
    binding: { key: "3", mod: true, nonMac: { mod: false, alt: true } },
    source: "ferryx",
  },
  {
    id: "workspace.select4",
    title: "Select workspace 4",
    group: "Workspaces",
    binding: { key: "4", mod: true, nonMac: { mod: false, alt: true } },
    source: "ferryx",
  },
  {
    id: "workspace.select5",
    title: "Select workspace 5",
    group: "Workspaces",
    binding: { key: "5", mod: true, nonMac: { mod: false, alt: true } },
    source: "ferryx",
  },
  {
    id: "workspace.select6",
    title: "Select workspace 6",
    group: "Workspaces",
    binding: { key: "6", mod: true, nonMac: { mod: false, alt: true } },
    source: "ferryx",
  },
  {
    id: "workspace.select7",
    title: "Select workspace 7",
    group: "Workspaces",
    binding: { key: "7", mod: true, nonMac: { mod: false, alt: true } },
    source: "ferryx",
  },
  {
    id: "workspace.select8",
    title: "Select workspace 8",
    group: "Workspaces",
    binding: { key: "8", mod: true, nonMac: { mod: false, alt: true } },
    source: "ferryx",
  },
  {
    id: "workspace.select9",
    title: "Select workspace 9",
    group: "Workspaces",
    binding: { key: "9", mod: true, nonMac: { mod: false, alt: true } },
    source: "ferryx",
  },
  {
    id: "terminal.splitRight",
    title: "Split terminal right",
    group: "Terminal Panes",
    binding: { key: "d", mod: true },
    source: "original",
  },
  {
    id: "terminal.splitDown",
    title: "Split terminal down",
    group: "Terminal Panes",
    binding: { key: "d", mod: true, shift: true },
    source: "original",
  },
  {
    id: "terminal.unsplit",
    title: "Close split view",
    group: "Terminal Panes",
    binding: { key: "d", mod: true, alt: true },
    aliases: [{ key: "w", mod: true, shift: true }],
    source: "ferryx",
  },
  {
    id: "terminal.togglePaneExpanded",
    title: "Maximize pane",
    group: "Terminal Panes",
    binding: { key: "d", mod: true, shift: true, alt: true },
    source: "ferryx",
  },
  {
    id: "terminal.focusNext",
    title: "Focus next terminal pane",
    group: "Terminal Panes",
    binding: { key: "]", mod: true },
    source: "original",
  },
  {
    id: "terminal.focusPrevious",
    title: "Focus previous terminal pane",
    group: "Terminal Panes",
    binding: { key: "[", mod: true },
    source: "original",
  },
  {
    id: "terminal.focusLeft",
    title: "Focus terminal pane to the left",
    group: "Terminal Panes",
    binding: { key: "ArrowLeft", mod: true, alt: true },
    source: "ferryx",
  },
  {
    id: "terminal.focusRight",
    title: "Focus terminal pane to the right",
    group: "Terminal Panes",
    binding: { key: "ArrowRight", mod: true, alt: true },
    source: "ferryx",
  },
  {
    id: "terminal.focusUp",
    title: "Focus terminal pane above",
    group: "Terminal Panes",
    binding: { key: "ArrowUp", mod: true, alt: true },
    source: "ferryx",
  },
  {
    id: "terminal.focusDown",
    title: "Focus terminal pane below",
    group: "Terminal Panes",
    binding: { key: "ArrowDown", mod: true, alt: true },
    source: "ferryx",
  },
  {
    id: "terminal.resizeLeft",
    title: "Resize terminal pane left",
    group: "Terminal Panes",
    binding: { key: "ArrowLeft", mod: true, control: true, nonMac: { mod: false, control: false, alt: true, shift: true } },
    source: "ferryx",
  },
  {
    id: "terminal.resizeRight",
    title: "Resize terminal pane right",
    group: "Terminal Panes",
    binding: { key: "ArrowRight", mod: true, control: true, nonMac: { mod: false, control: false, alt: true, shift: true } },
    source: "ferryx",
  },
  {
    id: "terminal.resizeUp",
    title: "Resize terminal pane up",
    group: "Terminal Panes",
    binding: { key: "ArrowUp", mod: true, control: true, nonMac: { mod: false, control: false, alt: true, shift: true } },
    source: "ferryx",
  },
  {
    id: "terminal.resizeDown",
    title: "Resize terminal pane down",
    group: "Terminal Panes",
    binding: { key: "ArrowDown", mod: true, control: true, nonMac: { mod: false, control: false, alt: true, shift: true } },
    source: "ferryx",
  },
  {
    id: "terminal.search",
    title: "Find in terminal",
    group: "Terminal Panes",
    // Bare Ctrl+F belongs to readline while the terminal owns focus off macOS.
    binding: { key: "f", mod: true, nonMac: { shift: true } },
    // Preserve the old chord outside terminals; the yield policy still protects the shell.
    aliases: [{ key: "f", mod: true }],
    source: "original",
  },
  {
    id: "terminal.copyMode",
    title: "Toggle terminal copy mode",
    group: "Terminal Panes",
    // Mod+Shift+Space (Cmd on macOS, Ctrl elsewhere); the earlier Mod+Shift+X chord stays an alias.
    binding: { key: "Space", mod: true, shift: true },
    aliases: [{ key: "x", mod: true, shift: true }],
    source: "ferryx",
  },
  {
    id: "terminal.previousPrompt",
    title: "Jump to previous prompt",
    group: "Terminal Panes",
    binding: { key: "ArrowUp", mod: true, nonMac: { shift: true } },
    menuAccelerator: false,
    source: "ferryx",
  },
  {
    id: "terminal.nextPrompt",
    title: "Jump to next prompt",
    group: "Terminal Panes",
    binding: { key: "ArrowDown", mod: true, nonMac: { shift: true } },
    menuAccelerator: false,
    source: "ferryx",
  },
  {
    id: "terminal.restart",
    title: "Restart terminal pane",
    group: "Terminal Panes",
    binding: { key: "r", mod: true, shift: true },
    source: "ferryx",
  },
  {
    id: "pane.toggleChatView",
    title: "Toggle chat and terminal view",
    group: "Terminal Panes",
    binding: { key: "m", mod: true, shift: true },
    source: "ferryx",
  },
  {
    id: "voice.dictate",
    title: "Toggle voice dictation",
    group: "Terminal Panes",
    binding: { key: "Space", alt: true, shift: true },
    palette: { include: true, keepsFocus: true },
    when: "hasActiveTab",
    source: "ferryx",
  },
  {
    id: "sidebar.left.toggle",
    title: "Toggle sidebar",
    group: "Global",
    binding: { key: "b", mod: true },
    palette: { include: true, keepsFocus: true },
    source: "original",
  },
  {
    id: "project.add",
    title: "Add project",
    group: "Global",
    binding: { key: "o", mod: true },
    aliases: [{ key: "n", mod: true }],
    source: "ferryx",
  },
  {
    id: "commandPalette.open",
    title: "Open command palette",
    group: "Global",
    binding: { key: "k", mod: true },
    aliases: [{ key: "p", mod: true }],
    source: "ferryx",
  },
  {
    // Desktop only: App registers no handler outside the Tauri shell, so the chord stays inert.
    id: "window.new",
    title: "New window",
    group: "Global",
    binding: { key: "n", mod: true, shift: true },
    source: "ferryx",
  },
  {
    id: "settings.toggle",
    title: "Toggle settings",
    group: "Global",
    binding: { key: ",", mod: true },
    source: "original",
  },
  {
    id: "appearance.cycleTheme",
    title: "Cycle theme",
    group: "Appearance",
    binding: { key: "a", mod: true, alt: true },
    source: "ferryx",
  },
  {
    id: "appearance.openSettings",
    title: "Open appearance settings",
    group: "Appearance",
    binding: { key: "a", mod: true, alt: true, shift: true },
    source: "ferryx",
  },
  {
    id: "notifications.toggle",
    title: "Show supervisor",
    group: "Global",
    // Mod+Shift+N moved to "window.new" (multi-window); Mod+Shift+I was already the alias.
    binding: { key: "i", mod: true, shift: true },
    source: "ferryx",
  },
  {
    id: "zoom.in",
    title: "Zoom in terminal",
    group: "View",
    binding: { key: "=", mod: true },
    aliases: [{ key: "+", mod: true, shift: true }],
    palette: { include: true, keepsFocus: true },
    source: "original",
  },
  {
    id: "zoom.out",
    title: "Zoom out terminal",
    group: "View",
    binding: { key: "-", mod: true },
    palette: { include: true, keepsFocus: true },
    source: "original",
  },
  {
    id: "zoom.reset",
    title: "Reset terminal zoom",
    group: "View",
    binding: { key: "0", mod: true },
    palette: { include: true, keepsFocus: true },
    source: "original",
  },
  // Activity Bar modes. The chords avoid every reserved neighbour on purpose: macOS Cmd+Shift+3/4/5
  // is the system screenshot row, Cmd+1..9 is `workspace.select*` and Ctrl+1..9 is `tab.select*`,
  // and the `terminal-first` preset parks workspaces on Alt+Shift+digit. That leaves Ctrl+Cmd+digit
  // on macOS and Ctrl+Alt+Shift+digit elsewhere, neither of which any other action claims.
  {
    id: "activity.mode1",
    title: "Switch to Supervisor mode",
    group: "Global",
    binding: { key: "1", mod: true, control: true, nonMac: { mod: false, alt: true, shift: true } },
    source: "ferryx",
  },
  {
    id: "activity.mode2",
    title: "Switch to Worktrees mode",
    group: "Global",
    binding: { key: "2", mod: true, control: true, nonMac: { mod: false, alt: true, shift: true } },
    source: "ferryx",
  },
  {
    id: "activity.mode3",
    title: "Switch to Browser mode",
    group: "Global",
    binding: { key: "3", mod: true, control: true, nonMac: { mod: false, alt: true, shift: true } },
    source: "ferryx",
  },
  {
    id: "activity.mode4",
    title: "Switch to Remote Desktop mode",
    group: "Global",
    binding: { key: "4", mod: true, control: true, nonMac: { mod: false, alt: true, shift: true } },
    source: "ferryx",
  },
  {
    id: "activity.mode5",
    title: "Switch to Mail mode",
    group: "Global",
    binding: { key: "5", mod: true, control: true, nonMac: { mod: false, alt: true, shift: true } },
    source: "ferryx",
  },
  {
    id: "global.summonFerryx",
    title: "Show or hide Ferryx",
    group: "Global",
    binding: { key: "" },
    when: "isDesktop",
    palette: { include: false },
    source: "ferryx",
  },
  {
    id: "help.showShortcuts",
    title: "Show keyboard shortcuts",
    group: "Global",
    // No bare `?` alias: a modifier-less chord would hijack typing in terminals and text fields.
    binding: { key: "/", mod: true },
    menu: { section: "Help", order: 0 },
    source: "ferryx",
  },
] satisfies ShortcutDefinition[]).map((entry, order): ShortcutDefinition => {
  const shortcut: ShortcutDefinition = entry;
  const section: MenuSection = shortcut.id.startsWith("terminal.") || shortcut.id.startsWith("pane.") || shortcut.id.startsWith("voice.") ? "Session"
    : shortcut.group === "Workspaces" ? "Worktree"
    : shortcut.id === "window.new" ? "Window"
    : shortcut.group === "View" || shortcut.group === "Appearance" || shortcut.id.startsWith("activity.") ? "View"
    : shortcut.id.startsWith("browser.") ? "Edit" : "File";
  // Browser chords act on the tab they address (Browser mode's tab on screen, else the layout's
  // focused browser pane), so the hidden worktree layout's active tab must not disable them.
  const when: ShortcutEnableKey | undefined = shortcut.id === "window.new" ? "isDesktop"
    : shortcut.id.startsWith("browser.") ? "hasBrowserTarget"
    : shortcut.id === "tab.close" || shortcut.id === "tab.duplicate" ? "hasActiveTab"
    : /^tab\.(?:next|previous|moveLeft|moveRight)$/.test(shortcut.id) ? "hasMultipleTabs"
    : shortcut.id === "terminal.splitRight" || shortcut.id === "terminal.splitDown" ? "canSplitActiveLeaf"
    : shortcut.id.startsWith("terminal.") || shortcut.id.startsWith("pane.") ? "hasActiveWorktree" : undefined;
  const defaultPaletteInclude = !/^(?:tab|workspace)\.select[1-9]$/.test(shortcut.id);
  return {
    ...shortcut,
    // The global summon hotkey is an OS-level registration configured in Settings, not a menu item.
    menu: shortcut.id === "global.summonFerryx" ? undefined : { section, order, ...shortcut.menu },
    palette: { include: defaultPaletteInclude, ...shortcut.palette },
    when: shortcut.when ?? when,
    handledByNativeMenu: shortcut.id !== "global.summonFerryx",
  };
});

/** Sparse user remaps: a binding replaces the primary chord and drops aliases; `null` unbinds. */
export type ShortcutOverrideMap = Partial<Record<ShortcutActionId, ShortcutBinding | null>>;

const NO_OVERRIDES: ShortcutOverrideMap = Object.freeze({});

/**
 * Named binding sets picked in Settings. `default` is the registry above. `terminal-first`
 * (Windows/Linux only; macOS always resolves `default`) leaves Ctrl+digit, Ctrl+Tab,
 * Ctrl+Shift+Tab and Ctrl+PageUp/PageDown to the terminal and moves those actions to Alt-based
 * chords under the same action ids. Sparse user overrides apply on top of either preset.
 */
export type ShortcutPreset = "default" | "terminal-first";

export const SHORTCUT_PRESETS: readonly ShortcutPreset[] = ["default", "terminal-first"];

type PresetBindings = { readonly binding: ShortcutBinding; readonly aliases?: readonly ShortcutBinding[] };

const PRESET_DIGITS = ["1", "2", "3", "4", "5", "6", "7", "8", "9"] as const;

/**
 * The `terminal-first` replacements; ids not listed keep their default bindings. The Ctrl chords
 * stay as aliases so they still work outside a terminal; inside `.terminal-host` the yield
 * predicate hands them to the PTY instead.
 */
export const TERMINAL_FIRST_BINDINGS: Readonly<Partial<Record<ShortcutActionId, PresetBindings>>> = {
  ...Object.fromEntries(PRESET_DIGITS.map((digit) => [
    `tab.select${digit}`,
    { binding: { key: digit, alt: true }, aliases: [{ key: digit, control: true }] },
  ])),
  // Alt+digit now selects tabs, so workspaces move to Alt+Shift+digit.
  ...Object.fromEntries(PRESET_DIGITS.map((digit) => [`workspace.select${digit}`, { binding: { key: digit, alt: true, shift: true } }])),
  "tab.next": {
    binding: { key: "PageDown", alt: true },
    aliases: [{ key: "]", mod: true, shift: true }, { key: "PageDown", control: true }, { key: "Tab", control: true }],
  },
  "tab.previous": {
    binding: { key: "PageUp", alt: true },
    aliases: [{ key: "[", mod: true, shift: true }, { key: "PageUp", control: true }, { key: "Tab", control: true, shift: true }],
  },
};

/** The preset's replacement table, or null when the platform/preset keeps the defaults. */
export function shortcutPresetLayer(
  preset: ShortcutPreset,
  isMac: boolean,
): Readonly<Partial<Record<ShortcutActionId, PresetBindings>>> | null {
  if (isMac || preset !== "terminal-first") return null;
  return TERMINAL_FIRST_BINDINGS;
}

/** The live registry: defaults with the preset, then user overrides, applied and unbound actions removed. */
export function resolvedShortcuts(
  overrides: ShortcutOverrideMap = NO_OVERRIDES,
  preset: ShortcutPreset = "default",
  isMac = detectMacPlatform(),
  isTauriRuntime = defaultNativeShortcutRuntime(),
): readonly ShortcutDefinition[] {
  const layer = shortcutPresetLayer(preset, isMac);
  if (isTauriRuntime && !layer && Object.keys(overrides).length === 0) return SHORTCUTS;
  const resolved: ShortcutDefinition[] = [];
  for (const original of SHORTCUTS) {
    const replacement = layer?.[original.id];
    let shortcut: ShortcutDefinition = original;
    if (replacement) {
      const { aliases: _presetAliases, ...base } = original;
      shortcut = replacement.aliases
        ? { ...base, binding: replacement.binding, aliases: replacement.aliases }
        : { ...base, binding: replacement.binding };
    }
    if (!Object.prototype.hasOwnProperty.call(overrides, shortcut.id)) {
      resolved.push(shortcut);
      continue;
    }
    const binding = overrides[shortcut.id];
    if (!binding) continue;
    const { aliases: _aliases, ...rest } = shortcut;
    resolved.push({ ...rest, binding, overridden: true });
  }
  return isTauriRuntime ? resolved : webPresetLayer(resolved, isMac);
}

function defaultNativeShortcutRuntime(): boolean {
  // SSR and unit-test process hosts retain the platform registry. Real web clients have no process host.
  return isDesktopShell(isTauri()) || getRuntimeProcessPlatform() !== null;
}

/** Browser-owned chords must never survive as primary bindings or aliases in the web client. */
export function webPresetLayer(shortcuts: readonly ShortcutDefinition[], isMac = detectMacPlatform()): readonly ShortcutDefinition[] {
  const reserved = (raw: ShortcutBinding) => {
    const b = resolveBinding(raw, isMac);
    return Boolean((b.mod || (!isMac && b.control)) && !(isMac && b.control) && !b.alt
      && ("wtnrl0123456789".includes(b.key.toLowerCase()) || b.key === "Tab" || b.key === "PageUp" || b.key === "PageDown"));
  };
  return shortcuts.map((shortcut) => {
    const binding = resolveBinding(shortcut.binding, isMac);
    // Tab digits move to Alt+Shift+N and workspace digits to Ctrl+Alt+N, which keeps both clear of
    // terminal-first's Alt(+Shift)+N and of activity.modeN (Ctrl+Cmd+N on macOS, Ctrl+Alt+Shift+N elsewhere).
    const webBinding = shortcut.webBinding ?? (!reserved(binding) ? binding
      : shortcut.id.startsWith("workspace.") ? { key: binding.key, alt: true, control: true }
      : { key: binding.key, alt: true, shift: true, control: Boolean(binding.shift) });
    return { ...shortcut, binding: webBinding, aliases: shortcut.aliases?.filter((alias) => !reserved(alias)) };
  });
}

export function isShortcutEnabled(shortcut: ShortcutDefinition, context: ShortcutCommandContext): boolean {
  return !shortcut.when || context[shortcut.when] === true;
}

export type NativeMenuItemSpec = {
  readonly id: ShortcutActionId;
  readonly label: string;
  readonly enabled: boolean;
  readonly shortcut?: string;
  readonly role?: string;
};
export type NativeMenuSectionSpec = { readonly label: MenuSection; readonly items: readonly NativeMenuItemSpec[] };

const ACCELERATOR_KEY_NAMES: Readonly<Record<string, string>> = {
  " ": "Space",
  ",": "Comma",
  "/": "Slash",
  "=": "Equal",
  "+": "Equal",
  "-": "Minus",
  "[": "BracketLeft",
  "]": "BracketRight",
  ArrowLeft: "Left",
  ArrowRight: "Right",
  ArrowUp: "Up",
  ArrowDown: "Down",
};

/** Formats a binding in Tauri/muda native menu accelerator syntax (e.g. `CmdOrCtrl+Shift+B`). */
export function formatBindingAccelerator(
  rawBinding: ShortcutBinding,
  isMac = detectMacPlatform(),
): string | undefined {
  const binding = resolveBinding(rawBinding, isMac);
  if (!binding.key) return undefined;
  return [
    binding.mod ? "CmdOrCtrl" : null,
    binding.control && !(binding.mod && !isMac) ? "Ctrl" : null,
    binding.alt ? "Alt" : null,
    binding.shift ? "Shift" : null,
    ACCELERATOR_KEY_NAMES[binding.key] ??
      (binding.key.length === 1 ? binding.key.toUpperCase() : binding.key),
  ]
    .filter(Boolean)
    .join("+");
}

export function buildNativeMenuTable(resolved: readonly ShortcutDefinition[], context: ShortcutCommandContext): NativeMenuSectionSpec[] {
  const sections: MenuSection[] = ["File", "Edit", "View", "Session", "Worktree", "Window", "Help"];
  const isMac = context.isMac ?? detectMacPlatform();
  return sections.map((label) => ({ label, items: resolved.filter((s) => s.menu?.section === label)
    .sort((a, b) => (a.menu?.order ?? 0) - (b.menu?.order ?? 0))
    .map((shortcut) => ({
      id: shortcut.id,
      label: shortcut.menu?.label ?? shortcut.title,
      enabled: isShortcutEnabled(shortcut, context),
      role: shortcut.menu?.role,
      shortcut: shortcut.menuAccelerator === false ? undefined : formatBindingAccelerator(shortcut.binding, isMac),
    })) }));
}

export function buildPaletteCommandsFromRegistry(resolved: readonly ShortcutDefinition[], context: ShortcutCommandContext, handlers: ShortcutHandlers) {
  return resolved.filter((shortcut) => shortcut.palette?.include !== false).map((shortcut) => ({
    id: shortcut.id, title: shortcut.title, label: shortcut.title, group: shortcut.palette?.group ?? shortcut.group,
    shortcut: shortcut.binding.key ? formatBindingLabel(shortcut.binding, context.isMac) : "",
    enabled: isShortcutEnabled(shortcut, context) && Boolean(handlers[shortcut.id]),
    keepsFocus: shortcut.palette?.keepsFocus,
    execute: () => {
      if (isShortcutEnabled(shortcut, context)) handlers[shortcut.id]?.();
    },
  }));
}

export function buildShortcutHelpGroups(resolved: readonly ShortcutDefinition[], isMac: boolean, isWeb: boolean) {
  const shortcuts = isWeb ? webPresetLayer(resolved, isMac) : resolved;
  return [...new Set(shortcuts.map((s) => s.group))].map((group) => ({ group,
    shortcuts: shortcuts.filter((s) => s.group === group).map((shortcut) => ({
      id: shortcut.id, title: shortcut.title, label: shortcut.binding.key ? formatBindingLabel(shortcut.binding, isMac) : "",
      aliases: shortcut.aliases?.map((alias) => formatBindingLabel(alias, isMac)) ?? [],
      overridden: shortcut.overridden === true,
      conflict: Boolean(shortcut.binding.key) && shortcuts.some((other) => other.id !== shortcut.id && !surfacesAreExclusive(shortcut.id, other.id)
        && effectiveChord(other.binding, isMac) === effectiveChord(shortcut.binding, isMac)),
    })),
  }));
}

/** Opposite sources within one accelerator delivery are consumed once; repeated same-source presses stay live. */
export function createShortcutDispatcher(handlers: ShortcutHandlers, now: () => number = () => performance.now()) {
  const deliveries = new Map<ShortcutActionId, { source: "keydown" | "menu"; at: number }>();
  return (id: ShortcutActionId, source: "keydown" | "menu", enabled = true) => {
    const handler = handlers[id];
    if (!handler || !enabled) return false;
    const at = now();
    const previous = deliveries.get(id);
    if (previous && previous.source !== source && at - previous.at >= 0 && at - previous.at < 50) {
      deliveries.delete(id);
      return false;
    }
    deliveries.set(id, { source, at });
    handler();
    return true;
  };
}

function resolvedShortcut(
  id: ShortcutActionId,
  overrides: ShortcutOverrideMap,
  preset: ShortcutPreset,
  isMac: boolean,
): ShortcutDefinition | undefined {
  return resolvedShortcuts(overrides, preset, isMac).find((shortcut) => shortcut.id === id);
}

export type ReservedChord = {
  readonly id: string;
  readonly title: string;
  readonly binding: ShortcutBinding;
  readonly platform: "mac" | "nonMac" | "all";
};

/**
 * Chords no action may be remapped onto: the terminal clipboard chords handled in
 * NativeTerminalPane (isPasteShortcut / isCopyShortcut) and the predefined macOS app-menu
 * items (Quit, Hide, Minimize). These stay fixed and are not themselves remappable.
 */
export const RESERVED_CHORDS: readonly ReservedChord[] = [
  { id: "clipboard.copy", title: "Copy", binding: { key: "c", mod: true }, platform: "mac" },
  { id: "clipboard.paste", title: "Paste", binding: { key: "v", mod: true }, platform: "mac" },
  { id: "clipboard.pasteShift", title: "Paste", binding: { key: "v", mod: true, shift: true }, platform: "mac" },
  { id: "clipboard.copyTerminal", title: "Copy", binding: { key: "c", control: true, shift: true }, platform: "all" },
  { id: "clipboard.pasteTerminal", title: "Paste", binding: { key: "v", control: true }, platform: "nonMac" },
  { id: "clipboard.pasteTerminalShift", title: "Paste", binding: { key: "v", control: true, shift: true }, platform: "nonMac" },
  { id: "clipboard.pasteInsert", title: "Paste", binding: { key: "Insert", shift: true }, platform: "all" },
  { id: "menu.quit", title: "Quit Ferryx", binding: { key: "q", mod: true }, platform: "mac" },
  { id: "menu.hide", title: "Hide Ferryx", binding: { key: "h", mod: true }, platform: "mac" },
  { id: "menu.hideOthers", title: "Hide Others", binding: { key: "h", mod: true, alt: true }, platform: "mac" },
  { id: "menu.minimize", title: "Minimize", binding: { key: "m", mod: true }, platform: "mac" },
];

export type ShortcutConflict =
  | { readonly kind: "action"; readonly actionId: ShortcutActionId; readonly title: string }
  | { readonly kind: "reserved"; readonly chord: ReservedChord };

/** Terminal actions App disables while a browser surface owns shortcuts, so they may share browser chords. */
const BROWSER_EXCLUSIVE_TERMINAL_ACTIONS = new Set<ShortcutActionId>([
  "terminal.focusNext",
  "terminal.focusPrevious",
  "terminal.search",
  "terminal.splitRight",
  "terminal.restart",
  "zoom.in",
  "zoom.out",
  "zoom.reset",
]);

function surfacesAreExclusive(a: ShortcutActionId, b: ShortcutActionId): boolean {
  return (a.startsWith("browser.") && BROWSER_EXCLUSIVE_TERMINAL_ACTIONS.has(b))
    || (b.startsWith("browser.") && BROWSER_EXCLUSIVE_TERMINAL_ACTIONS.has(a));
}

function effectiveChord(rawBinding: ShortcutBinding, isMac: boolean): string {
  const binding = resolveBinding(rawBinding, isMac);
  const key = binding.key === "+" ? "=" : binding.key === " " ? "Space" : normalizeKey(binding.key);
  return [
    binding.mod && isMac ? "meta" : "",
    binding.control || (binding.mod && !isMac) ? "ctrl" : "",
    binding.alt ? "alt" : "",
    binding.shift ? "shift" : "",
    key,
  ].join("|");
}

/**
 * Who already owns `binding` if `actionId` were bound to it: another live action (primary or
 * alias, with `overrides` applied) or a reserved clipboard/menu chord. `null` means it is free.
 */
export function findConflict(
  actionId: ShortcutActionId,
  binding: ShortcutBinding,
  overrides: ShortcutOverrideMap = NO_OVERRIDES,
  isMac = detectMacPlatform(),
  preset: ShortcutPreset = "default",
): ShortcutConflict | null {
  const chord = effectiveChord(binding, isMac);
  const reserved = RESERVED_CHORDS.find((candidate) =>
    (candidate.platform === "all" || (candidate.platform === "mac") === isMac)
    && effectiveChord(candidate.binding, isMac) === chord);
  if (reserved) return { kind: "reserved", chord: reserved };
  for (const shortcut of resolvedShortcuts(overrides, preset, isMac)) {
    if (shortcut.id === actionId || surfacesAreExclusive(actionId, shortcut.id)) continue;
    // Browser actions fire only while a browser tab owns shortcuts and there deliberately
    // pre-empt app/terminal chords (browser.print over the palette's Mod+P, bookmarkPage over
    // Mod+D), so they shadow a non-browser action in that tab instead of taking its chord.
    if (shortcut.id.startsWith("browser.") && !actionId.startsWith("browser.")) continue;
    if ([shortcut.binding, ...(shortcut.aliases ?? [])].some((candidate) => effectiveChord(candidate, isMac) === chord)) {
      return { kind: "action", actionId: shortcut.id, title: shortcut.title };
    }
  }
  return null;
}

export function resolveBinding(binding: ShortcutBinding, isMac: boolean): ShortcutBinding {
  const { nonMac, ...base } = binding;
  return isMac ? base : { ...base, ...nonMac };
}

export function formatBindingLabel(rawBinding: ShortcutBinding, isMac = detectMacPlatform()): string {
  const binding = resolveBinding(rawBinding, isMac);
  const key = displayKey(binding.key);
  if (isMac) {
    return `${binding.mod ? "⌘" : ""}${binding.control ? "⌃" : ""}${binding.alt ? "⌥" : ""}${binding.shift ? "⇧" : ""}${key}`;
  }

  return [
    binding.mod || binding.control ? "Ctrl" : null,
    binding.alt ? "Alt" : null,
    binding.shift ? "Shift" : null,
    key,
  ]
    .filter(Boolean)
    .join("+");
}

export function shortcutLabel(
  id: ShortcutActionId,
  isMac = detectMacPlatform(),
  overrides: ShortcutOverrideMap = NO_OVERRIDES,
  preset: ShortcutPreset = "default",
): string {
  const shortcut = resolvedShortcut(id, overrides, preset, isMac);
  if (!shortcut) return "";
  return formatBindingLabel(shortcut.binding, isMac);
}

export function shortcutAccelerator(
  id: ShortcutActionId,
  isMac = detectMacPlatform(),
  overrides: ShortcutOverrideMap = NO_OVERRIDES,
  preset: ShortcutPreset = "default",
): string | undefined {
  const shortcut = resolvedShortcut(id, overrides, preset, isMac);
  if (!shortcut) return undefined;
  return formatBindingAccelerator(shortcut.binding, isMac);
}

export function shortcutAliasesLabels(
  id: ShortcutActionId,
  isMac = detectMacPlatform(),
  overrides: ShortcutOverrideMap = NO_OVERRIDES,
  preset: ShortcutPreset = "default",
): string[] {
  const shortcut = resolvedShortcut(id, overrides, preset, isMac);
  if (!shortcut?.aliases?.length) return [];
  const primary = formatBindingLabel(shortcut.binding, isMac);
  // Platform-specific primary bindings can coincide with a compatibility alias.
  return shortcut.aliases.map((alias) => formatBindingLabel(alias, isMac)).filter((label) => label !== primary);
}

/**
 * Marks the surfaces whose text fields keep the Browser-mode tab chords, as a browser's omnibox
 * does: the Maho Command Bar and the address fields. Any other app field (Settings, Create
 * Space, Space rename) types the chord instead. A marked dialog also never counts as a modal
 * that blocks the Maho tab routes (see [`isBrowserModeBlockedByModal`]).
 */
export const MAHO_TAB_CHORDS_ATTRIBUTE = "data-maho-tab-chords";
const MAHO_TAB_CHORDS_SELECTOR = `[${MAHO_TAB_CHORDS_ATTRIBUTE}]`;

/** Mod+T (new tab) and Mod+W (close tab); Mod+L is `browser.focusAddress`, already let through. */
const BROWSER_MODE_EDITABLE_ACTIONS: ReadonlySet<ShortcutActionId> = new Set(["tab.newTerminal", "tab.close"]);

/**
 * Marks a dialog-role surface that is not a modal: an in-flow prompt or card the user can work
 * around (site permission bar, star toast, agent and vault approval cards, the drawer's Create
 * Space and Space edit panes). It does not block the Browser-mode tab chords.
 *
 * A separate marker, not `data-native-terminal-yield="off"`: the approval cards must keep
 * yielding (hiding the native page under them), and the star toast opts out of yielding while
 * carrying this marker too. Nor `aria-modal`: Settings renders `aria-modal={false}`.
 */
export const MAHO_NONMODAL_ATTRIBUTE = "data-maho-nonmodal";

/**
 * Whether a real app modal is open over Browser mode: a visible dialog or alertdialog that is
 * neither a Maho tab-chord surface nor marked [`MAHO_NONMODAL_ATTRIBUTE`] (Settings, the command
 * palette, app dialogs). While one is, Browser mode drops its tab routes, so Cmd/Ctrl+W cannot
 * close the Maho tab hidden behind it from any path: DOM chord, macOS menu event or a native
 * guest chord. It reads the DOM on every call, so the routes recover as soon as the modal closes.
 */
export function isBrowserModeBlockedByModal(doc: Document = document): boolean {
  for (const dialog of doc.querySelectorAll('[role="dialog"], [role="alertdialog"]')) {
    if (dialog.closest(`${MAHO_TAB_CHORDS_SELECTOR}, [${MAHO_NONMODAL_ATTRIBUTE}]`)) continue;
    if (dialog.closest('[aria-hidden="true"], [hidden]')) continue;
    return true;
  }
  return false;
}

export function isRemoteDesktopCapturingKeys(
  doc: Document | undefined = typeof document !== "undefined" ? document : undefined,
): boolean {
  if (!doc) return false;
  if (doc.activeElement instanceof Element && doc.activeElement.closest("[data-rd-capture-keys='true']") !== null) {
    return true;
  }
  const fullscreenCapture = doc.querySelector("[data-rd-fullscreen-capture='true']");
  if (!fullscreenCapture) return false;
  const active = doc.activeElement;
  if (active instanceof Element && active !== doc.body && active !== doc.documentElement) {
    if (
      active.closest('[role="dialog"], [role="alertdialog"], [role="menu"], [data-shortcut-recorder]') !== null
      || (active instanceof HTMLElement && (active.isContentEditable || active.tagName === "INPUT" || active.tagName === "TEXTAREA" || active.tagName === "SELECT"))
    ) {
      return false;
    }
  }
  return true;
}

export function useShortcuts(
  handlers: Partial<Record<ShortcutActionId, () => void>>,
  options: { isMac?: boolean; overrides?: ShortcutOverrideMap; preset?: ShortcutPreset; browserMode?: boolean;
    context?: ShortcutCommandContext; isTauriRuntime?: boolean; now?: () => number } = {},
) {
  const isMac = options.isMac ?? detectMacPlatform();
  const overrides = options.overrides ?? NO_OVERRIDES;
  const preset = options.preset ?? "default";
  const browserMode = options.browserMode ?? false;
  const context = options.context;
  const nativeRuntime = options.isTauriRuntime ?? defaultNativeShortcutRuntime();
  const now = options.now;

  useEffect(() => {
    const registration = ++shortcutRegistration;
    const shortcuts = resolvedShortcuts(overrides, preset, isMac, nativeRuntime);
    const dispatch = createShortcutDispatcher(handlers, now);
    const enabled = (shortcut: ShortcutDefinition) => !context || isShortcutEnabled(shortcut, context);
    const handleMenu = (event: Event) => {
      if (!(event instanceof CustomEvent) || typeof event.detail !== "object" || event.detail === null) return;
      // A remote desktop pane capturing keys sends menu chords to the remote host.
      if (isRemoteDesktopCapturingKeys()) return;
      const id: unknown = event.detail.id;
      const force = event.detail.force === true;
      const shortcut =
        shortcuts.find((candidate) => candidate.id === id) ??
        (force ? SHORTCUTS.find((candidate) => candidate.id === id && candidate.id !== "global.summonFerryx") : undefined);
      if (shortcut && (shortcut.handledByNativeMenu || force)) {
        dispatch(shortcut.id, "menu", enabled(shortcut));
      }
    };
    let disposed = false;
    let unlistenMenu: UnlistenFn | undefined;
    if (isDesktopShell(isTauri())) {
      void listen<{ id: string }>("ferryx://menu-action", (event) => {
        if (isRemoteDesktopCapturingKeys()) return;
        const shortcut = shortcuts.find((candidate) => candidate.id === event.payload.id);
        if (!disposed && shortcut?.handledByNativeMenu) dispatch(shortcut.id, "menu", enabled(shortcut));
      }, { target: currentWindowLabel() }).then((unlisten) => {
        if (disposed) unlisten();
        else unlistenMenu = unlisten;
      }).catch((error: unknown) => {
        console.warn("Failed to listen for shortcut menu actions", error);
      });
    }
    switchDebug("shortcut.hook.register", { registration, isMac, ...shortcutContext(),
      enabled: shortcuts.filter(({ id }) => handlers[id]).map(({ id }) => id),
      disabled: shortcuts.filter(({ id }) => !handlers[id]).map(({ id }) => id) });
    const handleKeyDown = (event: KeyboardEvent) => {
      const chord = shortcutChord(event);
      const trace = (stage: string, details: Record<string, unknown> = {}) => {
        if (chord) switchDebug(`shortcut.hook.${stage}`, { registration, isMac, ...chord, ...details });
      };
      trace("receipt");
      // A chord a higher-priority surface already claimed (the Browser-mode router opens the Maho
      // switcher on bare Ctrl+Tab / Ctrl+PageUp/PageDown before this runs) must not also fire an
      // app action.
      if (event.defaultPrevented) {
        trace("reject", { reason: "already-handled" });
        return;
      }
      // The Settings shortcut recorder captures raw chords; dispatching app actions while the
      // user records (e.g. Mod+, closing Settings, Mod+K opening the palette) would hijack it.
      if (event.target instanceof Element && event.target.closest("[data-shortcut-recorder]")) {
        trace("reject", { reason: "shortcut-recorder" });
        return;
      }
      if (
        (event.target instanceof Element && event.target.closest("[data-rd-capture-keys='true']"))
        || isRemoteDesktopCapturingKeys()
      ) {
        trace("reject", { reason: "remote-desktop-capture" });
        return;
      }
      for (const shortcut of shortcuts) {
        const handler = handlers[shortcut.id];
        if (!handler || !enabled(shortcut) || !shortcut.binding.key) {
          trace("reject", { action: shortcut.id, reason: "handler-disabled" });
          continue;
        }

        const matches =
          matchesBinding(event, shortcut.binding, isMac) ||
          Boolean(shortcut.aliases?.some((alias) => matchesBinding(event, alias, isMac)));

        if (!matches) {
          const reason = event.isComposing || event.keyCode === 229 || event.key === "Process" || event.key === "Dead"
            ? "ime" : event.getModifierState("AltGraph") ? "alt-graph" : "binding-mismatch";
          trace("reject", { action: shortcut.id, reason, binding: shortcut.binding, aliases: shortcut.aliases });
          continue;
        }
        trace("match", { action: shortcut.id });
        // A chord without Ctrl/Cmd/Alt (`?`, Shift+letter, a bare key) is typing: never claim it from a
        // terminal or a text field, whatever the binding or the action's editable-target exemption.
        if (!event.ctrlKey && !event.metaKey && !event.altKey
          && (isEditableTarget(event.target) || isTerminalTarget(event.target))) {
          trace("reject", { action: shortcut.id, reason: "unmodified-typing-target" });
          continue;
        }
        if (shouldYieldControlLetterToTerminal(event, isMac, preset)) {
          trace("reject", { action: shortcut.id, reason: "terminal-control-letter" });
          continue;
        }
        const inDialogTarget =
          event.target instanceof Element &&
          event.target.closest('[role="dialog"], [role="alertdialog"]') !== null;
        if (
          isEditableTarget(event.target) &&
          !isTerminalTarget(event.target) &&
          shortcut.id !== "commandPalette.open" &&
          !shortcut.id.startsWith("browser.") &&
          !shortcut.id.startsWith("activity.") &&
          shortcut.id !== "settings.toggle" &&
          shortcut.id !== "notifications.toggle" &&
          !(shortcut.id === "voice.dictate" && !inDialogTarget) &&
          !(browserMode && BROWSER_MODE_EDITABLE_ACTIONS.has(shortcut.id) && isMahoTabChordTarget(event.target))
        ) {
          trace("reject", { action: shortcut.id, reason: "editable-target" });
          continue;
        }
        event.preventDefault();
        // Toggle chords must act once while held. Other actions (tab stepping, zoom) are meant to repeat.
        if (
          event.repeat &&
          (shortcut.id === "commandPalette.open" ||
            shortcut.id === "terminal.restart" ||
            shortcut.id === "voice.dictate")
        ) {
          return;
        }
        traceShortcutAction(shortcut.id, () => dispatch(shortcut.id, "keydown"), { registration, source: "keydown" });
        return;
      }
      trace("unhandled");
    };

    window.addEventListener("keydown", handleKeyDown, true);
    window.addEventListener("ferryx://menu-action", handleMenu);
    return () => {
      disposed = true;
      unlistenMenu?.();
      window.removeEventListener("keydown", handleKeyDown, true);
      window.removeEventListener("ferryx://menu-action", handleMenu);
      switchDebug("shortcut.hook.unregister", { registration });
    };
  }, [browserMode, handlers, isMac, overrides, preset, context, nativeRuntime, now]);
}

export function isMacShortcutPlatform() {
  return detectMacPlatform();
}

/** Activity Bar modes, mirrored from `sidebarPersistence.ActivityMode` so this module stays React-free. */
export type ShortcutActivityMode = "supervisor" | "worktrees" | "browser" | "remoteDesktop" | "mail";

/** The Maho browser actions a mode-scoped chord can address. */
export type MahoBrowserShortcutAction =
  | "new-tab"
  | "close-tab"
  | "command-bar"
  | "switcher-next"
  | "switcher-prev"
  | "cycle-next"
  | "cycle-prev"
  | MahoTabSelectAction;

/** Activate the Nth Maho tab in drawer order (`tab.select1`..`tab.select9` in Browser mode). */
export type MahoTabSelectAction = `select-${1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 | 9}`;

/** The subset of a keydown the router reads, so tests can pass a plain object. */
export type BrowserModeShortcutEvent = Pick<
  KeyboardEvent,
  "key" | "code" | "metaKey" | "ctrlKey" | "altKey" | "shiftKey"
>;

/**
 * Browser mode claims only the switcher chords: bare Ctrl+Tab and Ctrl+PageUp/PageDown walk the
 * tab switcher (the same chords the page-focused native path sends as switcher ids). Every other
 * Browser-mode tab chord (new tab, close tab, command bar, tab N, direct steps) is a registry
 * action that useShortcuts dispatches with the user's overrides applied, and App routes it to
 * Maho. Every other mode keeps the registry untouched - in Worktrees mode Ctrl+Tab stays
 * `tab.next`/`tab.previous` and Cmd+Shift+I stays the Supervisor shortcut.
 *
 * Returns `null` when the mode does not own the chord, so the caller falls through to the
 * normal shortcut dispatcher.
 */
export function routeBrowserModeShortcut(
  event: BrowserModeShortcutEvent,
  activityMode: ShortcutActivityMode,
): MahoBrowserShortcutAction | null {
  if (activityMode !== "browser") return null;
  if (event.altKey) return null;

  // The switcher chords are Ctrl+Tab / Ctrl+Shift+Tab on every platform (a "bare Ctrl" chord);
  // Cmd+Tab on macOS belongs to the OS window switcher, so Meta must not reach them.
  const isTab = event.key === "Tab" || event.code === "Tab";

  if (isTab) {
    if (!event.ctrlKey || event.metaKey) return null;
    return event.shiftKey ? "switcher-prev" : "switcher-next";
  }
  // Like the native guest table, Shift does not change Ctrl+PageUp/PageDown.
  const isPage = (name: "PageUp" | "PageDown") => event.key === name || event.code === name;
  if (event.ctrlKey && !event.metaKey && (isPage("PageDown") || isPage("PageUp"))) {
    return isPage("PageDown") ? "switcher-next" : "switcher-prev";
  }
  return null;
}

/** Native shortcut actions (forwarded by the guest bridge while a page owns OS focus) that
 * Browser mode answers itself. The DOM router above covers the same chords when the app
 * webview has focus; this map covers the page-focused path so both land on Maho. */
const NATIVE_BROWSER_MODE_ACTIONS: Readonly<Record<string, MahoBrowserShortcutAction>> = {
  "tab-close": "close-tab",
  "tab-new-browser": "new-tab",
  "tab-next": "switcher-next",
  "tab-previous": "switcher-prev",
  "tab-cycle-next": "cycle-next",
  "tab-cycle-previous": "cycle-prev",
  "focus-address": "command-bar",
};

/**
 * Layout actions Browser mode answers by doing nothing: they would split, resize or rearrange
 * the worktree layout hidden behind Maho, or add a tab to it, which the user cannot see.
 */
const NATIVE_BROWSER_MODE_SWALLOWED = new Set([
  "split-right", "split-down", "pane-resize", "tab-new-terminal", "tab-duplicate", "tab-move",
]);

/** Sentinel from [`routeNativeBrowserModeShortcut`]: Browser mode owns the chord and drops it. */
export const NATIVE_BROWSER_MODE_SWALLOW = "swallow";

/**
 * Maps a native browser shortcut action to the Maho action Browser mode owns,
 * [`NATIVE_BROWSER_MODE_SWALLOW`] for a worktree-layout action Browser mode must not run
 * (split, new terminal), or `null` when the mode does not own it (any
 * other mode, or an action that is not about the layout), so the caller falls through to the
 * worktree handlers.
 */
export function routeNativeBrowserModeShortcut(
  action: string,
  activityMode: ShortcutActivityMode,
): MahoBrowserShortcutAction | typeof NATIVE_BROWSER_MODE_SWALLOW | null {
  if (activityMode !== "browser") return null;
  if (Object.prototype.hasOwnProperty.call(NATIVE_BROWSER_MODE_ACTIONS, action)) return NATIVE_BROWSER_MODE_ACTIONS[action];
  const select = /^tab-select-([1-9])$/.exec(action);
  if (select) return `select-${select[1]}` as MahoTabSelectAction;
  if (NATIVE_BROWSER_MODE_SWALLOWED.has(action)) return NATIVE_BROWSER_MODE_SWALLOW;
  return null;
}

/** Whether Browser mode drops this action (a native shortcut or menu event, by its native
 * action id) because it would change the worktree layout hidden behind Maho. */
export function isBrowserModeLayoutAction(action: string, activityMode: ShortcutActivityMode): boolean {
  return routeNativeBrowserModeShortcut(action, activityMode) === NATIVE_BROWSER_MODE_SWALLOW;
}

/** Whether this platform's webview exposes a native cache-bypassing reload: macOS WKWebView
 * `reloadFromOrigin`, Linux WebKitGTK `reload_bypass_cache` and Windows WebView2 CDP
 * `Page.reload {ignoreCache}` (`src-tauri/src/browser/hard_reload.rs`). */
export function isHardReloadSupportedPlatform() {
  if (typeof process !== "undefined" && typeof process.platform === "string") {
    return process.platform === "darwin" || process.platform === "linux" || process.platform === "win32";
  }
  if (typeof navigator === "undefined") return false;
  return /Mac|iPhone|iPad|iPod|Linux|Android|X11|Win/.test(`${navigator.userAgent ?? ""} ${navigator.platform ?? ""}`);
}

/**
 * True when `event.key` carries no latin character the matcher could compare against,
 * so the physical `event.code` is the only usable signal.
 *
 * This is the Hangul/IME case: a Korean 2-set layout reports `key: "ㅍ"` for physical V,
 * and without the `code` fallback every shortcut would die while the user is in Hangul mode.
 *
 * It deliberately does NOT hold for a latin remap such as Dvorak, where `key` is already
 * the character the user typed. Falling back to `code` there matches the wrong binding:
 * Dvorak's `,` sits on physical QWERTY-W, so Cmd+, would match `tab.close` (key "w",
 * declared before `settings.toggle`) and close the user's tab instead of opening Settings.
 */
export function isLayoutTransparent(eventKey: string): boolean {
  return eventKey.length !== 1 || !/^[a-zA-Z0-9,.\-=[\]<>_+{}]$/.test(eventKey);
}

export function matchesBinding(event: KeyboardEvent, rawBinding: ShortcutBinding, isMac: boolean): boolean {
  // Keydowns owned by an active IME composition must never match an app chord:
  // the physical `code` still reflects the shortcut key, but the keystroke belongs
  // to text conversion. WebKit signals this with legacy keyCode 229 and/or a
  // `Process`/`Dead` key value; `isComposing` covers spec-compliant engines.
  if (event.isComposing || event.keyCode === 229 || event.key === "Process" || event.key === "Dead") {
    return false;
  }

  // AltGr (Windows/Linux) reports ctrlKey+altKey while producing a typed glyph.
  // getModifierState("AltGraph") owns the keystroke for text entry, so it must
  // never match an app chord even though a real Ctrl+Alt chord has it inactive.
  if (event.getModifierState("AltGraph")) {
    return false;
  }

  const binding = resolveBinding(rawBinding, isMac);
  const expectedMeta = Boolean(binding.mod && isMac);
  const expectedControl = Boolean(binding.control || (binding.mod && !isMac));
  const expectedAlt = Boolean(binding.alt);
  const expectedShift = Boolean(binding.shift);

  if (event.metaKey !== expectedMeta) return false;
  if (event.ctrlKey !== expectedControl) return false;
  if (event.altKey !== expectedAlt) return false;
  if (event.shiftKey !== expectedShift) return false;

  const key = binding.key;
  const ekey = event.key;
  const ecode = event.code;

  if (key.toLowerCase() === "tab") {
    return ecode === "Tab" || ekey === "Tab";
  }
  if (key === "PageDown") {
    return ecode === "PageDown" || ekey === "PageDown";
  }
  if (key === "PageUp") {
    return ecode === "PageUp" || ekey === "PageUp";
  }
  if (key === "Space" || key === " ") {
    return ecode === "Space" || ekey === " " || ekey === "Space" || ekey === "Spacebar";
  }
  if (key === "]") {
    return ecode === "BracketRight" || ekey === "]" || ekey === "}";
  }
  if (key === "[") {
    return ecode === "BracketLeft" || ekey === "[" || ekey === "{";
  }
  if (key === "=" || key === "+") {
    return ecode === "Equal" || ecode === "NumpadAdd" || ekey === "=" || ekey === "+";
  }
  if (key === "-") {
    return ecode === "Minus" || ecode === "NumpadSubtract" || ekey === "-" || ekey === "_";
  }
  if (key === ",") {
    return ekey === "," || ekey === "<" || (isLayoutTransparent(ekey) && ecode === "Comma");
  }
  if (/^[0-9]$/.test(key)) {
    return ecode === `Digit${key}` || ecode === `Numpad${key}` || ekey === key;
  }
  if (key.length === 1 && /^[a-zA-Z]$/.test(key)) {
    return (
      ekey.toLowerCase() === key.toLowerCase() ||
      (isLayoutTransparent(ekey) && ecode === `Key${key.toUpperCase()}`)
    );
  }

  return normalizeKey(ekey) === normalizeKey(key);
}

function isEditableTarget(target: EventTarget | null) {
  if (!(target instanceof HTMLElement)) return false;
  return target.isContentEditable || target.tagName === "INPUT" || target.tagName === "TEXTAREA" || target.tagName === "SELECT";
}

function isMahoTabChordTarget(target: EventTarget | null) {
  return target instanceof HTMLElement && target.closest(MAHO_TAB_CHORDS_SELECTOR) !== null;
}

function isTerminalTarget(target: EventTarget | null) {
  return target instanceof HTMLElement && target.closest(".terminal-host") !== null;
}

/**
 * A bare Ctrl+<letter> belongs to the shell's readline namespace on Windows/Linux
 * (Ctrl+W deletes a word, Ctrl+R reverse-searches, Ctrl+A jumps to line start), and
 * off macOS `mod` resolves to Ctrl, so the app must not claim it while the terminal
 * owns focus — the keystroke has to reach the shell instead of being prevented.
 *
 * Only the bare chords yield: a chord carrying another modifier (Ctrl+Shift+*), the
 * non-letter chords (Ctrl+digit, Ctrl+Tab, Ctrl+PageUp/PageDown) and every macOS
 * chord stay claimed, because there `mod` is Cmd and this predicate is never true.
 *
 * The `terminal-first` preset widens this off macOS: Ctrl+digit, Ctrl+Tab, Ctrl+Shift+Tab and
 * Ctrl+PageUp/PageDown also reach the terminal, even when a user override binds them.
 */
export function shouldYieldControlLetterToTerminal(
  event: KeyboardEvent,
  isMac: boolean,
  preset: ShortcutPreset = "default",
): boolean {
  if (isMac) return false;
  if (!isTerminalTarget(event.target)) return false;
  if (!event.ctrlKey || event.metaKey || event.altKey) return false;
  if (preset === "terminal-first" && isTerminalFirstControlChord(event)) return true;
  if (event.shiftKey) return false;
  return /^[a-zA-Z]$/.test(event.key);
}

/** Ctrl+digit, Ctrl+Tab, Ctrl+Shift+Tab, Ctrl+PageUp/PageDown; the caller already checked Ctrl. */
function isTerminalFirstControlChord(event: KeyboardEvent): boolean {
  if (event.code === "Tab" || event.key === "Tab") return true;
  if (event.shiftKey) return false;
  if (/^(Digit|Numpad)[0-9]$/.test(event.code) || /^[0-9]$/.test(event.key)) return true;
  return event.key === "PageUp" || event.key === "PageDown" || event.code === "PageUp" || event.code === "PageDown";
}

function normalizeKey(key: string) {
  return key.length === 1 ? key.toLowerCase() : key;
}

function displayKey(key: string) {
  if (key === " ") return "Space";
  if (key === "PageDown") return "PgDn";
  if (key === "PageUp") return "PgUp";
  if (key === "Tab") return "Tab";
  return key.length === 1 ? key.toUpperCase() : key;
}

function detectMacPlatform() {
  if (typeof navigator === "undefined") return false;
  // iPadOS masquerades as macOS: it reports platform "MacIntel" and a Macintosh user
  // agent, and only the touch-point count separates it from a real Mac (which is 0),
  // so an iPad with a hardware keyboard must not resolve `mod` to Cmd.
  if (/iPhone|iPad|iPod/.test(navigator.platform)) return true;
  if (classifyNavigatorPlatform(navigator) === "macos" && (navigator.maxTouchPoints ?? 0) === 0) return true;
  return getRuntimeProcessPlatform() === "macos";
}
