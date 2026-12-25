import { fireEvent, render, screen, within } from "@testing-library/react";
import { GitBranch, TerminalSquare } from "lucide-react";
import { useState } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { setAdvancedFeaturesFallbackForTests } from "../lib/advancedFeatures";
import { clearThemeDraftPreview, getThemeDraftPreview, loadAppearanceSettings, saveAppearanceSettings, setThemeDraftPreview, useAppearanceSettings } from "../lib/appearanceSettings";
import type { PaletteItem } from "../lib/commandPalette/types";
import { executePaletteOpenInSplit, planPaletteOpenInSplit } from "../lib/paletteSplit";
import { isMacShortcutPlatform, shortcutLabel } from "../lib/shortcuts";
import type { PaneNode } from "../state/paneTree";
import type { ThemeDocumentV1 } from "../lib/themeDocument";
import type { TerminalTab, Worktree } from "../lib/types";
import { CommandPalette } from "./CommandPalette";

const browserFocus = vi.hoisted(() => ({
  focusAppWebview: vi.fn(async () => undefined),
  focusBrowser: vi.fn(async () => undefined),
}));
vi.mock("../lib/browserTauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../lib/browserTauri")>()),
  focusAppWebview: browserFocus.focusAppWebview,
  focusBrowser: browserFocus.focusBrowser,
}));

const worktrees: Worktree[] = [
  {
    path: "/repo/main",
    head: "abc123",
    branch: "refs/heads/orca/ws/main",
    bare: false,
    detached: false,
    locked: null,
    prunable: null,
  },
  {
    path: "/repo/feature",
    head: "def456",
    branch: "refs/heads/orca/ws/feature-search",
    bare: false,
    detached: false,
    locked: null,
    prunable: null,
  },
];

const tabs: TerminalTab[] = [
  { id: "tab-main", label: "main", sessionId: "session-main" },
  { id: "tab-feature", label: "feature shell", sessionId: "session-feature" },
];

const customThemes: ThemeDocumentV1[] = [
  { version: 1, id: "user-ocean", name: "Ocean", appearance: "dark", colors: { canvas: "#101214" } },
  { version: 1, id: "sunrise", name: "Sunrise", appearance: "light", colors: { canvas: "#ffffff" } },
];

function AppearancePalette({ onOpen = () => {} }: { onOpen?: () => void }) {
  const appearance = useAppearanceSettings();
  const [open, setOpen] = useState(true);
  return (
    <CommandPalette
      open={open}
      worktrees={worktrees}
      tabs={tabs}
      onSelectWorktree={() => {}}
      onSelectTab={() => {}}
      appearance={{ ...appearance, onOpen }}
      onClose={() => setOpen(false)}
    />
  );
}

