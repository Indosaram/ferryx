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

if (!(window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__) {
  (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {
    invoke: (cmd: string) => Promise.resolve(cmd === "cmd_browser_download_list" ? [] : undefined),
    transformCallback: () => 1,
  };
}
if (!(window as { __TAURI_EVENT_PLUGIN_INTERNALS__?: unknown }).__TAURI_EVENT_PLUGIN_INTERNALS__) {
  (window as { __TAURI_EVENT_PLUGIN_INTERNALS__?: unknown }).__TAURI_EVENT_PLUGIN_INTERNALS__ = {
    unregisterListener: () => {},
  };
}

const { act, cleanup, fireEvent, render, screen, waitFor, within } = await import("@testing-library/react");
const { afterEach, beforeEach, describe, expect, it, vi } = await import("vitest");
await import("./test/setup");

const native = vi.hoisted(() => ({
  registerProject: vi.fn(),
  listWorktrees: vi.fn(),
  loadSession: vi.fn(),
  saveSession: vi.fn(),
  isTauriRuntime: vi.fn(),
  setBadgeCount: vi.fn().mockResolvedValue({ supported: true, count: 0 }),
  acknowledgeAgentOutcome: vi.fn().mockResolvedValue(undefined),
  getSupervisorPanel: vi.fn(),
  panelHandlers: [] as Array<(event: import("./lib/supervisorPanel/contract").PanelEvent) => void>,
}));

vi.mock("./lib/tauri", async (importOriginal) => ({
  ...await importOriginal<typeof import("./lib/tauri")>(),
  registerProject: native.registerProject,
  listWorktrees: native.listWorktrees,
  loadSession: native.loadSession,
  saveSession: native.saveSession,
  isTauriRuntime: native.isTauriRuntime,
  setBadgeCount: native.setBadgeCount,
  acknowledgeAgentOutcome: native.acknowledgeAgentOutcome,
  getSupervisorPanel: native.getSupervisorPanel,
  onSupervisorPanelEvent: async (handler: (event: import("./lib/supervisorPanel/contract").PanelEvent) => void) => {
    native.panelHandlers.push(handler);
    return () => {
      const idx = native.panelHandlers.indexOf(handler);
      if (idx >= 0) native.panelHandlers.splice(idx, 1);
    };
  },
  getInitialProject: async () => ({ workspaceId: "local", repoRoot: "/local", gitRoot: null }),
  detectAgents: async () => [],
  listTerminalSessions: async () => [],
  ensureTerminalEvents: async () => undefined,
  onWorktreeChanged: async () => () => undefined,
  onTerminalLifecycle: async () => () => undefined,
  onTerminalOutput: async () => () => undefined,
  onNewTerminalTabMenu: async () => () => undefined,
  onNewWindowMenu: async () => () => undefined,
  onCloseTabMenu: async () => () => undefined,
  onSelectWorktreeMenu: async () => () => undefined,
  onSelectTabMenu: async () => () => undefined,
  onNextTabMenu: async () => () => undefined,
  onPrevTabMenu: async () => () => undefined,
  onSplitRightMenu: async () => () => undefined,
  onSplitDownMenu: async () => () => undefined,
  onCommandPaletteMenu: async () => () => undefined,
  onToggleSidebarMenu: async () => () => undefined,
  onOpenSettingsMenu: async () => () => undefined,
  onSelectActivityModeMenu: async () => () => undefined,
  onRemoteSelectionRequested: async () => () => undefined,
  listenDagRunUpdated: async () => () => undefined,
  publishFocusedTerminal: async () => undefined,
  getSupervisorPrs: async () => ({ prs: [], outage: null, refreshedAtMs: 0 }),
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
vi.mock("@tauri-apps/api/event", () => ({ emit: async () => undefined, listen: async () => () => undefined }));
vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({ isFocused: async () => true, onFocusChanged: async () => () => undefined }),
}));
vi.mock("./components/SettingsDialog", () => ({
  SettingsDialog: () => null,
}));
vi.mock("./components/BrowserPane", () => ({
  BrowserPane: () => null,
}));
vi.mock("./components/remoteDesktop/GlobalRemoteDesktopCanvas", () => ({
  GlobalRemoteDesktopCanvas: () => null,
  liveRemoteDesktopSessionCount: () => 0,
}));
vi.mock("./state/workspaceRuntime", () => {
  const runtime = {
    refreshWorktrees: vi.fn(async () => undefined),
    reportRuntimeError: vi.fn(),
    runtimeError: null,
  };
  return {
    useWorkspaceRuntime: () => runtime,
  };
});

const workspaceStoreModule = await import("./state/workspaceStore");
const { workspaceActivityDouble } = await import("./test/workspaceActivityDouble");
const { App } = await import("./App");
const {
  ACTIVE_PROJECT_STORAGE_KEY,
  ACTIVITY_MODE_STORAGE_KEY,
  PROJECTS_STORAGE_KEY,
  SIDEBAR_OPEN_STORAGE_KEY,
} = await import("./lib/storageKeys");
const { emptyPanelSnapshot } = await import("./lib/supervisorPanel/emptySnapshot");
const { applySessionStatusEvent } = await import("./lib/sessionStatusStore");
const { resetDaemonAttentionForTest } = await import("./lib/attentionFeed");
const {
  publishWindowAttentionItems,
  removeWindowAttentionItems,
  resetNotificationLeaderForTests,
} = await import("./lib/notificationLeader");
const { selectUnifiedInboxItems } = await import("./lib/attentionProjection");

type WorkspaceState = import("./state/workspaceStore").WorkspaceState;

function createBaseWorkspaceState(): WorkspaceState {
  return {
    workspaceId: "local",
    activeWorktreePath: "/local",
    layout: {
      tabs: [
        { id: "tab-wait", kind: "terminal", label: "Wait tab", sessionId: "sess-wait" },
        { id: "tab-fail", kind: "terminal", label: "Fail tab", sessionId: "sess-fail" },
        { id: "tab-done", kind: "terminal", label: "Done tab", sessionId: "sess-done" },
        { id: "tab-bell", kind: "terminal", label: "Bell tab", sessionId: "sess-bell" },
      ],
      activeTabId: "tab-wait",
      layoutsByTabId: {
        "tab-wait": { root: { type: "leaf", leafId: "l-wait" }, activeLeafId: "l-wait", expandedLeafId: null, sessionIdsByLeafId: { "l-wait": "sess-wait" } },
        "tab-fail": { root: { type: "leaf", leafId: "l-fail" }, activeLeafId: "l-fail", expandedLeafId: null, sessionIdsByLeafId: { "l-fail": "sess-fail" } },
        "tab-done": { root: { type: "leaf", leafId: "l-done" }, activeLeafId: "l-done", expandedLeafId: null, sessionIdsByLeafId: { "l-done": "sess-done" } },
        "tab-bell": { root: { type: "leaf", leafId: "l-bell" }, activeLeafId: "l-bell", expandedLeafId: null, sessionIdsByLeafId: { "l-bell": "sess-bell" } },
      },
    },
    worktreeLayouts: {},
    sessions: {
      "sess-wait": { id: "sess-wait", backendSessionId: "b-wait", cwd: "/local", worktreePath: "/local", lifecycle: "running", title: "Wait session" },
      "sess-fail": { id: "sess-fail", backendSessionId: "b-fail", cwd: "/local", worktreePath: "/local", lifecycle: "running", title: "Fail session" },
      "sess-done": { id: "sess-done", backendSessionId: "b-done", cwd: "/local", worktreePath: "/local", lifecycle: "running", title: "Done session" },
      "sess-bell": { id: "sess-bell", backendSessionId: "b-bell", cwd: "/local", worktreePath: "/local", lifecycle: "running", title: "Bell session" },
    },
    worktrees: [{ path: "/local", branch: "main", head: "", bare: false, detached: false, locked: null, prunable: null }],
    activityBySessionId: {},
    unreadTabIds: {},
    unreadWorktreePaths: {},
  } as unknown as WorkspaceState;
}

function readWorktreesBadgeCount(): number {
  const badge = screen.queryByTestId("activity-mode-worktrees-badge");
  return badge ? Number(badge.textContent ?? "0") : 0;
}

function readInboxBadgeCount(): number {
  const badge = screen.queryByTestId("inbox-badge");
  return badge ? Number(badge.textContent ?? "0") : 0;
}

function lastDockBadgeCount(): number | undefined {
  const calls = native.setBadgeCount.mock.calls;
  return calls.length > 0 ? calls[calls.length - 1]?.[0] : undefined;
}

describe("App badge synchronization across Dock, Inbox, and Worktrees rail", () => {
  let storeState: WorkspaceState;
  const markSessionActivitySeen = vi.fn((sessionId: string) => {
    const prev = storeState.activityBySessionId?.[sessionId];
    if (!prev) return;
    storeState = {
      ...storeState,
      activityBySessionId: {
        ...storeState.activityBySessionId,
        [sessionId]: { ...prev, seen: true },
      },
    };
  });
  const dispatchWorkspaceAction = vi.fn((action: { type: string; tabId?: string }) => {
    if (action.type === "CLEAR_TAB_UNREAD" && action.tabId) {
      const nextUnread = { ...storeState.unreadTabIds };
      delete nextUnread[action.tabId];
      storeState = { ...storeState, unreadTabIds: nextUnread };
    }
  });

  const emptyAgents: unknown[] = [];
  const emptyActivity: Record<string, never> = {};
  const emptyTargets: unknown[] = [];
  const subscribeNoop = () => () => undefined;
  const stableWorkspaceActions = {
    markTabUnread: vi.fn(),
    markWorktreeUnread: vi.fn(),
    subscribeTerminalBell: subscribeNoop,
    subscribeActivityNotification: subscribeNoop,
    subscribeSessionActivitySeen: subscribeNoop,
    markSessionActivitySeen,
    parkedActivityVersion: 0,
    openTab: vi.fn(async () => "tab-new"),
    createBrowserTab: vi.fn(async () => "tab-browser"),
    openFilePreviewTab: vi.fn(),
    adoptBrowserSession: vi.fn(),
    adoptBackendSession: vi.fn(),
    releaseTabsForMove: vi.fn(),
    duplicateBrowserTab: vi.fn(),
    navigateBrowserTab: vi.fn(),
    reloadBrowserTab: vi.fn(),
    ensureTabForWorktree: vi.fn(async () => "tab-wait"),
    closeTab: vi.fn(async () => undefined),
    closeOtherTabs: vi.fn(async () => undefined),
    closeTabsToRight: vi.fn(async () => undefined),
    closeTabsToLeft: vi.fn(async () => undefined),
    splitPane: vi.fn(async () => undefined),
    openBrowserPane: vi.fn(),
    moveTabToGroup: vi.fn(),
    moveTabToSplit: vi.fn(),
    detachPaneToTab: vi.fn(),
    closePane: vi.fn(async () => undefined),
    activateTab: vi.fn(),
    reorderTab: vi.fn(),
    renameTab: vi.fn(),
    setTabPinned: vi.fn(),
    focusPane: vi.fn(),
    setPaneView: vi.fn(),
    setPaneRatio: vi.fn(),
    setTabGroupRatio: vi.fn(),
    equalizePaneRun: vi.fn(),
    equalizeTabGroupRun: vi.fn(),
    swapPanes: vi.fn(),
    syncWorktrees: vi.fn(),
    restoreWorkspace: vi.fn(async () => undefined),
    resetAgentState: vi.fn(),
    resetWorktreeAgentState: vi.fn(),
    ensureSessionBackends: vi.fn(async () => undefined),
    dispatchWorkspaceAction,
    markBackendSessionUnavailable: vi.fn(),
    beginLaneLifecycle: vi.fn(),
    cancelLaneLifecycle: vi.fn(),
    refreshLaneLifecycles: vi.fn(async () => undefined),
  };

  beforeEach(() => {
    localStorage.clear();
    resetDaemonAttentionForTest();
    resetNotificationLeaderForTests();
    native.panelHandlers.length = 0;
    vi.clearAllMocks();

    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "local", repoRoot: "/local", gitRoot: null }]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "local");
    localStorage.setItem(ACTIVITY_MODE_STORAGE_KEY, "worktrees");
    localStorage.setItem(SIDEBAR_OPEN_STORAGE_KEY, "true");

    native.isTauriRuntime.mockReturnValue(true);
    native.registerProject.mockResolvedValue({ workspaceId: "local", repoRoot: "/local", gitRoot: null });
    native.listWorktrees.mockResolvedValue([{ path: "/local", branch: "main", head: "", bare: false, detached: false, locked: null, prunable: null }]);
    native.loadSession.mockResolvedValue(null);
    native.saveSession.mockResolvedValue(undefined);
    native.setBadgeCount.mockResolvedValue({ supported: true, count: 0 });
    native.acknowledgeAgentOutcome.mockResolvedValue(undefined);
    native.getSupervisorPanel.mockResolvedValue({ ...emptyPanelSnapshot(), setupRequired: false });

    storeState = createBaseWorkspaceState();
    const storeActivity = workspaceActivityDouble(() => storeState);
    vi.spyOn(workspaceStoreModule, "useWorkspaceStore").mockImplementation((() => ({
      state: storeState,
      activity: storeActivity,
      recoveredFromHmr: false,
      agents: emptyAgents,
      tabActivity: emptyActivity,
      worktreeActivity: emptyActivity,
      activityNotificationTargets: emptyTargets,
      ...stableWorkspaceActions,
    })) as unknown as typeof workspaceStoreModule.useWorkspaceStore);
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
    resetDaemonAttentionForTest();
    resetNotificationLeaderForTests();
  });

  it("opens the local tab of a paired pane from the inbox row its owner reported", async () => {
    const internals = (window as unknown as { __TAURI_INTERNALS__: { invoke: (cmd: string) => Promise<unknown> } }).__TAURI_INTERNALS__;
    const original = internals.invoke;
    const invoke = vi.spyOn(internals, "invoke").mockImplementation((cmd: string) =>
      cmd === "cmd_paired_session_owner" ? Promise.resolve("owner-wait") : original(cmd));
    storeState = {
      ...storeState,
      sessions: {
        ...storeState.sessions,
        "sess-wait": { ...storeState.sessions["sess-wait"], backendSessionId: "daemon-session:wait" },
      },
      activityBySessionId: {
        "sess-wait": { state: "done", title: "Paired task", isAgent: true, seen: false, episodeAtMs: 10 },
      },
    };
    render(<App />);
    await waitFor(() => expect(invoke.mock.calls.some(([cmd]) => cmd === "cmd_paired_session_owner")).toBe(true));
    await act(async () => {
      applySessionStatusEvent({
        type: "panel.session",
        session: {
          sessionRef: "local:owner-wait",
          hostId: "local",
          hostLabel: "This computer",
          workspaceId: "owner-ws",
          cwd: "/owner/wt",
          title: "Paired task",
          agent: "codex",
          state: "idle",
          stateSource: "daemon",
          screenChangedAtMs: null,
          stale: false,
          pendingPrompt: null,
          reason: null,
          lastAssistantLine: null,
          episodeId: "ep-owner",
          completedAtMs: 40,
          lastSeenAtMs: null,
          stateSinceMs: 40,
          updatedAtMs: 40,
          leaseExpiresAtMs: null,
          outcome: null,
          attention: {
            axes: { demand: "none", activity: "stopped", completion: "reported", read: "unread", ownership: "owner" },
            group: "unread",
          },
        },
      });
    });
    fireEvent.click(await screen.findByTestId("inbox-open-button"));
    const popup = await screen.findByTestId("inbox-popover");
    const items = within(popup).getAllByRole("region", { name: /^Inbox item for/ });
    expect(items).toHaveLength(1);
    fireEvent.click(within(items[0]!).getByRole("button", { name: /^Paired task/ }));

    expect(dispatchWorkspaceAction).toHaveBeenCalledWith({ type: "FOCUS_EXISTING_SESSION", sessionId: "sess-wait" });
  });

  it("keeps dockBadge === inboxBadge === worktreesBadge === unifiedInboxItems.length across waiting, failed, completed, bell, unopened daemon session, peer union, dismiss, and mark-all-read", async () => {
    const view = render(<App />);

    await waitFor(() => {
      expect(screen.getByTestId("inbox-open-button")).toBeInTheDocument();
      expect(lastDockBadgeCount()).toBe(0);
    });
    expect(readInboxBadgeCount()).toBe(0);
    expect(readWorktreesBadgeCount()).toBe(0);

    // 1. Waiting session
    storeState = {
      ...storeState,
      activityBySessionId: {
        ...storeState.activityBySessionId,
        "sess-wait": { state: "waiting", title: "Wait session", isAgent: true, seen: false, episodeAtMs: 10 },
      },
    };
    view.rerender(<App />);
    await waitFor(() => expect(lastDockBadgeCount()).toBe(1));
    expect(readInboxBadgeCount()).toBe(1);
    expect(readWorktreesBadgeCount()).toBe(1);

    // 2. Failed session
    storeState = {
      ...storeState,
      activityBySessionId: {
        ...storeState.activityBySessionId,
        "sess-fail": { state: "done", title: "Fail session", isAgent: true, failed: true, seen: false, completedAtMs: 20 },
      },
    };
    view.rerender(<App />);
    await waitFor(() => expect(lastDockBadgeCount()).toBe(2));
    expect(readInboxBadgeCount()).toBe(2);
    expect(readWorktreesBadgeCount()).toBe(2);

    // 3. Completed session
    storeState = {
      ...storeState,
      activityBySessionId: {
        ...storeState.activityBySessionId,
        "sess-done": { state: "done", title: "Done session", isAgent: true, seen: false, completedAtMs: 30 },
      },
    };
    view.rerender(<App />);
    await waitFor(() => expect(lastDockBadgeCount()).toBe(3));
    expect(readInboxBadgeCount()).toBe(3);
    expect(readWorktreesBadgeCount()).toBe(3);

    // 4. Bell on a tab
    storeState = {
      ...storeState,
      unreadTabIds: { "tab-bell": true },
    };
    view.rerender(<App />);
    await waitFor(() => expect(lastDockBadgeCount()).toBe(4));
    expect(readInboxBadgeCount()).toBe(4);
    expect(readWorktreesBadgeCount()).toBe(4);

    // 5. Unopened daemon session (in sessionStatusStore, not in workspaceStore)
    act(() => {
      applySessionStatusEvent({
        type: "panel.session",
        session: {
          sessionRef: "local:daemon-unopened",
          hostId: "local",
          hostLabel: "This computer",
          workspaceId: "other-ws",
          cwd: "/other/wt",
          title: "Unopened daemon task",
          agent: "codex",
          state: "blocked",
          stateSource: "daemon",
          screenChangedAtMs: null,
          stale: false,
          pendingPrompt: {
            promptId: "p-daemon", kind: "permission", question: "Run tests?", command: null,
            options: ["Allow", "Deny"], screenRevision: null,
          },
          reason: "Run tests?",
          lastAssistantLine: null,
          episodeId: "ep-daemon",
          completedAtMs: null,
          lastSeenAtMs: null,
          stateSinceMs: 40,
          updatedAtMs: 40,
          leaseExpiresAtMs: Date.now() + 60_000,
          outcome: null,
          attention: {
            axes: { demand: "approval", activity: "stopped", completion: "none", read: "unread", ownership: "owner" },
            group: "needsYou",
          },
        },
      });
    });
    await waitFor(() => expect(lastDockBadgeCount()).toBe(5));
    expect(readInboxBadgeCount()).toBe(5);
    expect(readWorktreesBadgeCount()).toBe(5);

    // 6. Peer window union: overlapping sessionRef counts as 0 extra, distinct session adds +1
    const overlappingFromPeer = selectUnifiedInboxItems({
      snapshot: emptyPanelSnapshot(),
      workspaces: [{
        workspaceId: "local",
        hostId: "local",
        sessions: [{ sessionId: "sess-wait", backendSessionId: "b-wait", title: "Wait session" }],
        activityBySessionId: { "sess-wait": { state: "waiting", title: "Wait session", isAgent: true } },
      }],
    });
    act(() => {
      publishWindowAttentionItems(overlappingFromPeer, { windowId: "ws-2" });
    });
    expect(readInboxBadgeCount()).toBe(5);
    expect(readWorktreesBadgeCount()).toBe(5);
    expect(lastDockBadgeCount()).toBe(5);

    const distinctFromPeer = selectUnifiedInboxItems({
      snapshot: emptyPanelSnapshot(),
      workspaces: [{
        workspaceId: "ws-peer-only",
        hostId: "local",
        sessions: [{ sessionId: "sess-peer", backendSessionId: "b-peer", title: "Peer-only session" }],
        activityBySessionId: { "sess-peer": { state: "waiting", title: "Peer-only session", isAgent: true } },
      }],
    });
    act(() => {
      publishWindowAttentionItems([...overlappingFromPeer, ...distinctFromPeer], { windowId: "ws-2" });
    });
    await waitFor(() => expect(lastDockBadgeCount()).toBe(6));
    expect(readInboxBadgeCount()).toBe(6);
    expect(readWorktreesBadgeCount()).toBe(6);

    // Closing peer window drops count back to 5
    act(() => {
      removeWindowAttentionItems("ws-2");
    });
    await waitFor(() => expect(lastDockBadgeCount()).toBe(5));
    expect(readInboxBadgeCount()).toBe(5);
    expect(readWorktreesBadgeCount()).toBe(5);

    // 7. Open Inbox and dismiss one item -> all three badges drop atomically from 5 -> 4
    fireEvent.click(screen.getByTestId("inbox-open-button"));
    const popup = await screen.findByTestId("inbox-popover");
    expect(within(popup).getAllByRole("region", { name: /^Inbox item for/ })).toHaveLength(5);

    fireEvent.click(within(popup).getByRole("button", { name: "Dismiss Unopened daemon task" }));
    await waitFor(() => expect(lastDockBadgeCount()).toBe(4));
    expect(readInboxBadgeCount()).toBe(4);
    expect(readWorktreesBadgeCount()).toBe(4);
    expect(native.acknowledgeAgentOutcome).toHaveBeenCalledWith("daemon-unopened", "ep-daemon");

    // 8. Click "Mark all read" -> all three badges drop atomically to 0
    fireEvent.click(within(popup).getByRole("button", { name: "Mark all read" }));
    await waitFor(() => expect(lastDockBadgeCount()).toBe(0));
    expect(readInboxBadgeCount()).toBe(0);
    expect(readWorktreesBadgeCount()).toBe(0);
    expect(within(popup).getByTestId("inbox-empty")).toBeInTheDocument();
  });
});
