import { JSDOM } from "jsdom";
import type { LaneLifecycleModel, LaneLifecycleTransport } from "./lib/sidebarPersistence";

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

const originalNavigatorPlatform = Object.getOwnPropertyDescriptor(globalThis.navigator, "platform");
const originalNavigatorUserAgent = Object.getOwnPropertyDescriptor(globalThis.navigator, "userAgent");
Object.defineProperty(globalThis.navigator, "platform", { configurable: true, value: "MacIntel" });
Object.defineProperty(globalThis.navigator, "userAgent", {
  configurable: true,
  value: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko)",
});

const { act, cleanup, fireEvent, render, screen, within } = await import("@testing-library/react");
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

type PanelEvent = import("./lib/supervisorPanel/contract").PanelEvent;
type PanelSnapshot = import("./lib/supervisorPanel/contract").PanelSnapshot;
type FleetSession = import("./lib/supervisorPanel/contract").FleetSession;
type Escalation = import("./lib/supervisorPanel/contract").Escalation;
type LayoutState = import("./lib/types").LayoutState;
type NativeTerminalAgentStatePayload = import("./lib/types").NativeTerminalAgentStatePayload;
type NativeTerminalBellPayload = import("./lib/types").NativeTerminalBellPayload;
type NativeTerminalTitlePayload = import("./lib/types").NativeTerminalTitlePayload;
type PersistedWorkspaceSession = import("./lib/types").PersistedWorkspaceSession;
type TerminalLifecyclePayload = import("./lib/types").TerminalLifecyclePayload;
type Worktree = import("./lib/types").Worktree;

const native = vi.hoisted(() => ({
  windowFocused: false,
  registerProject: vi.fn(),
  listWorktrees: vi.fn(),
  loadSession: vi.fn(),
  saveSession: vi.fn(),
  listTerminalSessions: vi.fn(),
  isTauriRuntime: vi.fn(),
  setBadgeCount: vi.fn(),
  dispatchNotification: vi.fn(),
  withdrawNotification: vi.fn(),
  acknowledgeAgentOutcome: vi.fn(),
  acknowledgeSession: vi.fn(),
  playNotificationSound: vi.fn(),
  getSupervisorPanel: vi.fn(),
  panelHandlers: [] as Array<(event: PanelEvent) => void>,
  agentStateHandlers: [] as Array<(payload: NativeTerminalAgentStatePayload) => void>,
  bellHandlers: [] as Array<(payload: NativeTerminalBellPayload) => void>,
  titleHandlers: [] as Array<(payload: NativeTerminalTitlePayload) => void>,
  focusHandlers: [] as Array<(sessionId: string) => void>,
  lifecycleHandlers: [] as Array<(payload: TerminalLifecyclePayload) => void>,
  windowFocusHandlers: [] as Array<(event: { payload: boolean }) => void>,
}));

vi.mock("./lib/tauri", async (importOriginal) => ({
  ...await importOriginal<typeof import("./lib/tauri")>(),
  registerProject: native.registerProject,
  syncDesktopLocalProjects: vi.fn(async () => undefined),
  syncDesktopSidebar: vi.fn(async () => 1),
  unregisterProject: vi.fn(async () => undefined),
  listWorktrees: native.listWorktrees,
  listExternalWorktrees: vi.fn(async () => []),
  loadSession: native.loadSession,
  saveSession: native.saveSession,
  listTerminalSessions: native.listTerminalSessions,
  getHostBootTimeMs: vi.fn(async () => null),
  isTauriRuntime: native.isTauriRuntime,
  setBadgeCount: native.setBadgeCount,
  dispatchNotification: native.dispatchNotification,
  withdrawNotification: native.withdrawNotification,
  acknowledgeAgentOutcome: native.acknowledgeAgentOutcome,
  acknowledgeSession: native.acknowledgeSession,
  playNotificationSound: native.playNotificationSound,
  getNotificationPermissionStatus: vi.fn(async () => ({ authorization: "authorized" as const })),
  requestNotificationPermission: vi.fn(async () => ({ granted: true })),
  getSupervisorPanel: native.getSupervisorPanel,
  onSupervisorPanelEvent: async (handler: (event: PanelEvent) => void) => {
    native.panelHandlers.push(handler);
    return () => {
      const idx = native.panelHandlers.indexOf(handler);
      if (idx >= 0) native.panelHandlers.splice(idx, 1);
    };
  },
  getInitialProject: async () => ({ workspaceId: "ws-main", repoRoot: "/repo/main", gitRoot: "/repo/main" }),
  detectAgents: async () => [],
  ensureTerminalEvents: async () => undefined,
  closeTerminal: vi.fn(async () => undefined),
  describeTerminal: vi.fn(async () => null),
  discoverAgentProviderSession: vi.fn(async () => null),
  onWorktreeChanged: async () => () => undefined,
  onTerminalLifecycle: async (handler: (payload: TerminalLifecyclePayload) => void) => {
    native.lifecycleHandlers.push(handler);
    return () => {
      const idx = native.lifecycleHandlers.indexOf(handler);
      if (idx >= 0) native.lifecycleHandlers.splice(idx, 1);
    };
  },
  onTerminalOutput: async () => () => undefined,
  onNativeTerminalTitle: async (handler: (payload: NativeTerminalTitlePayload) => void) => {
    native.titleHandlers.push(handler);
    return () => {
      const idx = native.titleHandlers.indexOf(handler);
      if (idx >= 0) native.titleHandlers.splice(idx, 1);
    };
  },
  onNativeTerminalBell: async (handler: (payload: NativeTerminalBellPayload) => void) => {
    native.bellHandlers.push(handler);
    return () => {
      const idx = native.bellHandlers.indexOf(handler);
      if (idx >= 0) native.bellHandlers.splice(idx, 1);
    };
  },
  onNativeTerminalAgentState: async (handler: (payload: NativeTerminalAgentStatePayload) => void) => {
    native.agentStateHandlers.push(handler);
    return () => {
      const idx = native.agentStateHandlers.indexOf(handler);
      if (idx >= 0) native.agentStateHandlers.splice(idx, 1);
    };
  },
  onNativeTerminalFocus: async (handler: (sessionId: string) => void) => {
    native.focusHandlers.push(handler);
    return () => {
      const idx = native.focusHandlers.indexOf(handler);
      if (idx >= 0) native.focusHandlers.splice(idx, 1);
    };
  },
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
  onNotificationActivated: async () => () => undefined,
  takeNotificationActivations: async () => [],
  onWindowSessionsOrphaned: async () => () => undefined,
  onSessionCorrupted: async () => () => undefined,
  onWindowSessionsAdopt: async () => () => undefined,
  takePendingWindowAdoptions: async () => [],
  listAppWindows: async () => [],
  listenDagRunUpdated: async () => () => undefined,
  listenDagWatchStatus: async () => () => undefined,
  watchDagProject: async (projectPath: string) => ({ projectPath, runs: [] }),
  watchDagPairedProject: async (workspaceId: string, remotePath: string) => ({
    projectPath: `paired:${workspaceId}:${remotePath}`,
    runs: [],
  }),
  watchDagSshProject: async (workspaceId: string, remotePath: string) => ({
    projectPath: `ssh:${workspaceId}:${remotePath}`,
    runs: [],
  }),
  unwatchDagProject: async () => undefined,
  discoverDagWatchRoots: async () => [],
  publishFocusedTerminal: async () => undefined,
  reportDesktopWindowFocus: async () => undefined,
  bootTrace: async () => undefined,
  setNativeTerminalDomOverlayInput: async () => undefined,
  getSupervisorPrs: async () => ({ prs: [], outage: null, refreshedAtMs: 0 }),
  getCliLauncherStatus: async () => ({
    launcherPath: "~/.local/bin/ferryx",
    isInstalled: false,
    isSymlink: false,
    currentTarget: null,
    activeExecutable: null,
    isSupported: false,
  }),
  getAccountEnrollmentStatus: async () => ({ enrolled: false, accountOrigin: null, enrolledAt: null }),
  listRemoteDevices: async () => [],
  getSystemPermissionsStatus: async () => ({
    platform: "macos",
    allGranted: true,
    fullDiskAccess: { status: "granted" as const, granted: true, canRequest: false, canOpenSettings: true, description: "" },
    accessibility: { status: "granted" as const, granted: true, canRequest: false, canOpenSettings: true, description: "" },
    notifications: { status: "granted" as const, granted: true, canRequest: false, canOpenSettings: true, description: "" },
  }),
  getGitHubStarStatus: async () => ({ starred: true, reason: null }),
}));

