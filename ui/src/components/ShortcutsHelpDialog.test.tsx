import { fireEvent, render, screen, within } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

import type { ShortcutOverrides } from "../lib/shortcutOverrides";
import { ShortcutsHelpDialog, type ShortcutsHelpDialogProps } from "./ShortcutsHelpDialog";

function renderDialog(props: Partial<ShortcutsHelpDialogProps> = {}) {
  const onClose = vi.fn();
  const onOpenShortcutSettings = vi.fn();
  render(
    <ShortcutsHelpDialog
      isMac={false}
      isWeb={false}
      overrides={{}}
      preset="default"
      onClose={onClose}
      onOpenShortcutSettings={onOpenShortcutSettings}
      {...props}
    />,
  );
  return { onClose, onOpenShortcutSettings };
}

function row(id: string) {
  const element = document.querySelector<HTMLElement>(`[data-shortcut-id="${id}"]`);
  if (!element) throw new Error(`no row for ${id}`);
  return element;
}

describe("ShortcutsHelpDialog", () => {
  it("is a labelled dialog listing registry commands by group", () => {
    renderDialog();

    const dialog = screen.getByRole("dialog", { name: "Keyboard shortcuts" });
    expect(within(dialog).getByRole("region", { name: "Tabs" })).toBeTruthy();
    expect(row("tab.newTerminal").textContent).toContain("New terminal tab");
  });

  it("shows Option glyphs on macOS and Alt elsewhere", () => {
    renderDialog({ isMac: true });
    expect(screen.getByTestId("shortcuts-help-platform").textContent).toContain("⌥");
    expect(row("tab.newChat").textContent).toContain("⌥");
  });

  it("shows Alt chords on Windows and Linux", () => {
    renderDialog({ isMac: false });
    expect(screen.getByTestId("shortcuts-help-platform").textContent).toContain("Alt");
    expect(row("tab.newChat").textContent).toContain("Ctrl+Alt+");
    expect(row("tab.newChat").textContent).not.toContain("⌥");
  });

  it("narrows the list with the fuzzy filter and reports an empty match", () => {
    renderDialog();
    const filter = screen.getByRole("searchbox", { name: "Filter shortcuts" });

    fireEvent.change(filter, { target: { value: "new terminal" } });
    expect(row("tab.newTerminal")).toBeTruthy();
    expect(document.querySelector('[data-shortcut-id="zoom.in"]')).toBeNull();

    fireEvent.change(filter, { target: { value: "zzzz-no-such-command" } });
    expect(screen.getByRole("status").textContent).toContain("No shortcuts match");
  });

  it("marks a user override and the commands whose chords collide", () => {
    const overrides: ShortcutOverrides = { "help.showShortcuts": { key: "t", mod: true, shift: true } };
    renderDialog({ overrides });

    expect(row("help.showShortcuts").textContent).toContain("Custom");
    expect(row("help.showShortcuts").textContent).toContain("Conflict");
    expect(row("tab.newTerminal").textContent).toContain("Conflict");
    expect(row("tab.newTerminal").textContent).not.toContain("Custom");
  });

  it("links to the shortcut settings and closes on Escape", () => {
    const { onClose, onOpenShortcutSettings } = renderDialog();

    fireEvent.click(screen.getByRole("button", { name: "Customize in Settings" }));
    expect(onOpenShortcutSettings).toHaveBeenCalledTimes(1);

    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
  });
});
