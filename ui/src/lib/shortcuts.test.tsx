import { fireEvent, renderHook } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

const { tauriRuntime, tauriListen } = vi.hoisted(() => ({
  tauriRuntime: { active: false },
  tauriListen: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", async (importOriginal) => {
  const actual = await importOriginal<typeof import("@tauri-apps/api/core")>();
  return { ...actual, isTauri: () => tauriRuntime.active };
});

vi.mock("@tauri-apps/api/event", () => ({
  listen: tauriListen,
}));

import {
  SHORTCUTS,
  buildNativeMenuTable,
  buildPaletteCommandsFromRegistry,
  buildShortcutHelpGroups,
  createShortcutDispatcher,
  findConflict,
  resolvedShortcuts,
  isBrowserModeBlockedByModal,
  isMacShortcutPlatform,
  isRemoteDesktopCapturingKeys,
  isShortcutEnabled,
  resolveBinding,
  routeNativeBrowserModeShortcut,
  NATIVE_BROWSER_MODE_SWALLOW,
  formatBindingAccelerator,
  formatBindingLabel,
  shortcutAccelerator,
  shortcutAliasesLabels,
  shortcutLabel,
  useShortcuts,
  type ShortcutActionId,
  type ShortcutBinding,
} from "./shortcuts";

const TERMINAL_CHORD_CASES: readonly [string, ShortcutActionId, KeyboardEventInit][] = [
  ["new terminal tab", "tab.newTerminal", { key: "t", metaKey: true }],
  ["new terminal tab in current directory", "tab.newTerminalAtCwd", { key: "ç", code: "KeyC", metaKey: true, altKey: true }],
  ["duplicate tab", "tab.duplicate", { key: "k", metaKey: true, shiftKey: true }],
  ["move tab left", "tab.moveLeft", { key: "”", code: "BracketLeft", metaKey: true, altKey: true, shiftKey: true }],
  ["move tab right", "tab.moveRight", { key: "’", code: "BracketRight", metaKey: true, altKey: true, shiftKey: true }],
  ["move tab right alias ctrl-shift-page-down", "tab.moveRight", { key: "PageDown", ctrlKey: true, shiftKey: true }],
  ["resize terminal pane left", "terminal.resizeLeft", { key: "ArrowLeft", metaKey: true, ctrlKey: true }],
  ["resize terminal pane right", "terminal.resizeRight", { key: "ArrowRight", metaKey: true, ctrlKey: true }],
  ["resize terminal pane up", "terminal.resizeUp", { key: "ArrowUp", metaKey: true, ctrlKey: true }],
  ["resize terminal pane down", "terminal.resizeDown", { key: "ArrowDown", metaKey: true, ctrlKey: true }],
  ["new chat tab", "tab.newChat", { key: "t", metaKey: true, altKey: true }],
  ["new chat tab with the macOS Option glyph", "tab.newChat", { key: "†", code: "KeyT", metaKey: true, altKey: true }],
  ["new browser tab", "tab.newBrowser", { key: "b", metaKey: true, shiftKey: true }],
  ["close active tab", "tab.close", { key: "w", metaKey: true }],
  ["next terminal tab primary", "tab.next", { key: "]", code: "BracketRight", metaKey: true, shiftKey: true }],
  ["next terminal tab alias page-down", "tab.next", { key: "PageDown", ctrlKey: true }],
  ["next terminal tab alias ctrl-tab", "tab.next", { key: "Tab", code: "Tab", ctrlKey: true }],
  ["previous terminal tab primary", "tab.previous", { key: "[", code: "BracketLeft", metaKey: true, shiftKey: true }],
  ["previous terminal tab alias page-up", "tab.previous", { key: "PageUp", ctrlKey: true }],
  ["previous terminal tab alias ctrl-shift-tab", "tab.previous", { key: "Tab", code: "Tab", ctrlKey: true, shiftKey: true }],
  ["split terminal right", "terminal.splitRight", { key: "d", metaKey: true }],
  ["split terminal down", "terminal.splitDown", { key: "d", metaKey: true, shiftKey: true }],
  ["close split view", "terminal.unsplit", { key: "d", metaKey: true, altKey: true }],
  ["close split view alias cmd-shift-w", "terminal.unsplit", { key: "w", metaKey: true, shiftKey: true }],
  [
    "close split view with the macOS Option glyph",
    "terminal.unsplit",
    { key: "∂", code: "KeyD", metaKey: true, altKey: true },
  ],
  ["focus next terminal pane", "terminal.focusNext", { key: "]", metaKey: true }],
  ["focus previous terminal pane", "terminal.focusPrevious", { key: "[", metaKey: true }],
  ["focus terminal pane left", "terminal.focusLeft", { key: "ArrowLeft", metaKey: true, altKey: true }],
  ["focus terminal pane right", "terminal.focusRight", { key: "ArrowRight", metaKey: true, altKey: true }],
  ["focus terminal pane up", "terminal.focusUp", { key: "ArrowUp", metaKey: true, altKey: true }],
  ["focus terminal pane down", "terminal.focusDown", { key: "ArrowDown", metaKey: true, altKey: true }],
  ["find in terminal", "terminal.search", { key: "f", metaKey: true }],
  ["toggle terminal copy mode", "terminal.copyMode", { key: " ", code: "Space", metaKey: true, shiftKey: true }],
  ["toggle terminal copy mode alias cmd-shift-x", "terminal.copyMode", { key: "x", metaKey: true, shiftKey: true }],
  ["jump to previous prompt", "terminal.previousPrompt", { key: "ArrowUp", metaKey: true }],
  ["jump to next prompt", "terminal.nextPrompt", { key: "ArrowDown", metaKey: true }],
  ["restart terminal pane", "terminal.restart", { key: "r", metaKey: true, shiftKey: true }],
  ["toggle sidebar", "sidebar.left.toggle", { key: "b", metaKey: true }],
  ["add project primary", "project.add", { key: "o", metaKey: true }],
  ["add project alias cmd-n", "project.add", { key: "n", metaKey: true }],
  ["open command palette primary", "commandPalette.open", { key: "k", metaKey: true }],
  ["open command palette alias cmd-p", "commandPalette.open", { key: "p", metaKey: true }],
  ["toggle settings", "settings.toggle", { key: ",", metaKey: true }],
  ["new window", "window.new", { key: "n", metaKey: true, shiftKey: true }],
  ["toggle notification center primary", "notifications.toggle", { key: "i", metaKey: true, shiftKey: true }],
  ["zoom in primary", "zoom.in", { key: "=", code: "Equal", metaKey: true }],
  ["zoom in alias shift-plus", "zoom.in", { key: "+", code: "Equal", metaKey: true, shiftKey: true }],
  ["zoom out", "zoom.out", { key: "-", code: "Minus", metaKey: true }],
  ["zoom reset", "zoom.reset", { key: "0", code: "Digit0", metaKey: true }],
  ["select workspace 1", "workspace.select1", { key: "1", metaKey: true }],
  ["select workspace 2", "workspace.select2", { key: "2", metaKey: true }],
  ["select workspace 3", "workspace.select3", { key: "3", metaKey: true }],
  ["select workspace 4", "workspace.select4", { key: "4", metaKey: true }],
  ["select workspace 5", "workspace.select5", { key: "5", metaKey: true }],
  ["select workspace 6", "workspace.select6", { key: "6", metaKey: true }],
  ["select workspace 7", "workspace.select7", { key: "7", metaKey: true }],
  ["select workspace 8", "workspace.select8", { key: "8", metaKey: true }],
  ["select workspace 9", "workspace.select9", { key: "9", metaKey: true }],
  ["select terminal tab 1", "tab.select1", { key: "1", ctrlKey: true }],
  ["select terminal tab 2", "tab.select2", { key: "2", ctrlKey: true }],
  ["select terminal tab 3", "tab.select3", { key: "3", ctrlKey: true }],
  ["select terminal tab 4", "tab.select4", { key: "4", ctrlKey: true }],
  ["select terminal tab 5", "tab.select5", { key: "5", ctrlKey: true }],
  ["select terminal tab 6", "tab.select6", { key: "6", ctrlKey: true }],
  ["select terminal tab 7", "tab.select7", { key: "7", ctrlKey: true }],
  ["select terminal tab 8", "tab.select8", { key: "8", ctrlKey: true }],
  ["select terminal tab 9", "tab.select9", { key: "9", ctrlKey: true }],
];

describe("command registry projections", () => {
  it.each([true, false])("remaps browser chords and aliases on web when isMac=%s", (isMac) => {
    const resolved = resolvedShortcuts({}, "default", isMac, false);
    const close = resolved.find((s) => s.id === "tab.close");
    expect(close?.binding).toMatchObject({ key: "w", alt: true, shift: true });
    const add = resolved.find((s) => s.id === "project.add");
    expect(add?.aliases).toEqual([]);
    expect(buildShortcutHelpGroups(resolved, isMac, true).flatMap((g) => g.shortcuts)
      .find((s) => s.id === "tab.close")?.label).toBe(isMac ? "⌥⇧W" : "Alt+Shift+W");
  });

  it("keeps terminal-first Alt chords while stripping browser-owned aliases on web", () => {
    const resolved = resolvedShortcuts({}, "terminal-first", false, false);
    expect(resolved.find((s) => s.id === "tab.select1")?.binding).toEqual({ key: "1", alt: true });
    expect(resolved.find((s) => s.id === "workspace.select1")?.binding).toEqual({ key: "1", alt: true, shift: true });
    expect(resolved.find((s) => s.id === "tab.next")?.aliases).toEqual([{ key: "]", mod: true, shift: true }]);
  });

  // Todo 71: browser chords follow the tab they act on, so an empty worktree layout (no active tab)
  // must not disable them while Browser mode shows a tab.
  it("gates browser chords on a browser target and tab.close on an active tab", () => {
    const pick = SHORTCUTS.find((s) => s.id === "browser.pickElement")!;
    const close = SHORTCUTS.find((s) => s.id === "tab.close")!;
    expect(isShortcutEnabled(pick, { hasActiveTab: false, hasBrowserTarget: true })).toBe(true);
    expect(isShortcutEnabled(pick, { hasActiveTab: true, hasBrowserTarget: false })).toBe(false);
    expect(isShortcutEnabled(close, { hasActiveTab: true, hasBrowserTarget: false })).toBe(true);
  });

  it.each([false, true])("shares enabled state with executable palette commands when active=%s", (hasActiveTab) => {
    const handler = vi.fn();
    const context = { isMac: false, hasActiveTab };
    const menu = buildNativeMenuTable(SHORTCUTS, context).flatMap((s) => s.items).find((s) => s.id === "tab.close");
    const command = buildPaletteCommandsFromRegistry(SHORTCUTS, context, { "tab.close": handler }).find((s) => s.id === "tab.close");
    command?.execute();
    expect(menu?.enabled).toBe(hasActiveTab);
    expect(command?.enabled).toBe(hasActiveTab);
    expect(handler).toHaveBeenCalledTimes(hasActiveTab ? 1 : 0);
  });

  it.each(["menu", "keydown"] as const)("dispatches paired sources once when %s arrives first", (first) => {
    let clock = 0;
    const handler = vi.fn();
    const dispatch = createShortcutDispatcher({ "tab.close": handler }, () => clock);
    dispatch("tab.close", first);
    clock = 49;
    dispatch("tab.close", first === "menu" ? "keydown" : "menu");
    expect(handler).toHaveBeenCalledOnce();
    clock = 100;
    dispatch("tab.close", first);
    expect(handler).toHaveBeenCalledTimes(2);
  });

  it("deduplicates menu events and keydown through the mounted hook", () => {
    const handler = vi.fn();
    const { unmount } = renderHook(() => useShortcuts({ "tab.close": handler }, {
      isMac: true, isTauriRuntime: true, context: { hasActiveTab: true }, now: () => 10,
    }));
    try {
      window.dispatchEvent(new CustomEvent("ferryx://menu-action", { detail: { id: "tab.close" } }));
      fireEvent.keyDown(window, { key: "w", metaKey: true });
      expect(handler).toHaveBeenCalledOnce();
    } finally {
      unmount();
    }
  });

  it("keeps reserved clipboard chords unavailable to the global hotkey", () => {
    expect(findConflict("global.summonFerryx", { key: "v", mod: true }, {}, true)?.kind).toBe("reserved");
    expect(shortcutLabel("global.summonFerryx", true)).toBe("");
  });

  it("keeps the OS-level summon hotkey out of the native menu table", () => {
    expect(SHORTCUTS.find((s) => s.id === "global.summonFerryx")?.menu).toBeUndefined();
    for (const isMac of [true, false]) {
      const ids = buildNativeMenuTable(SHORTCUTS, { isMac, isDesktop: true }).flatMap((s) => s.items).map((s) => s.id);
      expect(ids).not.toContain("global.summonFerryx");
      expect(ids).toContain("help.showShortcuts");
    }
  });

  it.each([
    ["default registry", {}],
    ["a bare ? override", { "help.showShortcuts": { key: "?", shift: true } }],
  ] as const)("never claims a typed ? from a terminal with the %s", (_label, overrides) => {
    for (const isMac of [true, false]) {
      const help = vi.fn();
      const { unmount } = renderHook(() => useShortcuts({ "help.showShortcuts": help }, { isMac, overrides }));
      const terminalHost = document.createElement("div");
      terminalHost.className = "terminal-host";
      const terminal = document.createElement("textarea");
      terminalHost.appendChild(terminal);
      document.body.appendChild(terminalHost);
      try {
        const typed = new KeyboardEvent("keydown", { key: "?", code: "Slash", shiftKey: true, bubbles: true, cancelable: true });
        terminal.dispatchEvent(typed);
        expect(typed.defaultPrevented).toBe(false);
        expect(help).not.toHaveBeenCalled();
      } finally {
        terminalHost.remove();
        unmount();
      }
    }
  });

  it("still opens the shortcuts help with Mod+/ from a terminal", () => {
    const help = vi.fn();
    const { unmount } = renderHook(() => useShortcuts({ "help.showShortcuts": help }, { isMac: true }));
    const terminalHost = document.createElement("div");
    terminalHost.className = "terminal-host";
    const terminal = document.createElement("textarea");
    terminalHost.appendChild(terminal);
    document.body.appendChild(terminalHost);
    try {
      const chord = new KeyboardEvent("keydown", { key: "/", code: "Slash", metaKey: true, bubbles: true, cancelable: true });
      terminal.dispatchEvent(chord);
      expect(chord.defaultPrevented).toBe(true);
      expect(help).toHaveBeenCalledOnce();
    } finally {
      terminalHost.remove();
      unmount();
    }
  });

  it.each([true, false])("keeps tab, workspace and activity digit chords distinct on web when isMac=%s", (isMac) => {
    const chordOf = (raw: ShortcutBinding) => {
      const b = resolveBinding(raw, isMac);
      return [b.mod && isMac ? "meta" : "", b.control || (b.mod && !isMac) ? "ctrl" : "", b.alt ? "alt" : "",
        b.shift ? "shift" : "", b.key.toLowerCase()].join("|");
    };
    const digits = ["1", "2", "3", "4", "5", "6", "7", "8", "9"];
    const workspaceOnMod = Object.fromEntries(digits.map((digit) => [`workspace.select${digit}`, { key: digit, mod: true }]));
    const scenarios = [
      resolvedShortcuts({}, "default", isMac, false),
      resolvedShortcuts({}, "terminal-first", isMac, false),
      resolvedShortcuts(workspaceOnMod, "default", isMac, false),
    ];
    for (const resolved of scenarios) {
      const owners = new Map<string, Set<ShortcutActionId>>();
      for (const shortcut of resolved) {
        if (!/^(tab\.select|workspace\.select|activity\.mode)\d$/.test(shortcut.id)) continue;
        for (const binding of [shortcut.binding, ...(shortcut.aliases ?? [])]) {
          const chord = chordOf(binding);
          owners.set(chord, (owners.get(chord) ?? new Set()).add(shortcut.id));
        }
      }
      const duplicates = [...owners].filter(([, ids]) => ids.size > 1).map(([chord, ids]) => `${chord}: ${[...ids].join(",")}`);
      expect(duplicates).toEqual([]);
    }
  });
});

describe("remote desktop shortcut capture", () => {
  it("reports capture state from the focused [data-rd-capture-keys='true'] target and suppresses useShortcuts", () => {
    const closeTab = vi.fn();
    const rdContainer = document.createElement("div");
    rdContainer.setAttribute("data-rd-capture-keys", "true");
    const rdInput = document.createElement("textarea");
    rdContainer.appendChild(rdInput);
    const outsideInput = document.createElement("input");
    document.body.append(rdContainer, outsideInput);

    const { unmount } = renderHook(() => useShortcuts({ "tab.close": closeTab }, { isMac: true }));
    try {
      rdInput.focus();
      expect(isRemoteDesktopCapturingKeys()).toBe(true);
      const captured = new KeyboardEvent("keydown", { key: "w", metaKey: true, bubbles: true, cancelable: true });
      rdInput.dispatchEvent(captured);
      expect(closeTab).not.toHaveBeenCalled();

      rdContainer.setAttribute("data-rd-capture-keys", "false");
      expect(isRemoteDesktopCapturingKeys()).toBe(false);

      rdContainer.setAttribute("data-rd-capture-keys", "true");
      outsideInput.focus();
      expect(isRemoteDesktopCapturingKeys()).toBe(false);
    } finally {
      unmount();
      rdContainer.remove();
      outsideInput.remove();
    }
  });

  it("drops a native menu action while a remote desktop pane captures keys", () => {
    const closeTab = vi.fn();
    const rdContainer = document.createElement("div");
    rdContainer.setAttribute("data-rd-capture-keys", "true");
    const rdInput = document.createElement("textarea");
    rdContainer.appendChild(rdInput);
    document.body.append(rdContainer);
    const { unmount } = renderHook(() => useShortcuts({ "tab.close": closeTab }, {
      isMac: true, isTauriRuntime: true, context: { hasActiveTab: true }, now: () => 10,
    }));
    try {
      rdInput.focus();
      window.dispatchEvent(new CustomEvent("ferryx://menu-action", { detail: { id: "tab.close" } }));
      expect(closeTab).not.toHaveBeenCalled();
      rdInput.blur();
      window.dispatchEvent(new CustomEvent("ferryx://menu-action", { detail: { id: "tab.close" } }));
      expect(closeTab).toHaveBeenCalledOnce();
    } finally {
      unmount();
      rdContainer.remove();
    }
  });

  it("suppresses window shortcuts and menu actions during fullscreen RD capture even when body is focused, while allowing local dialogs", () => {
    const closeTab = vi.fn();
    const newTerminal = vi.fn();
    const fsPane = document.createElement("div");
    fsPane.setAttribute("data-rd-fullscreen-capture", "true");
    const dialog = document.createElement("div");
    dialog.setAttribute("role", "dialog");
    const dialogInput = document.createElement("input");
    dialog.appendChild(dialogInput);
    document.body.append(fsPane, dialog);

    const { unmount } = renderHook(() => useShortcuts({
      "tab.close": closeTab,
      "tab.newTerminal": newTerminal,
    }, { isMac: true, isTauriRuntime: true, context: { hasActiveTab: true }, now: () => 20 }));
    try {
      (document.activeElement as HTMLElement | null)?.blur?.();
      expect(isRemoteDesktopCapturingKeys()).toBe(true);

      const cmdT = new KeyboardEvent("keydown", { key: "t", code: "KeyT", metaKey: true, bubbles: true, cancelable: true });
      window.dispatchEvent(cmdT);
      window.dispatchEvent(new CustomEvent("ferryx://menu-action", { detail: { id: "tab.close" } }));
      expect(newTerminal).not.toHaveBeenCalled();
      expect(closeTab).not.toHaveBeenCalled();

      // Focusing a local dialog input yields capture back so local modal interactions still work.
      dialogInput.focus();
      expect(isRemoteDesktopCapturingKeys()).toBe(false);

      fsPane.setAttribute("data-rd-fullscreen-capture", "false");
      dialogInput.blur();
      expect(isRemoteDesktopCapturingKeys()).toBe(false);
    } finally {
      unmount();
      fsPane.remove();
      dialog.remove();
    }
  });
});
describe("shortcut registry", () => {
  it.each([1, 2, 3, 4, 5, 6, 7, 8, 9] as const)("routes digit %s exclusively by platform modifier", (digit) => {
    for (const isMac of [false, true]) {
      for (const workspace of [false, true]) {
        // Given: both action families are enabled, as in App.
        const tab = vi.fn();
        const selectWorkspace = vi.fn();
        const { unmount } = renderHook(() => useShortcuts({
          [`tab.select${digit}`]: tab,
          [`workspace.select${digit}`]: selectWorkspace,
        }, { isMac }));
        const event = new KeyboardEvent("keydown", {
          key: String(digit), code: `Digit${digit}`, cancelable: true,
          ctrlKey: !workspace, metaKey: workspace && isMac, altKey: workspace && !isMac,
        });
        try {
          // When: the intended tab or workspace chord reaches window capture.
          window.dispatchEvent(event);
          // Then: exactly the intended handler consumes it.
          expect(workspace ? selectWorkspace : tab).toHaveBeenCalledOnce();
          expect(workspace ? tab : selectWorkspace).not.toHaveBeenCalled();
          expect(event.defaultPrevented).toBe(true);
        } finally {
          unmount();
        }
      }
    }
  });

  it("contains the required frontend actions with platform-aware Mod labels and aliases", () => {
    expect(SHORTCUTS.map((shortcut) => shortcut.id)).toEqual([
      "tab.newTerminal",
      "tab.newTerminalAtCwd",
      "tab.newChat",
      "tab.newBrowser",
      "tab.duplicate",
      "tab.reopenClosed",
      "tab.close",
      "browser.focusAddress",
      "browser.reload",
      "browser.hardReload",
      "browser.back",
      "browser.forward",
      "browser.find",
      "browser.bookmarkPage",
      "browser.showHistory",
      "browser.pickElement",
      "browser.searchSuggestions",
      "browser.print",
      "browser.readerMode",
      "browser.zoomIn",
      "browser.zoomOut",
      "browser.zoomReset",
      "tab.next",
      "tab.previous",
      "tab.moveLeft",
      "tab.moveRight",
      "tab.select1",
      "tab.select2",
      "tab.select3",
      "tab.select4",
      "tab.select5",
      "tab.select6",
      "tab.select7",
      "tab.select8",
      "tab.select9",
      "workspace.select1",
      "workspace.select2",
      "workspace.select3",
      "workspace.select4",
      "workspace.select5",
      "workspace.select6",
      "workspace.select7",
      "workspace.select8",
      "workspace.select9",
      "terminal.splitRight",
      "terminal.splitDown",
      "terminal.unsplit",
      "terminal.togglePaneExpanded",
      "terminal.focusNext",
      "terminal.focusPrevious",
      "terminal.focusLeft",
      "terminal.focusRight",
      "terminal.focusUp",
      "terminal.focusDown",
      "terminal.resizeLeft",
      "terminal.resizeRight",
      "terminal.resizeUp",
      "terminal.resizeDown",
      "terminal.search",
      "terminal.copyMode",
      "terminal.previousPrompt",
      "terminal.nextPrompt",
      "terminal.restart",
      "pane.toggleChatView",
      "voice.dictate",
      "sidebar.left.toggle",
      "project.add",
      "commandPalette.open",
      "window.new",
      "settings.toggle",
      "appearance.cycleTheme",
      "appearance.openSettings",
      "notifications.toggle",
      "zoom.in",
      "zoom.out",
      "zoom.reset",
      "activity.mode1",
      "activity.mode2",
      "activity.mode3",
      "activity.mode4",
      "activity.mode5",
      "global.summonFerryx",
      "help.showShortcuts",
    ]);

    expect(shortcutLabel("tab.newTerminal", true)).toBe("⌘T");
    expect(shortcutLabel("tab.newTerminal", false)).toBe("Ctrl+T");
    expect(shortcutLabel("sidebar.left.toggle", true)).toBe("⌘B");
    expect(shortcutLabel("sidebar.left.toggle", false)).toBe("Ctrl+B");
    expect(shortcutLabel("project.add", true)).toBe("⌘O");
    expect(shortcutLabel("project.add", false)).toBe("Ctrl+O");
    expect(shortcutAliasesLabels("project.add", true)).toEqual(["⌘N"]);
    expect(shortcutAliasesLabels("project.add", false)).toEqual(["Ctrl+N"]);
    expect(shortcutLabel("window.new", true)).toBe("⌘⇧N");
    expect(shortcutLabel("window.new", false)).toBe("Ctrl+Shift+N");
    expect(shortcutLabel("notifications.toggle", true)).toBe("⌘⇧I");
    expect(shortcutLabel("notifications.toggle", false)).toBe("Ctrl+Shift+I");
    expect(shortcutAliasesLabels("notifications.toggle", true)).toEqual([]);
    expect(shortcutLabel("terminal.splitDown", true)).toBe("⌘⇧D");
    expect(shortcutLabel("terminal.focusNext", true)).toBe("⌘]");
    expect(shortcutLabel("terminal.focusNext", false)).toBe("Ctrl+]");
    expect(shortcutLabel("terminal.focusPrevious", true)).toBe("⌘[");
    expect(shortcutLabel("terminal.focusPrevious", false)).toBe("Ctrl+[");
    expect(shortcutLabel("tab.next", true)).toBe("⌘⇧]");
    expect(shortcutAliasesLabels("tab.next", true)).toEqual(["⌃PgDn", "⌃Tab"]);
    expect(shortcutAliasesLabels("tab.next", false)).toEqual(["Ctrl+PgDn", "Ctrl+Tab"]);
    expect(shortcutLabel("tab.previous", true)).toBe("⌘⇧[");
    expect(shortcutAliasesLabels("tab.previous", true)).toEqual(["⌃PgUp", "⌃⇧Tab"]);
    expect(shortcutLabel("terminal.search", true)).toBe("⌘F");
    expect(shortcutLabel("terminal.search", false)).toBe("Ctrl+Shift+F");
    expect(shortcutLabel("terminal.copyMode", true)).toBe("⌘⇧Space");
    expect(shortcutLabel("terminal.copyMode", false)).toBe("Ctrl+Shift+Space");
    expect(shortcutAliasesLabels("terminal.copyMode", false)).toEqual(["Ctrl+Shift+X"]);
    // Shares its chord with browser hard reload; only one surface registers at a time.
    expect(shortcutLabel("terminal.restart", true)).toBe("⌘⇧R");
    expect(shortcutLabel("terminal.restart", false)).toBe("Ctrl+Shift+R");
    expect(shortcutLabel("pane.toggleChatView", true)).toBe("⌘⇧M");
    expect(shortcutLabel("pane.toggleChatView", false)).toBe("Ctrl+Shift+M");
    expect(shortcutLabel("voice.dictate", true)).toBe("⌥⇧Space");
    expect(shortcutLabel("voice.dictate", false)).toBe("Alt+Shift+Space");
    expect(formatBindingLabel({ key: " ", mod: true, shift: true }, true)).toBe("⌘⇧Space");
    expect(formatBindingLabel({ key: " ", mod: true, shift: true }, false)).toBe("Ctrl+Shift+Space");
    expect(buildNativeMenuTable(SHORTCUTS, { isMac: true, hasActiveTab: true })
      .find((section) => section.label === "Session")?.items.some((item) => item.id === "voice.dictate")).toBe(true);
    expect(shortcutLabel("settings.toggle", true)).toBe("⌘,");
    expect(shortcutLabel("settings.toggle", false)).toBe("Ctrl+,");
    expect(shortcutLabel("workspace.select1", true)).toBe("⌘1");
    expect(shortcutLabel("workspace.select1", false)).toBe("Alt+1");
    expect(shortcutLabel("workspace.select9", true)).toBe("⌘9");
    expect(shortcutLabel("tab.select1", true)).toBe("⌃1");
    expect(shortcutLabel("tab.select1", false)).toBe("Ctrl+1");
    expect(shortcutLabel("tab.select9", true)).toBe("⌃9");
    expect(shortcutLabel("browser.hardReload", true)).toBe("⌘⇧R");
    expect(shortcutLabel("browser.hardReload", false)).toBe("Ctrl+Shift+R");
    expect(shortcutLabel("zoom.in", true)).toBe("⌘=");
    expect(shortcutLabel("zoom.out", true)).toBe("⌘-");
    expect(shortcutLabel("zoom.reset", true)).toBe("⌘0");
  });

  it("registers the app shortcut router in capture phase", () => {
    const addEventListener = vi.spyOn(window, "addEventListener");
    const { unmount } = renderHook(() => useShortcuts({ "tab.newTerminal": vi.fn() }, { isMac: true }));

    expect(addEventListener).toHaveBeenCalledWith("keydown", expect.any(Function), true);
    unmount();
    addEventListener.mockRestore();
  });

  it("dispatches only registered modifier chords and preserves ordinary terminal typing and Ctrl-C", () => {
    const handlers = {
      "tab.newTerminal": vi.fn(),
      "terminal.splitRight": vi.fn(),
      "commandPalette.open": vi.fn(),
    };
    renderHook(() => useShortcuts(handlers, { isMac: true }));
    const terminalHost = document.createElement("div");
    terminalHost.className = "terminal-host";
    const terminal = document.createElement("textarea");
    terminal.className = "terminal-input";
    terminalHost.appendChild(terminal);
    document.body.appendChild(terminalHost);

    const ordinary = new KeyboardEvent("keydown", { key: "x", cancelable: true, bubbles: true });
    terminal.dispatchEvent(ordinary);
    expect(ordinary.defaultPrevented).toBe(false);

    const ctrlC = new KeyboardEvent("keydown", { key: "c", ctrlKey: true, cancelable: true, bubbles: true });
    terminal.dispatchEvent(ctrlC);
    expect(ctrlC.defaultPrevented).toBe(false);

    const split = new KeyboardEvent("keydown", { key: "d", metaKey: true, cancelable: true, bubbles: true });
    terminal.dispatchEvent(split);
    expect(split.defaultPrevented).toBe(true);
    expect(handlers["terminal.splitRight"]).toHaveBeenCalledOnce();

    terminalHost.remove();
  });

  it("leaves a bare Ctrl+letter to the shell when the terminal owns focus off macOS", () => {
    const handlers = {
      "terminal.splitRight": vi.fn(),
    };
    renderHook(() => useShortcuts(handlers, { isMac: false }));
    const terminalHost = document.createElement("div");
    terminalHost.className = "terminal-host";
    const terminal = document.createElement("textarea");
    terminalHost.appendChild(terminal);
    document.body.appendChild(terminalHost);

    // Ctrl+D is readline's EOF/delete-char on Windows and Linux; the app must not
    // claim it and must leave the keystroke to reach the shell.
    const ctrlD = new KeyboardEvent("keydown", { key: "d", code: "KeyD", ctrlKey: true, cancelable: true, bubbles: true });
    terminal.dispatchEvent(ctrlD);
    expect(handlers["terminal.splitRight"]).not.toHaveBeenCalled();
    expect(ctrlD.defaultPrevented).toBe(false);

    terminalHost.remove();
  });

  it("still claims the same Ctrl+letter chord outside the terminal off macOS", () => {
    const handlers = {
      "terminal.splitRight": vi.fn(),
    };
    renderHook(() => useShortcuts(handlers, { isMac: false }));

    const ctrlD = new KeyboardEvent("keydown", { key: "d", code: "KeyD", ctrlKey: true, cancelable: true, bubbles: true });
    document.body.dispatchEvent(ctrlD);
    expect(handlers["terminal.splitRight"]).toHaveBeenCalledOnce();
    expect(ctrlD.defaultPrevented).toBe(true);
  });

  it("still claims Ctrl+Shift+letter from the terminal off macOS", () => {
    const handlers = {
      "terminal.splitDown": vi.fn(),
    };
    renderHook(() => useShortcuts(handlers, { isMac: false }));
    const terminalHost = document.createElement("div");
    terminalHost.className = "terminal-host";
    const terminal = document.createElement("textarea");
    terminalHost.appendChild(terminal);
    document.body.appendChild(terminalHost);

    const ctrlShiftD = new KeyboardEvent("keydown", { key: "d", code: "KeyD", ctrlKey: true, shiftKey: true, cancelable: true, bubbles: true });
    terminal.dispatchEvent(ctrlShiftD);
    expect(handlers["terminal.splitDown"]).toHaveBeenCalledOnce();
    expect(ctrlShiftD.defaultPrevented).toBe(true);

    terminalHost.remove();
  });

  it("keeps claiming Cmd+letter from the terminal on macOS", () => {
    const handlers = {
      "terminal.splitRight": vi.fn(),
    };
    renderHook(() => useShortcuts(handlers, { isMac: true }));
    const terminalHost = document.createElement("div");
    terminalHost.className = "terminal-host";
    const terminal = document.createElement("textarea");
    terminalHost.appendChild(terminal);
    document.body.appendChild(terminalHost);

    const cmdD = new KeyboardEvent("keydown", { key: "d", code: "KeyD", metaKey: true, cancelable: true, bubbles: true });
    terminal.dispatchEvent(cmdD);
    expect(handlers["terminal.splitRight"]).toHaveBeenCalledOnce();
    expect(cmdD.defaultPrevented).toBe(true);

    terminalHost.remove();
  });

  it.each(TERMINAL_CHORD_CASES)("routes %s when terminal is focused", (_label, actionId, eventInit) => {
    const handlers: Partial<Record<ShortcutActionId, ReturnType<typeof vi.fn>>> = {
      "tab.newTerminal": vi.fn(),
      "tab.newTerminalAtCwd": vi.fn(),
      "tab.duplicate": vi.fn(),
      "tab.newChat": vi.fn(),
      "tab.newBrowser": vi.fn(),
      "tab.close": vi.fn(),
      "tab.next": vi.fn(),
      "tab.previous": vi.fn(),
      "tab.moveLeft": vi.fn(),
      "tab.moveRight": vi.fn(),
      "tab.select1": vi.fn(),
      "tab.select2": vi.fn(),
      "tab.select3": vi.fn(),
      "tab.select4": vi.fn(),
      "tab.select5": vi.fn(),
      "tab.select6": vi.fn(),
      "tab.select7": vi.fn(),
      "tab.select8": vi.fn(),
      "tab.select9": vi.fn(),
      "workspace.select1": vi.fn(),
      "workspace.select2": vi.fn(),
      "workspace.select3": vi.fn(),
      "workspace.select4": vi.fn(),
      "workspace.select5": vi.fn(),
      "workspace.select6": vi.fn(),
      "workspace.select7": vi.fn(),
      "workspace.select8": vi.fn(),
      "workspace.select9": vi.fn(),
      "terminal.splitRight": vi.fn(),
      "terminal.splitDown": vi.fn(),
      "terminal.unsplit": vi.fn(),
      "terminal.focusNext": vi.fn(),
      "terminal.focusPrevious": vi.fn(),
      "terminal.focusLeft": vi.fn(),
      "terminal.focusRight": vi.fn(),
      "terminal.focusUp": vi.fn(),
      "terminal.focusDown": vi.fn(),
      "terminal.resizeLeft": vi.fn(),
      "terminal.resizeRight": vi.fn(),
      "terminal.resizeUp": vi.fn(),
      "terminal.resizeDown": vi.fn(),
      "terminal.search": vi.fn(),
      "terminal.copyMode": vi.fn(),
      "terminal.previousPrompt": vi.fn(),
      "terminal.nextPrompt": vi.fn(),
      "terminal.restart": vi.fn(),
      "sidebar.left.toggle": vi.fn(),
      "project.add": vi.fn(),
      "commandPalette.open": vi.fn(),
      "window.new": vi.fn(),
      "settings.toggle": vi.fn(),
      "notifications.toggle": vi.fn(),
      "zoom.in": vi.fn(),
      "zoom.out": vi.fn(),
      "zoom.reset": vi.fn(),
    };
    renderHook(() => useShortcuts(handlers as any, { isMac: true }));
    const terminalHost = document.createElement("div");
    terminalHost.className = "terminal-host";
    const terminal = document.createElement("textarea");
    terminalHost.appendChild(terminal);
    document.body.appendChild(terminalHost);

    const event = new KeyboardEvent("keydown", { bubbles: true, cancelable: true, ...eventInit });
    terminal.dispatchEvent(event);

    expect(event.defaultPrevented).toBe(true);
    expect(handlers[actionId]).toHaveBeenCalledOnce();
    terminalHost.remove();
  });

  it("gives focus back after browser commands that act on the page in place", () => {
    const context = { isMac: true } as Parameters<typeof buildPaletteCommandsFromRegistry>[1];
    const commands = new Map(buildPaletteCommandsFromRegistry(SHORTCUTS, context, {}).map((command) => [command.id as string, command]));
    for (const id of ["reload", "hardReload", "bookmarkPage", "zoomIn", "zoomOut", "zoomReset"]) {
      expect(commands.get(`browser.${id}`)?.keepsFocus, id).toBe(true);
    }
    expect(commands.get("browser.showHistory")?.keepsFocus).toBeFalsy();
  });

  it("toggles the palette and pane restart once while their chords are held, and still repeats tab stepping", () => {
    const handlers = { "commandPalette.open": vi.fn(), "terminal.restart": vi.fn(), "tab.next": vi.fn() };
    renderHook(() => useShortcuts(handlers, { isMac: true }));

    fireEvent.keyDown(window, { key: "k", code: "KeyK", metaKey: true });
    const repeated = new KeyboardEvent("keydown", { key: "k", code: "KeyK", metaKey: true, repeat: true, cancelable: true });
    window.dispatchEvent(repeated);
    expect(repeated.defaultPrevented).toBe(true);
    expect(handlers["commandPalette.open"]).toHaveBeenCalledOnce();

    fireEvent.keyDown(window, { key: "r", code: "KeyR", metaKey: true, shiftKey: true });
    const repeatedRestart = new KeyboardEvent("keydown", {
      key: "r",
      code: "KeyR",
      metaKey: true,
      shiftKey: true,
      repeat: true,
      cancelable: true,
    });
    window.dispatchEvent(repeatedRestart);
    expect(repeatedRestart.defaultPrevented).toBe(true);
    expect(handlers["terminal.restart"]).toHaveBeenCalledOnce();

    fireEvent.keyDown(window, { key: "Tab", code: "Tab", ctrlKey: true });
    fireEvent.keyDown(window, { key: "Tab", code: "Tab", ctrlKey: true, repeat: true });
    expect(handlers["tab.next"]).toHaveBeenCalledTimes(2);
  });

  it("does not steal typing shortcuts from editable fields except global overlays", () => {
    const handlers = {
      "tab.newTerminal": vi.fn(),
      "tab.close": vi.fn(),
      "commandPalette.open": vi.fn(),
      "settings.toggle": vi.fn(),
      "notifications.toggle": vi.fn(),
      "voice.dictate": vi.fn(),
    };
    renderHook(() => useShortcuts(handlers, { isMac: false }));
    const input = document.createElement("input");
    document.body.appendChild(input);

    fireEvent.keyDown(input, { key: "t", ctrlKey: true });
    expect(handlers["tab.newTerminal"]).not.toHaveBeenCalled();

    fireEvent.keyDown(input, { key: "k", ctrlKey: true });
    expect(handlers["commandPalette.open"]).toHaveBeenCalledOnce();

    fireEvent.keyDown(input, { key: "i", ctrlKey: true, shiftKey: true });
    expect(handlers["notifications.toggle"]).toHaveBeenCalledOnce();

    fireEvent.keyDown(input, { key: " ", code: "Space", altKey: true, shiftKey: true });
    expect(handlers["voice.dictate"]).toHaveBeenCalledOnce();
    input.remove();
  });

  it("leaves the prompt-jump chords to text fields, from the router and the native menu", () => {
    for (const isMac of [true, false]) {
      const jump = vi.fn();
      const { unmount } = renderHook(() => useShortcuts({ "terminal.previousPrompt": jump }, { isMac }));
      const init = { key: "ArrowUp", code: "ArrowUp", metaKey: isMac, ctrlKey: !isMac, shiftKey: !isMac };
      const field = document.createElement("textarea");
      document.body.appendChild(field);
      try {
        expect(fireEvent.keyDown(field, init)).toBe(true);
        expect(jump).not.toHaveBeenCalled();
        expect(fireEvent.keyDown(window, init)).toBe(false);
        expect(jump).toHaveBeenCalledOnce();
      } finally {
        field.remove();
        unmount();
      }

      const items = buildNativeMenuTable(SHORTCUTS, { isMac, hasActiveWorktree: true }).flatMap((section) => section.items);
      for (const id of ["terminal.previousPrompt", "terminal.nextPrompt"]) {
        expect(items.find((item) => item.id === id)).toMatchObject({ enabled: true, shortcut: undefined });
      }
    }
  });

  // F_theme r8 new 2 / r9: in Browser mode Ctrl+T/W reach Maho from the omnibox or Command Bar
  // (marked `data-maho-tab-chords`), as in a browser. Any other app field types the chord, and
  // Worktrees mode keeps skipping both.
  it("lets Ctrl+T and Ctrl+W through only from a tab-chord field in Browser mode", () => {
    const surface = document.createElement("div");
    surface.setAttribute("data-maho-tab-chords", "");
    const omnibox = document.createElement("input");
    surface.appendChild(omnibox);
    const settingsField = document.createElement("input");
    document.body.append(surface, settingsField);
    try {
      for (const browserMode of [true, false]) {
        const handlers = { "tab.newTerminal": vi.fn(), "tab.close": vi.fn(), "tab.newBrowser": vi.fn() };
        const { unmount } = renderHook(() => useShortcuts(handlers, { isMac: false, browserMode }));
        const t = new KeyboardEvent("keydown", { key: "t", ctrlKey: true, bubbles: true, cancelable: true });
        omnibox.dispatchEvent(t);
        fireEvent.keyDown(omnibox, { key: "w", ctrlKey: true });
        fireEvent.keyDown(omnibox, { key: "b", ctrlKey: true, shiftKey: true });
        const calls = browserMode ? 1 : 0;
        expect(handlers["tab.newTerminal"]).toHaveBeenCalledTimes(calls);
        expect(handlers["tab.close"]).toHaveBeenCalledTimes(calls);
        expect(t.defaultPrevented).toBe(browserMode);
        // Only the two Browser-mode tab chords are exempt.
        expect(handlers["tab.newBrowser"]).not.toHaveBeenCalled();

        // An unmarked app field (Settings, Create Space, Space rename) keeps the chord.
        const typed = new KeyboardEvent("keydown", { key: "w", ctrlKey: true, bubbles: true, cancelable: true });
        settingsField.dispatchEvent(typed);
        fireEvent.keyDown(settingsField, { key: "t", ctrlKey: true });
        expect(handlers["tab.close"]).toHaveBeenCalledTimes(calls);
        expect(handlers["tab.newTerminal"]).toHaveBeenCalledTimes(calls);
        expect(typed.defaultPrevented).toBe(false);
        unmount();
      }
    } finally {
      surface.remove();
      settingsField.remove();
    }
  });

  it("treats any visible dialog except a tab-chord surface as a modal over Browser mode", () => {
    expect(isBrowserModeBlockedByModal()).toBe(false);
    const commandBar = document.createElement("div");
    commandBar.setAttribute("role", "dialog");
    commandBar.setAttribute("data-maho-tab-chords", "");
    document.body.appendChild(commandBar);
    try {
      expect(isBrowserModeBlockedByModal()).toBe(false);
      const settings = document.createElement("div");
      settings.setAttribute("role", "dialog");
      document.body.appendChild(settings);
      expect(isBrowserModeBlockedByModal()).toBe(true);
      settings.setAttribute("aria-hidden", "true");
      expect(isBrowserModeBlockedByModal()).toBe(false);
      settings.removeAttribute("aria-hidden");
      settings.setAttribute("role", "alertdialog");
      expect(isBrowserModeBlockedByModal()).toBe(true);
      settings.remove();
    } finally {
      commandBar.remove();
    }
  });

  it("ignores chords typed into the shortcut recorder", () => {
    const handlers = { "settings.toggle": vi.fn() };
    renderHook(() => useShortcuts(handlers, { isMac: false }));
    const recorder = document.createElement("div");
    recorder.setAttribute("data-shortcut-recorder", "");
    const recorderInput = document.createElement("input");
    recorder.appendChild(recorderInput);
    const plain = document.createElement("div");
    document.body.append(recorder, plain);

    const recorded = new KeyboardEvent("keydown", { key: ",", ctrlKey: true, bubbles: true, cancelable: true });
    recorderInput.dispatchEvent(recorded);
    expect(handlers["settings.toggle"]).not.toHaveBeenCalled();
    expect(recorded.defaultPrevented).toBe(false);

    fireEvent.keyDown(plain, { key: ",", ctrlKey: true });
    expect(handlers["settings.toggle"]).toHaveBeenCalledOnce();
    recorder.remove();
    plain.remove();
  });
});

type ImeEventInit = KeyboardEventInit & { keyCode?: number };

// A physical shortcut chord as it arrives from the OS: the `code` still reflects
// the shortcut key even while the keystroke is owned by an IME.
const IME_CHORDS: readonly { readonly name: string; readonly actionId: ShortcutActionId; readonly base: ImeEventInit }[] = [
  { name: "Ctrl+K command palette", actionId: "commandPalette.open", base: { key: "k", code: "KeyK", ctrlKey: true } },
  { name: "Ctrl+1 tab select", actionId: "tab.select1", base: { key: "1", code: "Digit1", ctrlKey: true } },
];

// Each entry isolates ONE IME-ownership signal so dropping any single guard
// clause in matchesBinding fails at least one case:
//  - isComposing: spec-compliant engines, key value stays the physical letter
//  - keyCode 229: legacy WebKit, isComposing false, key value stays physical
//  - key "Process": legacy composition marker without keyCode/isComposing
//  - key "Dead": dead-key composition without keyCode/isComposing
const IME_SIGNALS: readonly { readonly label: string; readonly overrides: ImeEventInit }[] = [
  { label: "isComposing-only", overrides: { isComposing: true } },
  { label: "keyCode 229-only", overrides: { isComposing: false, keyCode: 229 } },
  { label: "key Process-only", overrides: { isComposing: false, key: "Process" } },
  { label: "key Dead-only", overrides: { isComposing: false, key: "Dead" } },
];

const IME_CASES: readonly [string, ShortcutActionId, ImeEventInit][] = IME_CHORDS.flatMap((chord) =>
  IME_SIGNALS.map(
    (signal) =>
      [`${chord.name} / ${signal.label}`, chord.actionId, { ...chord.base, ...signal.overrides }] as [
        string,
        ShortcutActionId,
        ImeEventInit,
      ],
  ),
);

describe("IME-owned keydown handling", () => {
  it.each(IME_CASES)("ignores IME-owned keydown and leaves default intact: %s", (_label, actionId, eventInit) => {
    const handler = vi.fn();
    const handlers = { [actionId]: handler } as Partial<Record<ShortcutActionId, () => void>>;
    renderHook(() => useShortcuts(handlers, { isMac: false }));

    const imeEvent = new KeyboardEvent("keydown", { bubbles: true, cancelable: true, ...eventInit });
    window.dispatchEvent(imeEvent);

    expect(handler).not.toHaveBeenCalled();
    expect(imeEvent.defaultPrevented).toBe(false);
  });

  it.each(IME_CHORDS.map((chord) => [chord.name, chord.actionId, chord.base] as [string, ShortcutActionId, ImeEventInit]))(
    "still routes %s when not IME-composing",
    (_label, actionId, base) => {
      const handler = vi.fn();
      const handlers = { [actionId]: handler } as Partial<Record<ShortcutActionId, () => void>>;
      renderHook(() => useShortcuts(handlers, { isMac: false }));

      const realEvent = new KeyboardEvent("keydown", { bubbles: true, cancelable: true, ...base });
      window.dispatchEvent(realEvent);

      expect(handler).toHaveBeenCalledOnce();
      expect(realEvent.defaultPrevented).toBe(true);
    },
  );
});

describe("AltGr-owned keydown handling", () => {
  it("ignores an AltGr keydown that collides with the Ctrl+Alt unsplit chord and leaves default intact", () => {
    const handler = vi.fn();
    renderHook(() => useShortcuts({ "terminal.unsplit": handler }, { isMac: false }));

    // On Windows/Linux, AltGr reports ctrlKey+altKey while producing a typed
    // glyph; getModifierState("AltGraph") is the only signal distinguishing it
    // from a real Ctrl+Alt chord. Window-capture would otherwise eat the glyph.
    const altGrEvent = new KeyboardEvent("keydown", {
      key: "\u0111",
      code: "KeyD",
      ctrlKey: true,
      altKey: true,
      modifierAltGraph: true,
      bubbles: true,
      cancelable: true,
    });
    window.dispatchEvent(altGrEvent);

    expect(handler).not.toHaveBeenCalled();
    expect(altGrEvent.defaultPrevented).toBe(false);
  });

  it("still unsplits on a real Ctrl+Alt+D chord when AltGraph is not active", () => {
    const handler = vi.fn();
    renderHook(() => useShortcuts({ "terminal.unsplit": handler }, { isMac: false }));

    const chordEvent = new KeyboardEvent("keydown", {
      key: "d",
      code: "KeyD",
      ctrlKey: true,
      altKey: true,
      modifierAltGraph: false,
      bubbles: true,
      cancelable: true,
    });
    window.dispatchEvent(chordEvent);

    expect(handler).toHaveBeenCalledOnce();
    expect(chordEvent.defaultPrevented).toBe(true);
  });
});

function canonicalChordKey(binding: ShortcutBinding): string {
  const parts: string[] = [];
  if (binding.mod) parts.push("Mod");
  if (binding.control) parts.push("Control");
  if (binding.alt) parts.push("Alt");
  if (binding.shift) parts.push("Shift");
  parts.push(binding.key);
  return parts.join("+");
}

function collectShortcutCollisions(): Record<string, string[]> {
  const map: Record<string, string[]> = {};
  for (const shortcut of SHORTCUTS) {
    const chord = canonicalChordKey(shortcut.binding);
    if (!map[chord]) {
      map[chord] = [];
    }
    map[chord].push(shortcut.id);
  }
  const collisions: Record<string, string[]> = {};
  for (const [chord, ids] of Object.entries(map)) {
    if (ids.length > 1) {
      collisions[chord] = [...ids].sort();
    }
  }
  return collisions;
}

describe("shortcut chord collision invariants", () => {
  it("Mod+P prints in a browser tab and opens the palette elsewhere", () => {
    const print = vi.fn();
    const palette = vi.fn();
    const inBrowser = renderHook(() =>
      useShortcuts({ "browser.print": print, "commandPalette.open": palette }, { isMac: true }),
    );
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "p", code: "KeyP", metaKey: true, bubbles: true, cancelable: true }));
    expect(print).toHaveBeenCalledOnce();
    expect(palette).not.toHaveBeenCalled();
    inBrowser.unmount();

    const elsewhere = renderHook(() =>
      useShortcuts({ "browser.print": undefined, "commandPalette.open": palette }, { isMac: false }),
    );
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "p", code: "KeyP", ctrlKey: true, bubbles: true, cancelable: true }));
    expect(palette).toHaveBeenCalledOnce();
    elsewhere.unmount();
  });

  it("collision inventory is exactly the known colliding pairs", () => {
    const collisions = collectShortcutCollisions();
    expect(collisions).toEqual({
      "Mod+[": ["browser.back", "terminal.focusPrevious"],
      "Mod+]": ["browser.forward", "terminal.focusNext"],
      "Mod+d": ["browser.bookmarkPage", "terminal.splitRight"],
      "Mod+f": ["browser.find", "terminal.search"],
      "Mod+=": ["browser.zoomIn", "zoom.in"],
      "Mod+-": ["browser.zoomOut", "zoom.out"],
      "Mod+0": ["browser.zoomReset", "zoom.reset"],
      "Mod+Shift+r": ["browser.hardReload", "terminal.restart"],
    });
    // terminal.copyMode (Mod+Shift+Space) shares its chord with nothing.
    expect(Object.values(collisions).flat()).not.toContain("terminal.copyMode");
  });

  it("pane resize, tab move, duplicate and current-directory chords are free on every platform and preset", () => {
    const ids: readonly ShortcutActionId[] = [
      "tab.newTerminalAtCwd", "tab.duplicate", "tab.moveLeft", "tab.moveRight",
      "terminal.resizeLeft", "terminal.resizeRight", "terminal.resizeUp", "terminal.resizeDown",
    ];
    for (const isMac of [true, false]) {
      for (const preset of ["default", "terminal-first"] as const) {
        const resolved = resolvedShortcuts({}, preset, isMac, true);
        const webRows = buildShortcutHelpGroups(resolved, isMac, true).flatMap((group) => group.shortcuts);
        for (const id of ids) {
          const shortcut = resolved.find((candidate) => candidate.id === id)!;
          for (const binding of [shortcut.binding, ...(shortcut.aliases ?? [])]) {
            expect(findConflict(id, binding, {}, isMac, preset), `${id} isMac=${isMac} ${preset}`).toBeNull();
          }
          expect(webRows.find((row) => row.id === id)).toMatchObject({ conflict: false });
        }
      }
    }
    expect(findConflict("tab.duplicate", { key: "c", mod: true }, {}, true)).toMatchObject({ kind: "reserved" });
    expect(findConflict("tab.newTerminalAtCwd", { key: "v", control: true }, {}, false)).toMatchObject({ kind: "reserved" });
  });

  it("every colliding pair spans the browser/terminal surface split", () => {
    const collisions = collectShortcutCollisions();
    for (const [chord, ids] of Object.entries(collisions)) {
      // App.tsx guarantees only one surface's handlers are registered at a time,
      // so a collision is safe only if the two ids belong to different surfaces.
      // A collision between two same-surface ids would be a real, unresolvable conflict.
      expect(ids).toHaveLength(2);
      const hasBrowser = ids.some((id) => id.startsWith("browser."));
      // zoom.* is the terminal font zoom.
      const hasTerminal = ids.some((id) => id.startsWith("terminal.") || id.startsWith("zoom."));
      expect(hasBrowser, `Expected chord ${chord} to have a browser action`).toBe(true);
      expect(hasTerminal, `Expected chord ${chord} to have a terminal action`).toBe(true);
    }
  });

  it("Mod+=, Mod+Shift+=, Mod+- and Mod+0 zoom the browser page in a browser tab and the terminal font elsewhere", () => {
    const chords: readonly [KeyboardEventInit, "In" | "Out" | "Reset"][] = [
      [{ key: "=", code: "Equal" }, "In"],
      [{ key: "+", code: "Equal", shiftKey: true }, "In"],
      [{ key: "+", code: "NumpadAdd" }, "In"],
      [{ key: "-", code: "Minus" }, "Out"],
      [{ key: "0", code: "Digit0" }, "Reset"],
    ];
    for (const isMac of [true, false]) {
      for (const [init, direction] of chords) {
        const browserZoom = vi.fn();
        const terminalZoom = vi.fn();
        const browserId = `browser.zoom${direction}` as ShortcutActionId;
        const terminalId = `zoom.${direction.toLowerCase()}` as ShortcutActionId;
        const press = () => {
          const event = new KeyboardEvent("keydown", { ...init, metaKey: isMac, ctrlKey: !isMac, bubbles: true, cancelable: true });
          window.dispatchEvent(event);
          return event;
        };
        // App registers the browser handler and drops the terminal one while a browser owns shortcuts.
        const inBrowser = renderHook(() => useShortcuts({ [browserId]: browserZoom, [terminalId]: undefined }, { isMac }));
        expect(press().defaultPrevented).toBe(true);
        expect(browserZoom).toHaveBeenCalledOnce();
        expect(terminalZoom).not.toHaveBeenCalled();
        inBrowser.unmount();

        const elsewhere = renderHook(() => useShortcuts({ [browserId]: undefined, [terminalId]: terminalZoom }, { isMac }));
        expect(press().defaultPrevented).toBe(true);
        expect(terminalZoom).toHaveBeenCalledOnce();
        expect(browserZoom).toHaveBeenCalledOnce();
        elsewhere.unmount();
      }
    }
  });

  it("browser zoom follows a user override without moving the terminal font zoom", () => {
    const browserZoom = vi.fn();
    const terminalZoom = vi.fn();
    const overrides = { "browser.zoomIn": { key: "i", mod: true, alt: true } };
    const { unmount } = renderHook(() =>
      useShortcuts({ "browser.zoomIn": browserZoom, "zoom.in": terminalZoom }, { isMac: true, overrides }),
    );
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "i", code: "KeyI", metaKey: true, altKey: true, bubbles: true, cancelable: true }));
    expect(browserZoom).toHaveBeenCalledOnce();
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "=", code: "Equal", metaKey: true, bubbles: true, cancelable: true }));
    expect(terminalZoom).toHaveBeenCalledOnce();
    expect(browserZoom).toHaveBeenCalledOnce();
    unmount();
  });

  it("dispatcher resolves each chord by which surface's handler is registered", () => {
    // 1. With ONLY browser.back registered (terminal handler absent), dispatching Mod+[ calls browser handler
    const browserBack1 = vi.fn();
    const terminalPrev1 = vi.fn();
    const { unmount: unmount1 } = renderHook(() =>
      useShortcuts({ "browser.back": browserBack1, "terminal.focusPrevious": undefined }, { isMac: true }),
    );
    const ev1 = new KeyboardEvent("keydown", { key: "[", code: "BracketLeft", metaKey: true, bubbles: true, cancelable: true });
    window.dispatchEvent(ev1);
    expect(ev1.defaultPrevented).toBe(true);
    expect(browserBack1).toHaveBeenCalledOnce();
    expect(terminalPrev1).not.toHaveBeenCalled();
    unmount1();

    // 2. With ONLY terminal.focusPrevious registered (browser handler absent), dispatching Mod+[ calls terminal handler
    const browserBack2 = vi.fn();
    const terminalPrev2 = vi.fn();
    const { unmount: unmount2 } = renderHook(() =>
      useShortcuts({ "browser.back": undefined, "terminal.focusPrevious": terminalPrev2 }, { isMac: true }),
    );
    const ev2 = new KeyboardEvent("keydown", { key: "[", code: "BracketLeft", metaKey: true, bubbles: true, cancelable: true });
    window.dispatchEvent(ev2);
    expect(ev2.defaultPrevented).toBe(true);
    expect(terminalPrev2).toHaveBeenCalledOnce();
    expect(browserBack2).not.toHaveBeenCalled();
    unmount2();

    // 3. With ONLY browser.forward registered (terminal handler absent), dispatching Mod+] calls browser handler
    const browserForward1 = vi.fn();
    const terminalNext1 = vi.fn();
    const { unmount: unmount3 } = renderHook(() =>
      useShortcuts({ "browser.forward": browserForward1, "terminal.focusNext": undefined }, { isMac: true }),
    );
    const ev3 = new KeyboardEvent("keydown", { key: "]", code: "BracketRight", metaKey: true, bubbles: true, cancelable: true });
    window.dispatchEvent(ev3);
    expect(ev3.defaultPrevented).toBe(true);
    expect(browserForward1).toHaveBeenCalledOnce();
    expect(terminalNext1).not.toHaveBeenCalled();
    unmount3();

    // 4. With ONLY terminal.focusNext registered (browser handler absent), dispatching Mod+] calls terminal handler
    const browserForward2 = vi.fn();
    const terminalNext2 = vi.fn();
    const { unmount: unmount4 } = renderHook(() =>
      useShortcuts({ "browser.forward": undefined, "terminal.focusNext": terminalNext2 }, { isMac: true }),
    );
    const ev4 = new KeyboardEvent("keydown", { key: "]", code: "BracketRight", metaKey: true, bubbles: true, cancelable: true });
    window.dispatchEvent(ev4);
    expect(ev4.defaultPrevented).toBe(true);
    expect(terminalNext2).toHaveBeenCalledOnce();
    expect(browserForward2).not.toHaveBeenCalled();
    unmount4();
  });

  it("documents precedence order when both colliding handlers are registered (array order wins)", () => {
    // App.tsx must keep these mutually exclusive so this path is never taken in production.
    const browserBack = vi.fn();
    const terminalPrev = vi.fn();
    const { unmount } = renderHook(() =>
      useShortcuts(
        {
          "browser.back": browserBack,
          "terminal.focusPrevious": terminalPrev,
        },
        { isMac: true },
      ),
    );

    const ev = new KeyboardEvent("keydown", { key: "[", code: "BracketLeft", metaKey: true, bubbles: true, cancelable: true });
    window.dispatchEvent(ev);
    expect(ev.defaultPrevented).toBe(true);
    expect(browserBack).toHaveBeenCalledOnce();
    expect(terminalPrev).not.toHaveBeenCalled();
    unmount();
  });
});