vi.mock("@tauri-apps/api/event", () => ({
  emit: async () => undefined,
  listen: async () => () => undefined,
}));

vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({
    isFocused: async () => native.windowFocused,
    onFocusChanged: async (cb: (event: { payload: boolean }) => void) => {
      native.windowFocusHandlers.push(cb);
      return () => {
        const idx = native.windowFocusHandlers.indexOf(cb);
        if (idx >= 0) native.windowFocusHandlers.splice(idx, 1);
      };
    },
  }),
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
vi.mock("./components/SettingsDialog", () => ({ SettingsDialog: () => null }));
vi.mock("./components/BrowserPane", () => ({ BrowserPane: () => null }));
vi.mock("./components/remoteDesktop/GlobalRemoteDesktopCanvas", () => ({
  GlobalRemoteDesktopCanvas: () => null,
  liveRemoteDesktopSessionCount: () => 0,
}));

vi.mock("./components/TerminalSplitView", () => ({
  TerminalSplitView: ({
    layout,
    onActivateTab,
    onFocusPane,
    onClosePane,
    onCloseTab,
  }: {
    layout: LayoutState;
    onActivateTab: (tabId: string) => void;
    onFocusPane: (tabId: string, leafId: string) => void;
    onClosePane: (tabId: string, leafId: string) => void;
    onCloseTab: (tabId: string) => void;
  }) => (
    <div data-testid="terminal-split-view" data-active-tab={layout.activeTabId ?? ""}>
      {layout.tabs.map((tab) => {
        const tabLayout = layout.layoutsByTabId?.[tab.id];
        const leafEntries = Object.entries(tabLayout?.sessionIdsByLeafId ?? {});
        return (
          <div key={tab.id} data-testid={`split-tab-${tab.id}`}>
            <button type="button" onClick={() => onActivateTab(tab.id)}>
              Activate tab {tab.id}
            </button>
            <button type="button" onClick={() => onCloseTab(tab.id)}>
              Close tab {tab.id}
            </button>
            {leafEntries.map(([leafId, sessionId]) => (
              <div key={leafId} data-testid={`split-leaf-${tab.id}-${leafId}`} data-session-id={sessionId}>
                <button type="button" onClick={() => onFocusPane(tab.id, leafId)}>
                  Focus pane {tab.id}:{leafId}
                </button>
                <button type="button" onClick={() => onClosePane(tab.id, leafId)}>
                  Close pane {tab.id}:{leafId}
                </button>
              </div>
            ))}
          </div>
        );
      })}
    </div>
  ),
}));

const { App } = await import("./App");
const {
  ACTIVE_PROJECT_STORAGE_KEY,
  ACTIVITY_MODE_STORAGE_KEY,
  PROJECTS_STORAGE_KEY,
  SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY,
  SIDEBAR_OPEN_STORAGE_KEY,
} = await import("./lib/storageKeys");
const { setLaneLifecycleTransport } = await import("./lib/sidebarPersistence");
const { saveNotificationSettings } = await import("./lib/notificationSettings");
const { emptyPanelSnapshot } = await import("./lib/supervisorPanel/emptySnapshot");
const { resetDaemonAttentionForTest } = await import("./lib/attentionFeed");
const { refreshSessionStatusStore } = await import("./lib/sessionStatusStore");
const { stopNativeWindowFocusTracking } = await import("./lib/nativeWindowFocus");
const {
  WINDOW_ATTENTION_STALE_MS,
  publishWindowAttentionItems,
  removeWindowAttentionItems,
  resetNotificationLeaderForTests,
} = await import("./lib/notificationLeader");
const { selectUnifiedInboxItems } = await import("./lib/attentionProjection");
const { getWorkspaceRestoreStatus, resetWorkspaceRestore } = await import("./state/workspaceRestore");
const { clearHmrWorkspaceState } = await import("./state/hmrWorkspaceState");
const { clearWorkspaceSnapshot } = await import("./state/workspaceSnapshotCache");
const { resetAgentOutcomeAcksForTest } = await import("./lib/agentOutcomeAck");

const emptyLaneLifecycleModel: LaneLifecycleModel = { sections: [], revision: 0 };
const laneLifecycleEndpoint: LaneLifecycleTransport = {
  read: async () => emptyLaneLifecycleModel,
  reconcileIdentities: async () => emptyLaneLifecycleModel,
  write: async (request) => ({
    worktreeKey: request.worktreeKey,
    workspaceId: request.workspaceId,
    worktreePath: request.path,
    state: "active",
    effectiveState: "active",
    pinnedTabs: [],
    snoozedUntil: null,
    position: 0,
    revision: 1,
    updatedAt: "2026-12-03T00:00:00Z",
  }),
  writePinTabs: async (request) => ({
    worktreeKey: request.worktreeKey,
    workspaceId: request.workspaceId,
    worktreePath: request.path,
    state: "active",
    effectiveState: "active",
    pinnedTabs: [],
    snoozedUntil: null,
    position: 0,
    revision: 1,
    updatedAt: "2026-12-03T00:00:00Z",
  }),
  importOrder: async () => true,
  reorder: async () => undefined,
};

const DAEMON_EPOCH = "epoch-1";

