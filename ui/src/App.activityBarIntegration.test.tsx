// Integration coverage for the Activity Bar shell: the real `<App />` across all five modes.
//
// What this suite is for: the Wave 1-3 pieces were each tested alone, and the risk this todo
// exists to retire is the *seam* - the rail switching modes without unmounting the worktree
// surface, Browser mode drawing the real Maho drawer + canvas over the same store, the
// Command Bar / switcher / library actually being reachable from the shell, and the drawer
// collapsing under `Cmd+B` without taking the rail with it.
//
// The native page is replaced by a probe: the native surface's bounds/visibility contract is
// covered by `BrowserPane`'s own suite, and driving a real webview under jsdom is impossible.
// Everything else - `App`, `DesktopActivityBar`, `MahoBrowserSidebar`, `BrowserModeCanvas`,
// `MahoCommandBar`, `MahoLibraryMode`, `browserStore` - is the shipped code.

import { JSDOM } from "jsdom";

if (typeof window === "undefined") {
  const dom = new JSDOM("<!DOCTYPE html><html><body></body></html>", { url: "http://localhost:3000" });
  globalThis.window = dom.window as unknown as Window & typeof globalThis;
  globalThis.document = dom.window.document;
  globalThis.navigator = dom.window.navigator;
  globalThis.localStorage = dom.window.localStorage;
  globalThis.sessionStorage = dom.window.sessionStorage;
  globalThis.HTMLElement = dom.window.HTMLElement;
  globalThis.Element = dom.window.Element;
  globalThis.Node = dom.window.Node;
  globalThis.Event = dom.window.Event;
  globalThis.CustomEvent = dom.window.CustomEvent;
  globalThis.MouseEvent = dom.window.MouseEvent;
  globalThis.KeyboardEvent = dom.window.KeyboardEvent;
  globalThis.dispatchEvent = dom.window.dispatchEvent.bind(dom.window);
  globalThis.addEventListener = dom.window.addEventListener.bind(dom.window);
  globalThis.removeEventListener = dom.window.removeEventListener.bind(dom.window);
}

if (!(window as any).__TAURI_INTERNALS__) {
  (window as any).__TAURI_INTERNALS__ = {
    invoke: (cmd: string) => Promise.resolve(cmd === "cmd_browser_download_list" ? [] : undefined),
    transformCallback: () => 1,
  };
}
if (!(window as any).__TAURI_EVENT_PLUGIN_INTERNALS__) {
  (window as any).__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener: () => {} };
}

// The shortcut contract under test is the macOS one (`Cmd+B`); the detector reads
// navigator.platform and navigator.userAgent together, and jsdom interpolates the real
// process.platform into the user agent, so both are pinned.
const originalNavigatorPlatform = Object.getOwnPropertyDescriptor(globalThis.navigator, "platform");
const originalNavigatorUserAgent = Object.getOwnPropertyDescriptor(globalThis.navigator, "userAgent");
Object.defineProperty(globalThis.navigator, "platform", { configurable: true, value: "MacIntel" });
Object.defineProperty(globalThis.navigator, "userAgent", {
  configurable: true,
  value: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko)",
});

const { act, cleanup, fireEvent, render, screen, waitFor, within } = await import("@testing-library/react");
const { afterAll, afterEach, beforeEach, describe, expect, it, vi } = await import("vitest");
await import("./test/setup");

afterAll(() => {
  for (const [key, descriptor] of [
    ["platform", originalNavigatorPlatform],
    ["userAgent", originalNavigatorUserAgent],
  ] as const) {
    if (descriptor) Object.defineProperty(globalThis.navigator, key, descriptor);
    else Reflect.deleteProperty(globalThis.navigator, key);
  }
});

const native = vi.hoisted(() => ({
  registerProject: vi.fn(),
  listWorktrees: vi.fn(),
  loadSession: vi.fn(),
  saveSession: vi.fn(),
  isTauriRuntime: vi.fn(),
  newTerminalMenuHandler: null as null | (() => void),
  selectTabMenuHandler: null as null | ((digit: number) => void),
  selectWorktreeMenuHandler: null as null | ((digit: number) => void),
  splitRightMenuHandler: null as null | (() => void),
  splitDownMenuHandler: null as null | (() => void),
  closeTabMenuHandler: null as null | (() => void),
  nextTabMenuHandler: null as null | (() => void),
  prevTabMenuHandler: null as null | (() => void),
  cycleNextTabMenuHandler: null as null | (() => void),
  cyclePrevTabMenuHandler: null as null | (() => void),
  selectActivityModeMenuHandler: null as null | ((digit: number) => void),
}));

vi.mock("./lib/tauri", async (importOriginal) => ({
  ...await importOriginal<typeof import("./lib/tauri")>(),
  ...native,
  getInitialProject: async () => ({ workspaceId: "local", repoRoot: "/local", gitRoot: null }),
  detectAgents: async () => [],
  listTerminalSessions: async () => [],
  listTerminalInventory: async () => [],
  ensureTerminalEvents: async () => undefined,
  onWorktreeChanged: async () => () => undefined,
  onTerminalLifecycle: async () => () => undefined,
  onTerminalOutput: async () => () => undefined,
  onNewTerminalTabMenu: async (handler: () => void) => {
    native.newTerminalMenuHandler = handler;
    return () => {
      if (native.newTerminalMenuHandler === handler) native.newTerminalMenuHandler = null;
    };
  },
  onNewWindowMenu: async () => () => undefined,
  onCloseTabMenu: async (handler: () => void) => {
    native.closeTabMenuHandler = handler;
    return () => {
      if (native.closeTabMenuHandler === handler) native.closeTabMenuHandler = null;
    };
  },
  onSelectWorktreeMenu: async (handler: (digit: number) => void) => {
    native.selectWorktreeMenuHandler = handler;
    return () => {
      if (native.selectWorktreeMenuHandler === handler) native.selectWorktreeMenuHandler = null;
    };
  },
  onSelectTabMenu: async (handler: (digit: number) => void) => {
    native.selectTabMenuHandler = handler;
    return () => {
      if (native.selectTabMenuHandler === handler) native.selectTabMenuHandler = null;
    };
  },
  onNextTabMenu: async (handler: () => void) => {
    native.nextTabMenuHandler = handler;
    return () => {
      if (native.nextTabMenuHandler === handler) native.nextTabMenuHandler = null;
    };
  },
  onPrevTabMenu: async (handler: () => void) => {
    native.prevTabMenuHandler = handler;
    return () => {
      if (native.prevTabMenuHandler === handler) native.prevTabMenuHandler = null;
    };
  },
  onCycleNextTabMenu: async (handler: () => void) => {
    native.cycleNextTabMenuHandler = handler;
    return () => {
      if (native.cycleNextTabMenuHandler === handler) native.cycleNextTabMenuHandler = null;
    };
  },
  onCyclePrevTabMenu: async (handler: () => void) => {
    native.cyclePrevTabMenuHandler = handler;
    return () => {
      if (native.cyclePrevTabMenuHandler === handler) native.cyclePrevTabMenuHandler = null;
    };
  },
  onSplitRightMenu: async (handler: () => void) => {
    native.splitRightMenuHandler = handler;
    return () => {
      if (native.splitRightMenuHandler === handler) native.splitRightMenuHandler = null;
    };
  },
  onSplitDownMenu: async (handler: () => void) => {
    native.splitDownMenuHandler = handler;
    return () => {
      if (native.splitDownMenuHandler === handler) native.splitDownMenuHandler = null;
    };
  },
  onCommandPaletteMenu: async () => () => undefined,
  onToggleSidebarMenu: async () => () => undefined,
  onOpenSettingsMenu: async () => () => undefined,
  onSelectActivityModeMenu: async (handler: (digit: number) => void) => {
    native.selectActivityModeMenuHandler = handler;
    return () => {
      if (native.selectActivityModeMenuHandler === handler) native.selectActivityModeMenuHandler = null;
    };
  },
  onRemoteSelectionRequested: async () => () => undefined,
  listenDagRunUpdated: async () => () => undefined,
  publishFocusedTerminal: async () => undefined,
  observeAttention: async () => undefined,
  dispatchAttentionAction: async () => undefined,
  getAttentionSnapshot: async () => ({
    revision: 0,
    items: [],
    stage: [],
    center: [],
    counts: { dockBadge: 0, trayCount: 0, inboxStage: 0, inboxCenter: 0, supervisorNeedsYou: 0, worktreesBadge: 0, mailBadge: 0 },
    chattyPrompt: null,
    mutedSessions: [],
  }),
  onAttentionSnapshotUpdated: async () => () => undefined,
  onAttentionNavigate: async () => () => undefined,
  markAttentionNavigationReady: async () => undefined,
  onNotificationSettingsChanged: async () => () => undefined,
  getNotificationSettings: async () => ({}),
  setNotificationSettings: async (s: unknown) => s,
}));

