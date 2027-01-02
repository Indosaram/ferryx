import { act, fireEvent, render, screen } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { BrowserStateChangedPayload } from "../../../lib/browserTauri";

const host = vi.hoisted(() => ({
  invoke: vi.fn(),
  isTauri: vi.fn(() => false),
  emit: vi.fn(async () => {}),
  stateChanged: null as ((event: BrowserStateChangedPayload) => void) | null,
}));
const shellCaptured = vi.hoisted(() => ({
  canvasProps: null as Record<string, unknown> | null,
  sidebarProps: null as Record<string, unknown> | null,
}));
vi.mock("@tauri-apps/api/core", async (original) => ({
  ...(await original<typeof import("@tauri-apps/api/core")>()),
  invoke: host.invoke,
  isTauri: host.isTauri,
}));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}), emit: host.emit }));
vi.mock("../../../lib/browserTauri", async (original) => ({
  ...(await original<typeof import("../../../lib/browserTauri")>()),
  onBrowserStateChanged: vi.fn(async (callback: (event: BrowserStateChangedPayload) => void) => {
    host.stateChanged = callback;
    return () => { host.stateChanged = null; };
  }),
}));
vi.mock("./BrowserModeCanvas", () => ({
  BrowserModeCanvas: (props: Record<string, unknown>) => {
    shellCaptured.canvasProps = props;
    return null;
  },
}));
// The mini card mounts a real `BrowserPane` otherwise; these cases are about the shell around it,
// and the pane's own suite covers the native page surface.
vi.mock("../../BrowserPane", () => ({
  BrowserPane: () => null,
  dispatchBrowserPaneTool: vi.fn(),
}));
vi.mock("./MahoBrowserSidebar", () => ({
  MahoBrowserSidebar: (props: Record<string, unknown>) => {
    shellCaptured.sidebarProps = props;
    return null;
  },
}));
vi.mock("./mahoAutoArchive", () => ({ useBrowserAutoArchive: () => {} }));
const toastMocks = vi.hoisted(() => ({ info: vi.fn(), success: vi.fn(), error: vi.fn() }));
vi.mock("sonner", () => ({ toast: toastMocks }));
vi.mock("../../ui/sonner", () => ({ toast: toastMocks }));

import { isValidElement, type ReactElement } from "react";
import {
  BROWSER_MODE_SHORTCUT_EVENT,
  MAHO_AGENT_PANEL_WIDTH,
  MahoBrowserMiniPane,
  createMahoBrowserTab,
  openMahoSubProfileTab,
  openMiniBrowserTab,
  useMahoBrowserShell,
} from "./MahoBrowserShell";
import { OPEN_SETTINGS_EVENT } from "../../../lib/browserExtensions";
import { browserTabNavigation } from "../../../lib/browserTabNavigation";
import { BROWSER_SHORTCUT_EVENT, onBrowserShortcutRequested, resolveCreateRequest, type BrowserShortcutRequestedPayload } from "../../../lib/browserTauri";
import { saveBrowserSettings } from "../../../lib/browserSettings";
import {
  browserStore,
  selectFocusedBrowserId,
  selectSplitSecondaryId,
} from "../../../state/browserStore";
import { toast } from "../../ui/sonner";
import { sharedClosedTabStack } from "../../../lib/closedTabStack";
import type { BrowserAgentActivity } from "./MahoAgentControl";
import { createBrowserStore, type BrowserStore } from "../../../state/browserStore";
import * as nativeWindowFocus from "../../../lib/nativeWindowFocus";

const activity: BrowserAgentActivity = {
  activeTasks: [], pendingApprovals: [], controlledBrowserIds: [], handoffRequests: [],
  badgeCount: 0, errorCode: null, busy: false, controllers: [],
  controllerLabelFor: () => null, controllerIdFor: () => null,
  taskStatusFor: () => "running", planeFor: () => "cli", receiptFor: () => null, stateFor: () => "disconnected",
  takeOver: async () => {}, doneHandoff: async () => {}, respondToHelp: async () => {},
  revokeController: async () => {}, resolveApproval: async () => {},
};
function Shell({
  store,
  drawerOpen = true,
  onSessionClosed,
  onToggleSidebar,
}: {
  store: BrowserStore;
  drawerOpen?: boolean;
  onSessionClosed?: (browserId: string) => void;
  onToggleSidebar?: () => void;
}) {
  const elements = useMahoBrowserShell({ active: true, drawerOpen, activity, store, onSessionClosed, onToggleSidebar });
  return (
    <>
      {elements.drawer}
      {elements.canvas}
      {elements.overlays}
    </>
  );
}
function seed(count: number) {
  const store = createBrowserStore({ storage: null, now: () => 1 });
  for (let index = 0; index < count; index += 1) {
    store.upsertTab({ browserId: `tab-${index}`, title: `Page ${index}`, url: `https://page-${index}.test` });
  }
  return store;
}
function shortcut(action: string, browserId?: string) {
  act(() => window.dispatchEvent(new CustomEvent(BROWSER_MODE_SHORTCUT_EVENT, {
    detail: { action, ...(browserId ? { browserId } : {}) },
  })));
}

beforeEach(() => {
  window.localStorage.clear();
  browserTabNavigation.clear();
  shellCaptured.canvasProps = null;
  shellCaptured.sidebarProps = null;
  host.emit.mockClear();
  host.invoke.mockReset();
  host.invoke.mockResolvedValue(null);
  host.isTauri.mockReset();
  host.isTauri.mockReturnValue(false);
  host.stateChanged = null;
});