function buildSessionData(options?: {
  includeFeatureTab?: boolean;
  includeSplitTab?: boolean;
  includeBellTab?: boolean;
  includeMultiAgentTabs?: boolean;
}): {
  worktrees: Worktree[];
  persisted: PersistedWorkspaceSession;
  liveSessions: Array<{ sessionId: string; daemonEpoch: string; incarnation: string; worktreePath: string; running: boolean }>;
} {
  const worktrees: Worktree[] = [
    { path: "/repo/main", branch: "refs/heads/main", head: "head-main", bare: false, detached: false, locked: null, prunable: null },
    { path: "/repo/feature", branch: "refs/heads/feature", head: "head-feature", bare: false, detached: false, locked: null, prunable: null },
  ];
  const tabs: PersistedWorkspaceSession["workspaces"][string]["layout"]["tabs"] = [
    { id: "tab-1", kind: "terminal", label: "main", sessionId: "sess-1" },
  ];
  const layoutsByTabId: NonNullable<PersistedWorkspaceSession["workspaces"][string]["layout"]["layoutsByTabId"]> = {
    "tab-1": {
      root: { type: "leaf", leafId: "leaf-1" },
      activeLeafId: "leaf-1",
      expandedLeafId: null,
      sessionIdsByLeafId: { "leaf-1": "sess-1" },
    },
  };
  const terminalSessions: PersistedWorkspaceSession["workspaces"][string]["terminalSessions"] = {
    "sess-1": {
      localSessionId: "sess-1",
      backendSessionId: "backend-1",
      worktreePath: "/repo/main",
      cwd: "/repo/main",
      createdAt: 1000,
      daemonEpoch: DAEMON_EPOCH,
      incarnation: "inc-1",
      agentType: "codex",
    },
  };
  const liveSessions = [
    { sessionId: "backend-1", daemonEpoch: DAEMON_EPOCH, incarnation: "inc-1", worktreePath: "/repo/main", running: true },
  ];

  if (options?.includeFeatureTab) {
    tabs.push({ id: "tab-fail", kind: "terminal", label: "feature", sessionId: "sess-fail" });
    layoutsByTabId["tab-fail"] = {
      root: { type: "leaf", leafId: "leaf-fail" },
      activeLeafId: "leaf-fail",
      expandedLeafId: null,
      sessionIdsByLeafId: { "leaf-fail": "sess-fail" },
    };
    terminalSessions["sess-fail"] = {
      localSessionId: "sess-fail",
      backendSessionId: "backend-fail",
      worktreePath: "/repo/feature",
      cwd: "/repo/feature",
      createdAt: 1001,
      daemonEpoch: DAEMON_EPOCH,
      incarnation: "inc-fail",
      agentType: "codex",
    };
    liveSessions.push({
      sessionId: "backend-fail",
      daemonEpoch: DAEMON_EPOCH,
      incarnation: "inc-fail",
      worktreePath: "/repo/feature",
      running: true,
    });
  }

  if (options?.includeSplitTab) {
    tabs[0] = { id: "tab-split", kind: "terminal", label: "split-main", sessionId: "sess-a" };
    delete layoutsByTabId["tab-1"];
    delete terminalSessions["sess-1"];
    liveSessions.length = 0;

    layoutsByTabId["tab-split"] = {
      root: {
        type: "split",
        direction: "horizontal",
        ratio: 0.5,
        first: { type: "leaf", leafId: "leaf-a" },
        second: { type: "leaf", leafId: "leaf-b" },
      },
      activeLeafId: "leaf-a",
      expandedLeafId: null,
      sessionIdsByLeafId: {
        "leaf-a": "sess-a",
        "leaf-b": "sess-b",
      },
    };
    terminalSessions["sess-a"] = {
      localSessionId: "sess-a",
      backendSessionId: "backend-a",
      worktreePath: "/repo/main",
      cwd: "/repo/main",
      createdAt: 1000,
      daemonEpoch: DAEMON_EPOCH,
      incarnation: "inc-a",
      agentType: "codex",
    };
    terminalSessions["sess-b"] = {
      localSessionId: "sess-b",
      backendSessionId: "backend-b",
      worktreePath: "/repo/main",
      cwd: "/repo/main",
      createdAt: 1001,
      daemonEpoch: DAEMON_EPOCH,
      incarnation: "inc-b",
      agentType: "claude",
    };
    liveSessions.push(
      { sessionId: "backend-a", daemonEpoch: DAEMON_EPOCH, incarnation: "inc-a", worktreePath: "/repo/main", running: true },
      { sessionId: "backend-b", daemonEpoch: DAEMON_EPOCH, incarnation: "inc-b", worktreePath: "/repo/main", running: true },
    );
  }

  if (options?.includeBellTab) {
    tabs.push({ id: "tab-bell", kind: "terminal", label: "Bell shell", sessionId: "sess-bell" });
    layoutsByTabId["tab-bell"] = {
      root: { type: "leaf", leafId: "leaf-bell" },
      activeLeafId: "leaf-bell",
      expandedLeafId: null,
      sessionIdsByLeafId: { "leaf-bell": "sess-bell" },
    };
    terminalSessions["sess-bell"] = {
      localSessionId: "sess-bell",
      backendSessionId: "backend-bell",
      worktreePath: "/repo/main",
      cwd: "/repo/main",
      createdAt: 1002,
      daemonEpoch: DAEMON_EPOCH,
      incarnation: "inc-bell",
    };
    liveSessions.push({
      sessionId: "backend-bell",
      daemonEpoch: DAEMON_EPOCH,
      incarnation: "inc-bell",
      worktreePath: "/repo/main",
      running: true,
    });
  }

  if (options?.includeMultiAgentTabs) {
    for (const [suffix, agent] of [
      ["wait", "codex"],
      ["fail", "codex"],
      ["done", "claude"],
    ] as const) {
      tabs.push({ id: `tab-${suffix}`, kind: "terminal", label: `Tab ${suffix}`, sessionId: `sess-${suffix}` });
      layoutsByTabId[`tab-${suffix}`] = {
        root: { type: "leaf", leafId: `leaf-${suffix}` },
        activeLeafId: `leaf-${suffix}`,
        expandedLeafId: null,
        sessionIdsByLeafId: { [`leaf-${suffix}`]: `sess-${suffix}` },
      };
      terminalSessions[`sess-${suffix}`] = {
        localSessionId: `sess-${suffix}`,
        backendSessionId: `backend-${suffix}`,
        worktreePath: "/repo/main",
        cwd: "/repo/main",
        createdAt: 1010,
        daemonEpoch: DAEMON_EPOCH,
        incarnation: `inc-${suffix}`,
        agentType: agent,
      };
      liveSessions.push({
        sessionId: `backend-${suffix}`,
        daemonEpoch: DAEMON_EPOCH,
        incarnation: `inc-${suffix}`,
        worktreePath: "/repo/main",
        running: true,
      });
    }
  }

  const persisted: PersistedWorkspaceSession = {
    version: 3,
    timestamp: Date.now(),
    activeWorkspaceId: "ws-main",
    workspaces: {
      "ws-main": {
        workspaceId: "ws-main",
        repoRoot: "/repo/main",
        gitRoot: "/repo/main",
        worktrees: worktrees.map((wt) => ({
          path: wt.path,
          branch: wt.branch ?? "",
          head: wt.head,
          isMain: wt.path === "/repo/main",
          isLocked: false,
        })),
        activeWorktreePath: "/repo/main",
        layout: {
          splitMode: "single",
          primaryTabId: tabs[0]?.id ?? null,
          secondaryTabId: null,
          activeTabId: tabs[0]?.id ?? null,
          tabs,
          layoutsByTabId,
        },
        terminalSessions,
      },
    },
  };

  return { worktrees, persisted, liveSessions };
}

function makeFleetSession(overrides: Partial<FleetSession> & { sessionRef: string }): FleetSession {
  const now = Date.now();
  return {
    hostId: "local",
    hostLabel: "This computer",
    workspaceId: "ws-main",
    title: "Agent task",
    cwd: "/repo/main",
    agent: "codex",
    state: "working",
    stateSource: "provider",
    stateSinceMs: now,
    screenChangedAtMs: now,
    pendingPrompt: null,
    lastAssistantLine: null,
    updatedAtMs: now,
    stale: false,
    ...overrides,
  };
}

function makeEscalation(overrides: Partial<Escalation> & { sessionRef: string; promptId: string }): Escalation {
  const { promptId, ...rest } = overrides;
  return {
    prompt: {
      promptId,
      kind: "approval",
      question: "Run database migration?",
      command: "sqlx migrate run",
      options: ["Allow", "Deny"],
      screenRevision: "rev-1",
    },
    recommendedIndex: 0,
    reason: "Uses local development database only.",
    createdAtMs: Date.now(),
    ...rest,
  };
}