vi.mock("./lib/updater", () => ({
  startUpdatePolling: () => undefined,
  registerWindowCloseGuard: () => () => undefined,
  applyStagedUpdate: async () => undefined,
  checkForUpdate: async () => undefined,
  downloadAndInstallUpdate: async () => undefined,
  getBackgroundUpdateDownload: () => false,
  getCurrentVersion: async () => null,
  getUpdateChannel: () => "stable",
  getUpdateStatus: () => ({ state: "idle" }),
  setBackgroundUpdateDownload: () => undefined,
  setUpdateChannel: async () => undefined,
  stageAvailableUpdate: async () => undefined,
  subscribeUpdateStatus: () => () => undefined,
  updatesManagedExternally: async () => false,
  cancelUpdateDownload: async () => undefined,
  relaunchApp: async () => undefined,
}));

vi.mock("./lib/updateToast", () => ({ initUpdateToasts: () => () => undefined }));
// Only the remote-host Cmd+T test activates a host; the real connection would dial the relay.
vi.mock("./remote/RemoteApp", () => ({
  RemoteHostConnection: ({ hostId }: { hostId: string }) => <div data-testid="mock-remote-host-connection" data-host-id={hostId} />,
}));

vi.mock("@tauri-apps/api/event", () => ({ listen: async () => () => undefined }));
vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({ isFocused: async () => true, onFocusChanged: async () => () => undefined }),
}));

// The native page: a probe that records which browserId it was asked to draw, so the canvas
// and the mini pane can be told apart without a real webview.
vi.mock("./components/BrowserPane", () => ({
  BrowserPane: ({ tab, chromeMode, visible }: { tab: { browserId: string }; chromeMode?: string; visible?: boolean }) => (
    <div
      data-testid="browser-pane-probe"
      data-browser-id={tab.browserId}
      data-chrome={chromeMode ?? ""}
      data-visible={String(visible ?? true)}
    />
  ),
}));

// The Browser surfaces' IPC: no host here, and the store is the source of truth under test.
// The guest (page-focused) shortcut route; the modal-guard test drives it directly.
const guestShortcut = vi.hoisted(() => ({
  listener: null as null | ((payload: { browserId: string; action: string }) => void),
}));

vi.mock("./lib/browserTauri", async (importOriginal) => ({
  ...await importOriginal<typeof import("./lib/browserTauri")>(),
  onBrowserShortcutRequested: vi.fn(async (listener: (payload: { browserId: string; action: string }) => void) => {
    guestShortcut.listener = listener;
    return () => {
      if (guestShortcut.listener === listener) guestShortcut.listener = null;
    };
  }),
  createBrowser: vi.fn(async (request: { browserId?: string; url: string }) => ({
    browserId: request.browserId ?? "created",
    url: request.url,
    title: "",
    loading: false,
    canGoBack: false,
    canGoForward: false,
    visible: false,
  })),
  ensureBrowser: vi.fn(async (request: { browserId: string; url: string }) => ({
    browserId: request.browserId,
    url: request.url,
    title: "",
    loading: false,
    canGoBack: false,
    canGoForward: false,
    visible: false,
  })),
  closeBrowser: vi.fn(async () => undefined),
  navigateBrowser: vi.fn(async () => undefined),
  reloadBrowser: vi.fn(async () => undefined),
  setBrowserBounds: vi.fn(async () => undefined),
  setBrowserVisible: vi.fn(async () => undefined),
}));

// Remote Desktop keeps its own canvas; the probe records whether the shell kept it mounted.
// The store itself is a controllable fake so the rail badge is driven through App's real
// subscription instead of reaching into a module singleton.
const rdStore = vi.hoisted(() => {
  const listeners = new Set<() => void>();
  let state: { sessions: Record<string, unknown> } = { sessions: {} };
  const notify = () => { for (const listener of listeners) listener(); };
  return {
    getState: () => state,
    subscribe: (listener: () => void) => {
      listeners.add(listener);
      return () => { listeners.delete(listener); };
    },
    setSessions: (sessions: Record<string, unknown>) => {
      state = { sessions };
      notify();
    },
    reset: () => {
      state = { sessions: {} };
      notify();
    },
    connect: vi.fn(async () => undefined),
    disconnect: vi.fn(async () => undefined),
    getSession: (hostId: string) => state.sessions[hostId] ?? null,
    list: () => Object.values(state.sessions),
  };
});

vi.mock("./state/remoteDesktopStore", () => ({ remoteDesktopStore: rdStore }));

vi.mock("./components/remoteDesktop/GlobalRemoteDesktopCanvas", () => ({
  GlobalRemoteDesktopCanvas: ({
    active,
    activeHostId,
    trafficLightClearancePx = 0,
  }: {
    active: boolean;
    activeHostId: string | null;
    trafficLightClearancePx?: number;
  }) => (
    <div
      data-testid="global-rd-canvas"
      data-active={String(active)}
      data-host-id={activeHostId ?? ""}
      data-traffic-light-clearance={String(trafficLightClearancePx)}
    />
  ),
  liveRemoteDesktopSessionCount: (state: { sessions?: Record<string, unknown> }) =>
    Object.keys(state.sessions ?? {}).length,
}));

// Mail is a large lazy tree; the probe records mount persistence, visibility, and traffic-light clearance.
vi.mock("./components/MailPane", () => ({
  MailPane: ({ visible, trafficLightClearancePx = 0 }: { visible: boolean; trafficLightClearancePx?: number }) => (
    <div
      data-testid="mail-pane-probe"
      data-visible={String(visible)}
      data-traffic-light-clearance={String(trafficLightClearancePx)}
    />
  ),
}));

// The Settings dialog is a lazy heavy tree; the Activity Bar suite never drives it, so it is
// replaced with a placeholder that keeps the shell's Suspense contract visible.
vi.mock("./components/SettingsDialog", () => ({
  SettingsDialog: ({ open }: { open: boolean }) =>
    open ? (
      <div data-testid="settings-dialog" role="dialog" aria-label="Settings">
        <input aria-label="Settings search" />
      </div>
    ) : null,
}));

const workspace = {
  activateTab: vi.fn(),
  closeTab: vi.fn(() => Promise.resolve(undefined)),
  splitPane: vi.fn(() => Promise.resolve(undefined)),
  closePane: vi.fn(() => Promise.resolve(undefined)),
  focusPane: vi.fn(),
  setPaneRatio: vi.fn(),
  swapPanes: vi.fn(),
  ensureTabForWorktree: vi.fn(() => Promise.resolve("tab-1")),
  ensureSessionBackends: vi.fn(() => Promise.resolve(undefined)),
  openTab: vi.fn(() => Promise.resolve("tab-2")),
  syncWorktrees: vi.fn(),
  markWorktreeDeleted: vi.fn(),
  killSession: vi.fn(),
  restoreWorkspace: vi.fn(() => Promise.resolve(undefined)),
  createBrowserTab: vi.fn(() => Promise.resolve("tab-browser")),
  adoptBrowserSession: vi.fn(() => "tab-adopted"),
  dispatchWorkspaceAction: vi.fn(),
  storeState: {
    workspaceId: "local",
    activeWorktreePath: "/local",
    layout: {
      tabs: [{ id: "tab-1", kind: "terminal", label: "Terminal 1", sessionId: "session-1" }],
      activeTabId: "tab-1",
      layoutsByTabId: {
        "tab-1": {
          root: { type: "leaf", leafId: "leaf-1" },
          activeLeafId: "leaf-1",
          expandedLeafId: null,
          sessionIdsByLeafId: { "leaf-1": "session-1" },
        },
      },
    },
    sessions: {
      "session-1": {
        id: "session-1",
        backendSessionId: "backend-1",
        cwd: "/local",
        worktreePath: "/local",
        workspaceId: "local",
        worktree: null,
        lifecycle: "running",
      },
    },
    worktrees: [{ path: "/local", branch: "main", head: "", bare: false, detached: false, locked: null, prunable: null }],
    unreadTabIds: {},
    unreadWorktreePaths: {},
  },
};

const workspaceStoreModule = await import("./state/workspaceStore");
const { workspaceActivityDouble } = await import("./test/workspaceActivityDouble");

vi.mock("./state/workspaceRuntime", () => ({
  useWorkspaceRuntime: () => ({
    refreshWorktrees: vi.fn().mockResolvedValue(undefined),
    reportRuntimeError: vi.fn(),
    runtimeError: null,
  }),
}));

import { App } from "./App";
import { ACTIVE_PROJECT_STORAGE_KEY, PROJECTS_STORAGE_KEY, ACTIVITY_MODE_STORAGE_KEY, SHORTCUT_OVERRIDES_STORAGE_KEY } from "./lib/storageKeys";
import { browserStore, selectActiveBrowserId } from "./state/browserStore";
import { isMacShortcutPlatform } from "./lib/shortcuts";
import { remoteHostStore } from "./state/remoteHostStore";

