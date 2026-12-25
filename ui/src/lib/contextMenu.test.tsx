import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const tauriMocks = vi.hoisted(() => ({
  isTauri: vi.fn(() => false),
  invoke: vi.fn(async () => undefined),
  listen: vi.fn(async () => () => undefined),
}));

vi.mock("@tauri-apps/api/core", () => ({
  isTauri: tauriMocks.isTauri,
  invoke: tauriMocks.invoke,
}));
vi.mock("@tauri-apps/api/event", () => ({
  listen: tauriMocks.listen,
}));

import { ContextMenuHost } from "../components/ui/ContextMenuHost";
import {
  dismissActiveDomContextMenu,
  markContextMenuKeyHandled,
  openContextMenu,
  type NativeMenuEntry,
} from "./contextMenu";
import { normalizeMenuEntries } from "./menuEntries";

beforeEach(() => {
  tauriMocks.isTauri.mockReturnValue(false);
  tauriMocks.invoke.mockClear();
  tauriMocks.listen.mockClear();
});

afterEach(() => {
  dismissActiveDomContextMenu();
  cleanup();
  vi.unstubAllEnvs();
});

describe("normalizeMenuEntries", () => {
  it("strips leading, trailing, and duplicate separators and drops empty submenus", () => {
    const raw: NativeMenuEntry[] = [
      { kind: "separator" },
      { kind: "item", id: "a", label: "Alpha" },
      { kind: "separator" },
      { kind: "separator" },
      { kind: "submenu", label: "Empty", items: [{ kind: "separator" }] },
      {
        kind: "submenu",
        label: "Valid",
        items: [
          { kind: "separator" },
          { kind: "item", id: "b", label: "Beta" },
          { kind: "separator" },
        ],
      },
      { kind: "separator" },
    ];
    expect(normalizeMenuEntries(raw)).toEqual([
      { kind: "item", id: "a", label: "Alpha" },
      { kind: "separator" },
      {
        kind: "submenu",
        label: "Valid",
        items: [{ kind: "item", id: "b", label: "Beta" }],
      },
    ]);
  });
});