async function flushMicrotasks(steps = 12): Promise<void> {
  for (let i = 0; i < steps; i++) {
    await act(async () => {
      await Promise.resolve();
    });
  }
}

async function flushUntil(assertion: () => void, steps = 30): Promise<void> {
  let lastError: unknown;
  for (let i = 0; i < steps; i++) {
    await act(async () => {
      await Promise.resolve();
      if (i > 0) await vi.advanceTimersByTimeAsync(10);
    });
    try {
      assertion();
      return;
    } catch (error) {
      lastError = error;
    }
  }
  throw lastError;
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

function readWorktreeSlot(path: string): { text: string | null; slotState: string | null; outcome: string | null } {
  const btn = document.querySelector<HTMLElement>(`[data-shortcut-worktree-path="${path}"]`);
  if (!btn) throw new Error(`Worktree row button not found for path: ${path}`);
  const dot = within(btn).queryByTestId("worktree-status-dot");
  if (!dot) return { text: null, slotState: null, outcome: null };
  return {
    text: dot.textContent,
    slotState: dot.getAttribute("data-slot-state"),
    outcome: dot.getAttribute("data-outcome"),
  };
}

async function openInboxPopover(): Promise<HTMLElement> {
  const existing = screen.queryByTestId("inbox-popover");
  if (existing) return existing;
  fireEvent.click(screen.getByTestId("inbox-open-button"));
  await flushUntil(() => expect(screen.getByTestId("inbox-popover")).toBeInTheDocument());
  return screen.getByTestId("inbox-popover");
}

async function assertAllBadgesAndInbox(expected: number, options?: { checkPopover?: boolean }): Promise<void> {
  expect(lastDockBadgeCount()).toBe(expected);
  expect(readInboxBadgeCount()).toBe(expected);
  expect(readWorktreesBadgeCount()).toBe(expected);

  if (options?.checkPopover === false) return;

  const existingPopover = screen.queryByTestId("inbox-popover");
  const openedHere = !existingPopover;
  const popup = await openInboxPopover();
  const cards = within(popup).queryAllByRole("region", { name: /^Inbox item for/ });
  expect(cards).toHaveLength(expected);
  if (expected === 0) {
    expect(within(popup).getByTestId("inbox-empty")).toBeInTheDocument();
  }
  if (openedHere) {
    fireEvent.click(within(popup).getByRole("button", { name: "Close inbox" }));
    await flushMicrotasks(2);
  }
}

async function setWindowFocused(focused: boolean): Promise<void> {
  native.windowFocused = focused;
  vi.spyOn(document, "hasFocus").mockReturnValue(focused);
  await act(async () => {
    for (const handler of [...native.windowFocusHandlers]) {
      handler({ payload: focused });
    }
    window.dispatchEvent(new Event(focused ? "focus" : "blur"));
    await Promise.resolve();
  });
  await flushMicrotasks(4);
}

function emitPanel(event: PanelEvent): void {
  for (const handler of [...native.panelHandlers]) {
    handler(event);
  }
}

function emitAgentState(payload: NativeTerminalAgentStatePayload): void {
  for (const handler of [...native.agentStateHandlers]) {
    handler(payload);
  }
}

function emitBell(payload: NativeTerminalBellPayload): void {
  for (const handler of [...native.bellHandlers]) {
    handler(payload);
  }
}

describe("App unified attention E2E", () => {
  let currentPanelSnapshot: PanelSnapshot;
  let worktreesByWorkspace: Record<string, Worktree[]>;
  let currentPersistedSession: PersistedWorkspaceSession;
  let currentLiveSessions: Array<{ sessionId: string; daemonEpoch: string; incarnation: string; worktreePath: string; running: boolean }>;

  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-03T12:00:00Z"));
    resetAgentOutcomeAcksForTest();

    localStorage.clear();
    localStorage.setItem("ferryx.sidebar.showWorktrees", "true");
    resetDaemonAttentionForTest();
    resetNotificationLeaderForTests();
    stopNativeWindowFocusTracking();
    resetWorkspaceRestore();
    clearHmrWorkspaceState();
    clearWorkspaceSnapshot();
    setLaneLifecycleTransport(laneLifecycleEndpoint);

    native.panelHandlers.length = 0;
    native.agentStateHandlers.length = 0;
    native.bellHandlers.length = 0;
    native.titleHandlers.length = 0;
    native.focusHandlers.length = 0;
    native.lifecycleHandlers.length = 0;
    native.windowFocusHandlers.length = 0;
    native.windowFocused = false;
    vi.clearAllMocks();

    vi.spyOn(document, "visibilityState", "get").mockReturnValue("visible");
    vi.spyOn(document, "hasFocus").mockImplementation(() => native.windowFocused);

    saveNotificationSettings({ enabled: true, terminalBell: true, agentTaskComplete: true });
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "ws-main", repoRoot: "/repo/main", gitRoot: "/repo/main" }]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "ws-main");
    localStorage.setItem(ACTIVITY_MODE_STORAGE_KEY, "worktrees");
    localStorage.setItem(SIDEBAR_OPEN_STORAGE_KEY, "true");
    localStorage.setItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, JSON.stringify([]));

    const seeded = buildSessionData({ includeFeatureTab: true });
    currentPersistedSession = seeded.persisted;
    currentLiveSessions = seeded.liveSessions;
    worktreesByWorkspace = { "ws-main": seeded.worktrees };
    currentPanelSnapshot = { ...emptyPanelSnapshot(), setupRequired: false };

    native.isTauriRuntime.mockReturnValue(true);
    native.registerProject.mockImplementation(async (request: { workspaceId: string; repoPath: string }) => ({
      workspaceId: request.workspaceId,
      repoRoot: request.repoPath,
      gitRoot: request.repoPath,
    }));
    native.listWorktrees.mockImplementation(async (workspaceId: string) => worktreesByWorkspace[workspaceId] ?? []);
    native.loadSession.mockImplementation(async () => currentPersistedSession);
    native.saveSession.mockResolvedValue(undefined);
    native.listTerminalSessions.mockImplementation(async () => currentLiveSessions);
    native.setBadgeCount.mockImplementation(async (count: number) => ({ supported: true, count }));
    native.dispatchNotification.mockResolvedValue({ submitted: true });
    native.withdrawNotification.mockResolvedValue(undefined);
    native.acknowledgeAgentOutcome.mockResolvedValue(undefined);
    native.acknowledgeSession.mockResolvedValue(undefined);
    native.playNotificationSound.mockResolvedValue({ played: true });
    native.getSupervisorPanel.mockImplementation(async () => currentPanelSnapshot);
  });

  afterEach(() => {
    cleanup();
    setLaneLifecycleTransport(null);
    stopNativeWindowFocusTracking();
    resetDaemonAttentionForTest();
    resetNotificationLeaderForTests();
    resetWorkspaceRestore();
    clearHmrWorkspaceState();
    clearWorkspaceSnapshot();
    vi.clearAllTimers();
    vi.restoreAllMocks();
    vi.useRealTimers();
  });

  async function mountApp(): Promise<void> {
    render(<App />);
    await flushUntil(() => {
      expect(screen.getByTestId("inbox-open-button")).toBeInTheDocument();
      expect(getWorkspaceRestoreStatus("ws-main")).toBe("restored");
      expect(native.panelHandlers.length).toBeGreaterThan(0);
      expect(native.windowFocusHandlers.length).toBeGreaterThan(0);
      expect(lastDockBadgeCount()).toBe(0);
    });
  }

  it("drives all 6 core lifecycle transitions with badge parity, 2s grace, episode-bound ack, and pane-close clearing", async () => {
    await mountApp();
    await assertAllBadgesAndInbox(0);

    // 1. Working with verified leaseExpiresAtMs -> Sidebar shows "running", all badges 0.
    const workingSession = makeFleetSession({
      sessionRef: "local:backend-1",
      workspaceId: "ws-main",
      cwd: "/repo/main",
      title: "Core lifecycle task",
      state: "working",
      episodeId: "ep-1",
      leaseExpiresAtMs: Date.now() + 5_000,
      attention: {
        axes: { demand: "none", activity: "working", completion: "none", read: "read", ownership: "owner" },
        group: "working",
      },
    });
    act(() => {
      emitPanel({ type: "panel.session", session: workingSession });
    });
    await flushMicrotasks(4);

    expect(readWorktreeSlot("/repo/main")).toMatchObject({ text: "running", slotState: "working" });
    await assertAllBadgesAndInbox(0);

    // 2. Quiet >3s with renewed heartbeat lease -> stays "running" (NOT dropped!), badges stay 0.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(3_500);
    });
    act(() => {
      emitPanel({
        type: "panel.session",
        session: {
          ...workingSession,
          updatedAtMs: Date.now(),
          leaseExpiresAtMs: Date.now() + 5_000,
        },
      });
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(3_500);
    });
    expect(readWorktreeSlot("/repo/main")).toMatchObject({ text: "running", slotState: "working" });
    await assertAllBadgesAndInbox(0);

    // 3. Pending prompt (needsYou + promptId) -> Sidebar shows "needs input", Inbox renders card, all 3 badges match.
    const promptSession = makeFleetSession({
      ...workingSession,
      state: "blocked",
      pendingPrompt: {
        promptId: "prompt-1",
        kind: "approval",
        question: "Run database migration?",
        command: "sqlx migrate run",
        options: ["Allow", "Deny"],
        screenRevision: "rev-1",
      },
      reason: "Run database migration?",
      updatedAtMs: Date.now(),
      leaseExpiresAtMs: Date.now() + 60_000,
      attention: {
        axes: { demand: "approval", activity: "stopped", completion: "none", read: "unread", ownership: "owner" },
        group: "needsYou",
      },
    });
    const escalation = makeEscalation({ sessionRef: "local:backend-1", promptId: "prompt-1" });
    act(() => {
      emitPanel({ type: "panel.session", session: promptSession });
      emitPanel({ type: "panel.decision", sessionRef: "local:backend-1", decision: escalation });
    });
    await flushUntil(() => expect(lastDockBadgeCount()).toBe(1));

    expect(readWorktreeSlot("/repo/main")).toMatchObject({ text: "needs input", slotState: "waiting" });
    await assertAllBadgesAndInbox(1);

    // Verify Inbox card renders the pending prompt details.
    const promptPopover = await openInboxPopover();
    expect(within(promptPopover).getByText("Core lifecycle task")).toBeInTheDocument();
    expect(within(promptPopover).getByText("Run database migration?")).toBeInTheDocument();
    fireEvent.click(within(promptPopover).getByRole("button", { name: "Close inbox" }));
    await flushMicrotasks(2);

    // 4. Prompt resolved -> completion (unread + completedAtMs + episodeId) -> Sidebar shows "done",
    // Inbox renders card, all 3 badges match, and 2s banner grace is respected via fake timers.
    native.dispatchNotification.mockClear();
    // The daemon stamps every read uniquely; the completion is read after the prompt frame.
    const completedAt = promptSession.updatedAtMs + 1;
    const doneSession = makeFleetSession({
      ...promptSession,
      state: "idle",
      pendingPrompt: null,
      reason: null,
      lastAssistantLine: "Migration applied cleanly.",
      episodeId: "ep-done-1",
      completedAtMs: completedAt,
      lastSeenAtMs: null,
      outcome: "done",
      updatedAtMs: completedAt,
      leaseExpiresAtMs: null,
      attention: {
        axes: { demand: "none", activity: "stopped", completion: "reported", read: "unread", ownership: "owner" },
        group: "unread",
      },
    });
    act(() => {
      emitPanel({ type: "panel.decision", sessionRef: "local:backend-1", decision: null });
      emitPanel({ type: "panel.session", session: doneSession });
    });
    await flushMicrotasks(4);

    expect(readWorktreeSlot("/repo/main")).toMatchObject({ text: "done", slotState: "done", outcome: "done" });
    await assertAllBadgesAndInbox(1);
    expect(native.dispatchNotification).not.toHaveBeenCalled();

    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_999);
    });
    expect(native.dispatchNotification).not.toHaveBeenCalled();

    await act(async () => {
      await vi.advanceTimersByTimeAsync(1);
    });
    expect(native.dispatchNotification).toHaveBeenCalledTimes(1);
    expect(native.dispatchNotification).toHaveBeenCalledWith(
      expect.objectContaining({
        source: "agent-task-complete",
        attentionReason: "done",
      }),
    );

    // 5a. Episode-bound acknowledge via focus return -> flips to seen, card vanishes immediately,
    // all 3 badges drop to 0 atomically, and stale snapshot cannot resurrect.
    await setWindowFocused(true);
    await flushUntil(() => expect(lastDockBadgeCount()).toBe(0));

    expect(native.acknowledgeAgentOutcome).toHaveBeenCalledWith("backend-1", "ep-done-1");
    expect(native.withdrawNotification).toHaveBeenCalledWith({ workspaceId: "ws-main", sessionId: "sess-1" });
    expect(readWorktreeSlot("/repo/main")).toMatchObject({ text: null, slotState: null });
    await assertAllBadgesAndInbox(0);

    // Re-emitting stale snapshot or old episode cannot resurrect.
    currentPanelSnapshot = { ...emptyPanelSnapshot(), setupRequired: false, sessions: [doneSession] };
    act(() => {
      emitPanel({ type: "panel.session", session: { ...doneSession, updatedAtMs: Date.now() } });
    });
    await act(async () => {
      await refreshSessionStatusStore();
    });
    await flushMicrotasks(4);
    await assertAllBadgesAndInbox(0);

    // 5b. Episode-bound acknowledge via Dismiss + "Mark all read", plus repeated promptId non-resurrection.
    await setWindowFocused(false);
    const repeatPromptSession = makeFleetSession({
      ...workingSession,
      state: "blocked",
      pendingPrompt: {
        promptId: "prompt-repeat",
        kind: "question",
        question: "Keep cache warm?",
        command: null,
        options: ["Yes", "No"],
        screenRevision: "rev-2",
      },
      episodeId: "ep-repeat-1",
      // Newer than the stale completion frame re-emitted at this same instant above.
      updatedAtMs: Date.now() + 1,
      leaseExpiresAtMs: Date.now() + 60_000,
      attention: {
        axes: { demand: "question", activity: "stopped", completion: "none", read: "unread", ownership: "owner" },
        group: "needsYou",
      },
    });
    const repeatEscalation = makeEscalation({
      sessionRef: "local:backend-1",
      promptId: "prompt-repeat",
      prompt: repeatPromptSession.pendingPrompt!,
      reason: "Cache warm-up speeds up next run.",
    });
    currentPanelSnapshot = { ...emptyPanelSnapshot(), setupRequired: false };
    act(() => {
      emitPanel({ type: "panel.session", session: repeatPromptSession });
      emitPanel({ type: "panel.decision", sessionRef: "local:backend-1", decision: repeatEscalation });
    });
    await flushUntil(() => expect(lastDockBadgeCount()).toBe(1));
    await assertAllBadgesAndInbox(1);

    const dismissPopup = await openInboxPopover();
    fireEvent.click(within(dismissPopup).getByRole("button", { name: "Dismiss Core lifecycle task" }));
    await flushUntil(() => expect(lastDockBadgeCount()).toBe(0));
    expect(within(dismissPopup).getByTestId("inbox-empty")).toBeInTheDocument();
    expect(readInboxBadgeCount()).toBe(0);
    expect(readWorktreesBadgeCount()).toBe(0);

    // Repeated same promptId cannot resurrect.
    act(() => {
      emitPanel({ type: "panel.session", session: { ...repeatPromptSession, updatedAtMs: Date.now() + 2 } });
      emitPanel({ type: "panel.decision", sessionRef: "local:backend-1", decision: { ...repeatEscalation, createdAtMs: Date.now() } });
    });
    await flushMicrotasks(4);
    expect(within(dismissPopup).getByTestId("inbox-empty")).toBeInTheDocument();
    expect(lastDockBadgeCount()).toBe(0);
    expect(readInboxBadgeCount()).toBe(0);
    expect(readWorktreesBadgeCount()).toBe(0);

    // A genuinely new promptId does appear and clears via "Mark all read".
    const freshPromptSession = makeFleetSession({
      ...repeatPromptSession,
      pendingPrompt: {
        promptId: "prompt-fresh",
        kind: "question",
        question: "Deploy preview?",
        command: null,
        options: ["Yes", "No"],
        screenRevision: "rev-3",
      },
      episodeId: "ep-fresh-1",
      updatedAtMs: Date.now() + 3,
      leaseExpiresAtMs: Date.now() + 60_000,
    });
    const freshEscalation = makeEscalation({
      sessionRef: "local:backend-1",
      promptId: "prompt-fresh",
      prompt: freshPromptSession.pendingPrompt!,
      createdAtMs: Date.now() + 1,
    });
    act(() => {
      emitPanel({ type: "panel.session", session: freshPromptSession });
      emitPanel({ type: "panel.decision", sessionRef: "local:backend-1", decision: freshEscalation });
    });
    await flushUntil(() => expect(lastDockBadgeCount()).toBe(1));
    expect(within(dismissPopup).getAllByRole("region", { name: /^Inbox item for/ })).toHaveLength(1);
    expect(readInboxBadgeCount()).toBe(1);
    expect(readWorktreesBadgeCount()).toBe(1);

    fireEvent.click(within(dismissPopup).getByRole("button", { name: "Mark all read" }));
    await flushUntil(() => expect(lastDockBadgeCount()).toBe(0));
    expect(within(dismissPopup).getByTestId("inbox-empty")).toBeInTheDocument();
    expect(readInboxBadgeCount()).toBe(0);
    expect(readWorktreesBadgeCount()).toBe(0);
    fireEvent.click(within(dismissPopup).getByRole("button", { name: "Close inbox" }));
    await flushMicrotasks(2);

    // 6. Mid-turn failure (failed / outcome: "error") stays visible until pane close;
    // panel.sessionRemoved clears Sidebar, Inbox, and all badges to 0.
    const failedSession = makeFleetSession({
      sessionRef: "local:backend-fail",
      workspaceId: "ws-main",
      cwd: "/repo/feature",
      title: "Feature build",
      state: "idle",
      health: { type: "failed", reason: "Process crashed mid-turn" },
      outcome: "error",
      reason: "Process crashed mid-turn",
      episodeId: "ep-fail-1",
      completedAtMs: Date.now(),
      updatedAtMs: Date.now(),
      leaseExpiresAtMs: null,
      attention: {
        axes: { demand: "error", activity: "stopped", completion: "reported", read: "unread", ownership: "owner" },
        group: "needsYou",
      },
    });
    act(() => {
      emitPanel({ type: "panel.session", session: failedSession });
    });
    await flushUntil(() => expect(lastDockBadgeCount()).toBe(1));

    expect(readWorktreeSlot("/repo/feature")).toMatchObject({ text: "failed", slotState: "failed", outcome: "error" });
    await assertAllBadgesAndInbox(1);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(10_000);
    });
    expect(readWorktreeSlot("/repo/feature")).toMatchObject({ text: "failed", slotState: "failed", outcome: "error" });
    await assertAllBadgesAndInbox(1);

    fireEvent.click(screen.getByRole("button", { name: "Close pane tab-fail:leaf-fail" }));
    act(() => {
      emitPanel({ type: "panel.sessionRemoved", sessionRef: "local:backend-fail" });
    });
    await flushUntil(() => expect(lastDockBadgeCount()).toBe(0));

    expect(readWorktreeSlot("/repo/feature")).toMatchObject({ text: null, slotState: null });
    await assertAllBadgesAndInbox(0);
  }, 20_000);

  it("renders waiting, failed, completed, and bell items in Inbox when supervisor is off (setupRequired: true)", async () => {
    const seeded = buildSessionData({ includeBellTab: true, includeMultiAgentTabs: true });
    currentPersistedSession = seeded.persisted;
    currentLiveSessions = seeded.liveSessions;
    worktreesByWorkspace = { "ws-main": seeded.worktrees };
    currentPanelSnapshot = { ...emptyPanelSnapshot(), setupRequired: true };

    await mountApp();
    await assertAllBadgesAndInbox(0);

    // Waiting via native terminal agent state
    act(() => {
      emitAgentState({
        sessionId: "backend-wait",
        state: "blocked",
        ruleId: "codex-perm",
        manifestId: "codex",
        agent: "codex",
        kind: "permission",
        detail: "Allow shell command?",
      });
    });
    await flushUntil(() => expect(lastDockBadgeCount()).toBe(1));
    await assertAllBadgesAndInbox(1);

    // Failed via native terminal agent state (working -> idle with outcome: "error")
    act(() => {
      emitAgentState({
        sessionId: "backend-fail",
        state: "working",
        ruleId: "codex-work",
        manifestId: "codex",
        agent: "codex",
      });
      emitAgentState({
        sessionId: "backend-fail",
        state: "idle",
        ruleId: "codex-idle",
        manifestId: "codex",
        agent: "codex",
        outcome: "error",
        detail: "Agent died mid-turn",
      });
    });
    await flushUntil(() => expect(lastDockBadgeCount()).toBe(2));
    await assertAllBadgesAndInbox(2);

    // Completed via native terminal agent state (working -> idle with outcome: "done")
    act(() => {
      emitAgentState({
        sessionId: "backend-done",
        state: "working",
        ruleId: "claude-work",
        manifestId: "claude",
        agent: "claude",
      });
      emitAgentState({
        sessionId: "backend-done",
        state: "idle",
        ruleId: "claude-idle",
        manifestId: "claude",
        agent: "claude",
        outcome: "done",
      });
    });
    await flushUntil(() => expect(lastDockBadgeCount()).toBe(3));
    await assertAllBadgesAndInbox(3);

    // Bell via native terminal bell
    act(() => {
      emitBell({ sessionId: "backend-bell", count: 1 });
    });
    await flushUntil(() => expect(lastDockBadgeCount()).toBe(4));
    await assertAllBadgesAndInbox(4);

    const popup = await openInboxPopover();
    expect(within(popup).getByRole("button", { name: /^Tab wait, Approval,/ })).toBeInTheDocument();
    expect(within(popup).getByRole("button", { name: /^Tab fail, Failed,/ })).toBeInTheDocument();
    expect(within(popup).getByRole("button", { name: /^Tab done, Done,/ })).toBeInTheDocument();
    expect(within(popup).getByRole("button", { name: /^Bell shell, Bell,/ })).toBeInTheDocument();
    fireEvent.click(within(popup).getByRole("button", { name: "Close inbox" }));
  }, 20_000);

  it("projects an unopened project worktree running and unread daemon session into Sidebar, Inbox, and badges", async () => {
    localStorage.setItem(
      PROJECTS_STORAGE_KEY,
      JSON.stringify([
        { workspaceId: "ws-main", repoRoot: "/repo/main", gitRoot: "/repo/main" },
        { workspaceId: "ws-unopened", repoRoot: "/repo/unopened", gitRoot: "/repo/unopened" },
      ]),
    );
    localStorage.setItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, JSON.stringify(["ws-unopened"]));
    worktreesByWorkspace["ws-unopened"] = [
      {
        path: "/repo/unopened/wt-feature",
        branch: "refs/heads/feature-x",
        head: "head-x",
        bare: false,
        detached: false,
        locked: null,
        prunable: null,
      },
    ];

    await mountApp();
    await flushUntil(() => expect(screen.getByRole("button", { name: "Expand ws-unopened" })).toBeInTheDocument());
    fireEvent.click(screen.getByRole("button", { name: "Expand ws-unopened" }));
    await flushUntil(() => expect(document.querySelector('[data-shortcut-worktree-path="/repo/unopened/wt-feature"]')).not.toBeNull());

    const unopenedWorking = makeFleetSession({
      sessionRef: "local:daemon-unopened",
      workspaceId: "ws-unopened",
      cwd: "/repo/unopened/wt-feature",
      title: "Unopened daemon task",
      agent: "codex",
      state: "working",
      episodeId: "ep-unopened-1",
      leaseExpiresAtMs: Date.now() + 60_000,
      attention: {
        axes: { demand: "none", activity: "working", completion: "none", read: "read", ownership: "owner" },
        group: "working",
      },
    });
    act(() => {
      emitPanel({ type: "panel.session", session: unopenedWorking });
    });
    await flushMicrotasks(4);

    expect(readWorktreeSlot("/repo/unopened/wt-feature")).toMatchObject({ text: "running", slotState: "working" });
    await assertAllBadgesAndInbox(0);

    const completedAt = Date.now() + 100;
    act(() => {
      emitPanel({
        type: "panel.session",
        session: {
          ...unopenedWorking,
          state: "idle",
          episodeId: "ep-unopened-2",
          completedAtMs: completedAt,
          lastSeenAtMs: null,
          outcome: "done",
          updatedAtMs: completedAt,
          leaseExpiresAtMs: null,
          attention: {
            axes: { demand: "none", activity: "stopped", completion: "reported", read: "unread", ownership: "owner" },
            group: "unread",
          },
        },
      });
    });
    await flushUntil(() => expect(lastDockBadgeCount()).toBe(1));

    expect(readWorktreeSlot("/repo/unopened/wt-feature")).toMatchObject({ text: "done", slotState: "done", outcome: "done" });
    await assertAllBadgesAndInbox(1);

    const popup = await openInboxPopover();
    expect(within(popup).getByText("Unopened daemon task")).toBeInTheDocument();
  }, 20_000);

  it("marks a paired computer's dismissed Inbox row read on that computer, not on this daemon", async () => {
    await mountApp();
    const host = "https://relay.ferryx.dev/host/machine-a";
    const sessionRef = `${host}:remote-1`;
    const completedAt = Date.now();
    act(() => {
      emitPanel({
        type: "panel.session",
        session: makeFleetSession({
          sessionRef,
          hostId: host,
          hostLabel: "maho-mac",
          workspaceId: undefined,
          cwd: "/Users/me/code/daas",
          title: "Remote task",
          state: "idle",
          episodeId: "done:42",
          completedAtMs: completedAt,
          lastSeenAtMs: null,
          outcome: "done",
          updatedAtMs: completedAt,
          attention: {
            axes: { demand: "none", activity: "stopped", completion: "reported", read: "unread", ownership: "owner" },
            group: "unread",
          },
        }),
      });
    });
    await flushUntil(() => expect(lastDockBadgeCount()).toBe(1));

    const popup = await openInboxPopover();
    fireEvent.click(within(popup).getByRole("button", { name: "Dismiss Remote task" }));
    await flushUntil(() => expect(lastDockBadgeCount()).toBe(0));

    expect(native.acknowledgeSession).toHaveBeenCalledWith(sessionRef, "done:42");
    expect(native.acknowledgeAgentOutcome).not.toHaveBeenCalled();
  }, 20_000);

  it("never auto-marks seen while OS window is blurred, and acknowledges active leaf on focus return", async () => {
    await mountApp();

    const completedAt = Date.now();
    act(() => {
      emitPanel({
        type: "panel.session",
        session: makeFleetSession({
          sessionRef: "local:backend-1",
          workspaceId: "ws-main",
          cwd: "/repo/main",
          title: "Background completion",
          state: "idle",
          episodeId: "ep-blur-1",
          completedAtMs: completedAt,
          lastSeenAtMs: null,
          outcome: "done",
          updatedAtMs: completedAt,
          attention: {
            axes: { demand: "none", activity: "stopped", completion: "reported", read: "unread", ownership: "owner" },
            group: "unread",
          },
        }),
      });
    });
    await flushUntil(() => expect(lastDockBadgeCount()).toBe(1));

    // Stay blurred for 5s -> must NOT auto-mark seen.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(5_000);
    });
    expect(native.acknowledgeAgentOutcome).not.toHaveBeenCalled();
    expect(readWorktreeSlot("/repo/main")).toMatchObject({ text: "done", slotState: "done" });
    await assertAllBadgesAndInbox(1);

    // Focus OS window -> acknowledges active leaf only.
    await setWindowFocused(true);
    await flushUntil(() => expect(lastDockBadgeCount()).toBe(0));

    expect(native.acknowledgeAgentOutcome).toHaveBeenCalledWith("backend-1", "ep-blur-1");
    expect(native.withdrawNotification).toHaveBeenCalledWith({ workspaceId: "ws-main", sessionId: "sess-1" });
    expect(readWorktreeSlot("/repo/main")).toMatchObject({ text: null, slotState: null });
    await assertAllBadgesAndInbox(0);
  }, 20_000);

  it("preserves inactive split-pane leaf unread on window focus until that leaf is focused", async () => {
    const seeded = buildSessionData({ includeSplitTab: true });
    currentPersistedSession = seeded.persisted;
    currentLiveSessions = seeded.liveSessions;
    worktreesByWorkspace = { "ws-main": seeded.worktrees };

    await mountApp();
    await assertAllBadgesAndInbox(0);

    const completedAt = Date.now();
    act(() => {
      emitAgentState({
        sessionId: "backend-a",
        state: "working",
        ruleId: "codex-work",
        manifestId: "codex",
        agent: "codex",
      });
      emitAgentState({
        sessionId: "backend-a",
        state: "idle",
        ruleId: "codex-idle",
        manifestId: "codex",
        agent: "codex",
        outcome: "done",
      });
      emitAgentState({
        sessionId: "backend-b",
        state: "working",
        ruleId: "claude-work",
        manifestId: "claude",
        agent: "claude",
      });
      emitAgentState({
        sessionId: "backend-b",
        state: "idle",
        ruleId: "claude-idle",
        manifestId: "claude",
        agent: "claude",
        outcome: "done",
      });
      emitPanel({
        type: "panel.session",
        session: makeFleetSession({
          sessionRef: "local:backend-a",
          workspaceId: "ws-main",
          cwd: "/repo/main",
          title: "Active leaf task",
          state: "idle",
          episodeId: "ep-leaf-a",
          completedAtMs: completedAt,
          lastSeenAtMs: null,
          outcome: "done",
          updatedAtMs: completedAt,
          attention: {
            axes: { demand: "none", activity: "stopped", completion: "reported", read: "unread", ownership: "owner" },
            group: "unread",
          },
        }),
      });
      emitPanel({
        type: "panel.session",
        session: makeFleetSession({
          sessionRef: "local:backend-b",
          workspaceId: "ws-main",
          cwd: "/repo/main",
          title: "Background leaf task",
          state: "idle",
          episodeId: "ep-leaf-b",
          completedAtMs: completedAt + 1,
          lastSeenAtMs: null,
          outcome: "done",
          updatedAtMs: completedAt + 1,
          attention: {
            axes: { demand: "none", activity: "stopped", completion: "reported", read: "unread", ownership: "owner" },
            group: "unread",
          },
        }),
      });
    });
    await flushUntil(() => expect(lastDockBadgeCount()).toBe(2));
    await assertAllBadgesAndInbox(2);

    // Focusing OS window acknowledges ONLY the active split leaf (leaf-a / backend-a).
    await setWindowFocused(true);
    await flushUntil(() => expect(lastDockBadgeCount()).toBe(1));

    expect(native.acknowledgeAgentOutcome).toHaveBeenCalledWith("backend-a", "ep-leaf-a");
    expect(native.acknowledgeAgentOutcome).not.toHaveBeenCalledWith("backend-b", expect.anything());
    await assertAllBadgesAndInbox(1);

    const popup = await openInboxPopover();
    expect(within(popup).getByText("Background leaf task")).toBeInTheDocument();
    expect(within(popup).queryByText("Active leaf task")).toBeNull();
    fireEvent.click(within(popup).getByRole("button", { name: "Close inbox" }));
    await flushMicrotasks(2);

    // Focusing the inactive split leaf clears its unread attention as well.
    fireEvent.click(screen.getByRole("button", { name: "Focus pane tab-split:leaf-b" }));
    await flushUntil(() => expect(lastDockBadgeCount()).toBe(0));

    expect(native.acknowledgeAgentOutcome).toHaveBeenCalledWith("backend-b", "ep-leaf-b");
    await assertAllBadgesAndInbox(0);
  }, 20_000);

  it("adds a bell-only terminal tab to Inbox and clears it on read", async () => {
    const seeded = buildSessionData({ includeBellTab: true });
    currentPersistedSession = seeded.persisted;
    currentLiveSessions = seeded.liveSessions;
    worktreesByWorkspace = { "ws-main": seeded.worktrees };

    await mountApp();
    await assertAllBadgesAndInbox(0);

    act(() => {
      emitBell({ sessionId: "backend-bell", count: 1 });
    });
    await flushUntil(() => expect(lastDockBadgeCount()).toBe(1));

    expect(native.dispatchNotification).toHaveBeenCalledWith(
      expect.objectContaining({
        source: "terminal-bell",
        target: { workspaceId: "ws-main", sessionId: "sess-bell" },
      }),
    );
    await assertAllBadgesAndInbox(1);

    // Activating the bell tab reads it and clears Inbox + all 3 badges to 0.
    fireEvent.click(screen.getByRole("button", { name: "Activate tab tab-bell" }));
    await flushUntil(() => expect(lastDockBadgeCount()).toBe(0));
    await assertAllBadgesAndInbox(0);
  }, 20_000);

  it("unions multi-window attention items via notificationLeader and drops closed and stale dead peers cleanly", async () => {
    await mountApp();
    await assertAllBadgesAndInbox(0);

    const localPrompt = makeFleetSession({
      sessionRef: "local:backend-1",
      workspaceId: "ws-main",
      cwd: "/repo/main",
      title: "Local waiting task",
      state: "blocked",
      pendingPrompt: {
        promptId: "prompt-union-1",
        kind: "approval",
        question: "Approve build?",
        command: null,
        options: ["Allow", "Deny"],
        screenRevision: "rev-u1",
      },
      episodeId: "ep-u1",
      updatedAtMs: Date.now(),
      leaseExpiresAtMs: Date.now() + 120_000,
      attention: {
        axes: { demand: "approval", activity: "stopped", completion: "none", read: "unread", ownership: "owner" },
        group: "needsYou",
      },
    });
    act(() => {
      emitPanel({ type: "panel.session", session: localPrompt });
    });
    await flushUntil(() => expect(lastDockBadgeCount()).toBe(1));
    await assertAllBadgesAndInbox(1);

    // Overlapping sessionRef from peer window ws-2 counts as 1 total (union deduplicates).
    const [overlappingItem] = selectUnifiedInboxItems({
      snapshot: emptyPanelSnapshot(),
      workspaces: [
        {
          workspaceId: "ws-main",
          hostId: "local",
          sessions: [{ sessionId: "sess-1", backendSessionId: "backend-1", title: "Local waiting task" }],
          activityBySessionId: { "sess-1": { state: "waiting", title: "Local waiting task", isAgent: true } },
        },
      ],
    });
    const [distinctItem] = selectUnifiedInboxItems({
      snapshot: emptyPanelSnapshot(),
      workspaces: [
        {
          workspaceId: "ws-peer-only",
          hostId: "local",
          sessions: [{ sessionId: "sess-peer", backendSessionId: "backend-peer-only", title: "Peer window task" }],
          activityBySessionId: { "sess-peer": { state: "waiting", title: "Peer window task", isAgent: true } },
        },
      ],
    });
    expect(overlappingItem).toBeDefined();
    expect(distinctItem).toBeDefined();

    act(() => {
      publishWindowAttentionItems([overlappingItem!], { windowId: "ws-2" });
    });
    await flushMicrotasks(4);
    await assertAllBadgesAndInbox(1);

    // Distinct sessionRef from peer window ws-2 unions to 2 total.
    act(() => {
      publishWindowAttentionItems([overlappingItem!, distinctItem!], { windowId: "ws-2" });
    });
    await flushUntil(() => expect(lastDockBadgeCount()).toBe(2));
    await assertAllBadgesAndInbox(2);

    // Closing peer window ws-2 drops count cleanly back to 1.
    act(() => {
      removeWindowAttentionItems("ws-2");
    });
    await flushUntil(() => expect(lastDockBadgeCount()).toBe(1));
    await assertAllBadgesAndInbox(1);

    // Dead peer window ws-3 that stops heartbeating is evicted after WINDOW_ATTENTION_STALE_MS.
    act(() => {
      publishWindowAttentionItems([distinctItem!], { windowId: "ws-3", nowMs: Date.now() });
    });
    await flushUntil(() => expect(lastDockBadgeCount()).toBe(2));
    await assertAllBadgesAndInbox(2);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(WINDOW_ATTENTION_STALE_MS + 5_500);
    });
    await flushUntil(() => expect(lastDockBadgeCount()).toBe(1));
    await assertAllBadgesAndInbox(1);
  }, 20_000);
});