describe("Maho browser shell parity wiring", () => {
  it("opens all tabs from the switcher's more slot and selects an untouched tab", async () => {
    const store = seed(10);
    render(<Shell store={store} />);
    await act(async () => {});
    shortcut("switcher-next");
    const options = screen.getAllByRole("option");
    fireEvent.click(options[options.length - 1]);
    expect(screen.getByRole("dialog", { name: "Maho command bar" })).toBeInTheDocument();
    expect(screen.getAllByRole("option")).toHaveLength(10);
    fireEvent.click(screen.getAllByRole("option").find((option) => option.getAttribute("data-browser-id") === "tab-9")!);
    expect(store.getState().mru[0]).toBe("tab-9");
  });

  it.each(["switcher-next", "switcher-prev"])("leaves the focused second split pane on one %s", async (action) => {
    const store = seed(2);
    store.touch("tab-1");
    store.touch("tab-0");
    store.openSplit(undefined, "tab-1");
    store.focusSplitPane("tab-1");
    render(<Shell store={store} />);
    await act(async () => {});

    shortcut(action);
    fireEvent.keyUp(window, { key: "Control" });

    expect(selectFocusedBrowserId(store.getState())).toBe("tab-0");
  });

  it("refreshes cached thumbnails on deactivation and load finish", async () => {
    const store = seed(2);
    store.touch("tab-0");
    host.invoke.mockImplementation(async (command, args) => command === "cmd_browser_capture_thumbnail"
      ? `data:image/png;base64,${(args as { browserId: string }).browserId}` : null);
    render(<Shell store={store} />);
    await act(async () => {});
    await act(async () => { store.touch("tab-1"); });
    expect(host.invoke).toHaveBeenCalledWith("cmd_browser_capture_thumbnail", { browserId: "tab-0" });
    await act(async () => { host.stateChanged?.({ browserId: "tab-1", url: "https://page-1.test", loading: false }); });
    expect(host.invoke).toHaveBeenCalledWith("cmd_browser_capture_thumbnail", { browserId: "tab-1" });
    shortcut("switcher-next");
    expect(document.querySelectorAll(".maho-switcher-thumbnail")).toHaveLength(2);
  });

  it("drives the real Browser-mode split from the command bar, disables Split right without a second tab, and removes Split down", async () => {
    const store = seed(1);
    store.touch("tab-0");
    render(<Shell store={store} />);
    await act(async () => {});

    shortcut("command-bar");
    let input = screen.getByRole("combobox");
    fireEvent.change(input, { target: { value: ">split down" } });
    expect(screen.queryByRole("option", { name: /Split down/i })).toBeNull();
    fireEvent.change(input, { target: { value: ">split right" } });
    expect(screen.queryByRole("option", { name: /Split right/ })).toBeNull();
    fireEvent.keyDown(input, { key: "Escape" });

    act(() => {
      store.upsertTab({ browserId: "tab-1", title: "Page 1", url: "https://page-1.test" });
    });
    shortcut("command-bar");
    input = screen.getByRole("combobox");
    fireEvent.change(input, { target: { value: ">split right" } });
    fireEvent.keyDown(input, { key: "Enter" });
    expect(selectSplitSecondaryId(store.getState())).toBe("tab-1");

    shortcut("command-bar");
    input = screen.getByRole("combobox");
    fireEvent.change(input, { target: { value: ">swap split" } });
    fireEvent.keyDown(input, { key: "Enter" });
    expect(store.getState().activeBrowserIdBySpace[store.getState().activeSpaceId]).toBe("tab-1");
    expect(selectSplitSecondaryId(store.getState())).toBe("tab-0");

    shortcut("command-bar");
    input = screen.getByRole("combobox");
    fireEvent.change(input, { target: { value: ">close split" } });
    fireEvent.keyDown(input, { key: "Enter" });
    expect(selectSplitSecondaryId(store.getState())).toBeNull();
  });

  // Another app window hears this one only through a Tauri emit, which reaches every window.
  it.each([
    [">toggle sidebar", "Toggle sidebar"],
    [">open library", "Open library"],
  ])("keeps the %s sidebar toggle in this window", async (query, title) => {
    const store = seed(1);
    const thisWindow = vi.fn<(payload: BrowserShortcutRequestedPayload) => void>();
    const unlisten = await onBrowserShortcutRequested(thisWindow);
    render(<Shell store={store} drawerOpen={false} />);
    await act(async () => {});
    shortcut("command-bar");
    const input = screen.getByRole("combobox");
    fireEvent.change(input, { target: { value: query } });
    expect(screen.getAllByRole("option")[0]).toHaveTextContent(title);
    fireEvent.keyDown(input, { key: "Enter" });
    expect(thisWindow.mock.calls.map(([payload]) => payload.action)).toEqual(["sidebar-toggle"]);
    expect(host.emit).not.toHaveBeenCalled();
    unlisten();
  });

  it("executes the shell reload command", async () => {
    const store = seed(1);
    store.touch("tab-0");
    render(<Shell store={store} />);
    await act(async () => {});
    shortcut("command-bar");
    const input = screen.getByRole("combobox");
    fireEvent.change(input, { target: { value: ">reload" } });
    fireEvent.keyDown(input, { key: "Enter" });
    expect(host.invoke).toHaveBeenCalledWith("cmd_browser_reload", expect.objectContaining({ browserId: "tab-0" }));
  });

  it("tells the host which session Mod+W ended, so no worktree pane keeps it", async () => {
    const store = seed(2);
    store.touch("tab-1");
    const onSessionClosed = vi.fn();
    render(<Shell store={store} onSessionClosed={onSessionClosed} />);
    await act(async () => {});
    await act(async () => {
      shortcut("close-tab");
    });
    expect(onSessionClosed).toHaveBeenCalledTimes(1);
    expect(onSessionClosed).toHaveBeenCalledWith("tab-1");
  });

  it("reopens a tab closed with Mod+W as a Maho tab through the command bar", async () => {
    while (sharedClosedTabStack().pop()) { /* drain the process-wide stack */ }
    const store = seed(1);
    store.touch("tab-0");
    render(<Shell store={store} />);
    await act(async () => {});
    await act(async () => {
      shortcut("close-tab");
    });
    expect(store.getState().tabs["tab-0"]).toBeUndefined();
    expect(sharedClosedTabStack().size()).toBe(1);

    host.invoke.mockImplementation(async (command, args) => command === "cmd_browser_create"
      ? { ...(args as { request: { browserId: string } }).request, url: "https://page-0.test", title: "Page 0" }
      : null);
    shortcut("command-bar");
    const input = screen.getByRole("combobox");
    fireEvent.change(input, { target: { value: ">reopen closed" } });
    await act(async () => {
      fireEvent.keyDown(input, { key: "Enter" });
    });

    expect(host.invoke).toHaveBeenCalledWith("cmd_browser_create", expect.objectContaining({
      request: expect.objectContaining({ url: "https://page-0.test" }),
    }));
    await vi.waitFor(() => expect(Object.values(store.getState().tabs).map((tab) => tab.url)).toEqual(["https://page-0.test"]));
    expect(sharedClosedTabStack().size()).toBe(0);
  });

  it("does not reopen a Mod+W-closed tab before its close has settled", async () => {
    while (sharedClosedTabStack().pop()) { /* drain the process-wide stack */ }
    vi.mocked(toast.info).mockClear();
    const store = seed(1);
    store.touch("tab-0");
    let finishClose: () => void = () => {};
    host.invoke.mockImplementation((command, args) => {
      if (command === "cmd_browser_close") return new Promise<null>((resolve) => { finishClose = () => resolve(null); });
      if (command === "cmd_browser_create") {
        return Promise.resolve({ ...(args as { request: { browserId: string } }).request, url: "https://page-0.test", title: "Page 0" });
      }
      return Promise.resolve(null);
    });
    render(<Shell store={store} />);
    await act(async () => {});
    await act(async () => {
      shortcut("close-tab");
    });
    expect(host.invoke).toHaveBeenCalledWith("cmd_browser_close", expect.anything());

    const reopen = async () => {
      shortcut("command-bar");
      const input = screen.getByRole("combobox");
      fireEvent.change(input, { target: { value: ">reopen closed" } });
      await act(async () => {
        fireEvent.keyDown(input, { key: "Enter" });
      });
    };
    await reopen();
    await vi.waitFor(() => expect(toast.info).toHaveBeenCalledWith("No closed tab to reopen"));
    expect(host.invoke).not.toHaveBeenCalledWith("cmd_browser_create", expect.anything());

    await act(async () => finishClose());
    await reopen();
    await vi.waitFor(() => expect(Object.values(store.getState().tabs).map((tab) => tab.url)).toEqual(["https://page-0.test"]));
    expect(host.invoke.mock.calls.filter(([command]) => command === "cmd_browser_create")).toHaveLength(1);
  });

  /** Holds `cmd_browser_close` open until the test settles it; every command is recorded. */
  function deferredClose(order: string[] = []) {
    let finishClose: () => void = () => {};
    host.invoke.mockImplementation((command) => {
      order.push(command as string);
      return command === "cmd_browser_close"
        ? new Promise<null>((resolve) => { finishClose = () => resolve(null); })
        : Promise.resolve(null);
    });
    return { order, finish: () => finishClose() };
  }

  it("gives the keyboard to the page that takes the closed tab's place, as Chrome does", async () => {
    const store = seed(2);
    store.touch("tab-0");
    const close = deferredClose();
    render(<Shell store={store} />);
    await act(async () => {});
    await act(async () => {
      shortcut("close-tab");
    });
    // BrowserModeCanvas (mocked here) claims the next most-recently-used tab once the active one goes.
    act(() => store.touch("tab-1"));
    await act(async () => close.finish());
    await vi.waitFor(() => expect(host.invoke).toHaveBeenCalledWith("cmd_browser_focus", { browserId: "tab-1", address: false }));
    expect(close.order.indexOf("cmd_browser_close")).toBeLessThan(close.order.indexOf("cmd_browser_focus"));
    expect(close.order).not.toContain("cmd_browser_focus_app");
  });

  it.each([
    ["no tab is left", 1, (_store: BrowserStore) => {}],
    ["the next tab is unloaded", 2, (store: BrowserStore) => { store.setSuspended("tab-1", true); store.touch("tab-1"); }],
  ])("hands the keyboard back to the app webview when %s", async (_case, count, claimNext) => {
    const store = seed(count);
    store.touch("tab-0");
    const close = deferredClose();
    render(<Shell store={store} />);
    await act(async () => {});
    await act(async () => {
      shortcut("close-tab");
    });
    act(() => claimNext(store));
    await act(async () => close.finish());
    await vi.waitFor(() => expect(close.order).toContain("cmd_browser_focus_app"));
    expect(close.order.indexOf("cmd_browser_close")).toBeLessThan(close.order.indexOf("cmd_browser_focus_app"));
    expect(close.order).not.toContain("cmd_browser_focus");
  });

  it.each([
    ["the window lost focus", () => window.dispatchEvent(new Event("blur"))],
    ["the person clicked elsewhere", () => window.dispatchEvent(new Event("pointerdown"))],
  ])("leaves the keyboard alone when %s while the close was pending", async (_case, moveKeyboard) => {
    const store = seed(2);
    store.touch("tab-0");
    const close = deferredClose();
    render(<Shell store={store} />);
    await act(async () => {});
    await act(async () => {
      shortcut("close-tab");
    });
    act(() => store.touch("tab-1"));
    expect(close.order).toContain("cmd_browser_close");
    act(() => moveKeyboard());
    await act(async () => close.finish());
    expect(close.order).not.toContain("cmd_browser_focus");
    expect(close.order).not.toContain("cmd_browser_focus_app");
  });

  it("keeps the keyboard where it is when the close is rejected", async () => {
    host.invoke.mockImplementation(async (command) => {
      if (command === "cmd_browser_close") throw { code: "BROWSER_CLOSE_FAILED", message: "busy" };
      return null;
    });
    const store = seed(1);
    store.touch("tab-0");
    render(<Shell store={store} />);
    await act(async () => {});
    await act(async () => {
      shortcut("close-tab");
    });
    await vi.waitFor(() => expect(host.invoke).toHaveBeenCalledWith("cmd_browser_close", expect.anything()));
    expect(host.invoke).not.toHaveBeenCalledWith("cmd_browser_focus_app");
  });

  it("keeps the closed tab and tells the user when reopening it fails", async () => {
    while (sharedClosedTabStack().pop()) { /* drain the process-wide stack */ }
    vi.mocked(toast.error).mockClear();
    sharedClosedTabStack().push({ kind: "browser", url: "https://closed.test/" });
    host.invoke.mockImplementation(async (command) => {
      if (command === "cmd_browser_create") throw { code: "BROWSER_LIMIT", message: "too many tabs" };
      return null;
    });
    const store = seed(1);
    render(<Shell store={store} />);
    await act(async () => {});
    shortcut("command-bar");
    const input = screen.getByRole("combobox");
    fireEvent.change(input, { target: { value: ">reopen closed" } });
    await act(async () => {
      fireEvent.keyDown(input, { key: "Enter" });
    });

    await vi.waitFor(() =>
      expect(toast.error).toHaveBeenCalledWith(
        "Reopen closed tab failed. Your plan's limit has been reached.",
        { action: { label: "Copy details", onClick: expect.any(Function) } },
      ),
    );
    expect(sharedClosedTabStack().pop()).toEqual({ kind: "browser", url: "https://closed.test/" });
  });

  it("tells the user when a reload is rejected", async () => {
    vi.mocked(toast.error).mockClear();
    host.invoke.mockImplementation(async (command) => {
      if (command === "cmd_browser_reload") throw { code: "BROWSER_NOT_FOUND", message: "gone" };
      return null;
    });
    const store = seed(1);
    store.touch("tab-0");
    render(<Shell store={store} />);
    await act(async () => {});
    shortcut("command-bar");
    const input = screen.getByRole("combobox");
    fireEvent.change(input, { target: { value: ">reload" } });
    await act(async () => {
      fireEvent.keyDown(input, { key: "Enter" });
    });
    expect(toast.error).toHaveBeenCalledWith(
      "Reload failed. That tab is closed, or that computer is showing another worktree.",
      { action: { label: "Copy details", onClick: expect.any(Function) } },
    );
  });

  it("steps onto and past an errored tab whose session cannot come back, without recreating it", async () => {
    vi.mocked(toast.error).mockClear();
    const store = seed(3);
    store.touch("tab-0");
    store.setState((prev) => ({ ...prev, tabs: { ...prev.tabs, "tab-1": { ...prev.tabs["tab-1"], hydrationError: "BROWSER_HOST_UNAVAILABLE" } } }));
    host.invoke.mockImplementation(async (command) => {
      if (command === "cmd_browser_create" || command === "cmd_browser_get_state") throw { code: "BROWSER_HOST_UNAVAILABLE" };
      return null;
    });
    render(<Shell store={store} />);
    await act(async () => {});

    await act(async () => { shortcut("cycle-next"); });
    expect(store.getState().activeBrowserIdBySpace[store.getState().activeSpaceId]).toBe("tab-1");
    await act(async () => { shortcut("cycle-next"); });
    expect(store.getState().activeBrowserIdBySpace[store.getState().activeSpaceId]).toBe("tab-2");
    await act(async () => { shortcut("select-2"); });
    expect(store.getState().activeBrowserIdBySpace[store.getState().activeSpaceId]).toBe("tab-1");

    // The canvas notice owns the retry; selecting the tab neither recreates it nor toasts.
    expect(host.invoke).not.toHaveBeenCalledWith("cmd_browser_create", expect.anything());
    expect(host.invoke).not.toHaveBeenCalledWith("cmd_browser_get_state", expect.anything());
    expect(toast.error).not.toHaveBeenCalled();
    expect(store.getState().tabs["tab-1"].hydrationError).toBe("BROWSER_HOST_UNAVAILABLE");
  });

  it("tells the user when closing the active tab is rejected", async () => {
    vi.mocked(toast.error).mockClear();
    host.invoke.mockImplementation(async (command) => {
      if (command === "cmd_browser_close") throw { code: "BROWSER_CLOSE_FAILED", message: "busy" };
      return null;
    });
    const store = seed(1);
    store.touch("tab-0");
    render(<Shell store={store} />);
    await act(async () => {});
    await act(async () => {
      shortcut("close-tab");
    });
    await vi.waitFor(() =>
      expect(toast.error).toHaveBeenCalledWith(
        "Close tab failed. Something went wrong. Try again.",
        { action: { label: "Copy details", onClick: expect.any(Function) } },
      ),
    );
    // The session is still running: its row comes back as the page, so Mod+W can close it again.
    expect(store.getState().tabs["tab-0"]).toBeDefined();
    expect(store.getState().activeBrowserIdBySpace[store.getState().activeSpaceId]).toBe("tab-0");
  });

  it("lets Close tab from the command bar give the keyboard to the next page, not back to the closed one", async () => {
    // The page had the keyboard when the bar opened: the bar's own close would refocus that page.
    const hasFocus = vi.spyOn(document, "hasFocus").mockReturnValue(false);
    const store = seed(2);
    store.touch("tab-0");
    const close = deferredClose();
    render(<Shell store={store} />);
    await act(async () => {});
    shortcut("command-bar");
    await act(async () => {});
    const input = screen.getByRole("combobox");
    fireEvent.change(input, { target: { value: ">close tab" } });
    await act(async () => { fireEvent.keyDown(input, { key: "Enter" }); });
    act(() => store.touch("tab-1"));
    await act(async () => close.finish());
    await vi.waitFor(() => expect(host.invoke).toHaveBeenCalledWith("cmd_browser_focus", { browserId: "tab-1", address: false }));
    expect(host.invoke).not.toHaveBeenCalledWith("cmd_browser_focus", { browserId: "tab-0", address: false });
    hasFocus.mockRestore();
  });

  it("leaves the keyboard alone when Ferryx stopped being the focused window during the close", async () => {
    // The page view held the keyboard, so the document had no focus and saw no blur.
    const hasFocus = vi.spyOn(document, "hasFocus").mockReturnValue(false);
    const windowFocused = vi.spyOn(nativeWindowFocus, "getNativeWindowFocused").mockReturnValue(true);
    const store = seed(2);
    store.touch("tab-0");
    const close = deferredClose();
    render(<Shell store={store} />);
    await act(async () => {});
    await act(async () => { shortcut("close-tab"); });
    act(() => store.touch("tab-1"));
    windowFocused.mockReturnValue(false);
    await act(async () => close.finish());
    expect(close.order).not.toContain("cmd_browser_focus");
    expect(close.order).not.toContain("cmd_browser_focus_app");
    windowFocused.mockRestore();
    hasFocus.mockRestore();
  });

  it("gives the keyboard on when the page held it in a window that is not Ferryx's", async () => {
    // A Chromium engine page on macOS takes the keyboard into the engine app's own window, so
    // Ferryx's window is unfocused before the close starts and stays so.
    const hasFocus = vi.spyOn(document, "hasFocus").mockReturnValue(false);
    const windowFocused = vi.spyOn(nativeWindowFocus, "getNativeWindowFocused").mockReturnValue(false);
    const store = seed(2);
    store.touch("tab-0");
    const close = deferredClose();
    render(<Shell store={store} />);
    await act(async () => {});
    await act(async () => { shortcut("close-tab"); });
    act(() => store.touch("tab-1"));
    await act(async () => close.finish());
    await vi.waitFor(() => expect(host.invoke).toHaveBeenCalledWith("cmd_browser_focus", { browserId: "tab-1", address: false }));
    windowFocused.mockRestore();
    hasFocus.mockRestore();
  });

  it("still gives the keyboard on when an element inside the app blurs during the close", async () => {
    // Chromium blurs a focused input that is removed (the command bar's), which a captured
    // window listener also sees; only the window itself losing focus means the person moved on.
    const hasFocus = vi.spyOn(document, "hasFocus").mockReturnValue(false);
    const store = seed(2);
    store.touch("tab-0");
    const close = deferredClose();
    render(<Shell store={store} />);
    await act(async () => {});
    await act(async () => { shortcut("close-tab"); });
    const stray = document.createElement("input");
    document.body.append(stray);
    stray.dispatchEvent(new FocusEvent("blur"));
    stray.remove();
    act(() => store.touch("tab-1"));
    await act(async () => close.finish());
    await vi.waitFor(() => expect(host.invoke).toHaveBeenCalledWith("cmd_browser_focus", { browserId: "tab-1", address: false }));
    hasFocus.mockRestore();
  });

  it("lets Open library keep the keyboard in the library when the drawer was collapsed", async () => {
    // The library is open but its drawer is hidden: the command shows the drawer again and the
    // Archive search takes the keyboard, so the bar must not hand it back to the page.
    const hasFocus = vi.spyOn(document, "hasFocus").mockReturnValue(false);
    const store = seed(1);
    store.touch("tab-0");
    const { rerender } = render(<Shell store={store} />);
    await act(async () => {});
    const runLibrary = async () => {
      shortcut("command-bar");
      await act(async () => {});
      const input = screen.getByRole("combobox");
      fireEvent.change(input, { target: { value: ">open library" } });
      await act(async () => { fireEvent.keyDown(input, { key: "Enter" }); });
    };
    await runLibrary();
    rerender(<Shell store={store} drawerOpen={false} />);
    await act(async () => {});
    host.invoke.mockClear();
    await runLibrary();
    await act(async () => {});
    expect(host.invoke).not.toHaveBeenCalledWith("cmd_browser_focus", { browserId: "tab-0", address: false });
    hasFocus.mockRestore();
  });

  it.each([
    ["Ask agent on this page", ">ask agent"],
    ["Open library", ">open library"],
  ])("lets the command bar give the page its keyboard back when %s finds its panel already open", async (_title, query) => {
    const hasFocus = vi.spyOn(document, "hasFocus").mockReturnValue(false);
    const store = seed(1);
    store.touch("tab-0");
    render(<Shell store={store} />);
    await act(async () => {});
    const runCommand = async () => {
      shortcut("command-bar");
      await act(async () => {});
      const input = screen.getByRole("combobox");
      fireEvent.change(input, { target: { value: query } });
      await act(async () => { fireEvent.keyDown(input, { key: "Enter" }); });
    };
    // The first run mounts the panel, which takes the keyboard itself.
    await runCommand();
    expect(host.invoke).not.toHaveBeenCalledWith("cmd_browser_focus", { browserId: "tab-0", address: false });
    // The second mounts nothing, so the page that had the keyboard gets it back.
    await runCommand();
    await vi.waitFor(() => expect(host.invoke).toHaveBeenCalledWith("cmd_browser_focus", { browserId: "tab-0", address: false }));
    hasFocus.mockRestore();
  });

  it("keeps a private tab's address in the private profile when Show all tabs opens it elsewhere", async () => {
    const store = seed(9);
    store.touch("tab-0");
    store.upsertTab({ browserId: "secret", title: "Secret", url: "https://secret.test/", private: true });
    host.invoke.mockImplementation(async (command, args) => command === "cmd_browser_create"
      ? { ...(args as { request: { browserId: string } }).request, url: "https://secret.test/", title: "Secret" }
      : null);
    render(<Shell store={store} />);
    await act(async () => {});

    for (const keys of [{ metaKey: true }, { shiftKey: true }]) {
      host.invoke.mockClear();
      shortcut("switcher-next");
      const slots = screen.getAllByRole("option");
      fireEvent.click(slots[slots.length - 1]);
      fireEvent.mouseEnter(screen.getAllByRole("option").find((option) => option.getAttribute("data-browser-id") === "secret")!);
      await act(async () => {
        fireEvent.keyDown(screen.getByRole("combobox"), { key: "Enter", ...keys });
      });
      await vi.waitFor(() => expect(host.invoke).toHaveBeenCalledWith("cmd_browser_create", expect.objectContaining({
        request: expect.objectContaining({ url: "https://secret.test/", profile: "private" }),
      })));
    }
    await vi.waitFor(() => {
      const copies = Object.values(store.getState().tabs).filter((tab) => tab.url === "https://secret.test/" && tab.browserId !== "secret");
      expect(copies).toHaveLength(2);
      expect(copies.every((tab) => tab.private)).toBe(true);
    });
  });

  it("keeps an address typed over a private tab in the private profile in every new tab it opens", async () => {
    const store = seed(1);
    store.upsertTab({ browserId: "secret", title: "Secret", url: "https://secret.test/", private: true });
    store.touch("secret");
    host.invoke.mockImplementation(async (command, args) => command === "cmd_browser_create"
      ? { ...(args as { request: { browserId: string } }).request, title: "Typed" }
      : null);
    render(<Shell store={store} />);
    await act(async () => {});

    // Cmd+T then Enter, Cmd+L then Mod+Enter, Cmd+L then Shift+Enter (Mini Pane).
    for (const [action, keys] of [["new-tab", {}], ["command-bar", { metaKey: true }], ["command-bar", { shiftKey: true }]] as const) {
      host.invoke.mockClear();
      shortcut(action);
      const input = screen.getByRole("combobox");
      fireEvent.change(input, { target: { value: "example.com" } });
      await act(async () => {
        fireEvent.keyDown(input, { key: "Enter", ...keys });
      });
      await vi.waitFor(() => expect(host.invoke).toHaveBeenCalledWith("cmd_browser_create", expect.objectContaining({
        request: expect.objectContaining({ url: "https://example.com", profile: "private" }),
      })));
    }
    await vi.waitFor(() => {
      const opened = Object.values(store.getState().tabs).filter((tab) => tab.url === "https://example.com");
      expect(opened).toHaveLength(3);
      expect(opened.every((tab) => tab.private)).toBe(true);
    });
  });

  it("does not report a failed focus step as a failed close", async () => {
    vi.mocked(toast.error).mockClear();
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    host.invoke.mockImplementation(async (command) => {
      if (command === "cmd_browser_focus_app") throw { code: "BROWSER_NOT_FOUND", message: "gone" };
      return null;
    });
    const store = seed(1);
    store.touch("tab-0");
    render(<Shell store={store} />);
    await act(async () => {});
    await act(async () => { shortcut("close-tab"); });
    await vi.waitFor(() => expect(warn).toHaveBeenCalledWith("Giving the keyboard to the page in front failed", expect.anything()));
    expect(toast.error).not.toHaveBeenCalled();
    warn.mockRestore();
  });

  // Todo 55 (F3 final run, IS-8): a Browser-mode tab opened with no profile of its own ran in the
  // default profile but kept none, so after "qa" became the default its restore reopened it in
  // "qa" (another cookie jar). The tab keeps the profile the host opened it in.
  it("keeps a new tab in the profile it opened in after the default profile changes", async () => {
    saveBrowserSettings({ profiles: [{ id: "default", name: "Default" }, { id: "qa", name: "Qa" }], defaultProfileId: "default" });
    host.invoke.mockImplementation(async (command, args) => {
      if (command !== "cmd_browser_create") return null;
      const { request } = args as { request: { browserId: string; url: string; profile: string } };
      return { ...request, profileId: request.profile, title: "" };
    });
    const browserId = await createMahoBrowserTab("https://cookie.test/");
    expect(browserId).not.toBeNull();
    try {
      expect(browserStore.getState().tabs[browserId!].profileId).toBe("default");

      saveBrowserSettings({ profiles: [{ id: "default", name: "Default" }, { id: "qa", name: "Qa" }], defaultProfileId: "qa" });
      const restore = await resolveCreateRequest({ browserId: browserId!, url: "https://cookie.test/" });
      expect(restore.profile).toBe("default");
      // A tab opened after the change follows the new default.
      const fresh = await resolveCreateRequest({ browserId: "not-in-the-store", url: "https://cookie.test/" });
      expect(fresh.profile).toBe("qa");
    } finally {
      browserStore.closeTab(browserId!);
    }
  });

  it("navigates the pane the Command Bar was opened for even after focus changes, and closes focused secondary leaving primary", async () => {
    const store = seed(2);
    store.touch("tab-1");
    store.touch("tab-0");
    store.openSplit(store.getState().activeSpaceId, "tab-1");
    store.focusSplitPane("tab-1");
    render(<Shell store={store} />);
    await act(async () => {});

    shortcut("command-bar", "tab-1");
    const input = screen.getByRole("combobox");
    act(() => { store.focusSplitPane("tab-0"); });
    fireEvent.change(input, { target: { value: "https://secondary.test" } });
    fireEvent.keyDown(input, { key: "Enter" });
    expect(host.invoke).toHaveBeenCalledWith("cmd_browser_navigate", { browserId: "tab-1", url: "https://secondary.test" });

    await act(async () => {
      shortcut("close-tab", "tab-1");
    });
    expect(store.getState().tabs["tab-1"]).toBeUndefined();
    expect(store.getState().tabs["tab-0"]).toBeDefined();
    expect(selectFocusedBrowserId(store.getState())).toBe("tab-0");
  });

  it("renders both agent panel and mini pane together, notifies onOpenInSpace when mini promotes, and reports openMiniBrowserTab failures", async () => {
    const store = seed(1);
    store.touch("tab-0");
    store.upsertTab({ browserId: "mini:1", title: "Mini", url: "https://mini.test/" });
    store.setMini("mini:1");
    render(<Shell store={store} />);
    await act(async () => {});

    shortcut("command-bar");
    const input = screen.getByRole("combobox");
    fireEvent.change(input, { target: { value: ">ask agent" } });
    await act(async () => { fireEvent.keyDown(input, { key: "Enter" }); });

    const overlay = shellCaptured.canvasProps?.rightOverlayPane as ReactElement<{ children?: unknown[] }> | null;
    expect(isValidElement(overlay)).toBe(true);
    const children = Array.isArray(overlay?.props.children) ? (overlay.props.children.filter(Boolean) as ReactElement<Record<string, unknown>>[]) : [];
    expect(children).toHaveLength(2);
    expect(children[0].props["data-testid"]).toBe("maho-agent-panel-slot");
    expect((children[0].props.style as Record<string, string>)["--maho-agent-panel-width"]).toBe(`${MAHO_AGENT_PANEL_WIDTH}px`);
    expect(children[1].props.rightOffset).toBe(MAHO_AGENT_PANEL_WIDTH);

    vi.mocked(toast.error).mockClear();
    host.invoke.mockRejectedValueOnce({ code: "BROWSER_CREATE_FAILED", message: "boom" });
    await expect(openMiniBrowserTab("https://fail.test/", store)).rejects.toEqual({ code: "BROWSER_CREATE_FAILED", message: "boom" });
    expect(toast.error).toHaveBeenCalledWith(
      "Mini browser failed. Something went wrong. Try again.",
      { action: { label: "Copy details", onClick: expect.any(Function) } },
    );

    const onOpenInSpace = vi.fn();
    const space = store.createSpace({ name: "Work" });
    expect(space.ok).toBe(true);
    render(<MahoBrowserMiniPane visible store={store} onOpenInSpace={onOpenInSpace} />);
    fireEvent.click(screen.getByRole("button", { name: /^Open in / }));
    expect(onOpenInSpace).toHaveBeenCalledWith("mini:1");
    expect(selectFocusedBrowserId(store.getState())).toBe("mini:1");
  });

  it("uses restored browserTabNavigation for Go back and reports Go back failure via reportMahoActionFailure", async () => {
    vi.mocked(toast.error).mockClear();
    saveBrowserSettings({ restoreTabsOnLaunch: true, rememberBrowsingHistory: true });
    browserTabNavigation.record("tab-0", "https://first.test/", "First", "default");
    browserTabNavigation.record("tab-0", "https://page-0.test/", "Page 0", "default");
    browserTabNavigation.restore("tab-0", "https://page-0.test/", false);

    const store = seed(1);
    store.touch("tab-0");
    host.invoke.mockImplementation(async (command) => {
      if (command === "cmd_browser_navigate") throw { code: "BROWSER_NOT_FOUND", message: "gone" };
      return null;
    });
    render(<Shell store={store} />);
    await act(async () => {});

    shortcut("command-bar");
    const input = screen.getByRole("combobox");
    fireEvent.change(input, { target: { value: ">go back" } });
    const option = screen.getByRole("option", { name: /Go back/ });
    expect(option).not.toHaveAttribute("aria-disabled", "true");
    await act(async () => { fireEvent.keyDown(input, { key: "Enter" }); });

    await vi.waitFor(() =>
      expect(toast.error).toHaveBeenCalledWith(
        "Back failed. That tab is closed, or that computer is showing another worktree.",
        { action: { label: "Copy details", onClick: expect.any(Function) } },
      ),
    );
  });

  it("exposes Command Bar entries for find, zoom, print, bookmark, pick element, DevTools, extensions, and external browser", async () => {
    const store = seed(1);
    store.touch("tab-0");
    const paneEvents: Array<{ browserId: string; action: string }> = [];
    const settingsEvents: unknown[] = [];
    const onShortcut = (event: Event) => paneEvents.push((event as CustomEvent<{ browserId: string; action: string }>).detail);
    const onSettings = (event: Event) => settingsEvents.push((event as CustomEvent).detail);
    window.addEventListener(BROWSER_SHORTCUT_EVENT, onShortcut);
    window.addEventListener(OPEN_SETTINGS_EVENT, onSettings);
    try {
      render(<Shell store={store} />);
      await act(async () => {});

      const run = async (query: string) => {
        shortcut("command-bar");
        const input = screen.getByRole("combobox");
        fireEvent.change(input, { target: { value: query } });
        await act(async () => { fireEvent.keyDown(input, { key: "Enter" }); });
      };

      await run(">find in page");
      await run(">bookmark page");
      await run(">pick element");
      expect(paneEvents).toEqual([
        { browserId: "tab-0", action: "find" },
        { browserId: "tab-0", action: "bookmark-page" },
        { browserId: "tab-0", action: "pick-element" },
      ]);

      await run(">zoom in");
      await run(">zoom out");
      await run(">reset zoom");
      await run(">print page");
      await run(">developer tools");
      await run(">open in system browser");
      await run(">manage extensions");

      expect(host.invoke).toHaveBeenCalledWith("cmd_browser_zoom_step", { browserId: "tab-0", direction: "in" });
      expect(host.invoke).toHaveBeenCalledWith("cmd_browser_zoom_step", { browserId: "tab-0", direction: "out" });
      expect(host.invoke).toHaveBeenCalledWith("cmd_browser_zoom_step", { browserId: "tab-0", direction: "reset" });
      expect(host.invoke).toHaveBeenCalledWith("cmd_browser_print", { browserId: "tab-0" });
      expect(host.invoke).toHaveBeenCalledWith("cmd_browser_open_devtools", { browserId: "tab-0" });
      expect(host.invoke).toHaveBeenCalledWith("cmd_browser_open_external", { url: "https://page-0.test" });
      expect(host.invoke).toHaveBeenCalledWith("cmd_browser_extensions_open_page", {
        profile: undefined,
        page: { kind: "manage" },
      });
      expect(settingsEvents).toEqual([]);
    } finally {
      window.removeEventListener(BROWSER_SHORTCUT_EVENT, onShortcut);
      window.removeEventListener(OPEN_SETTINGS_EVENT, onSettings);
    }
  });

  it("never captures or stores thumbnails for private tabs and forwards thumbnails to MahoLibraryMode", async () => {
    const store = seed(1);
    store.upsertTab({ browserId: "secret", title: "Secret", url: "https://secret.test/", private: true });
    store.touch("tab-0");
    host.invoke.mockImplementation(async (command, args) => command === "cmd_browser_capture_thumbnail"
      ? `data:image/png;base64,${(args as { browserId: string }).browserId}` : null);

    render(<Shell store={store} />);
    await act(async () => {});
    await act(async () => { store.touch("secret"); });

    expect(host.invoke).not.toHaveBeenCalledWith("cmd_browser_capture_thumbnail", { browserId: "secret" });
    const libraryEl = shellCaptured.sidebarProps?.libraryContent as ReactElement<{ thumbnailStore?: { getSnapshot: () => Record<string, string> } }> | undefined;
    expect(libraryEl?.props.thumbnailStore?.getSnapshot()).toEqual({ "tab-0": "data:image/png;base64,tab-0" });
  });

  it("offsets the docked mini by the real measured agent panel width when rendered in the canvas overlay", async () => {
    const store = seed(1);
    store.touch("tab-0");
    store.upsertTab({ browserId: "mini:1", title: "Mini", url: "https://mini.test/" });
    store.setMini("mini:1");

    const observers: Array<{ target: Element | null; callback: ResizeObserverCallback }> = [];
    const OriginalResizeObserver = globalThis.ResizeObserver;
    vi.stubGlobal("ResizeObserver", class {
      private record: { target: Element | null; callback: ResizeObserverCallback };
      constructor(callback: ResizeObserverCallback) {
        this.record = { target: null, callback };
        observers.push(this.record);
      }
      observe(target: Element) { this.record.target = target; }
      unobserve() {}
      disconnect() {}
    });
    try {
      render(<Shell store={store} />);
      await act(async () => {});

      shortcut("command-bar");
      const input = screen.getByRole("combobox");
      fireEvent.change(input, { target: { value: ">ask agent" } });
      await act(async () => { fireEvent.keyDown(input, { key: "Enter" }); });

      const overlay = shellCaptured.canvasProps?.rightOverlayPane as ReactElement;
      const { container, rerender: rerenderOverlay } = render(overlay);
      const slot = container.querySelector('[data-testid="maho-agent-panel-slot"]') as HTMLElement;
      expect(slot).not.toBeNull();
      expect(slot.style.getPropertyValue("--maho-agent-panel-width")).toBe(`${MAHO_AGENT_PANEL_WIDTH}px`);

      // Simulate real panel layout width (e.g. narrow window or resized panel) and trigger ResizeObserver.
      slot.getBoundingClientRect = () => ({ width: 356, height: 600, top: 0, left: 644, right: 1000, bottom: 600, x: 644, y: 0, toJSON: () => ({}) } as DOMRect);
      await act(async () => {
        for (const entry of observers) {
          if (entry.target === slot) entry.callback([], {} as ResizeObserver);
        }
      });
      const updatedOverlay = shellCaptured.canvasProps?.rightOverlayPane as ReactElement<{ children?: unknown[] }>;
      const children = (updatedOverlay.props.children ?? []).filter(Boolean) as ReactElement<Record<string, unknown>>[];
      expect(children[1].props.rightOffset).toBe(356);
      rerenderOverlay(updatedOverlay);
      expect(screen.getByTestId("maho-mini-pane").style.right).toBe("368px");
    } finally {
      vi.stubGlobal("ResizeObserver", OriginalResizeObserver);
    }
  });

  it("gives the keyboard to the page left on screen when the split closes", async () => {
    const store = seed(2);
    store.touch("tab-0");
    store.openSplit(undefined, "tab-1");
    render(<Shell store={store} />);
    await act(async () => {});

    shortcut("command-bar", "tab-1");
    const input = screen.getByRole("combobox");
    fireEvent.change(input, { target: { value: ">Close split" } });
    host.invoke.mockClear();
    await act(async () => { fireEvent.keyDown(input, { key: "Enter" }); });
    const focused = host.invoke.mock.calls.filter(([command]) => command === "cmd_browser_focus");
    expect(focused.map(([, args]) => (args as { browserId: string }).browserId)).toEqual(["tab-0"]);
  });

  it("runs commands on the mini page the Command Bar was opened from", async () => {
    const store = seed(1);
    store.touch("tab-0");
    store.upsertTab({ browserId: "mini:1", title: "Mini", url: "https://mini.test/" });
    store.setMini("mini:1");
    render(<Shell store={store} />);
    await act(async () => {});

    shortcut("command-bar", "mini:1");
    const input = screen.getByRole("combobox");
    fireEvent.change(input, { target: { value: ">Reload tab" } });
    host.invoke.mockClear();
    await act(async () => { fireEvent.keyDown(input, { key: "Enter" }); });
    const reloads = host.invoke.mock.calls.filter(([command]) => command === "cmd_browser_reload");
    expect(reloads).toHaveLength(1);
    expect(reloads[0][1]).toMatchObject({ browserId: "mini:1" });
  });

  it("disables Find, Pick element, Bookmark, Zoom, Print, and DevTools when tab is errored, suspended, unmounted, in library view, or pick capability is false", async () => {
    const store = seed(1);
    store.touch("tab-0");
    const expectDisabledCommands = (expectedDisabled: string[]) => {
      shortcut("command-bar");
      const input = screen.getByRole("combobox");
      for (const name of expectedDisabled) {
        fireEvent.change(input, { target: { value: `>${name}` } });
        expect(screen.queryByRole("option", { name: new RegExp(`^${name}$`, "i") })).toBeNull();
      }
      // The first Escape clears the command query, the second closes the bar: each check opens it
      // afresh, which is when the shell re-reads the page's DOM.
      fireEvent.keyDown(input, { key: "Escape" });
      fireEvent.keyDown(input, { key: "Escape" });
      expect(screen.queryByRole("combobox")).toBeNull();
    };
    const pageCommands = ["Find in page", "Pick element", "Bookmark page", "Zoom in", "Zoom out", "Reset zoom", "Print page", "Developer Tools"];

    // 1. hydrationError
    store.setState((prev) => ({
      ...prev,
      tabs: { ...prev.tabs, "tab-0": { ...prev.tabs["tab-0"], hydrationError: "SESSION_FAILED" } },
    }));
    render(<Shell store={store} />);
    await act(async () => {});
    expectDisabledCommands(pageCommands);

    // 2. suspended
    act(() => {
      store.setState((prev) => {
        const nextTab = { ...prev.tabs["tab-0"] };
        delete nextTab.hydrationError;
        return { ...prev, tabs: { ...prev.tabs, "tab-0": nextTab } };
      });
      store.setSuspended("tab-0", true);
    });
    expectDisabledCommands(pageCommands);

    // 3. no mounted pane when canvas is present without matching pane
    act(() => {
      store.setSuspended("tab-0", false);
      store.touch("tab-0");
    });
    const fakeCanvas = document.createElement("div");
    fakeCanvas.setAttribute("data-testid", "browser-mode-canvas");
    document.body.appendChild(fakeCanvas);
    try {
      expectDisabledCommands(pageCommands);

      // 4. library mode showing instead of the page inside the focused pane
      const fakePane = document.createElement("div");
      fakePane.setAttribute("data-testid", "browser-canvas-pane");
      fakePane.setAttribute("data-browser-id", "tab-0");
      const fakeLibrary = document.createElement("div");
      fakeLibrary.setAttribute("data-testid", "browser-library");
      fakePane.appendChild(fakeLibrary);
      fakeCanvas.appendChild(fakePane);
      expectDisabledCommands(pageCommands);

      // Removing library makes page actions available again, except Pick element when pick=false.
      fakeLibrary.remove();
      host.invoke.mockImplementation(async (command) => (
        command === "cmd_browser_snapshot_capability" ? { supported: true, formats: ["png"], pick: false } : null
      ));
      act(() => {
        store.upsertTab({ browserId: "tab-1", title: "Page 1", url: "https://page-1.test/" });
        store.touch("tab-1");
        fakePane.setAttribute("data-browser-id", "tab-1");
      });
      shortcut("command-bar");
      await vi.waitFor(() => expect(host.invoke).toHaveBeenCalledWith("cmd_browser_snapshot_capability", { browserId: "tab-1" }));
      // Let the capability answer reach the shell's state.
      await act(async () => {});
      const input = screen.getByRole("combobox");
      fireEvent.change(input, { target: { value: ">Find in page" } });
      expect(screen.getByRole("option", { name: "Find in page" })).toBeInTheDocument();
      fireEvent.change(input, { target: { value: ">Pick element" } });
      expect(screen.queryByRole("option", { name: "Pick element" })).toBeNull();
      fireEvent.keyDown(input, { key: "Escape" });
    } finally {
      fakeCanvas.remove();
    }
  });

  it("reports reload failures from sidebar and canvas header exactly once each", async () => {
    const store = seed(1);
    store.touch("tab-0");
    host.invoke.mockRejectedValue(new Error("reload-boom"));
    render(<Shell store={store} />);
    await act(async () => {});

    vi.mocked(toast.error).mockClear();
    const sidebarOnReload = shellCaptured.sidebarProps?.onReload as (() => void) | undefined;
    sidebarOnReload?.();
    await vi.waitFor(() => expect(toast.error).toHaveBeenCalledTimes(1));
    expect(toast.error).toHaveBeenCalledWith(
      "Reload failed. Something went wrong. Try again.",
      { action: { label: "Copy details", onClick: expect.any(Function) } },
    );

    vi.mocked(toast.error).mockClear();
    const canvasOnReload = shellCaptured.canvasProps?.onReload as ((browserId: string) => void) | undefined;
    canvasOnReload?.("tab-0");
    await vi.waitFor(() => expect(toast.error).toHaveBeenCalledTimes(1));
    expect(toast.error).toHaveBeenCalledWith(
      "Reload failed. Something went wrong. Try again.",
      { action: { label: "Copy details", onClick: expect.any(Function) } },
    );
  });

  it("keeps MahoBrowserChatPanel mounted (hidden, visible=false) after closing once opened without taking rightOffset", async () => {
    const store = seed(1);
    store.touch("tab-0");
    store.upsertTab({ browserId: "mini:1", title: "Mini", url: "https://mini.test/" });
    store.setMini("mini:1");
    render(<Shell store={store} />);
    await act(async () => {});

    // Before first open, sidebar no longer receives duplicate agent toggle and only mini renders.
    expect(shellCaptured.sidebarProps?.onToggleAgentPanel).toBeUndefined();
    expect(shellCaptured.canvasProps?.onOpenExtensions).toBeUndefined();
    const initialOverlay = shellCaptured.canvasProps?.rightOverlayPane as ReactElement<{ children?: unknown[] }> | null;
    const initialChildren = Array.isArray(initialOverlay?.props.children)
      ? (initialOverlay.props.children.filter(Boolean) as ReactElement<Record<string, unknown>>[])
      : [];
    expect(initialChildren).toHaveLength(1);

    // Open agent panel via canvas toggle.
    const onToggleAgentPanel = shellCaptured.canvasProps?.onToggleAgentPanel as (() => void) | undefined;
    act(() => { onToggleAgentPanel?.(); });

    const openOverlay = shellCaptured.canvasProps?.rightOverlayPane as ReactElement<{ children?: unknown[] }>;
    const openChildren = (openOverlay.props.children ?? []).filter(Boolean) as ReactElement<Record<string, unknown>>[];
    expect(openChildren).toHaveLength(2);
    expect(openChildren[0].props["data-testid"]).toBe("maho-agent-panel-slot");
    expect(openChildren[0].props.className).toBe("maho-agent-panel-slot");
    expect((openChildren[0].props.children as ReactElement<{ visible?: boolean }>).props.visible).toBe(true);
    expect(openChildren[1].props.rightOffset).toBe(MAHO_AGENT_PANEL_WIDTH);

    // Close agent panel: slot stays mounted with `hidden` class, visible=false, and rightOffset=0.
    act(() => { onToggleAgentPanel?.(); });

    const closedOverlay = shellCaptured.canvasProps?.rightOverlayPane as ReactElement<{ children?: unknown[] }>;
    const closedChildren = (closedOverlay.props.children ?? []).filter(Boolean) as ReactElement<Record<string, unknown>>[];
    expect(closedChildren).toHaveLength(2);
    expect(closedChildren[0].props["data-testid"]).toBe("maho-agent-panel-slot");
    expect(closedChildren[0].props.className).toBe("hidden");
    expect(closedChildren[0].props["aria-hidden"]).toBe(true);
    expect((closedChildren[0].props.children as ReactElement<{ visible?: boolean }>).props.visible).toBe(false);
    expect(closedChildren[1].props.rightOffset).toBe(0);
  });

  it("opens sub-profile tabs via cmd_browser_open_sub_profile_tab in Tauri and preserves parent profileId in store", async () => {
    const store = seed(1);
    host.isTauri.mockReturnValue(true);
    host.invoke.mockImplementation(async (command, args) => {
      if (command !== "cmd_browser_open_sub_profile_tab") return null;
      const { browserId, profileId, url } = args as {
        browserId: string;
        profileId: string;
        url: string;
      };
      return { browserId, profileId, url, title: "Staging", sessionSequence: 1 };
    });

    const tabId = await openMahoSubProfileTab(
      {
        id: "subprofile:default:staging-admin",
        profileId: "default",
        name: "Staging admin",
        note: null,
        createdAtMs: 1,
        expiresAtMs: 2,
        ttlRemainingMs: 1,
        activeTabCount: 0,
      },
      "https://staging.example.com/",
      store,
    );

    expect(tabId).not.toBeNull();
    expect(host.invoke).toHaveBeenCalledWith(
      "cmd_browser_open_sub_profile_tab",
      expect.objectContaining({
        profileId: "default",
        subProfileName: "subprofile:default:staging-admin",
        url: "https://staging.example.com/",
        visible: false,
      }),
    );
    expect(store.getState().tabs[tabId!]?.profileId).toBe("default");
  });
});