describe("openContextMenu DOM fallback", () => {
  it("renders a portaled DOM context menu when non-Tauri, supports keyboard navigation, and invokes onAction", async () => {
    render(<ContextMenuHost />);
    const onAction = vi.fn();
    await act(async () => {
      await openContextMenu(
        "cmd_native_popup_menu",
        [
          { kind: "item", id: "copy", label: "Copy", shortcut: "⌘C" },
          { kind: "item", id: "disabled", label: "Disabled", enabled: false },
          { kind: "separator" },
          { kind: "item", id: "pin", label: "Pinned", checked: true },
        ],
        { x: 40, y: 60 },
        onAction,
        { ariaLabel: "Test menu", testId: "test-ctx-menu" },
      );
    });

    const menu = screen.getByTestId("test-ctx-menu");
    expect(menu).toBeInTheDocument();
    const copyBtn = screen.getByRole("menuitem", { name: /Copy/ });
    const pinBtn = screen.getByRole("menuitemcheckbox", { name: "Pinned" });
    expect(document.activeElement).toBe(copyBtn);
    expect(pinBtn).toHaveAttribute("aria-checked", "true");

    fireEvent.keyDown(copyBtn, { key: "ArrowDown" });
    expect(document.activeElement).toBe(pinBtn);

    fireEvent.click(pinBtn);
    expect(onAction).toHaveBeenCalledWith("pin");
    expect(screen.queryByTestId("test-ctx-menu")).not.toBeInTheDocument();
  });

  it("dismisses on Escape and restores focus to the previously focused element", async () => {
    render(
      <>
        <button type="button" data-testid="origin">Origin</button>
        <ContextMenuHost />
      </>,
    );
    const origin = screen.getByTestId("origin");
    origin.focus();

    const onDismiss = vi.fn();
    await act(async () => {
      await openContextMenu(
        "cmd_native_popup_menu",
        [{ kind: "item", id: "a", label: "Action" }],
        { x: 10, y: 10 },
        vi.fn(),
        { onDismiss },
      );
    });
    expect(screen.getByTestId("dom-context-menu")).toBeInTheDocument();

    fireEvent.keyDown(window, { key: "Escape" });
    expect(screen.queryByTestId("dom-context-menu")).not.toBeInTheDocument();
    expect(onDismiss).toHaveBeenCalledOnce();
    expect(document.activeElement).toBe(origin);
  });

  it("supports keyboard submenu navigation (ArrowRight to enter, ArrowLeft to return) and closes on scroll or blur", async () => {
    render(<ContextMenuHost />);
    const onAction = vi.fn();
    await act(async () => {
      await openContextMenu(
        "cmd_native_popup_menu",
        [
          {
            kind: "submenu",
            label: "More",
            items: [
              { kind: "item", id: "sub-a", label: "Sub Alpha" },
              { kind: "item", id: "sub-b", label: "Sub Beta" },
            ],
          },
          { kind: "item", id: "root-b", label: "Root Beta" },
        ],
        { x: 20, y: 20 },
        onAction,
      );
    });

    const trigger = screen.getByRole("menuitem", { name: "More" });
    expect(document.activeElement).toBe(trigger);

    fireEvent.keyDown(trigger, { key: "ArrowRight" });
    const subAlpha = screen.getByRole("menuitem", { name: "Sub Alpha" });
    expect(document.activeElement).toBe(subAlpha);

    fireEvent.keyDown(subAlpha, { key: "ArrowDown" });
    expect(document.activeElement).toBe(screen.getByRole("menuitem", { name: "Sub Beta" }));

    fireEvent.keyDown(document.activeElement!, { key: "ArrowLeft" });
    expect(screen.queryByRole("menuitem", { name: "Sub Alpha" })).not.toBeInTheDocument();
    expect(document.activeElement).toBe(trigger);

    fireEvent.scroll(document);
    expect(screen.queryByTestId("dom-context-menu")).not.toBeInTheDocument();
  });

  it("delegates to native Tauri popup when isTauri() is true", async () => {
    tauriMocks.isTauri.mockReturnValue(true);
    await openContextMenu(
      "cmd_native_terminal_context_menu",
      [{ kind: "item", id: "paste", label: "Paste" }],
      { x: 15, y: 25 },
      vi.fn(),
    );
    expect(tauriMocks.invoke).toHaveBeenCalledWith(
      "cmd_native_terminal_context_menu",
      expect.objectContaining({ position: { x: 15, y: 25 } }),
    );
  });

  it("uses the DOM menu in the mobile app, which has no native menu commands", async () => {
    vi.stubEnv("VITE_FERRYX_MOBILE", "1");
    tauriMocks.isTauri.mockReturnValue(true);
    render(<ContextMenuHost />);
    const onAction = vi.fn();
    await act(async () => {
      await openContextMenu(
        "cmd_native_sidebar_context_menu",
        [{ kind: "item", id: "open", label: "Open Worktree" }],
        { x: 10, y: 10 },
        onAction,
      );
    });

    fireEvent.click(screen.getByRole("menuitem", { name: "Open Worktree" }));
    expect(onAction).toHaveBeenCalledWith("open");
    expect(tauriMocks.invoke).not.toHaveBeenCalled();
  });

  it("dismisses instead of calling a native menu in the mobile app without a mounted host", async () => {
    vi.stubEnv("VITE_FERRYX_MOBILE", "1");
    tauriMocks.isTauri.mockReturnValue(true);
    const onDismiss = vi.fn();
    await openContextMenu(
      "cmd_native_sidebar_context_menu",
      [{ kind: "item", id: "open", label: "Open Worktree" }],
      { x: 10, y: 10 },
      vi.fn(),
      { onDismiss },
    );
    expect(onDismiss).toHaveBeenCalledOnce();
    expect(tauriMocks.invoke).not.toHaveBeenCalled();
  });

  it("formats raw Tauri accelerator strings in ContextMenuHost instead of showing CmdOrCtrl literally", async () => {
    render(<ContextMenuHost />);
    await act(async () => {
      await openContextMenu(
        "cmd_native_new_tab_menu",
        [{ kind: "item", id: "new-tab", label: "New Terminal", shortcut: "CmdOrCtrl+Shift+T" }],
        { x: 10, y: 10 },
        vi.fn(),
        { testId: "accel-menu" },
      );
    });
    const menu = screen.getByTestId("accel-menu");
    expect(menu.textContent).not.toContain("CmdOrCtrl");
    expect(menu.textContent).toMatch(/⌘⇧T|Ctrl\+Shift\+T/);
  });

  it("suppresses synthetic (0, 0) follow-up contextmenu events after Shift+F10 / ContextMenu key", () => {
    const onSurfaceContextMenu = vi.fn();
    render(
      <button type="button" data-testid="ctx-target" onContextMenu={onSurfaceContextMenu}>
        Row
      </button>,
    );
    const target = screen.getByTestId("ctx-target");

    markContextMenuKeyHandled();
    const synthetic = new MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: 0, clientY: 0 });
    target.dispatchEvent(synthetic);
    expect(synthetic.defaultPrevented).toBe(true);
    expect(onSurfaceContextMenu).not.toHaveBeenCalled();

    // A genuine mouse right-click at non-zero coordinates still reaches the handler.
    fireEvent.contextMenu(target, { clientX: 120, clientY: 80 });
    expect(onSurfaceContextMenu).toHaveBeenCalledTimes(1);
  });
});
