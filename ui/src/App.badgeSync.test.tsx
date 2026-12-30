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

import type { AttentionItem, AttentionSnapshot } from "./lib/attentionTypes";

const EMPTY_SNAPSHOT: AttentionSnapshot = {
  revision: 0,
  items: [],
  stage: [],
  center: [],
  counts: {
    dockBadge: 0,
    trayCount: 0,
    inboxStage: 0,
    inboxCenter: 0,
    supervisorNeedsYou: 0,
    worktreesBadge: 0,
    mailBadge: 0,
  },
  chattyPrompt: null,
  mutedSessions: [],
};

const native = vi.hoisted(() => ({
  registerProject: vi.fn(),
  listWorktrees: vi.fn(),
  loadSession: vi.fn(),
  saveSession: vi.fn(),
  isTauriRuntime: vi.fn(),
  observeAttention: vi.fn(async () => undefined),
  dispatchAttentionAction: vi.fn(async () => undefined),
  getAttentionSnapshot: vi.fn(async () => EMPTY_SNAPSHOT),
  snapshotHandlers: [] as Array<(snapshot: AttentionSnapshot) => void>,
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
  observeAttention: native.observeAttention,
  dispatchAttentionAction: native.dispatchAttentionAction,
  getAttentionSnapshot: native.getAttentionSnapshot,
  onAttentionSnapshotUpdated: async (handler: (snapshot: AttentionSnapshot) => void) => {
    native.snapshotHandlers.push(handler);
    return () => {
      const idx = native.snapshotHandlers.indexOf(handler);
      if (idx >= 0) native.snapshotHandlers.splice(idx, 1);
    };
  },
  onAttentionNavigate: async () => () => undefined,
  markAttentionNavigationReady: async () => undefined,
  onNotificationSettingsChanged: async () => () => undefined,
  getNotificationSettings: async () => ({}),
  setNotificationSettings: async (s: unknown) => s,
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
  listTerminalInventory: async () => [],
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
const { NO_ROLE_PANES, workspaceActivityDouble } = await import("./test/workspaceActivityDouble");
const { App } = await import("./App");
const {
  ACTIVE_PROJECT_STORAGE_KEY,
  ACTIVITY_MODE_STORAGE_KEY,
  PROJECTS_STORAGE_KEY,
  SIDEBAR_OPEN_STORAGE_KEY,
} = await import("./lib/storageKeys");
const { emptyPanelSnapshot } = await import("./lib/supervisorPanel/emptySnapshot");
const { resetSessionStatusStoreForTests } = await import("./lib/sessionStatusStore");
const { resetAttentionStoreForTests } = await import("./lib/attentionStore");
const { resetPairedSessionOwnersForTest } = await import("./lib/pairedSessionOwners");
const { setMailUnreadCount } = await import("./mail/unreadStore");
const { setMailTransport } = await import("./mail/shellTransport");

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
  } as unknown as WorkspaceState;
}

function makeItem(backendSessionId: string, kind: AttentionItem["kind"], title: string): AttentionItem {
  const shelf = kind === "completed" || kind === "bell" ? "center" : "stage";
  return {
    key: { type: "session", hostId: "local", backendSessionId },
    kind,
    shelf,
    status: { type: "active" },
    title,
    body: "local / main",
    episodeId: `ep-${backendSessionId}`,
    workspaceLabel: "local",
    worktreeLabel: "main",
    agentLabel: "Claude",
    target: { type: "session", hostId: "local", backendSessionId, workspaceHint: "local" },
    promptAction: null,
    createdAtMs: 1_000,
    updatedAtMs: 2_000,
    turnDurationMs: null,
    bannerShown: true,
    muted: false,
  };
}

function makeSnapshot(revision: number, items: AttentionItem[]): AttentionSnapshot {
  const stage = items.filter((i) => i.shelf === "stage");
  const center = items.filter((i) => i.shelf === "center");
  return {
    revision,
    items,
    stage,
    center,
    counts: {
      dockBadge: items.length,
      trayCount: items.length,
      inboxStage: stage.length,
      inboxCenter: center.length,
      supervisorNeedsYou: stage.length,
      worktreesBadge: items.length,
      mailBadge: 0,
    },
    chattyPrompt: null,
    mutedSessions: [],
  };
}

function readWorktreesBadgeCount(): number {
  const badge = screen.queryByTestId("activity-mode-worktrees-badge");
  return badge ? Number(badge.textContent ?? "0") : 0;
}

function readInboxBadgeCount(): number {
  const badge = screen.queryByTestId("inbox-badge");
  return badge ? Number(badge.textContent ?? "0") : 0;
}

function readCollapsedSupervisorBadgeCount(): number {
  const badge = screen.queryByTestId("collapsed-attention-badge");
  return badge ? Number(badge.textContent ?? "0") : 0;
}

function readMailBadgeCount(): number {
  const badge = screen.queryByTestId("activity-mode-mail-badge");
  return badge ? Number(badge.textContent ?? "0") : 0;
}

describe("App badge synchronization from Rust AttentionSnapshot", () => {
  let storeState: WorkspaceState;

  const emptyAgents: unknown[] = [];
  const emptyActivity: Record<string, never> = {};
  const subscribeNoop = () => () => undefined;
  const stableWorkspaceActions = {
    markSessionActivitySeen: vi.fn(),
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
    markWorktreeDeleted: vi.fn(),
    killSession: vi.fn(),
    restoreWorkspace: vi.fn(async () => undefined),
    resetAgentState: vi.fn(),
    resetWorktreeAgentState: vi.fn(),
    ensureSessionBackends: vi.fn(async () => undefined),
    dispatchWorkspaceAction: vi.fn(),
    markBackendSessionUnavailable: vi.fn(),
    beginLaneLifecycle: vi.fn(),
    cancelLaneLifecycle: vi.fn(),
    refreshLaneLifecycles: vi.fn(async () => undefined),
    subscribeSessionActivitySeen: subscribeNoop,
  };

  beforeEach(() => {
    localStorage.clear();
    resetAttentionStoreForTests();
    resetSessionStatusStoreForTests();
    setMailUnreadCount(0);
    setMailTransport(null);
    native.panelHandlers.length = 0;
    native.snapshotHandlers.length = 0;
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
    native.getAttentionSnapshot.mockResolvedValue(EMPTY_SNAPSHOT);
    native.acknowledgeAgentOutcome.mockResolvedValue(undefined);
    native.getSupervisorPanel.mockResolvedValue({ ...emptyPanelSnapshot(), setupRequired: false });

    storeState = createBaseWorkspaceState();
    const storeActivity = workspaceActivityDouble(() => storeState);
    vi.spyOn(workspaceStoreModule, "useWorkspaceStore").mockImplementation((() => ({
      state: storeState,
      activity: storeActivity,
      rolePaneMenu: NO_ROLE_PANES,
      recoveredFromHmr: false,
      agents: emptyAgents,
      tabActivity: emptyActivity,
      worktreeActivity: emptyActivity,
      ...stableWorkspaceActions,
    })) as unknown as typeof workspaceStoreModule.useWorkspaceStore);
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
    resetPairedSessionOwnersForTest();
    resetAttentionStoreForTests();
    resetSessionStatusStoreForTests();
    setMailUnreadCount(0);
    setMailTransport(null);
  });

  function pushSnapshot(snapshot: AttentionSnapshot) {
    act(() => {
      for (const handler of native.snapshotHandlers) handler(snapshot);
    });
  }

  it("observes and opens a paired pane by the session id its owner reports", async () => {
    const internals = (window as unknown as { __TAURI_INTERNALS__: { invoke: (cmd: string) => Promise<unknown> } }).__TAURI_INTERNALS__;
    const original = internals.invoke;
    vi.spyOn(internals, "invoke").mockImplementation((cmd: string) =>
      cmd === "cmd_paired_session_owner" ? Promise.resolve("owner-wait") : original(cmd));
    storeState = {
      ...storeState,
      sessions: {
        ...storeState.sessions,
        "sess-wait": { ...storeState.sessions["sess-wait"]!, backendSessionId: "daemon-session:wait" },
      },
    };
    render(<App />);
    await waitFor(() =>
      expect(native.observeAttention).toHaveBeenLastCalledWith(expect.objectContaining({ activeSessionRef: "local:owner-wait" })),
    );
    await waitFor(() => expect(native.snapshotHandlers.length).toBeGreaterThan(0));
    pushSnapshot(makeSnapshot(1, [makeItem("owner-wait", "question", "Paired task")]));

    fireEvent.click(screen.getByTestId("inbox-open-button"));
    const popup = await screen.findByTestId("inbox-popover");
    fireEvent.click(within(popup).getByRole("button", { name: /^Paired task/ }));
    expect(stableWorkspaceActions.dispatchWorkspaceAction).toHaveBeenCalledWith({ type: "FOCUS_EXISTING_SESSION", sessionId: "sess-wait" });
  });

  it("keeps Inbox, Worktrees, and collapsed Supervisor badges synchronized with Rust AttentionSnapshot across waiting, failed, completed, bell, dismiss, and mark-all-read", async () => {
    render(<App />);

    await waitFor(() => {
      expect(screen.getByTestId("inbox-open-button")).toBeInTheDocument();
      expect(native.snapshotHandlers.length).toBeGreaterThan(0);
    });
    expect(readInboxBadgeCount()).toBe(0);
    expect(readWorktreesBadgeCount()).toBe(0);
    expect(readCollapsedSupervisorBadgeCount()).toBe(0);

    const waitItem = makeItem("b-wait", "question", "Wait session");
    const failItem = makeItem("b-fail", "failed", "Fail session");
    const doneItem = makeItem("b-done", "completed", "Done session");
    const bellItem = makeItem("b-bell", "bell", "Bell session");
    const daemonItem = makeItem("daemon-unopened", "approval", "Unopened daemon task");

    pushSnapshot(makeSnapshot(1, [waitItem]));
    expect(readInboxBadgeCount()).toBe(1);
    expect(readWorktreesBadgeCount()).toBe(1);
    expect(readCollapsedSupervisorBadgeCount()).toBe(1);

    pushSnapshot(makeSnapshot(2, [waitItem, failItem, doneItem, bellItem, daemonItem]));
    expect(readInboxBadgeCount()).toBe(5);
    expect(readWorktreesBadgeCount()).toBe(5);
    expect(readCollapsedSupervisorBadgeCount()).toBe(3);

    // Open Inbox and dismiss one item -> routes acknowledge action to Rust and drops badges when snapshot updates
    fireEvent.click(screen.getByTestId("inbox-open-button"));
    const popup = await screen.findByTestId("inbox-popover");
    expect(within(popup).getAllByRole("region", { name: /^Inbox item for/ })).toHaveLength(5);

    fireEvent.click(within(popup).getByRole("button", { name: "Dismiss Unopened daemon task" }));
    await waitFor(() =>
      expect(native.dispatchAttentionAction).toHaveBeenCalledWith({
        type: "acknowledge",
        key: daemonItem.key,
      }),
    );
    pushSnapshot(makeSnapshot(3, [waitItem, failItem, doneItem, bellItem]));
    expect(readInboxBadgeCount()).toBe(4);
    expect(readWorktreesBadgeCount()).toBe(4);
    expect(readCollapsedSupervisorBadgeCount()).toBe(2);

    // Click "Mark all read" -> dispatches acknowledgeAll and drops all badges to 0 when snapshot empties
    fireEvent.click(within(popup).getByRole("button", { name: "Mark all read" }));
    await waitFor(() =>
      expect(native.dispatchAttentionAction).toHaveBeenCalledWith({ type: "acknowledgeAll" }),
    );
    pushSnapshot(makeSnapshot(4, []));
    expect(readInboxBadgeCount()).toBe(0);
    expect(readWorktreesBadgeCount()).toBe(0);
    expect(readCollapsedSupervisorBadgeCount()).toBe(0);
    expect(within(popup).getByTestId("inbox-empty")).toBeInTheDocument();
  });

  it("keeps the full mail unread count on new mail arrival and hides mailBadge when unreadBadgeEnabled is false", async () => {
    let unreadBadgeEnabled = true;
    const mailListeners = new Set<(event: import("./mail/shellTransport").MailBackendEvent) => void>();
    setMailTransport({
      kind: "tauri",
      status: async () => ({ configured: true, opened: true }),
      subscribe: (listener) => {
        mailListeners.add(listener);
        return () => { mailListeners.delete(listener); };
      },
      call: async (method) => {
        if (method === "GetUnreadSummary") {
          return { ok: true, resultJson: JSON.stringify({ total_unread: 12, by_account: [] }) };
        }
        if (method === "GetAppSetting") {
          return {
            ok: true,
            resultJson: JSON.stringify(
              JSON.stringify({
                desktop_notifications: true,
                sound_enabled: true,
                unread_badge_enabled: unreadBadgeEnabled,
                notification_preview: "sender_subject",
              }),
            ),
          };
        }
        return { ok: true, resultJson: "null" };
      },
    });

    render(<App />);
    await waitFor(() => {
      expect(native.snapshotHandlers.length).toBeGreaterThan(0);
      expect(readMailBadgeCount()).toBe(12);
    });

    // New mail arrives in Rust AttentionSnapshot (`mailBadge: 1`): must stay 12, never drop 12 -> 1.
    const baseSnap = makeSnapshot(10, []);
    pushSnapshot({ ...baseSnap, counts: { ...baseSnap.counts, mailBadge: 1 } });
    expect(readMailBadgeCount()).toBe(12);

    // Turning off Mail's unreadBadgeEnabled suppresses the rail badge even when Rust mailBadge > 0.
    unreadBadgeEnabled = false;
    act(() => {
      for (const listener of mailListeners) listener({ kind: "behaviorPrefsChanged" });
    });
    await waitFor(() => expect(readMailBadgeCount()).toBe(0));
    pushSnapshot({ ...baseSnap, revision: 11, counts: { ...baseSnap.counts, mailBadge: 3 } });
    expect(readMailBadgeCount()).toBe(0);

    // Re-enabling unreadBadgeEnabled restores Math.max(attention.counts.mailBadge, mailUnreadCount).
    unreadBadgeEnabled = true;
    act(() => {
      for (const listener of mailListeners) listener({ kind: "behaviorPrefsChanged" });
    });
    await waitFor(() => expect(readMailBadgeCount()).toBe(12));
  });
});