describe("macOS platform detection", () => {
  const MAC_PLATFORM = "MacIntel";
  const MAC_USER_AGENT =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Version/17.0 Safari/605.1.15";

  // jsdom answers for its own host: the `process.platform` fallback would report macOS
  // on every developer Mac and hide whatever the browser signals decided, so it is
  // pinned off here. `maxTouchPoints` is defined explicitly (possibly as undefined)
  // because jsdom's prototype carries it and an own undefined value is what the
  // detector sees for a property the webview never exposes.
  function withPlatformSignals<T>(
    platform: string,
    userAgent: string,
    maxTouchPoints: number | undefined,
    run: () => T,
  ): T {
    const processPlatform = Object.getOwnPropertyDescriptor(process, "platform");
    Object.defineProperty(navigator, "platform", { value: platform, configurable: true });
    Object.defineProperty(navigator, "userAgent", { value: userAgent, configurable: true });
    Object.defineProperty(navigator, "maxTouchPoints", { value: maxTouchPoints, configurable: true });
    Object.defineProperty(process, "platform", { value: "linux", configurable: true });
    try {
      return run();
    } finally {
      const stubbed: { platform?: unknown; userAgent?: unknown; maxTouchPoints?: unknown } = navigator;
      delete stubbed.platform;
      delete stubbed.userAgent;
      delete stubbed.maxTouchPoints;
      if (processPlatform) Object.defineProperty(process, "platform", processPlatform);
    }
  }

  function detectMac(platform: string, userAgent: string, maxTouchPoints?: number): boolean {
    return withPlatformSignals(platform, userAgent, maxTouchPoints, () => isMacShortcutPlatform());
  }

  it("detects macOS when the webview does not expose maxTouchPoints", () => {
    // Given: a Mac webview missing the property entirely, so `undefined` reaches both branches.
    // When: detection runs from the platform string and, separately, from the user agent alone.
    // Then: neither branch loses macOS to the absent property.
    expect(detectMac(MAC_PLATFORM, MAC_USER_AGENT)).toBe(true);
    expect(detectMac("Linux x86_64", MAC_USER_AGENT)).toBe(true);
  });

  it("still detects macOS when maxTouchPoints is reported as zero", () => {
    expect(detectMac(MAC_PLATFORM, MAC_USER_AGENT, 0)).toBe(true);
    expect(detectMac("Linux x86_64", MAC_USER_AGENT, 0)).toBe(true);
  });

  it("does not treat a touch-capable MacIntel device as macOS", () => {
    // Given: an iPad with a hardware keyboard, which reports the Mac platform string
    // and a Macintosh user agent and is separated from a real Mac only by touch points.
    // When: detection runs.
    // Then: a non-zero count still disqualifies it in both branches.
    expect(detectMac(MAC_PLATFORM, MAC_USER_AGENT, 5)).toBe(false);
    expect(detectMac("Linux x86_64", MAC_USER_AGENT, 5)).toBe(false);
  });

  it("resolves Mod to Cmd on a Mac webview without maxTouchPoints", () => {
    // The regression this guards: losing macOS detection turns the label into Ctrl+T.
    expect(
      withPlatformSignals(MAC_PLATFORM, MAC_USER_AGENT, undefined, () => shortcutLabel("tab.newTerminal")),
    ).toBe("⌘T");
  });

  it("formats native menu accelerators in Tauri syntax and omits unbound shortcuts", () => {
    expect(shortcutAccelerator("tab.newTerminal", true)).toBe("CmdOrCtrl+T");
    expect(shortcutAccelerator("tab.newChat", true)).toBe("CmdOrCtrl+Alt+T");
    expect(shortcutAccelerator("tab.newBrowser", true)).toBe("CmdOrCtrl+Shift+B");
    expect(shortcutAccelerator("tab.newTerminal", false)).toBe("CmdOrCtrl+T");
    expect(shortcutAccelerator("tab.newTerminal", true, { "tab.newTerminal": null })).toBeUndefined();
    expect(formatBindingAccelerator({ key: ",", mod: true }, true)).toBe("CmdOrCtrl+Comma");
    expect(formatBindingAccelerator({ key: " ", mod: true, shift: true }, true)).toBe("CmdOrCtrl+Shift+Space");
    expect(formatBindingAccelerator({ key: "" }, true)).toBeUndefined();
  });
});

