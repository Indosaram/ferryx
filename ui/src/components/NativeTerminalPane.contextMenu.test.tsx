import { act, cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { TerminalSession } from "../lib/types";
import { saveTerminalSettings } from "../lib/terminalSettings";
import { setSessionMouseTracking } from "../lib/terminalLinkTarget";
import { resetNativeTerminalLifecycleForTest } from "../lib/nativeTerminalLifecycle";
import {
  NativeTerminalPane,
  resetNativeTerminalPaneForTest,
  type TerminalPaneContextActions,
} from "./NativeTerminalPane";

const mocks = vi.hoisted(() => ({
  invoke: vi.fn<(cmd: string, args?: any) => Promise<any>>(async () => undefined),
  openContextMenu: vi.fn<typeof import("../lib/contextMenu").openContextMenu>(async () => () => undefined),
  isMac: null as boolean | null,
}));

vi.mock("../lib/shortcuts", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../lib/shortcuts")>();
  return { ...actual, isMacShortcutPlatform: () => mocks.isMac ?? actual.isMacShortcutPlatform() };
});

vi.mock("@tauri-apps/api/core", () => ({
  invoke: (cmd: string, args?: any) => mocks.invoke(cmd, args),
  isTauri: () => true,
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async () => () => undefined),
}));

vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({
    onDragDropEvent: vi.fn(async () => () => undefined),
  }),
}));

vi.mock("sonner", () => ({
  toast: { error: vi.fn(), info: vi.fn(), loading: vi.fn(), success: vi.fn(), dismiss: vi.fn() },
}));

vi.mock("../lib/contextMenu", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../lib/contextMenu")>();
  return {
    ...actual,
    openContextMenu: (...args: Parameters<typeof actual.openContextMenu>) => mocks.openContextMenu(...args),
  };
});

vi.mock("../lib/tauri", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../lib/tauri")>();
  return {
    ...actual,
    onNativeTerminalScrollbar: vi.fn(async () => () => undefined),
    onNativeTerminalInputReceipt: vi.fn(async () => () => undefined),
    onNativeTerminalFocus: vi.fn(async () => () => undefined),
    onNativeTerminalPaste: vi.fn(async () => () => undefined),
    onNativeTerminalCopyOrInterrupt: vi.fn(async () => () => undefined),
    setNativeTerminalScrollbarOverlay: vi.fn(async () => undefined),
    setNativeTerminalAttentionFrame: vi.fn(async () => undefined),
  };
});

function makeSession(id = "sess-ctx", backendSessionId = "backend-ctx"): TerminalSession {
  return {
    id,
    backendSessionId,
    cwd: "/tmp/project",
    workspaceId: "ws-1",
    worktreePath: "/tmp/project",
    worktree: { wsId: "ws-1", slug: "main" },
    lifecycle: "running",
  };
}