describe("CommandPalette", () => {
  beforeEach(() => {
    localStorage.clear();
    clearThemeDraftPreview();
    browserFocus.focusAppWebview.mockClear();
  });

  it("takes the keyboard back from a page view when it opens, then focuses its field", async () => {
    // Mod+K forwarded by a focused Chromium page opens the palette while the engine window still
    // holds OS keyboard focus; without this the field received no key (todo 60).
    let release: () => void = () => undefined;
    browserFocus.focusAppWebview.mockImplementationOnce(() => new Promise<undefined>((resolve) => {
      release = () => resolve(undefined);
    }));
    render(<AppearancePalette />);
    const input = screen.getByRole("combobox", { name: "Search commands" });
    expect(browserFocus.focusAppWebview).toHaveBeenCalledTimes(1);
    input.blur();
    release();
    await vi.waitFor(() => expect(input).toHaveFocus());
  });

  it("filters appearance commands and preserves worktrees and tabs for an empty query", () => {
    saveAppearanceSettings({ customThemes });
    render(<AppearancePalette />);
    expect(screen.getByRole("region", { name: "Worktrees" })).toBeInTheDocument();
    expect(screen.getByRole("region", { name: "Sessions / Tabs" })).toBeInTheDocument();

    const input = screen.getByPlaceholderText("Search commands, themes, worktrees, and tabs…");
    fireEvent.change(input, { target: { value: "theme" } });
    const commands = within(screen.getByRole("region", { name: "Commands" }));
    expect(commands.getAllByRole("button").map((button) => button.dataset.commandId)).toEqual([
      "appearance.theme.user-ocean", "appearance.theme.sunrise", "appearance.cycleTheme", "theme-picker.open",
    ]);
    expect(screen.queryByRole("region", { name: "Worktrees" })).not.toBeInTheDocument();
    expect(screen.queryByRole("region", { name: "Sessions / Tabs" })).not.toBeInTheDocument();

    fireEvent.change(input, { target: { value: "zzz" } });
    expect(screen.queryByRole("region", { name: "Commands" })).not.toBeInTheDocument();
    expect(document.querySelectorAll("[data-command-id]")).toHaveLength(0);
    fireEvent.change(input, { target: { value: "theme" } });
    expect(document.querySelector('[data-command-id="appearance.cycleTheme"]')).toBeInTheDocument();
  });

  it.each([true, false])("cycles the stored built-in theme and closes (saved user themes: %s)", (hasThemes) => {
    saveAppearanceSettings({ theme: "dark", customThemes: hasThemes ? customThemes : [], activeCustomThemeId: hasThemes ? "user-ocean" : null });
    render(<AppearancePalette />);
    const command = document.querySelector('[data-command-id="appearance.cycleTheme"]')!;
    expect(command.querySelector("kbd")).toHaveTextContent(shortcutLabel("appearance.cycleTheme", isMacShortcutPlatform()));
    fireEvent.click(command);
    expect(loadAppearanceSettings()).toMatchObject({ theme: "light", activeCustomThemeId: null });
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
  });

  it("reselects a saved user theme through the store and closes", () => {
    saveAppearanceSettings({ customThemes, theme: "light", themeHalves: { light: "sunrise", dark: "user-ocean" } });
    render(<AppearancePalette />);
    setThemeDraftPreview(customThemes[1]);
    fireEvent.click(document.querySelector('[data-command-id="appearance.theme.user-ocean"]')!);
    expect(loadAppearanceSettings().themeHalves).toBeUndefined();
    expect(getThemeDraftPreview()).toBeNull();
    expect(loadAppearanceSettings()).toMatchObject({ theme: "light", activeCustomThemeId: "user-ocean" });
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
  });

  it("opens the picker from theme search and rolls preview back without changing saved halves", () => {
    const themeHalves = { light: "sunrise", dark: "user-ocean" };
    saveAppearanceSettings({ customThemes, themeHalves });
    render(<AppearancePalette />);
    fireEvent.change(screen.getByRole("combobox", { name: "Search commands" }), { target: { value: "theme" } });
    const browse = document.querySelector('[data-command-id="theme-picker.open"]')!;
    expect(browse.querySelector("kbd")).toBeNull();
    fireEvent.click(browse);
    const picker = screen.getByRole("region", { name: "Theme picker" });
    const builtins = within(picker).getAllByRole("button").filter((button) => button.textContent?.includes("Built-in"));
    expect(builtins).toHaveLength(4);
    fireEvent.mouseEnter(within(picker).getByRole("button", { name: /Sunrise/ }));
    expect(getThemeDraftPreview()?.doc.id).toBe("sunrise");
    fireEvent.keyDown(window, { key: "Escape" });
    expect(getThemeDraftPreview()).toBeNull();
    expect(loadAppearanceSettings().themeHalves).toEqual(themeHalves);
    expect(screen.getByRole("combobox", { name: "Search commands" })).toBeInTheDocument();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
  });

  it.each(["charcoal", "system", "light", "dark"])("selects built-in %s and clears split selection and preview", (theme) => {
    saveAppearanceSettings({ customThemes, themeHalves: { light: "sunrise", dark: "user-ocean" } });
    render(<AppearancePalette />);
    fireEvent.click(document.querySelector('[data-command-id="theme-picker.open"]')!);
    const picker = screen.getByRole("region", { name: "Theme picker" });
    const button = within(picker).getByRole("button", { name: new RegExp(`^${theme === "system" ? "System" : theme === "light" ? "Light" : theme === "charcoal" ? "Charcoal" : "Dark"}`) });
    setThemeDraftPreview(customThemes[0]);
    fireEvent.click(button);
    expect(loadAppearanceSettings()).toMatchObject({ theme, activeCustomThemeId: null });
    expect(loadAppearanceSettings().themeHalves).toBeUndefined();
    expect(getThemeDraftPreview()).toBeNull();
  });

  it("opens the supplied appearance surface with a shortcut hint and closes", () => {
    const onOpen = vi.fn();
    render(<AppearancePalette onOpen={onOpen} />);
    const command = document.querySelector('[data-command-id="appearance.openSettings"]')!;
    expect(command.querySelector("kbd")).toHaveTextContent(shortcutLabel("appearance.openSettings", isMacShortcutPlatform()));
    fireEvent.click(command);
    expect(onOpen).toHaveBeenCalledOnce();
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
  });

  it("hides appearance commands and shortcut hints when no appearance surface is installed", () => {
    saveAppearanceSettings({ customThemes });
    const { container } = render(
      <CommandPalette open worktrees={worktrees} tabs={tabs} onSelectWorktree={vi.fn()} onSelectTab={vi.fn()} onClose={vi.fn()} />,
    );
    expect(container.querySelector('[data-command-id^="appearance."]')).not.toBeInTheDocument();
    for (const id of ["appearance.cycleTheme", "appearance.openSettings"] as const) {
      const hint = shortcutLabel(id, isMacShortcutPlatform());
      expect(Array.from(container.querySelectorAll("kbd")).some((kbd) => kbd.textContent === hint)).toBe(false);
    }
  });
  it("lists worktrees and terminal tabs and switches the selected item", () => {
    const onSelectWorktree = vi.fn();
    const onSelectTab = vi.fn();
    const onClose = vi.fn();

    render(
      <CommandPalette
        open
        worktrees={worktrees}
        tabs={tabs}
        onSelectWorktree={onSelectWorktree}
        onSelectTab={onSelectTab}
        onClose={onClose}
      />,
    );

    expect(screen.getByRole("dialog", { name: "Command palette" })).toBeInTheDocument();
    fireEvent.change(screen.getByPlaceholderText("Search commands, worktrees, and tabs…"), { target: { value: "feature" } });
    fireEvent.click(screen.getByRole("button", { name: /feature-search/i }));
    expect(onSelectWorktree).toHaveBeenCalledWith(worktrees[1]);
    expect(onClose).toHaveBeenCalledOnce();

    fireEvent.change(screen.getByPlaceholderText("Search commands, worktrees, and tabs…"), { target: { value: "shell" } });
    fireEvent.click(screen.getByRole("button", { name: /feature shell/i }));
    expect(onSelectTab).toHaveBeenCalledWith("tab-feature");
  });

  it("closes on Escape", () => {
    const onClose = vi.fn();
    render(
      <CommandPalette open worktrees={worktrees} tabs={tabs} onSelectWorktree={vi.fn()} onSelectTab={vi.fn()} onClose={onClose} />,
    );
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledOnce();
  });
  it("offers New Window only when the desktop shell provides it", () => {
    const onNewWindow = vi.fn();
    const onClose = vi.fn();
    const first = render(
      <CommandPalette open worktrees={worktrees} tabs={tabs} onSelectWorktree={vi.fn()} onSelectTab={vi.fn()} onClose={vi.fn()} />,
    );
    expect(within(first.container).queryByRole("button", { name: "New Window" })).not.toBeInTheDocument();
    first.unmount();

    const { container } = render(
      <CommandPalette open worktrees={worktrees} tabs={tabs} onSelectWorktree={vi.fn()} onSelectTab={vi.fn()} onNewWindow={onNewWindow} onClose={onClose} />,
    );
    const palette = within(container);
    fireEvent.change(palette.getByPlaceholderText("Search commands, worktrees, and tabs…"), { target: { value: "window" } });
    const command = palette.getByRole("button", { name: "New Window" });
    expect(command).toHaveAttribute("data-command-id", "window.new");
    fireEvent.click(command);
    expect(onNewWindow).toHaveBeenCalledOnce();
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("ranks prefix and word-boundary hits first and highlights merged spans with <mark>", () => {
    render(
      <CommandPalette open worktrees={worktrees} tabs={tabs} onSelectWorktree={vi.fn()} onSelectTab={vi.fn()} onClose={vi.fn()} />,
    );
    fireEvent.change(screen.getByPlaceholderText("Search commands, worktrees, and tabs…"), { target: { value: "shell" } });
    const sessions = screen.getByRole("region", { name: "Sessions / Tabs" });
    const marks = Array.from(sessions.querySelectorAll("mark")).map((mark) => mark.textContent);
    expect(marks).toEqual(["shell"]);
    expect(within(sessions).getByRole("button", { name: "feature shell" })).toBeInTheDocument();

    fireEvent.change(screen.getByPlaceholderText("Search commands, worktrees, and tabs…"), { target: { value: "ma" } });
    const worktreeRows = within(screen.getByRole("region", { name: "Worktrees" })).getAllByRole("button");
    expect(worktreeRows[0]).toHaveTextContent("main");
    expect(worktreeRows[0].querySelector("mark")).toHaveTextContent("ma");
  });

  it("moves the active row with ArrowDown/ArrowUp/Home/End, wraps, and runs it on Enter", () => {
    const onSelectWorktree = vi.fn();
    const onSelectTab = vi.fn();
    const onClose = vi.fn();
    render(
      <CommandPalette open worktrees={worktrees} tabs={tabs} onSelectWorktree={onSelectWorktree} onSelectTab={onSelectTab} onClose={onClose} />,
    );
    const input = screen.getByPlaceholderText("Search commands, worktrees, and tabs…");
    const activeLabel = () => document.getElementById(input.getAttribute("aria-activedescendant") ?? "")?.textContent;
    expect(activeLabel()).toContain("main");
    fireEvent.keyDown(input, { key: "ArrowUp" });
    expect(activeLabel()).toBe("feature shell");
    fireEvent.keyDown(input, { key: "ArrowDown" });
    expect(activeLabel()).toContain("orca/ws/main");
    fireEvent.keyDown(input, { key: "ArrowDown" });
    expect(activeLabel()).toContain("feature-search");
    fireEvent.keyDown(input, { key: "End" });
    expect(activeLabel()).toBe("feature shell");
    fireEvent.keyDown(input, { key: "Home" });
    fireEvent.keyDown(input, { key: "ArrowDown" });
    fireEvent.keyDown(input, { key: "ArrowDown" });
    fireEvent.keyDown(input, { key: "Enter" });
    expect(onSelectTab).toHaveBeenCalledWith("tab-main");
    expect(onSelectWorktree).not.toHaveBeenCalled();
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("runs registry shortcut commands and refuses disabled ones on click and Enter", () => {
    const closeTab = vi.fn();
    const onClose = vi.fn();
    const view = render(
      <CommandPalette
        open
        worktrees={worktrees}
        tabs={tabs}
        onSelectWorktree={vi.fn()}
        onSelectTab={vi.fn()}
        shortcutHandlers={{ "tab.close": closeTab }}
        shortcutContext={{ hasActiveTab: false }}
        onClose={onClose}
      />,
    );
    const input = screen.getByPlaceholderText("Search commands, worktrees, and tabs…");
    fireEvent.change(input, { target: { value: "close active tab" } });
    const command = document.querySelector('[data-command-id="tab.close"]')!;
    expect(command).toHaveAttribute("aria-disabled", "true");
    expect(input.getAttribute("aria-activedescendant")).toBe(command.id);
    expect(document.querySelector('[data-command-id="commandPalette.open"]')).toBeNull();
    fireEvent.click(command);
    fireEvent.keyDown(input, { key: "Enter" });
    expect(closeTab).not.toHaveBeenCalled();
    expect(onClose).not.toHaveBeenCalled();

    view.rerender(
      <CommandPalette
        open
        worktrees={worktrees}
        tabs={tabs}
        onSelectWorktree={vi.fn()}
        onSelectTab={vi.fn()}
        shortcutHandlers={{ "tab.close": closeTab }}
        shortcutContext={{ hasActiveTab: true }}
        onClose={onClose}
      />,
    );
    expect(document.querySelector('[data-command-id="tab.close"]')).not.toHaveAttribute("aria-disabled");
    fireEvent.keyDown(input, { key: "Enter" });
    expect(closeTab).toHaveBeenCalledOnce();
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("opens a tab in a split with Alt+Enter or the inline Split button and refuses redundant splits", () => {
    const root: PaneNode = { type: "leaf", leafId: "leaf-main" };
    const moveTabToSplit = vi.fn();
    const onClose = vi.fn();
    const plan = (tabId: string) => planPaletteOpenInSplit(root, tabId, "tab-main", "leaf-main", { targetGroupId: "group-1" });
    const onOpenTabInSplit = vi.fn((tabId: string) => executePaletteOpenInSplit(plan(tabId), moveTabToSplit));
    const onSelectTab = vi.fn();
    render(
      <CommandPalette
        open
        worktrees={worktrees}
        tabs={tabs}
        onSelectWorktree={vi.fn()}
        onSelectTab={onSelectTab}
        onOpenTabInSplit={onOpenTabInSplit}
        canOpenTabInSplit={(tabId) => plan(tabId).ok}
        onClose={onClose}
      />,
    );
    const input = screen.getByPlaceholderText("Search commands, worktrees, and tabs…");

    fireEvent.change(input, { target: { value: "main" } });
    fireEvent.keyDown(input, { key: "Enter", altKey: true });
    expect(onOpenTabInSplit).not.toHaveBeenCalled();
    fireEvent.keyDown(input, { key: "End" });
    expect(screen.getByRole("button", { name: "Open in split" })).toBeDisabled();
    fireEvent.keyDown(input, { key: "Enter", altKey: true });
    expect(onOpenTabInSplit).not.toHaveBeenCalled();
    expect(moveTabToSplit).not.toHaveBeenCalled();
    expect(onClose).not.toHaveBeenCalled();
    expect(onSelectTab).not.toHaveBeenCalled();
    expect(screen.getByRole("dialog", { name: "Command palette" })).toBeInTheDocument();

    fireEvent.change(input, { target: { value: "shell" } });
    fireEvent.keyDown(input, { key: "Enter", altKey: true });
    expect(moveTabToSplit).toHaveBeenCalledWith("tab-feature", "group-1", "horizontal", "second", { tabId: "tab-main", leafId: "leaf-main" });
    expect(onSelectTab).not.toHaveBeenCalled();
    expect(onClose).toHaveBeenCalledOnce();

    fireEvent.click(screen.getByRole("button", { name: "Open in split" }));
    expect(moveTabToSplit).toHaveBeenCalledTimes(2);
  });

  it("hides the inline Split button when no split handler is installed", () => {
    render(
      <CommandPalette open worktrees={worktrees} tabs={tabs} onSelectWorktree={vi.fn()} onSelectTab={vi.fn()} onClose={vi.fn()} />,
    );
    const input = screen.getByPlaceholderText("Search commands, worktrees, and tabs…");
    fireEvent.change(input, { target: { value: "shell" } });
    expect(screen.queryByRole("button", { name: "Open in split" })).not.toBeInTheDocument();
    fireEvent.keyDown(input, { key: "Enter", altKey: true });
    expect(screen.getByRole("dialog", { name: "Command palette" })).toBeInTheDocument();
  });

  it("renders a concise single-line footer with navigation hints and the Palette shortcut", () => {
    const { rerender } = render(
      <CommandPalette open worktrees={worktrees} tabs={tabs} onSelectWorktree={vi.fn()} onSelectTab={vi.fn()} onClose={vi.fn()} />,
    );
    const footer = screen.getByTestId("command-palette-footer");
    expect(footer).toHaveClass("flex-wrap");
    const isMac = isMacShortcutPlatform();
    const paletteChord = shortcutLabel("commandPalette.open", isMac);
    expect(footer).toHaveTextContent("↑↓Navigate");
    expect(footer).toHaveTextContent("↵Open");
    expect(footer).not.toHaveTextContent("Split");
    expect(footer).toHaveTextContent("EscClose");
    expect(footer).toHaveTextContent(`Palette${paletteChord}`);
    // Does not dump unrelated global shortcuts into the footer.
    expect(footer).not.toHaveTextContent("Close active tab");
    expect(footer).not.toHaveTextContent(shortcutLabel("tab.close", isMac));
    expect(Array.from(footer.querySelectorAll("kbd")).map((kbd) => kbd.textContent)).toEqual([
      "↑↓",
      "↵",
      "Esc",
      paletteChord,
    ]);

    rerender(
      <CommandPalette
        open
        worktrees={worktrees}
        tabs={tabs}
        onSelectWorktree={vi.fn()}
        onSelectTab={vi.fn()}
        onOpenTabInSplit={vi.fn()}
        onClose={vi.fn()}
      />,
    );
    const splitFooter = screen.getByTestId("command-palette-footer");
    expect(splitFooter).toHaveTextContent(`${isMac ? "⌥↵" : "Alt+↵"}Split`);
    expect(Array.from(splitFooter.querySelectorAll("kbd")).map((kbd) => kbd.textContent)).toEqual([
      "↑↓",
      "↵",
      isMac ? "⌥↵" : "Alt+↵",
      "Esc",
      paletteChord,
    ]);
  });

  it("updates footer hints and empty state across default and themes modes", () => {
    render(<AppearancePalette />);
    const input = screen.getByPlaceholderText("Search commands, themes, worktrees, and tabs…");
    fireEvent.change(input, { target: { value: "zzzz-no-match" } });
    expect(screen.getByText("No matching commands, worktrees, or tabs.")).toBeInTheDocument();

    fireEvent.change(input, { target: { value: "theme" } });
    fireEvent.click(document.querySelector('[data-command-id="theme-picker.open"]')!);
    const footer = screen.getByTestId("command-palette-footer");
    expect(footer).toHaveTextContent("↑↓Navigate");
    expect(footer).toHaveTextContent("↵Apply");
    expect(footer).toHaveTextContent("EscBack");
    expect(footer).not.toHaveTextContent("Split");
  });

  it("gates Split right with browser behind advanced features", () => {
    setAdvancedFeaturesFallbackForTests(false);
    const { rerender } = render(
      <CommandPalette
        open
        worktrees={worktrees}
        tabs={tabs}
        onSelectWorktree={vi.fn()}
        onSelectTab={vi.fn()}
        onSplitWithBrowser={vi.fn()}
        onClose={vi.fn()}
      />,
    );
    expect(screen.queryByText("Split right with browser")).toBeNull();

    setAdvancedFeaturesFallbackForTests(true);
    rerender(
      <CommandPalette
        open
        worktrees={worktrees}
        tabs={tabs}
        onSelectWorktree={vi.fn()}
        onSelectTab={vi.fn()}
        onSplitWithBrowser={vi.fn()}
        onClose={vi.fn()}
      />,
    );
    expect(screen.getByText("Split right with browser")).toBeInTheDocument();
  });

  it("keeps the highlighted item selected when an attention item is inserted above it", () => {
    const runs = { first: vi.fn(), second: vi.fn(), attention: vi.fn() };
    const worktreeItems: PaletteItem[] = [
      { id: "wt:first", kind: "worktree", section: "Worktrees", title: "first", icon: GitBranch, run: runs.first },
      { id: "wt:second", kind: "worktree", section: "Worktrees", title: "second", icon: GitBranch, run: runs.second },
    ];
    const attentionItem: PaletteItem = {
      id: "att:1",
      kind: "attention",
      section: "Needs Attention",
      title: "agent done",
      icon: TerminalSquare,
      run: runs.attention,
    };
    const palette = (items: PaletteItem[]) => (
      <CommandPalette
        open
        worktrees={[]}
        tabs={[]}
        items={items}
        onSelectWorktree={vi.fn()}
        onSelectTab={vi.fn()}
        onClose={vi.fn()}
      />
    );
    const { rerender } = render(palette(worktreeItems));
    const input = screen.getByRole("combobox", { name: "Search commands" });

    // The initial highlight stays on its row too, before any arrow key.
    rerender(palette([attentionItem, ...worktreeItems]));
    fireEvent.keyDown(input, { key: "Enter" });
    expect(runs.first).toHaveBeenCalledOnce();

    rerender(palette(worktreeItems));
    fireEvent.keyDown(input, { key: "ArrowDown" });
    rerender(palette([attentionItem, ...worktreeItems]));
    fireEvent.keyDown(input, { key: "Enter" });
    expect(runs.second).toHaveBeenCalledOnce();
    expect(runs.attention).not.toHaveBeenCalled();

    // A row that disappears leaves the selection at the same place in the list.
    rerender(palette([attentionItem, worktreeItems[0]]));
    fireEvent.keyDown(input, { key: "Enter" });
    expect(runs.first).toHaveBeenCalledTimes(2);

    // A new query starts at its first row.
    rerender(palette([attentionItem, ...worktreeItems]));
    fireEvent.change(input, { target: { value: "#" } });
    fireEvent.keyDown(input, { key: "Enter" });
    expect(runs.attention).toHaveBeenCalledOnce();
  });

  it("drills into item sub-actions via ArrowRight or Mod+., filters them, and pops back on Backspace/Escape", () => {
    const onDelete = vi.fn();
    const onRename = vi.fn();
    const onClose = vi.fn();
    const richItems: PaletteItem[] = [
      {
        id: "wt:1",
        kind: "worktree",
        section: "Worktrees",
        title: "alpha",
        icon: GitBranch,
        run: vi.fn(),
        subActions: [
          { id: "delete", title: "Delete worktree", destructive: true, run: onDelete },
          {
            id: "rename",
            title: "Rename item…",
            prompt: {
              title: "Rename item",
              placeholder: "New name",
              initialValue: "alpha",
              submitLabel: "Save",
              onSubmit: onRename,
            },
          },
        ],
      },
    ];

    render(
      <CommandPalette
        open
        worktrees={[]}
        tabs={[]}
        items={richItems}
        onSelectWorktree={vi.fn()}
        onSelectTab={vi.fn()}
        onClose={onClose}
      />,
    );

    const input = screen.getByRole("combobox", { name: "Search commands" }) as HTMLInputElement;
    fireEvent.keyDown(input, { key: "ArrowRight" });
    expect(screen.getByRole("region", { name: "Actions for alpha" })).toBeInTheDocument();

    const actionInput = screen.getByRole("combobox", { name: "Search actions for alpha" });
    fireEvent.keyDown(actionInput, { key: "Backspace" });
    expect(screen.getByRole("region", { name: "Worktrees" })).toBeInTheDocument();
    expect(onClose).not.toHaveBeenCalled();

    fireEvent.keyDown(screen.getByRole("combobox", { name: "Search commands" }), {
      key: ".",
      metaKey: isMacShortcutPlatform(),
      ctrlKey: !isMacShortcutPlatform(),
    });
    const nextActionInput = screen.getByRole("combobox", { name: "Search actions for alpha" });
    fireEvent.change(nextActionInput, { target: { value: "rename" } });
    fireEvent.keyDown(nextActionInput, { key: "Enter" });

    const promptInput = screen.getByRole("textbox", { name: "Rename item" });
    expect(promptInput).toHaveValue("alpha");
    fireEvent.change(promptInput, { target: { value: "beta" } });
    fireEvent.keyDown(promptInput, { key: "Enter" });
    expect(onRename).toHaveBeenCalledWith("beta");
    expect(onClose).toHaveBeenCalledOnce();
    expect(onDelete).not.toHaveBeenCalled();
  });

  it("supports Alt+J/Alt+K, PageDown/PageUp, and guards Enter during IME composition (keyCode 229)", () => {
    const onRunFirst = vi.fn();
    const onRunLast = vi.fn();
    const richItems: PaletteItem[] = Array.from({ length: 10 }, (_, idx) => ({
      id: `item:${idx}`,
      kind: "tab" as const,
      section: "Sessions / Tabs",
      title: `Session ${idx}`,
      icon: TerminalSquare,
      run: idx === 0 ? onRunFirst : idx === 9 ? onRunLast : vi.fn(),
    }));

    render(
      <CommandPalette
        open
        worktrees={[]}
        tabs={[]}
        items={richItems}
        onSelectWorktree={vi.fn()}
        onSelectTab={vi.fn()}
        onClose={vi.fn()}
      />,
    );

    const input = screen.getByRole("combobox", { name: "Search commands" });
    const activeText = () => document.getElementById(input.getAttribute("aria-activedescendant") ?? "")?.textContent;

    expect(activeText()).toContain("Session 0");
    fireEvent.keyDown(input, { key: "Enter", keyCode: 229 });
    expect(onRunFirst).not.toHaveBeenCalled();

    fireEvent.keyDown(input, { key: "j", code: "KeyJ", altKey: true });
    expect(activeText()).toContain("Session 1");
    fireEvent.keyDown(input, { key: "k", code: "KeyK", altKey: true });
    expect(activeText()).toContain("Session 0");

    fireEvent.keyDown(input, { key: "PageDown" });
    expect(activeText()).toContain("Session 8");
    fireEvent.keyDown(input, { key: "PageDown" });
    expect(activeText()).toContain("Session 9");
    fireEvent.keyDown(input, { key: "Enter" });
    expect(onRunLast).toHaveBeenCalledOnce();
  });

  it("restores focusBrowser only when dismissed without committing an action", () => {
    browserFocus.focusAppWebview.mockClear();
    browserFocus.focusBrowser.mockClear();
    const hasFocusSpy = vi.spyOn(document, "hasFocus").mockReturnValue(false);
    try {
      const { rerender } = render(
        <CommandPalette
          open
          worktrees={worktrees}
          tabs={tabs}
          activeBrowserId="browser-42"
          onSelectWorktree={vi.fn()}
          onSelectTab={vi.fn()}
          onClose={vi.fn()}
        />,
      );
      expect(browserFocus.focusAppWebview).toHaveBeenCalled();

      rerender(
        <CommandPalette
          open={false}
          worktrees={worktrees}
          tabs={tabs}
          activeBrowserId="browser-42"
          onSelectWorktree={vi.fn()}
          onSelectTab={vi.fn()}
          onClose={vi.fn()}
        />,
      );
      expect(browserFocus.focusBrowser).toHaveBeenCalledWith("browser-42");

      browserFocus.focusBrowser.mockClear();
      const onSelectWorktree = vi.fn();
      const view = render(
        <CommandPalette
          open
          worktrees={worktrees}
          tabs={tabs}
          activeBrowserId="browser-42"
          onSelectWorktree={onSelectWorktree}
          onSelectTab={vi.fn()}
          onClose={vi.fn()}
        />,
      );
      fireEvent.keyDown(screen.getByRole("combobox", { name: "Search commands" }), { key: "Enter" });
      expect(onSelectWorktree).toHaveBeenCalledOnce();
      view.unmount();
      expect(browserFocus.focusBrowser).not.toHaveBeenCalled();
    } finally {
      hasFocusSpy.mockRestore();
    }
  });

  it("returns focus to the opener after a command that moves none, and leaves it alone after one that does", () => {
    const composer = document.createElement("textarea");
    document.body.appendChild(composer);
    const openPalette = (activeAction: "copy" | "open") => {
      composer.focus();
      const view = render(
        <CommandPalette
          open
          worktrees={[]}
          tabs={[]}
          items={[{
            id: "wt:1",
            kind: "worktree",
            section: "Worktrees",
            title: "alpha",
            icon: GitBranch,
            subActions: [
              { id: "copy", title: "Copy path", keepsFocus: true, run: vi.fn() },
              { id: "open", title: "Open worktree", run: vi.fn() },
            ],
          }]}
          onSelectWorktree={vi.fn()}
          onSelectTab={vi.fn()}
          onClose={vi.fn()}
        />,
      );
      fireEvent.keyDown(screen.getByRole("combobox", { name: "Search commands" }), { key: "ArrowRight" });
      fireEvent.click(document.querySelector(`[data-action-id="${activeAction}"]`)!);
      view.unmount();
    };
    try {
      openPalette("copy");
      expect(composer).toHaveFocus();
      openPalette("open");
      expect(composer).not.toHaveFocus();

      composer.focus();
      saveAppearanceSettings({ theme: "dark" });
      render(<AppearancePalette />);
      fireEvent.click(document.querySelector('[data-command-id="appearance.cycleTheme"]')!);
      expect(composer).toHaveFocus();
    } finally {
      composer.remove();
    }
  });

  it("does not hijack Dvorak Mod+V (code Period) as Mod+. and ignores Escape during IME composition", () => {
    const onClose = vi.fn();
    const isMac = isMacShortcutPlatform();
    const richItems: PaletteItem[] = [
      {
        id: "item:1",
        kind: "tab",
        section: "Sessions / Tabs",
        title: "Alpha",
        icon: TerminalSquare,
        run: vi.fn(),
        subActions: [{ id: "sub:1", title: "Sub Action", icon: TerminalSquare, run: vi.fn() }],
      },
    ];
    render(
      <CommandPalette
        open
        worktrees={[]}
        tabs={[]}
        items={richItems}
        onSelectWorktree={vi.fn()}
        onSelectTab={vi.fn()}
        onClose={onClose}
      />,
    );

    const input = screen.getByRole("combobox", { name: "Search commands" });
    // Dvorak Cmd+V / Ctrl+V produces key "v" on physical Period: must NOT open Actions mode.
    fireEvent.keyDown(input, { key: "v", code: "Period", metaKey: isMac, ctrlKey: !isMac });
    expect(screen.queryByRole("region", { name: "Actions for Alpha" })).toBeNull();

    // IME Escape while composing must not close the palette.
    fireEvent.compositionStart(input);
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).not.toHaveBeenCalled();
    fireEvent.compositionEnd(input);
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledOnce();
  });
});