describe("routeNativeBrowserModeShortcut", () => {
  it("maps page-focused tab chords to Maho actions in Browser mode", () => {
    expect(routeNativeBrowserModeShortcut("tab-close", "browser")).toBe("close-tab");
    expect(routeNativeBrowserModeShortcut("tab-new-browser", "browser")).toBe("new-tab");
    expect(routeNativeBrowserModeShortcut("tab-next", "browser")).toBe("switcher-next");
    expect(routeNativeBrowserModeShortcut("tab-previous", "browser")).toBe("switcher-prev");
    expect(routeNativeBrowserModeShortcut("tab-cycle-next", "browser")).toBe("cycle-next");
    expect(routeNativeBrowserModeShortcut("tab-cycle-previous", "browser")).toBe("cycle-prev");
    expect(routeNativeBrowserModeShortcut("tab-cycle-next", "worktrees")).toBeNull();
    expect(routeNativeBrowserModeShortcut("focus-address", "browser")).toBe("command-bar");
  });

  it("swallows worktree-layout actions in Browser mode so the hidden layout never changes", () => {
    for (const action of ["split-right", "split-down", "tab-new-terminal"]) {
      expect(routeNativeBrowserModeShortcut(action, "browser")).toBe(NATIVE_BROWSER_MODE_SWALLOW);
      expect(routeNativeBrowserModeShortcut(action, "worktrees")).toBeNull();
    }
    expect(routeNativeBrowserModeShortcut("tab-select-0", "browser")).toBeNull();
  });

  // F_theme r7 cell 4: tab.select N in Browser mode activates Maho tab N.
  it("maps page-focused tab-select-N to the Maho select-N action in Browser mode", () => {
    expect(routeNativeBrowserModeShortcut("tab-select-1", "browser")).toBe("select-1");
    expect(routeNativeBrowserModeShortcut("tab-select-9", "browser")).toBe("select-9");
    expect(routeNativeBrowserModeShortcut("tab-select-2", "worktrees")).toBeNull();
  });

  it("leaves other actions and other modes to the worktree handlers", () => {
    expect(routeNativeBrowserModeShortcut("reload", "browser")).toBeNull();
    expect(routeNativeBrowserModeShortcut("toString", "browser")).toBeNull();
    for (const mode of ["worktrees", "supervisor", "remoteDesktop"] as const) {
      expect(routeNativeBrowserModeShortcut("tab-close", mode)).toBeNull();
    }
  });
});