/** The rail's mode button, by its user-facing name. */
function railTab(name: "Supervisor" | "Worktrees" | "Browser" | "Remote Desktop" | "Mail") {
  return screen.getByRole("tab", { name });
}

function seedStoreTab(browserId: string, url = `https://${browserId}.test/`, agentControlled = false) {
  const result = browserStore.upsertTab({ browserId, url, title: browserId, agentControlled });
  expect(result.ok).toBe(true);
}

describe("Activity Bar shell integration", () => {
  beforeEach(() => {
    localStorage.clear();
    browserStore.reset();
    remoteHostStore.setHosts([]);
    remoteHostStore.setActiveHost(null);
    rdStore.reset();
    vi.clearAllMocks();

    const storeActivity = workspaceActivityDouble(() => workspace.storeState as never);
    vi.spyOn(workspaceStoreModule, "useWorkspaceStore").mockImplementation((() => ({
      state: workspace.storeState,
      activity: storeActivity,
      agents: [],
      tabActivity: {},
      worktreeActivity: {},
      activityNotificationTargets: [],
      activateTab: workspace.activateTab,
      closeTab: workspace.closeTab,
      splitPane: workspace.splitPane,
      closePane: workspace.closePane,
      focusPane: workspace.focusPane,
      setPaneRatio: workspace.setPaneRatio,
      swapPanes: workspace.swapPanes,
      ensureTabForWorktree: workspace.ensureTabForWorktree,
      ensureSessionBackends: workspace.ensureSessionBackends,
      openTab: workspace.openTab,
      syncWorktrees: workspace.syncWorktrees,
      markWorktreeDeleted: workspace.markWorktreeDeleted,
      killSession: workspace.killSession,
      restoreWorkspace: workspace.restoreWorkspace,
      createBrowserTab: workspace.createBrowserTab,
      adoptBrowserSession: workspace.adoptBrowserSession,
      dispatchWorkspaceAction: workspace.dispatchWorkspaceAction,
      subscribeTerminalBell: () => () => undefined,
      subscribeActivityNotification: () => () => undefined,
    })) as any);

    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "local", repoRoot: "/local", gitRoot: "/local" }]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "local");

    native.isTauriRuntime.mockReturnValue(false);
    native.registerProject.mockResolvedValue({ workspaceId: "local", repoRoot: "/local", gitRoot: "/local" });
    native.listWorktrees.mockResolvedValue([{ path: "/local", branch: null }]);
    native.loadSession.mockResolvedValue(null);
    native.saveSession.mockResolvedValue(undefined);
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("keeps the worktree surface, Remote Desktop canvas, and visited Mail surface mounted across all five modes", async () => {
    render(<App />);

    const surface = await screen.findByTestId("workspace-surface");
    expect(surface).toBeVisible();
    // Mail mounts lazily on first visit instead of slowing startup when Worktrees is active.
    expect(screen.queryByTestId("activity-canvas-mail")).toBeNull();

    // Supervisor -> Worktrees -> Browser -> Remote Desktop -> Mail -> Worktrees.
    act(() => { railTab("Supervisor").click(); });
    expect(screen.getByTestId("desktop-supervisor-workspace")).toBeVisible();
    expect(screen.getByTestId("workspace-surface")).toBeInTheDocument();
    expect(screen.getByTestId("workspace-surface")).not.toBeVisible();

    act(() => { railTab("Worktrees").click(); });
    expect(screen.getByTestId("workspace-surface")).toBeVisible();

    act(() => { railTab("Browser").click(); });
    // The worktree surface stays mounted (hidden, not unmounted): unmounting it would tear down
    // PTY attachments and native surfaces, which is the reload this shell exists to prevent.
    const hiddenSurface = screen.getByTestId("workspace-surface");
    expect(hiddenSurface).toBeInTheDocument();
    expect(hiddenSurface).toHaveAttribute("hidden");
    expect(screen.getByTestId("activity-canvas-browser")).toBeInTheDocument();

    act(() => { railTab("Remote Desktop").click(); });
    expect(screen.getByTestId("global-rd-canvas")).toHaveAttribute("data-active", "true");
    expect(screen.getByTestId("workspace-surface")).toHaveAttribute("hidden");

    act(() => { railTab("Mail").click(); });
    expect(railTab("Mail")).toHaveAttribute("aria-selected", "true");
    expect(localStorage.getItem(ACTIVITY_MODE_STORAGE_KEY)).toBe("mail");
    expect(screen.getByTestId("activity-canvas-mail")).toHaveAttribute("data-active", "true");
    expect(screen.getByTestId("activity-canvas-mail")).toBeVisible();
    expect(screen.getByTestId("mail-pane-probe")).toHaveAttribute("data-visible", "true");
    expect(screen.getByTestId("mail-pane-probe")).toHaveAttribute("data-traffic-light-clearance", "24");
    expect(screen.getByTestId("workspace-surface")).toHaveAttribute("hidden");

    act(() => { railTab("Worktrees").click(); });
    expect(screen.getByTestId("workspace-surface")).toBeVisible();
    // Both RD and Mail stay mounted while hidden so live sessions, drafts, and scroll survive.
    expect(screen.getByTestId("global-rd-canvas")).toHaveAttribute("data-active", "false");
    expect(screen.getByTestId("activity-canvas-mail")).toHaveAttribute("data-active", "false");
    expect(screen.getByTestId("activity-canvas-mail")).toHaveAttribute("hidden");
    expect(screen.getByTestId("mail-pane-probe")).toHaveAttribute("data-visible", "false");
    expect(rdStore.disconnect).not.toHaveBeenCalled();
  });

  it("draws the Maho drawer and canvas in Browser mode and collapses the drawer on Cmd+B while the rail stays", async () => {
    render(<App />);
    await screen.findByTestId("workspace-surface");

    act(() => { railTab("Browser").click(); });

    const drawer = screen.getByTestId("activity-drawer-browser");
    expect(within(drawer).getByRole("complementary", { name: /Browser sidebar/ })).toBeInTheDocument();
    expect(screen.getByTestId("browser-mode-canvas")).toBeInTheDocument();
    // Cmd+B collapses the drawer; the Activity Bar is the shell's left edge and never hides.
    act(() => {
      fireEvent.keyDown(window, { key: "b", metaKey: true });
    });
    await waitFor(() => expect(screen.queryByTestId("activity-drawer-browser")).toBeNull());
    expect(railTab("Browser")).toBeInTheDocument();
    expect(screen.getByTestId("browser-mode-canvas")).toBeInTheDocument();
  });

  it("opens the Command Bar from the Browser-mode chord event and toggles the Library over the tab body", async () => {
    seedStoreTab("tab-a", "https://example.com/");
    seedStoreTab("agent-bg", "https://agent.example.com/", true);
    browserStore.touch("tab-a");
    render(<App />);
    await screen.findByTestId("workspace-surface");
    act(() => { railTab("Browser").click(); });

    // The chord router in `App` publishes the action; the shell owns the surface that shows it.
    act(() => {
      window.dispatchEvent(new CustomEvent("ferryx:browser-mode-shortcut", { detail: { action: "command-bar" } }));
    });
    const commandBar = await screen.findByRole("dialog", { name: "Maho command bar" });
    expect(commandBar).toBeInTheDocument();
    act(() => { fireEvent.keyDown(window, { key: "Escape" }); });
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "Maho command bar" })).toBeNull());

    // Library replaces the tab body (favorites, pinned, Today) with the library rail. Agent tasks
    // stay: they are their own section below the body, not part of it.
    const drawer = screen.getByTestId("activity-drawer-browser");
    expect(within(drawer).getByTestId("maho-agent-tasks")).toBeInTheDocument();
    expect(within(drawer).queryByRole("tablist", { name: "Browser library" })).toBeNull();
    const libraryToggle = within(drawer).getByRole("button", { name: "Library" });
    act(() => { libraryToggle.click(); });
    expect(await within(drawer).findByRole("tablist", { name: "Browser library" })).toBeInTheDocument();
    act(() => { libraryToggle.click(); });
    await waitFor(() => expect(within(drawer).queryByRole("tablist", { name: "Browser library" })).toBeNull());
  });

  it("tidy groups the Space's Today tabs and shows the browser badge for an agent-controlled tab", async () => {
    seedStoreTab("docs-1", "https://docs.example.com/a");
    seedStoreTab("docs-2", "https://docs.example.com/b");
    seedStoreTab("agent-1", "https://agent.example.com/", true);
    browserStore.touch("agent-1");
    render(<App />);
    await screen.findByTestId("workspace-surface");

    // An agent-controlled tab is the Browser mode's attention count.
    await waitFor(() => expect(screen.getByTestId("activity-mode-browser-badge")).toHaveTextContent("1"));

    act(() => { railTab("Browser").click(); });
    const drawer = screen.getByTestId("activity-drawer-browser");
    const tidy = within(drawer).getByRole("button", { name: "Tidy Today" });
    act(() => { tidy.click(); });

    // Two tabs on one host become one folder named for that host.
    await waitFor(() => expect(Object.values(browserStore.getState().folders).map((folder) => folder.name)).toContain("docs.example.com"));
    expect(browserStore.getState().tabs["docs-1"]?.folderId).toBeDefined();
  });

  // F_theme r2 D6: with the app webview focused (sidebar, Command Bar) in Browser mode, the
  // native menu events and the app's own chords must not act on the hidden worktree layout.
  it("drops app-focused layout menus and chords in Browser mode and runs them again in Worktrees", async () => {
    render(<App />);
    await screen.findByTestId("workspace-surface");
    await waitFor(() => expect(native.splitRightMenuHandler).toBeTypeOf("function"));
    act(() => { railTab("Browser").click(); });
    workspace.splitPane.mockClear();
    workspace.openTab.mockClear();
    workspace.activateTab.mockClear();

    await act(async () => {
      native.splitRightMenuHandler?.();
      native.splitDownMenuHandler?.();
      native.selectTabMenuHandler?.(1);
      native.newTerminalMenuHandler?.();
      fireEvent.keyDown(window, { key: "d", metaKey: true });
      fireEvent.keyDown(window, { key: "d", metaKey: true, shiftKey: true });
      fireEvent.keyDown(window, { key: "c", metaKey: true, altKey: true });
      fireEvent.keyDown(window, { key: "k", metaKey: true, shiftKey: true });
      fireEvent.keyDown(window, { key: "1", ctrlKey: true });
    });
    expect(workspace.splitPane).not.toHaveBeenCalled();
    expect(workspace.openTab).not.toHaveBeenCalled();
    expect(workspace.activateTab).not.toHaveBeenCalled();

    act(() => { railTab("Worktrees").click(); });
    await act(async () => {
      native.splitRightMenuHandler?.();
      fireEvent.keyDown(window, { key: "1", ctrlKey: true });
    });
    expect(workspace.splitPane).toHaveBeenCalledWith("tab-1", "leaf-1", "horizontal");
    expect(workspace.activateTab).toHaveBeenCalledWith("tab-1");
  });

  it("never bookmarks the hidden worktree browser tab on Cmd+D in Browser mode", async () => {
    const terminalState = workspace.storeState;
    workspace.storeState = {
      ...terminalState,
      layout: {
        tabs: [{ id: "tab-b", kind: "browser", label: "Docs", browserId: "wt-browser", url: "https://docs.test/" }],
        activeTabId: "tab-b",
        layoutsByTabId: {},
      },
    } as unknown as typeof terminalState;
    const bookmarks: unknown[] = [];
    const onShortcut = (event: Event) => {
      const detail = (event as CustomEvent<{ action: string }>).detail;
      if (detail?.action === "bookmark-page") bookmarks.push(detail);
    };
    window.addEventListener("ferryx:browser-shortcut", onShortcut);
    try {
      render(<App />);
      await screen.findByTestId("workspace-surface");
      await waitFor(() => expect(native.splitRightMenuHandler).toBeTypeOf("function"));
      act(() => { railTab("Browser").click(); });
      act(() => {
        native.splitRightMenuHandler?.();
        fireEvent.keyDown(window, { key: "d", metaKey: true });
      });
      expect(bookmarks).toEqual([]);

      act(() => { railTab("Worktrees").click(); });
      act(() => { native.splitRightMenuHandler?.(); });
      expect(bookmarks).toEqual([{ browserId: "wt-browser", action: "bookmark-page" }]);
    } finally {
      window.removeEventListener("ferryx:browser-shortcut", onShortcut);
      workspace.storeState = terminalState;
    }
  });

  // F_theme r3 new 1: the macOS monitor consumes app-focused Cmd+W, Cmd+T and Ctrl+Tab and sends
  // menu events, so the DOM Browser-mode router never sees them; the menu listeners route them.
  describe("app-focused tab menus in Browser mode", () => {
    async function renderBrowserMode(handler: () => ((...args: never[]) => void) | null) {
      seedStoreTab("maho-a");
      seedStoreTab("maho-b");
      browserStore.touch("maho-b");
      browserStore.touch("maho-a");
      render(<App />);
      await screen.findByTestId("workspace-surface");
      await waitFor(() => expect(handler()).toBeTypeOf("function"));
      act(() => { railTab("Browser").click(); });
      workspace.activateTab.mockClear();
      workspace.openTab.mockClear();
      workspace.closePane.mockClear();
      workspace.closeTab.mockClear();
    }

    function expectWorktreeLayoutUntouched() {
      expect(workspace.activateTab).not.toHaveBeenCalled();
      expect(workspace.openTab).not.toHaveBeenCalled();
      expect(workspace.closePane).not.toHaveBeenCalled();
      expect(workspace.closeTab).not.toHaveBeenCalled();
    }

    it("menu close-tab (Cmd+W) closes the active Maho tab", async () => {
      await renderBrowserMode(() => native.closeTabMenuHandler);
      act(() => { native.closeTabMenuHandler?.(); });
      await waitFor(() => expect(browserStore.getState().tabs["maho-a"]).toBeUndefined());
      expect(browserStore.getState().tabs["maho-b"]).toBeDefined();
      expectWorktreeLayoutUntouched();
    });

    it("menu new-terminal-tab (Cmd+T) opens the Maho new-tab Command Bar", async () => {
      await renderBrowserMode(() => native.newTerminalMenuHandler);
      act(() => { native.newTerminalMenuHandler?.(); });
      expect(await screen.findByRole("dialog", { name: "Maho command bar" })).toBeInTheDocument();
      expectWorktreeLayoutUntouched();
    });

    it("menu next-tab (Ctrl+Tab) opens the Maho tab switcher", async () => {
      await renderBrowserMode(() => native.nextTabMenuHandler);
      act(() => { native.nextTabMenuHandler?.(); });
      const switcher = await screen.findByRole("dialog", { name: "Tab switcher" });
      expect(switcher).toHaveAttribute("data-direction", "forward");
      expectWorktreeLayoutUntouched();
    });

    it("menu prev-tab (Ctrl+Shift+Tab) opens the Maho tab switcher backwards", async () => {
      await renderBrowserMode(() => native.prevTabMenuHandler);
      act(() => { native.prevTabMenuHandler?.(); });
      const switcher = await screen.findByRole("dialog", { name: "Tab switcher" });
      expect(switcher).toHaveAttribute("data-direction", "backward");
      expectWorktreeLayoutUntouched();
    });

    // F_theme r6 new 2: an app-focused Ctrl+PageDown opens the switcher, the same as the
    // page-focused chord (`tab-next` from the guest), instead of stepping directly.
    it("app-focused Ctrl+PageDown opens the Maho tab switcher", async () => {
      await renderBrowserMode(() => native.nextTabMenuHandler);
      act(() => { fireEvent.keyDown(window, { key: "PageDown", code: "PageDown", ctrlKey: true }); });
      const switcher = await screen.findByRole("dialog", { name: "Tab switcher" });
      expect(switcher).toHaveAttribute("data-direction", "forward");
      expect(selectActiveBrowserId(browserStore.getState())).toBe("maho-a");
      expectWorktreeLayoutUntouched();
    });

    // F_theme r4 new 2: Cmd+Shift+] / [ step to the adjacent Maho tab directly; only Ctrl+Tab
    // opens the switcher. Seeded drawer order is maho-a, maho-b with maho-a active.
    it("menu cycle-next/prev (Cmd+Shift+] / [) switch the Maho tab without the switcher", async () => {
      await renderBrowserMode(() => native.cycleNextTabMenuHandler);
      act(() => { native.cycleNextTabMenuHandler?.(); });
      await waitFor(() => expect(selectActiveBrowserId(browserStore.getState())).toBe("maho-b"));
      act(() => { native.cyclePrevTabMenuHandler?.(); });
      await waitFor(() => expect(selectActiveBrowserId(browserStore.getState())).toBe("maho-a"));
      expect(screen.queryByRole("dialog", { name: "Tab switcher" })).toBeNull();
      expectWorktreeLayoutUntouched();
    });

    it("app-focused Cmd+Shift+] switches the Maho tab without the switcher", async () => {
      await renderBrowserMode(() => native.cycleNextTabMenuHandler);
      act(() => { fireEvent.keyDown(window, { key: "}", code: "BracketRight", metaKey: true, shiftKey: true }); });
      await waitFor(() => expect(selectActiveBrowserId(browserStore.getState())).toBe("maho-b"));
      expect(screen.queryByRole("dialog", { name: "Tab switcher" })).toBeNull();
      expectWorktreeLayoutUntouched();
    });

    // F_theme r5 new 1 and 2: a rebound tab.next is a direct step (no switcher, which would never
    // commit without a Control key-up), and the override replaces Cmd+Shift+] in Browser mode too.
    it("a rebound tab.next (Cmd+Alt+Right) switches the Maho tab without the switcher", async () => {
      localStorage.setItem(SHORTCUT_OVERRIDES_STORAGE_KEY, JSON.stringify({
        "tab.next": { key: "ArrowRight", mod: true, alt: true },
      }));
      await renderBrowserMode(() => native.cycleNextTabMenuHandler);
      act(() => { fireEvent.keyDown(window, { key: "}", code: "BracketRight", metaKey: true, shiftKey: true }); });
      expect(selectActiveBrowserId(browserStore.getState())).toBe("maho-a");
      act(() => { fireEvent.keyDown(window, { key: "ArrowRight", code: "ArrowRight", metaKey: true, altKey: true }); });
      await waitFor(() => expect(selectActiveBrowserId(browserStore.getState())).toBe("maho-b"));
      expect(screen.queryByRole("dialog", { name: "Tab switcher" })).toBeNull();
      expectWorktreeLayoutUntouched();
    });

    // F_theme r7 cell 2: tab.close, tab.newTerminal and browser.focusAddress are registry actions
    // in Browser mode too, so a user override applies there and the old default stops working.
    it("a rebound tab.close (Cmd+Alt+W) closes the Maho tab, never a worktree pane, and Cmd+W stands down", async () => {
      localStorage.setItem(SHORTCUT_OVERRIDES_STORAGE_KEY, JSON.stringify({
        "tab.close": { key: "w", mod: true, alt: true },
      }));
      await renderBrowserMode(() => native.closeTabMenuHandler);
      act(() => { fireEvent.keyDown(window, { key: "w", code: "KeyW", metaKey: true }); });
      expect(browserStore.getState().tabs["maho-a"]).toBeDefined();
      act(() => { fireEvent.keyDown(window, { key: "w", code: "KeyW", metaKey: true, altKey: true }); });
      await waitFor(() => expect(browserStore.getState().tabs["maho-a"]).toBeUndefined());
      expect(browserStore.getState().tabs["maho-b"]).toBeDefined();
      expectWorktreeLayoutUntouched();
    });

    it("default Cmd+T and Cmd+L open the Maho Command Bar through the registry", async () => {
      await renderBrowserMode(() => native.newTerminalMenuHandler);
      act(() => { fireEvent.keyDown(window, { key: "t", code: "KeyT", metaKey: true }); });
      expect(await screen.findByRole("dialog", { name: "Maho command bar" })).toBeInTheDocument();
      act(() => { fireEvent.keyDown(window, { key: "Escape" }); });
      await waitFor(() => expect(screen.queryByRole("dialog", { name: "Maho command bar" })).toBeNull());
      act(() => { fireEvent.keyDown(window, { key: "l", code: "KeyL", metaKey: true }); });
      expect(await screen.findByRole("dialog", { name: "Maho command bar" })).toBeInTheDocument();
      expectWorktreeLayoutUntouched();
    });

    it("a rebound browser.focusAddress (Cmd+Alt+L) opens the Command Bar and Cmd+L stands down", async () => {
      localStorage.setItem(SHORTCUT_OVERRIDES_STORAGE_KEY, JSON.stringify({
        "browser.focusAddress": { key: "l", mod: true, alt: true },
      }));
      await renderBrowserMode(() => native.newTerminalMenuHandler);
      act(() => { fireEvent.keyDown(window, { key: "l", code: "KeyL", metaKey: true }); });
      expect(screen.queryByRole("dialog", { name: "Maho command bar" })).toBeNull();
      act(() => { fireEvent.keyDown(window, { key: "l", code: "KeyL", metaKey: true, altKey: true }); });
      expect(await screen.findByRole("dialog", { name: "Maho command bar" })).toBeInTheDocument();
    });

    // F_theme r8 new 2: Mod+W and Mod+T still act from inside the Command Bar's text field, as
    // in a browser omnibox (the DOM path Windows and Linux take for an app-side input).
    it("Cmd+W and Cmd+T from the Command Bar input act on the Maho tabs", async () => {
      await renderBrowserMode(() => native.closeTabMenuHandler);
      act(() => { fireEvent.keyDown(window, { key: "l", code: "KeyL", metaKey: true }); });
      const field = await screen.findByTestId("maho-command-bar-input");
      act(() => { fireEvent.keyDown(field, { key: "w", code: "KeyW", metaKey: true }); });
      await waitFor(() => expect(browserStore.getState().tabs["maho-a"]).toBeUndefined());
      act(() => { fireEvent.keyDown(screen.getByTestId("maho-command-bar-input"), { key: "t", code: "KeyT", metaKey: true }); });
      await waitFor(() => expect(screen.getByRole("dialog", { name: "Maho command bar" })).toBeInTheDocument());
      expectWorktreeLayoutUntouched();
    });

    // F_theme r9: only the omnibox and the Command Bar keep the tab chords inside a text field.
    // Ctrl+W/T typed in the Create Space form or the Space rename field edit that field.
    it("Ctrl+W and Ctrl+T in the Create Space and Space rename fields leave the Maho tabs alone", async () => {
      await renderBrowserMode(() => native.closeTabMenuHandler);
      const drawer = screen.getByTestId("activity-drawer-browser");
      // The platform is pinned to macOS above, so the primary modifier must be Cmd: a Ctrl chord
      // would never match and the test would pass with or without the fix. It is asserted here.
      expect(isMacShortcutPlatform()).toBe(true);
      const chord = (field: HTMLElement) => {
        for (const key of ["w", "t"]) {
          act(() => { fireEvent.keyDown(field, { key, code: `Key${key.toUpperCase()}`, metaKey: true }); });
        }
      };

      act(() => { within(drawer).getByRole("button", { name: "Create Space" }).click(); });
      chord(within(screen.getByRole("dialog", { name: "Create Space" })).getByRole("textbox", { name: "Space name" }));
      act(() => { within(drawer).getByRole("button", { name: "Create Space" }).click(); });

      act(() => { within(drawer).getAllByRole("button", { name: "Edit Space" })[0].click(); });
      chord(within(drawer).getAllByRole("textbox", { name: "Space name" })[0]);

      expect(browserStore.getState().tabs["maho-a"]).toBeDefined();
      expect(selectActiveBrowserId(browserStore.getState())).toBe("maho-a");
      expect(screen.queryByRole("dialog", { name: "Maho command bar" })).toBeNull();
      expectWorktreeLayoutUntouched();
    });

    // F_theme r9: a modal over Browser mode (Settings here) owns Cmd/Ctrl+W on every path: the DOM
    // chord from its field (Windows/Linux), the macOS menu event and a page-focused guest chord.
    it("with Settings open, no Cmd/Ctrl+W path closes the hidden Maho tab", async () => {
      await renderBrowserMode(() => native.closeTabMenuHandler);
      await waitFor(() => expect(guestShortcut.listener).toBeTypeOf("function"));
      act(() => { within(screen.getByTestId("desktop-activity-bar")).getByRole("button", { name: "Settings" }).click(); });
      // Settings is lazy: wait for the loaded dialog's own field, not just a Settings dialog,
      // because the Suspense fallback is also role=dialog "Settings" with no children.
      const settingsField = await screen.findByRole("textbox", { name: "Settings search" }, { timeout: 5_000 });
      expect(settingsField.closest('[role="dialog"][aria-label="Settings"]')).not.toBeNull();

      act(() => { fireEvent.keyDown(settingsField, { key: "w", code: "KeyW", metaKey: true }); });
      act(() => { fireEvent.keyDown(document.body, { key: "w", code: "KeyW", metaKey: true }); });
      act(() => { native.closeTabMenuHandler?.(); });
      act(() => { guestShortcut.listener?.({ browserId: "maho-a", action: "tab-close" }); });
      act(() => { native.newTerminalMenuHandler?.(); });
      act(() => { native.nextTabMenuHandler?.(); });

      expect(browserStore.getState().tabs["maho-a"]).toBeDefined();
      expect(screen.queryByRole("dialog", { name: "Maho command bar" })).toBeNull();
      expect(screen.queryByRole("dialog", { name: "Tab switcher" })).toBeNull();
      expectWorktreeLayoutUntouched();

      // F_theme r10: the routes recover as soon as Settings closes (Cmd+, toggles it).
      act(() => { fireEvent.keyDown(document.body, { key: ",", code: "Comma", metaKey: true }); });
      await waitFor(() => expect(screen.queryByTestId("settings-dialog")).toBeNull());
      act(() => { native.closeTabMenuHandler?.(); });
      await waitFor(() => expect(browserStore.getState().tabs["maho-a"]).toBeUndefined());
      expectWorktreeLayoutUntouched();
    });

    // F_theme r10: in-flow prompts are not modals; an approval card and the permission bar shown
    // over Browser mode leave Cmd+W live.
    it("Cmd+W still closes the Maho tab while non-modal prompts are on screen", async () => {
      await renderBrowserMode(() => native.closeTabMenuHandler);
      const prompts = document.createElement("div");
      prompts.innerHTML = [
        '<div role="alertdialog" data-maho-nonmodal="" aria-label="Site permission request"></div>',
        '<div role="dialog" data-maho-nonmodal="" aria-label="Star Ferryx on GitHub"></div>',
        '<div role="alertdialog" data-maho-nonmodal="" data-testid="browser-agent-approval"></div>',
      ].join("");
      document.body.appendChild(prompts);
      try {
        act(() => { fireEvent.keyDown(document.body, { key: "w", code: "KeyW", metaKey: true }); });
        await waitFor(() => expect(browserStore.getState().tabs["maho-a"]).toBeUndefined());
        expectWorktreeLayoutUntouched();
      } finally {
        prompts.remove();
      }
    });

    // F_theme r7 cell 4: tab.select N in Browser mode activates the Nth Maho tab in drawer order
    // (seeded maho-a, maho-b; maho-a active), from the app chord and from the menu.
    it("Ctrl+2 and the tab-select menu activate Maho tab N", async () => {
      await renderBrowserMode(() => native.selectTabMenuHandler);
      act(() => { fireEvent.keyDown(window, { key: "2", code: "Digit2", ctrlKey: true }); });
      await waitFor(() => expect(selectActiveBrowserId(browserStore.getState())).toBe("maho-b"));
      act(() => { native.selectTabMenuHandler?.(1); });
      await waitFor(() => expect(selectActiveBrowserId(browserStore.getState())).toBe("maho-a"));
      expectWorktreeLayoutUntouched();
    });

    // F_theme r4 new 3: with a remote host active, the menu Cmd+T is not Browser mode's; it goes
    // to handleAddTerminalTab, which refuses visibly, the same as the DOM router stands down.
    it("menu new-terminal-tab (Cmd+T) does not open the Maho Command Bar while a remote host is active", async () => {
      await renderBrowserMode(() => native.newTerminalMenuHandler);
      act(() => {
        remoteHostStore.upsertHost({
          hostId: "remote-worker-1",
          name: "Remote Worker 1",
          address: "https://relay.ferryx.dev",
          transport: "relay",
          authStatus: "paired",
          online: true,
        });
        remoteHostStore.setActiveHost("remote-worker-1");
      });
      await screen.findByTestId("mock-remote-host-connection");
      act(() => { native.newTerminalMenuHandler?.(); });
      expect(screen.queryByRole("dialog", { name: "Maho command bar" })).toBeNull();
      expect(workspace.openTab).not.toHaveBeenCalled();
    });
  });

  // F_theme r7 cell 3: selecting worktree N from Browser mode shows it, so the shell switches to
  // Worktrees mode first instead of opening it behind the Maho canvas.
  it("worktree select-by-index from Browser mode switches to Worktrees mode", async () => {
    render(<App />);
    await screen.findByTestId("workspace-surface");
    await waitFor(() => expect(native.selectWorktreeMenuHandler).toBeTypeOf("function"));
    act(() => { railTab("Browser").click(); });
    expect(screen.getByTestId("workspace-surface")).toHaveAttribute("hidden");
    act(() => { native.selectWorktreeMenuHandler?.(1); });
    await waitFor(() => expect(railTab("Worktrees")).toHaveAttribute("aria-selected", "true"));
    expect(screen.getByTestId("workspace-surface")).toBeVisible();

    act(() => { railTab("Browser").click(); });
    act(() => { fireEvent.keyDown(window, { key: "1", code: "Digit1", metaKey: true }); });
    await waitFor(() => expect(railTab("Worktrees")).toHaveAttribute("aria-selected", "true"));
  });

  // F_theme r3 new 4: an app-focused Cmd+D bookmarks the Maho tab on screen, the same as the
  // page-focused chord, through both the macOS monitor's menu event and the DOM chord.
  it("bookmarks the active Maho tab on an app-focused Cmd+D in Browser mode", async () => {
    seedStoreTab("maho-a");
    browserStore.touch("maho-a");
    const bookmarks: unknown[] = [];
    const onShortcut = (event: Event) => {
      const detail = (event as CustomEvent<{ action: string }>).detail;
      if (detail?.action === "bookmark-page") bookmarks.push(detail);
    };
    window.addEventListener("ferryx:browser-shortcut", onShortcut);
    try {
      render(<App />);
      await screen.findByTestId("workspace-surface");
      await waitFor(() => expect(native.splitRightMenuHandler).toBeTypeOf("function"));
      act(() => { railTab("Browser").click(); });
      workspace.splitPane.mockClear();
      act(() => {
        native.splitRightMenuHandler?.();
        fireEvent.keyDown(window, { key: "d", metaKey: true });
      });
      const mahoBookmark = { browserId: "maho-a", action: "bookmark-page" };
      expect(bookmarks).toEqual([mahoBookmark, mahoBookmark]);
      expect(workspace.splitPane).not.toHaveBeenCalled();
    } finally {
      window.removeEventListener("ferryx:browser-shortcut", onShortcut);
    }
  });

  // Todo 46: app-focused browser chords in Browser mode act on the Maho tab on screen, never on a
  // browser pane of the worktree layout hidden behind it (or nothing when that layout has none).
  describe("app-focused browser chords in Browser mode", () => {
    const chords = [
      { init: { key: "h", code: "KeyH", shiftKey: true }, action: "show-history" },
      { init: { key: "e", code: "KeyE", shiftKey: true }, action: "pick-element" },
      { init: { key: "l", code: "KeyL", shiftKey: true }, action: "search-suggestions" },
      // Option+R types "\u00ae" on macOS; the binding matches the physical key.
      { init: { key: "\u00ae", code: "KeyR", altKey: true }, action: "reader-toggle" },
    ];
    const worktreeBrowserLayout = {
      tabs: [{ id: "tab-b", kind: "browser", label: "Docs", browserId: "wt-browser", url: "https://docs.test/" }],
      activeTabId: "tab-b",
      layoutsByTabId: {},
    };
    // Todo 71: a project with no worktree tab open (F3 had none) disabled every browser chord and
    // Cmd+W in Browser mode, because their availability followed the hidden layout's active tab.
    const emptyLayout = { tabs: [], activeTabId: null, layoutsByTabId: {} };

    it.each([
      ["a browser tab", worktreeBrowserLayout],
      ["a terminal tab", null],
      ["no tab at all", emptyLayout],
    ])("sends them to the active Maho tab while the hidden layout shows %s", async (_name, layout) => {
      const terminalState = workspace.storeState;
      if (layout) workspace.storeState = { ...terminalState, layout } as unknown as typeof terminalState;
      seedStoreTab("maho-a");
      browserStore.touch("maho-a");
      const received: unknown[] = [];
      const onShortcut = (event: Event) => { received.push((event as CustomEvent).detail); };
      window.addEventListener("ferryx:browser-shortcut", onShortcut);
      try {
        render(<App />);
        await screen.findByTestId("workspace-surface");
        act(() => { railTab("Browser").click(); });
        await waitFor(() => expect(railTab("Browser")).toHaveAttribute("aria-selected", "true"));
        // The platform is pinned to macOS, so Mod is Cmd; a Ctrl chord would match nothing.
        expect(isMacShortcutPlatform()).toBe(true);
        for (const { init } of chords) {
          act(() => { fireEvent.keyDown(window, { ...init, metaKey: true }); });
        }
        expect(received).toEqual(chords.map(({ action }) => ({ browserId: "maho-a", action })));
      } finally {
        window.removeEventListener("ferryx:browser-shortcut", onShortcut);
        workspace.storeState = terminalState;
      }
    });

    it("closes the active Maho tab on an app-focused Cmd+W while the hidden layout has no tab", async () => {
      const terminalState = workspace.storeState;
      workspace.storeState = { ...terminalState, layout: emptyLayout } as unknown as typeof terminalState;
      seedStoreTab("maho-a");
      seedStoreTab("maho-b");
      browserStore.touch("maho-a");
      try {
        render(<App />);
        await screen.findByTestId("workspace-surface");
        act(() => { railTab("Browser").click(); });
        await waitFor(() => expect(railTab("Browser")).toHaveAttribute("aria-selected", "true"));
        act(() => { fireEvent.keyDown(window, { key: "w", code: "KeyW", metaKey: true }); });
        await waitFor(() => expect(browserStore.getState().tabs["maho-a"]).toBeUndefined());
        expect(browserStore.getState().tabs["maho-b"]).toBeDefined();
      } finally {
        workspace.storeState = terminalState;
      }
    });

    it("still sends them to the layout's browser pane in Worktrees mode", async () => {
      const terminalState = workspace.storeState;
      workspace.storeState = { ...terminalState, layout: worktreeBrowserLayout } as unknown as typeof terminalState;
      seedStoreTab("maho-a");
      browserStore.touch("maho-a");
      const received: unknown[] = [];
      const onShortcut = (event: Event) => { received.push((event as CustomEvent).detail); };
      window.addEventListener("ferryx:browser-shortcut", onShortcut);
      try {
        render(<App />);
        await screen.findByTestId("workspace-surface");
        act(() => { railTab("Worktrees").click(); });
        await waitFor(() => expect(railTab("Worktrees")).toHaveAttribute("aria-selected", "true"));
        for (const { init } of chords) {
          act(() => { fireEvent.keyDown(window, { ...init, metaKey: true }); });
        }
        expect(received).toEqual(chords.map(({ action }) => ({ browserId: "wt-browser", action })));
      } finally {
        window.removeEventListener("ferryx:browser-shortcut", onShortcut);
        workspace.storeState = terminalState;
      }
    });
  });

  it("counts a live Remote Desktop session on the rail and shows the mode's drawer", async () => {
    // A connected session is the rail's Remote Desktop badge. The session lives in the global
    // store, which is what makes it survive the mode switches the previous case covers.
    rdStore.setSessions({
      "host-1": {
        hostId: "host-1",
        label: "Studio",
        rdSessionId: "rd-host-1",
        status: "connected",
        wireState: null,
        reason: null,
      },
    });

    render(<App />);
    await screen.findByTestId("workspace-surface");

    await waitFor(() => expect(screen.getByTestId("activity-mode-remoteDesktop-badge")).toHaveTextContent("1"));

    act(() => { railTab("Remote Desktop").click(); });
    const rdDrawer = await screen.findByTestId("activity-drawer-remote-desktop");
    expect(rdDrawer).toBeInTheDocument();
    expect(localStorage.getItem(ACTIVITY_MODE_STORAGE_KEY)).toBe("remoteDesktop");
    // The canvas is the mode's main area, and it is the one that was already mounted.
    expect(screen.getByTestId("global-rd-canvas")).toHaveAttribute("data-active", "true");
    // On macOS the 24px overhang sits in the drawer header while open, then shifts to the canvas when collapsed.
    const rdHeader = within(rdDrawer).getByRole("heading", { name: "Remote Desktop" }).closest("header");
    expect(rdHeader).toHaveStyle({ paddingLeft: "36px" });
    expect(screen.getByTestId("global-rd-canvas")).toHaveAttribute("data-traffic-light-clearance", "0");

    act(() => { screen.getByTestId("activity-drawer-toggle").click(); });
    expect(screen.queryByTestId("activity-drawer-remote-desktop")).toBeNull();
    expect(screen.getByTestId("global-rd-canvas")).toHaveAttribute("data-traffic-light-clearance", "24");
  });

  it("clears traffic lights with 36px rail height + 24px sidebar overhang and switches modes from native menu or input focus", async () => {
    render(<App />);
    await screen.findByTestId("workspace-surface");

    expect(screen.getByTestId("titlebar-traffic-light-pad")).toHaveStyle({ height: "36px" });
    expect(screen.getByTestId("sidebar-traffic-light-overhang-pad")).toHaveStyle({ width: "24px" });
    expect(screen.getByTestId("workspace-surface").style.getPropertyValue("--workspace-traffic-light-clearance")).toBe("");

    // Collapsing the Worktrees drawer transfers the 24px macOS overhang variable to workspace-surface for top banners.
    act(() => { screen.getByTestId("activity-drawer-toggle").click(); });
    expect(screen.getByTestId("workspace-surface").style.getPropertyValue("--workspace-traffic-light-clearance")).toBe("24px");
    act(() => { screen.getByTestId("activity-drawer-toggle").click(); });
    expect(screen.getByTestId("workspace-surface").style.getPropertyValue("--workspace-traffic-light-clearance")).toBe("");

    // Native macOS key monitor forwards activity mode digits to the focused window.
    expect(native.selectActivityModeMenuHandler).not.toBeNull();
    act(() => { native.selectActivityModeMenuHandler?.(3); });
    expect(screen.getByTestId("activity-canvas-browser")).toBeInTheDocument();
    expect(railTab("Browser")).toHaveAttribute("aria-selected", "true");

    act(() => { native.selectActivityModeMenuHandler?.(5); });
    expect(screen.getByTestId("activity-canvas-mail")).toHaveAttribute("data-active", "true");
    expect(railTab("Mail")).toHaveAttribute("aria-selected", "true");

    // Ctrl+Cmd+2 switches to Worktrees even when focus is inside a text input.
    const input = document.createElement("input");
    document.body.appendChild(input);
    input.focus();
    try {
      act(() => {
        fireEvent.keyDown(input, { key: "2", code: "Digit2", metaKey: true, ctrlKey: true });
      });
      expect(railTab("Worktrees")).toHaveAttribute("aria-selected", "true");
      expect(screen.getByTestId("workspace-surface")).toBeVisible();

      act(() => {
        fireEvent.keyDown(input, { key: "5", code: "Digit5", metaKey: true, ctrlKey: true });
      });
      expect(railTab("Mail")).toHaveAttribute("aria-selected", "true");
      expect(screen.getByTestId("activity-canvas-mail")).toBeVisible();
    } finally {
      input.remove();
    }
  });

  async function closeBrowserTabFromPalette(browserId: string) {
    seedStoreTab(browserId);
    render(<App />);
    await screen.findByTestId("workspace-surface");
    fireEvent.keyDown(window, { key: "k", metaKey: true });
    const input = await screen.findByRole("combobox", { name: "Search commands" });
    fireEvent.change(input, { target: { value: `@${browserId}` } });
    fireEvent.keyDown(input, { key: ".", metaKey: true });
    fireEvent.click(await screen.findByRole("button", { name: "Close browser tab" }));
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "Command palette" })).toBeNull());
  }

  it("records a browser tab closed from the command palette for reopen closed tab", async () => {
    const { sharedClosedTabStack } = await import("./lib/closedTabStack");
    await closeBrowserTabFromPalette("maho-a");
    expect(browserStore.getState().tabs["maho-a"]).toBeUndefined();
    expect(workspace.dispatchWorkspaceAction).toHaveBeenCalledWith({ type: "BROWSER_SESSION_GONE", browserId: "maho-a" });
    await waitFor(() => expect(sharedClosedTabStack().pop()).toMatchObject({ kind: "browser", url: "https://maho-a.test/" }));
  });

  it("brings back a browser tab whose close from the command palette the host refused", async () => {
    const { closeBrowser } = await import("./lib/browserTauri");
    const { sharedClosedTabStack } = await import("./lib/closedTabStack");
    vi.mocked(closeBrowser).mockRejectedValueOnce({ code: "BROWSER_CLOSE_FAILED", message: "busy" });
    const recorded = sharedClosedTabStack().size();
    await closeBrowserTabFromPalette("maho-a");
    await waitFor(() => expect(browserStore.getState().tabs["maho-a"]).toBeDefined());
    expect(sharedClosedTabStack().size()).toBe(recorded);
  });

  it("shows unread Mail count on the rail tab and switches to Mail mode from the command palette", async () => {
    const { setMailUnreadCount } = await import("./mail/unreadStore");
    setMailUnreadCount(4);
    try {
      render(<App />);
      await screen.findByTestId("workspace-surface");

      await waitFor(() => expect(screen.getByTestId("activity-mode-mail-badge")).toHaveTextContent("4"));

      act(() => {
        fireEvent.keyDown(window, { key: "k", metaKey: true });
      });
      const openMail = await screen.findByText("Open Mail");
      act(() => {
        fireEvent.click(openMail);
      });

      expect(railTab("Mail")).toHaveAttribute("aria-selected", "true");
      expect(screen.getByTestId("activity-canvas-mail")).toBeVisible();
      expect(screen.getByTestId("workspace-surface")).toHaveAttribute("hidden");

      // Worktree layout shortcuts stay silent while Mail mode hides the workspace surface.
      act(() => {
        native.closeTabMenuHandler?.();
        native.newTerminalMenuHandler?.();
        native.splitRightMenuHandler?.();
        native.splitDownMenuHandler?.();
        fireEvent.keyDown(window, { key: "w", metaKey: true });
        fireEvent.keyDown(window, { key: "t", metaKey: true });
        fireEvent.keyDown(window, { key: "d", metaKey: true });
      });
      expect(workspace.closeTab).not.toHaveBeenCalled();
      expect(workspace.closePane).not.toHaveBeenCalled();
      expect(workspace.openTab).not.toHaveBeenCalled();
      expect(workspace.splitPane).not.toHaveBeenCalled();
    } finally {
      setMailUnreadCount(0);
    }
  });

  it("keeps collapse, resources, and settings solely on the Activity Bar without duplicating them in the worktrees sidebar", async () => {
    render(<App />);
    await screen.findByTestId("workspace-surface");

    const rail = screen.getByTestId("desktop-activity-bar");
    const sidebar = document.querySelector('[data-slot="sidebar"]');
    if (!(sidebar instanceof HTMLElement)) throw new Error("expected mounted worktrees sidebar");

    expect(within(rail).getByRole("button", { name: "Collapse sidebar" })).toBeInTheDocument();
    expect(within(rail).getByRole("button", { name: "System resources" })).toBeInTheDocument();
    expect(within(rail).getByRole("button", { name: "Settings" })).toBeInTheDocument();

    expect(within(sidebar).queryByRole("button", { name: "Hide sidebar" })).toBeNull();
    expect(within(sidebar).queryByRole("button", { name: "System resources" })).toBeNull();
    expect(within(sidebar).queryByRole("button", { name: "Settings" })).toBeNull();
    expect(within(sidebar).getByRole("button", { name: "Add project" })).toBeInTheDocument();
    expect(within(sidebar).getByRole("button", { name: "Open inbox" })).toBeInTheDocument();

    expect(document.querySelectorAll('[data-shortcut="sidebar.left.toggle"]')).toHaveLength(1);
    expect(document.querySelectorAll('[data-shortcut="settings.toggle"]')).toHaveLength(1);

    act(() => { within(rail).getByRole("button", { name: "Settings" }).click(); });
    expect(await screen.findByTestId("settings-dialog")).toBeInTheDocument();

    act(() => { within(rail).getByRole("button", { name: "Collapse sidebar" }).click(); });
    expect(document.querySelector('[data-slot="sidebar"]')).toBeNull();
    expect(within(rail).getByRole("button", { name: "Show sidebar" })).toBeInTheDocument();
  });

  it("routes app-focused and page-focused chords to the focused split pane, wires Collapse sidebar, and switches to Browser mode on mini promotion", async () => {
    seedStoreTab("maho-a", "https://a.test/");
    seedStoreTab("maho-b", "https://b.test/");
    browserStore.touch("maho-b");
    browserStore.touch("maho-a");
    browserStore.openSplit(browserStore.getState().activeSpaceId, "maho-b");
    browserStore.focusSplitPane("maho-b");

    const invokeSpy = vi.spyOn((window as any).__TAURI_INTERNALS__, "invoke");
    const received: unknown[] = [];
    const onShortcut = (event: Event) => received.push((event as CustomEvent).detail);
    window.addEventListener("ferryx:browser-shortcut", onShortcut);
    try {
      render(<App />);
      await screen.findByTestId("workspace-surface");
      act(() => { railTab("Browser").click(); });
      await waitFor(() => expect(railTab("Browser")).toHaveAttribute("aria-selected", "true"));

      // App-focused reload, hard reload, back, forward, find, print, and zoom hit focused secondary pane maho-b.
      act(() => {
        fireEvent.keyDown(window, { key: "r", code: "KeyR", metaKey: true });
        fireEvent.keyDown(window, { key: "r", code: "KeyR", metaKey: true, shiftKey: true });
        fireEvent.keyDown(window, { key: "[", code: "BracketLeft", metaKey: true });
        fireEvent.keyDown(window, { key: "]", code: "BracketRight", metaKey: true });
        fireEvent.keyDown(window, { key: "f", code: "KeyF", metaKey: true });
        fireEvent.keyDown(window, { key: "p", code: "KeyP", metaKey: true });
        fireEvent.keyDown(window, { key: "=", code: "Equal", metaKey: true });
        fireEvent.keyDown(window, { key: "-", code: "Minus", metaKey: true });
        fireEvent.keyDown(window, { key: "0", code: "Digit0", metaKey: true });
      });

      expect(received).toEqual([
        { browserId: "maho-b", action: "reload" },
        { browserId: "maho-b", action: "reload-hard" },
        { browserId: "maho-b", action: "back" },
        { browserId: "maho-b", action: "forward" },
        { browserId: "maho-b", action: "find" },
      ]);
      const invoked = invokeSpy.mock.calls.map(([cmd, args]) => [cmd, args]);
      expect(invoked).toContainEqual(["cmd_browser_print", { browserId: "maho-b" }]);
      expect(invoked).toContainEqual(["cmd_browser_zoom_step", { browserId: "maho-b", direction: "in" }]);
      expect(invoked).toContainEqual(["cmd_browser_zoom_step", { browserId: "maho-b", direction: "out" }]);
      expect(invoked).toContainEqual(["cmd_browser_zoom_step", { browserId: "maho-b", direction: "reset" }]);

      // Page-focused split chords stay swallowed; page-focused close-tab closes maho-b and keeps maho-a.
      workspace.splitPane.mockClear();
      act(() => {
        guestShortcut.listener?.({ browserId: "maho-b", action: "split-right" });
        guestShortcut.listener?.({ browserId: "maho-b", action: "split-down" });
        guestShortcut.listener?.({ browserId: "maho-b", action: "tab-close" });
      });
      expect(workspace.splitPane).not.toHaveBeenCalled();
      await waitFor(() => expect(browserStore.getState().tabs["maho-b"]).toBeUndefined());
      expect(browserStore.getState().tabs["maho-a"]).toBeDefined();

      // Browser sidebar Collapse sidebar toggles the drawer off.
      const drawer = screen.getByTestId("activity-drawer-browser");
      act(() => { within(drawer).getByRole("button", { name: "Collapse sidebar" }).click(); });
      await waitFor(() => expect(screen.queryByTestId("activity-drawer-browser")).toBeNull());

      // Promoting Mini Pane from Worktrees mode switches back to Browser mode with that tab active.
      act(() => { railTab("Worktrees").click(); });
      await waitFor(() => expect(railTab("Worktrees")).toHaveAttribute("aria-selected", "true"));
      act(() => {
        browserStore.upsertTab({ browserId: "mini:app", url: "https://mini.test/", title: "Mini" });
        browserStore.setMini("mini:app");
      });
      const promoteButton = await screen.findByRole("button", { name: /^Open in / });
      act(() => { promoteButton.click(); });
      await waitFor(() => expect(railTab("Browser")).toHaveAttribute("aria-selected", "true"));
      expect(browserStore.getState().activeBrowserIdBySpace[browserStore.getState().activeSpaceId]).toBe("mini:app");
    } finally {
      window.removeEventListener("ferryx:browser-shortcut", onShortcut);
    }
  });

  it("drops hidden worktree layout chords and native menu handlers while Remote Desktop mode is active and restores them in Worktrees", async () => {
    render(<App />);
    await screen.findByTestId("workspace-surface");
    await waitFor(() => expect(native.splitRightMenuHandler).toBeTypeOf("function"));

    act(() => { railTab("Remote Desktop").click(); });
    expect(screen.getByTestId("global-rd-canvas")).toHaveAttribute("data-active", "true");
    expect(screen.getByTestId("workspace-surface")).toHaveAttribute("hidden");

    workspace.openTab.mockClear();
    workspace.closeTab.mockClear();
    workspace.closePane.mockClear();
    workspace.splitPane.mockClear();
    workspace.activateTab.mockClear();

    await act(async () => {
      native.newTerminalMenuHandler?.();
      native.splitRightMenuHandler?.();
      native.splitDownMenuHandler?.();
      native.selectTabMenuHandler?.(1);
      fireEvent.keyDown(window, { key: "t", code: "KeyT", metaKey: true });
      fireEvent.keyDown(window, { key: "w", code: "KeyW", metaKey: true });
      fireEvent.keyDown(window, { key: "d", code: "KeyD", metaKey: true });
      fireEvent.keyDown(window, { key: "d", code: "KeyD", metaKey: true, shiftKey: true });
      fireEvent.keyDown(window, { key: "1", code: "Digit1", ctrlKey: true });
      fireEvent.keyDown(window, { key: "Tab", code: "Tab", ctrlKey: true });
    });

    expect(workspace.openTab).not.toHaveBeenCalled();
    expect(workspace.closeTab).not.toHaveBeenCalled();
    expect(workspace.closePane).not.toHaveBeenCalled();
    expect(workspace.splitPane).not.toHaveBeenCalled();
    expect(workspace.activateTab).not.toHaveBeenCalled();

    // Returning to Worktrees restores worktree layout shortcuts.
    act(() => { railTab("Worktrees").click(); });
    await act(async () => {
      fireEvent.keyDown(window, { key: "t", code: "KeyT", metaKey: true });
    });
    expect(workspace.openTab).toHaveBeenCalled();
  });
  // Rendering the whole App under jsdom takes several seconds on a cold shared runner, and this
  // case additionally waits on a lazy dynamic import. The deadline only moves past what a loaded
  // machine can exceed; it does not change what the case asserts.
}, 60_000);