describe("NativeTerminalPane context menu", () => {
  beforeEach(() => {
    localStorage.clear();
    mocks.isMac = null;
    mocks.invoke.mockReset();
    mocks.openContextMenu.mockReset();
    mocks.openContextMenu.mockResolvedValue(() => undefined);
    resetNativeTerminalLifecycleForTest();
    resetNativeTerminalPaneForTest();
    setSessionMouseTracking("backend-ctx", false);

    mocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "cmd_native_terminal_attach") {
        return { attached: true, cols: 80, rows: 24, cellWidthPx: 8, cellHeightPx: 16 };
      }
      if (cmd === "cmd_native_terminal_set_bounds") {
        return { cols: 80, rows: 24, cellWidthPx: 8, cellHeightPx: 16 };
      }
      if (cmd === "cmd_native_terminal_context_probe") {
        return {
          hasSelection: true,
          mouseTrackingEnabled: false,
          hyperlink: "https://ferryx.dev/docs",
        };
      }
      if (cmd === "cmd_native_terminal_clipboard_content") {
        return { kind: "text", text: "pasted-text" };
      }
      return undefined;
    });
  });

  afterEach(() => {
    cleanup();
    setSessionMouseTracking("backend-ctx", false);
  });

  it("opens native terminal context menu with hyperlink, selection, and pane actions by default", async () => {
    const paneContextActions: TerminalPaneContextActions = {
      onSplitRight: vi.fn(),
      onSplitDown: vi.fn(),
      onToggleBroadcast: vi.fn(),
      broadcastActive: true,
      canExpand: true,
      isExpanded: false,
      onToggleExpanded: vi.fn(),
      onRestartPane: vi.fn(),
      onClosePane: vi.fn(),
      canClosePane: true,
      runAgentItems: [{ kind: "item", id: "agent:claude", label: "Claude" }],
      onRunAgent: vi.fn(),
    };

    const { container } = render(
      <NativeTerminalPane
        sessionId="sess-ctx"
        session={makeSession()}
        active
        paneContextActions={paneContextActions}
      />,
    );
    const surface = container.firstElementChild as HTMLElement;
    surface.getBoundingClientRect = () => ({
      left: 0,
      top: 0,
      right: 640,
      bottom: 384,
      width: 640,
      height: 384,
      x: 0,
      y: 0,
      toJSON: () => ({}),
    });

    await act(async () => {
      fireEvent.contextMenu(surface, { clientX: 40, clientY: 20 });
    });

    await waitFor(() => expect(mocks.openContextMenu).toHaveBeenCalledTimes(1));
    const [command, entries, position, onAction] = mocks.openContextMenu.mock.calls[0];
    const items = entries.filter((entry) => entry.kind === "item");
    expect(command).toBe("cmd_native_terminal_context_menu");
    expect(position).toEqual({ x: 40, y: 20 });
    expect(items.find((i) => i.id === "link-open")?.label).toBe("Open Link");
    expect(items.find((i) => i.id === "link-copy")?.label).toBe("Copy Link");
    expect(items.find((i) => i.id === "copy")?.enabled).toBe(true);
    expect(items.find((i) => i.id === "toggle-broadcast")?.checked).toBe(true);
    expect(items.find((i) => i.id === "split-right")?.label).toBe("Split Right");
    expect(items.find((i) => i.id === "toggle-expand")?.label).toBe("Maximize Pane");
    expect(items.find((i) => i.id === "close-pane")?.label).toBe("Close Pane");

    expect(entries).toContainEqual({ kind: "submenu", label: "Run Agent Here", items: paneContextActions.runAgentItems });

    onAction("agent:claude");
    expect(paneContextActions.onRunAgent).toHaveBeenCalledExactlyOnceWith("agent:claude");
    onAction("split-right");
    expect(paneContextActions.onSplitRight).toHaveBeenCalledTimes(1);
    onAction("toggle-broadcast");
    expect(paneContextActions.onToggleBroadcast).toHaveBeenCalledTimes(1);
    onAction("close-pane");
    expect(paneContextActions.onClosePane).toHaveBeenCalledTimes(1);
  });

  it("yields right-click to mouse-tracking TUIs unless Shift is held", async () => {
    setSessionMouseTracking("backend-ctx", true);
    mocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "cmd_native_terminal_context_probe") {
        return { hasSelection: false, mouseTrackingEnabled: true, hyperlink: null };
      }
      return undefined;
    });

    const { container } = render(
      <NativeTerminalPane sessionId="sess-ctx" session={makeSession()} active />,
    );
    const surface = container.firstElementChild as HTMLElement;

    await act(async () => {
      fireEvent.contextMenu(surface, { clientX: 20, clientY: 20, shiftKey: false });
    });
    expect(mocks.openContextMenu).not.toHaveBeenCalled();

    await act(async () => {
      fireEvent.contextMenu(surface, { clientX: 20, clientY: 20, shiftKey: true });
    });
    await waitFor(() => expect(mocks.openContextMenu).toHaveBeenCalledTimes(1));
  });

  it("respects rightClickAction='paste' without opening a menu", async () => {
    saveTerminalSettings({ rightClickAction: "paste" });
    const { container } = render(
      <NativeTerminalPane sessionId="sess-ctx" session={makeSession()} active />,
    );
    const surface = container.firstElementChild as HTMLElement;

    await act(async () => {
      fireEvent.contextMenu(surface, { clientX: 20, clientY: 20 });
    });
    await waitFor(() =>
      expect(mocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_clipboard_content", undefined),
    );
    expect(mocks.openContextMenu).not.toHaveBeenCalled();
  });

  it("respects rightClickAction='copy-or-paste' by copying when selection exists", async () => {
    saveTerminalSettings({ rightClickAction: "copy-or-paste" });
    const { container } = render(
      <NativeTerminalPane sessionId="sess-ctx" session={makeSession()} active />,
    );
    const surface = container.firstElementChild as HTMLElement;

    await act(async () => {
      fireEvent.contextMenu(surface, { clientX: 20, clientY: 20 });
    });
    await waitFor(() =>
      expect(mocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_copy_selection", {
        sessionId: "backend-ctx",
      }),
    );
    expect(mocks.openContextMenu).not.toHaveBeenCalled();
  });

  it("opens the terminal context menu on Shift+F10 from the focus sink without leaking F10 to PTY", async () => {
    const { getByTestId } = render(
      <NativeTerminalPane sessionId="sess-ctx" session={makeSession()} active />,
    );
    const focusSink = getByTestId("native-terminal-focus-sink");
    focusSink.focus();

    await act(async () => {
      fireEvent.keyDown(focusSink, { key: "F10", shiftKey: true });
    });
    await waitFor(() => expect(mocks.openContextMenu).toHaveBeenCalledTimes(1));
    const keyInputs = mocks.invoke.mock.calls.filter(([cmd]) => cmd === "cmd_native_terminal_input");
    expect(keyInputs).toHaveLength(0);
  });

  it("does not swallow the next DOM paste in an external input after right-click paste", async () => {
    saveTerminalSettings({ rightClickAction: "paste" });
    const { container } = render(
      <div>
        <NativeTerminalPane sessionId="sess-ctx" session={makeSession()} active />
        <input data-testid="external-search" />
      </div>,
    );
    const surface = container.querySelector('[data-testid="native-terminal-pane"]') as HTMLElement;
    const externalInput = container.querySelector('[data-testid="external-search"]') as HTMLInputElement;

    await act(async () => {
      fireEvent.contextMenu(surface, { clientX: 20, clientY: 20 });
    });
    await waitFor(() =>
      expect(mocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_clipboard_content", undefined),
    );

    externalInput.focus();
    const pasteEvent = new Event("paste", { bubbles: true, cancelable: true });
    externalInput.dispatchEvent(pasteEvent);
    expect(pasteEvent.defaultPrevented).toBe(false);
  });

  it("does not double-send right-click to mouse-tracking TUIs when pointerup precedes contextmenu", async () => {
    setSessionMouseTracking("backend-ctx", true);
    mocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "cmd_native_terminal_context_probe") {
        return { hasSelection: false, mouseTrackingEnabled: true, hyperlink: null };
      }
      return undefined;
    });

    const { container } = render(
      <NativeTerminalPane sessionId="sess-ctx" session={makeSession()} active />,
    );
    const surface = container.firstElementChild as HTMLElement;

    await act(async () => {
      fireEvent.pointerDown(surface, { button: 2, pointerId: 1, clientX: 20, clientY: 20 });
      fireEvent.pointerUp(window, { button: 2, pointerId: 1, clientX: 20, clientY: 20 });
      fireEvent.contextMenu(surface, { clientX: 20, clientY: 20, shiftKey: false });
    });

    await waitFor(() => {
      const mouseCalls = mocks.invoke.mock.calls
        .filter(([cmd]) => cmd === "cmd_native_terminal_mouse")
        .map(([, args]) => ({ action: args.event.action, button: args.event.button }));
      expect(mouseCalls).toEqual([
        { action: "Press", button: "Right" },
        { action: "Release", button: "Right" },
      ]);
    });
    expect(mocks.openContextMenu).not.toHaveBeenCalled();
  });

  it("keeps the selection for the menu on a macOS Ctrl+click", async () => {
    mocks.isMac = true;
    let hasSelection = true;
    mocks.invoke.mockImplementation(async (cmd: string, args?: any) => {
      // The host replaces the selection on every left press it receives.
      if (cmd === "cmd_native_terminal_mouse" && args.event.button === "Left") hasSelection = false;
      if (cmd === "cmd_native_terminal_context_probe") {
        return { hasSelection, mouseTrackingEnabled: false, hyperlink: null };
      }
      return undefined;
    });
    const { container } = render(
      <NativeTerminalPane sessionId="sess-ctx" session={makeSession()} active />,
    );
    const surface = container.firstElementChild as HTMLElement;

    await act(async () => {
      fireEvent.pointerDown(surface, { button: 0, ctrlKey: true, pointerId: 1, clientX: 20, clientY: 20 });
    });
    await act(async () => {
      fireEvent.contextMenu(surface, { button: 0, ctrlKey: true, clientX: 20, clientY: 20 });
    });

    await waitFor(() => expect(mocks.openContextMenu).toHaveBeenCalledTimes(1));
    const items = mocks.openContextMenu.mock.calls[0][1].filter((entry) => entry.kind === "item");
    expect(items.find((item) => item.id === "copy")?.enabled).toBe(true);
    expect(mocks.invoke.mock.calls.filter(([cmd]) => cmd === "cmd_native_terminal_mouse")).toHaveLength(0);
  });

  it("sends a macOS Ctrl+click to mouse-tracking TUIs as one right click", async () => {
    mocks.isMac = true;
    setSessionMouseTracking("backend-ctx", true);
    mocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "cmd_native_terminal_context_probe") {
        return { hasSelection: false, mouseTrackingEnabled: true, hyperlink: null };
      }
      return undefined;
    });
    const { container } = render(
      <NativeTerminalPane sessionId="sess-ctx" session={makeSession()} active />,
    );
    const surface = container.firstElementChild as HTMLElement;

    await act(async () => {
      fireEvent.pointerDown(surface, { button: 0, ctrlKey: true, pointerId: 1, clientX: 20, clientY: 20 });
      fireEvent.contextMenu(surface, { button: 0, ctrlKey: true, clientX: 20, clientY: 20 });
    });

    await waitFor(() => {
      const mouseCalls = mocks.invoke.mock.calls
        .filter(([cmd]) => cmd === "cmd_native_terminal_mouse")
        .map(([, args]) => ({ action: args.event.action, button: args.event.button }));
      expect(mouseCalls).toEqual([
        { action: "Press", button: "Right" },
        { action: "Release", button: "Right" },
      ]);
    });
    expect(mocks.openContextMenu).not.toHaveBeenCalled();
  });

  it("does not hijack Shift+F10 or ContextMenu when focus is on another interactive UI control", async () => {
    const externalKeyDown = vi.fn();
    render(
      <div>
        <button type="button" data-testid="sidebar-row-btn" onKeyDown={externalKeyDown}>
          Worktree row
        </button>
        <NativeTerminalPane sessionId="sess-ctx" session={makeSession()} active />
      </div>,
    );
    const btn = document.querySelector('[data-testid="sidebar-row-btn"]') as HTMLButtonElement;
    btn.focus();

    await act(async () => {
      fireEvent.keyDown(btn, { key: "F10", shiftKey: true });
      fireEvent.keyDown(btn, { key: "ContextMenu" });
    });

    expect(mocks.openContextMenu).not.toHaveBeenCalled();
    expect(externalKeyDown).toHaveBeenCalledTimes(2);
    const keyInputs = mocks.invoke.mock.calls.filter(([cmd]) => cmd === "cmd_native_terminal_input");
    expect(keyInputs).toHaveLength(0);
  });
});
