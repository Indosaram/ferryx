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

const { act, cleanup, fireEvent, render, renderHook, waitFor } = await import("@testing-library/react");
const { afterEach, beforeEach, describe, expect, it, vi } = await import("vitest");
await import("./test/setup");

import type { AttentionSnapshot, NavigationTarget } from "./lib/attentionTypes";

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

let nativeFocusChanged: ((event: { payload: boolean }) => void) | null = null;
let resolveNativeFocusTrackingReady: (() => void) | null = null;
let nativeFocusTrackingReady = new Promise<void>((resolve) => {
  resolveNativeFocusTrackingReady = resolve;
});

vi.mock("@tauri-apps/api/event", () => ({
  emit: async () => undefined,
  listen: async () => () => undefined,
}));

vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({
    isFocused: async () => false,
    onFocusChanged: async (callback: (event: { payload: boolean }) => void) => {
      nativeFocusChanged = callback;
      resolveNativeFocusTrackingReady?.();
      return () => {};
    },
    setFocus: async () => undefined,
  }),
}));

let attentionNavigateListener: ((target: NavigationTarget) => void) | null = null;
let attentionSnapshotListener: ((snapshot: AttentionSnapshot) => void) | null = null;

const grantedPermission = {
  status: "granted" as const, granted: true, canRequest: false,
  canOpenSettings: true, description: "",
};

const panel = vi.hoisted(() => ({
  load: vi.fn<() => Promise<import("./lib/supervisorPanel/contract").PanelSnapshot>>(),
  subscribe: vi.fn<(handler: (event: import("./lib/supervisorPanel/contract").PanelEvent) => void) => Promise<() => void>>(),
  handlers: [] as Array<(event: import("./lib/supervisorPanel/contract").PanelEvent) => void>,
}));

const native = vi.hoisted(() => ({
  createWorktree: vi.fn(),
  getWorktreeStatus: vi.fn(),
  getInitialProject: vi.fn(),
  listWorktrees: vi.fn(),
  registerProject: vi.fn(),
  signalTerminal: vi.fn(),
  resetAgentState: vi.fn<(sessionId: string) => Promise<void>>(),
  saveSession: vi.fn(),
  loadSession: vi.fn(),
  clearSession: vi.fn(),
  listTerminalSessions: vi.fn(),
  spawnTerminal: vi.fn(),
  detectAgents: vi.fn(),
  writeTerminal: vi.fn(),
  isTauriRuntime: vi.fn(() => true),
  onNewTerminalTabMenu: vi.fn(),
  onNewWindowMenu: vi.fn(),
  onCloseTabMenu: vi.fn(),
  onSelectTabMenu: vi.fn(),
  onNextTabMenu: vi.fn(),
  onPrevTabMenu: vi.fn(),
  onSplitRightMenu: vi.fn(),
  onSplitDownMenu: vi.fn(),
  onCommandPaletteMenu: vi.fn(),
  onToggleSidebarMenu: vi.fn(),
  onOpenSettingsMenu: vi.fn(),
  onSelectActivityModeMenu: vi.fn(),
  onSelectWorktreeMenu: vi.fn(),
  onTerminalLifecycle: vi.fn(),
  onTerminalOutput: vi.fn(),
  onTerminalRemoteStatus: vi.fn(),
  publishFocusedTerminal: vi.fn(),
  onRemoteSelectionRequested: vi.fn(),
  onWorktreeChanged: vi.fn(),
  reportDesktopWindowFocus: vi.fn(),
  observeAttention: vi.fn(),
  dispatchAttentionAction: vi.fn(),
  getAttentionSnapshot: vi.fn(),
  onAttentionSnapshotUpdated: vi.fn(async (cb: (snapshot: AttentionSnapshot) => void) => {
    attentionSnapshotListener = cb;
    return () => {
      if (attentionSnapshotListener === cb) attentionSnapshotListener = null;
    };
  }),
  onAttentionNavigate: vi.fn(async (cb: (target: NavigationTarget) => void) => {
    attentionNavigateListener = cb;
    return () => {
      if (attentionNavigateListener === cb) attentionNavigateListener = null;
    };
  }),
  markAttentionNavigationReady: vi.fn(),
  getNotificationSettings: vi.fn(),
  setNotificationSettings: vi.fn(async (s: unknown) => s),
  onNotificationSettingsChanged: vi.fn(),
  acknowledgeAgentOutcome: vi.fn(),
  playNotificationSound: vi.fn(),
}));

vi.mock("./lib/tauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./lib/tauri")>()),
  isDemoMode: vi.fn(async () => false),
  listExternalWorktrees: vi.fn(async () => []),
  discardWindowSession: vi.fn(async () => undefined),
  onWindowSessionsOrphaned: vi.fn(async () => () => undefined),
  onSessionCorrupted: vi.fn(async () => () => undefined),
  // The paired remote watcher subscribes as soon as a paired project is open.
  onTerminalRemoteStatus: vi.fn(async () => () => undefined),
  onWindowSessionsAdopt: vi.fn(async () => () => undefined),
  takePendingWindowAdoptions: vi.fn(async () => []),
  moveSessionsToWindow: vi.fn(async () => ({ targetLabel: "ws-new", moved: [], skipped: [], queued: false })),
  listAppWindows: vi.fn(async () => []),
  openNewWindow: vi.fn(async () => undefined),
  listenDagRunUpdated: vi.fn(() => Promise.resolve(() => undefined)),
  listenDagWatchStatus: vi.fn(async () => () => undefined),
  getNotificationPermissionStatus: vi.fn(async () => ({ authorization: "authorized" })),
  requestNotificationPermission: vi.fn(async () => ({ granted: true })),
  watchDagProject: vi.fn((projectPath: string) => Promise.resolve({ projectPath, runs: [] })),
  watchDagPairedProject: vi.fn((workspaceId: string, remotePath: string) =>
    Promise.resolve({ projectPath: `paired:${workspaceId}:${remotePath}`, runs: [] }),
  ),
  watchDagSshProject: vi.fn((workspaceId: string, remotePath: string) =>
    Promise.resolve({ projectPath: `ssh:${workspaceId}:${remotePath}`, runs: [] }),
  ),
  unwatchDagProject: vi.fn(() => Promise.resolve()),
  discoverDagWatchRoots: vi.fn(() => Promise.resolve([])),
  DEFAULT_WORKSPACE_ID: "default",
  DEFAULT_TERMINAL_FONT_STACK: "monospace",
  getTerminalPreferences: () => Promise.resolve({}),
  createWorktree: native.createWorktree,
  getWorktreeStatus: native.getWorktreeStatus,
  previewWorktreeDelete: vi.fn(),
  deleteWorktree: vi.fn(),
  deleteWorktreeDestructive: vi.fn(),
  getInitialProject: native.getInitialProject,
  getSystemPermissionsStatus: vi.fn(async () => ({
    platform: "macos", allGranted: true,
    fullDiskAccess: grantedPermission,
    accessibility: grantedPermission,
    notifications: grantedPermission,
  } satisfies import("./lib/types").SystemPermissionsStatus)),
  listWorktrees: native.listWorktrees,
  registerProject: native.registerProject,
  signalTerminal: native.signalTerminal,
  resetAgentState: native.resetAgentState,
  saveSession: native.saveSession,
  loadSession: native.loadSession,
  clearSession: native.clearSession,
  listTerminalSessions: native.listTerminalSessions,
  listTerminalInventory: native.listTerminalSessions,
  getHostBootTimeMs: vi.fn(async () => null),
  spawnTerminal: native.spawnTerminal,
  closeTerminal: vi.fn(),
  getTerminalCwd: vi.fn(),
  resizeTerminal: vi.fn(),
  waitForTerminalExit: vi.fn(),
  detectAgents: native.detectAgents,
  writeTerminal: native.writeTerminal,
  isTauriRuntime: native.isTauriRuntime,
  onNewTerminalTabMenu: native.onNewTerminalTabMenu,
  onNewWindowMenu: native.onNewWindowMenu,
  onCloseTabMenu: native.onCloseTabMenu,
  onSelectTabMenu: native.onSelectTabMenu,
  onNextTabMenu: native.onNextTabMenu,
  onPrevTabMenu: native.onPrevTabMenu,
  onCycleNextTabMenu: async () => () => undefined,
  onCyclePrevTabMenu: async () => () => undefined,
  onSplitRightMenu: native.onSplitRightMenu,
  onSplitDownMenu: native.onSplitDownMenu,
  onCommandPaletteMenu: native.onCommandPaletteMenu,
  onToggleSidebarMenu: native.onToggleSidebarMenu,
  onOpenSettingsMenu: native.onOpenSettingsMenu,
  onSelectActivityModeMenu: native.onSelectActivityModeMenu,
  onSelectWorktreeMenu: native.onSelectWorktreeMenu,
  onTerminalLifecycle: native.onTerminalLifecycle,
  onNativeTerminalTitle: async () => () => {},
  onNativeTerminalBell: async () => () => {},
  onNativeTerminalAgentState: async () => () => {},
  onNativeTerminalFocus: async () => () => {},
  onTerminalOutput: native.onTerminalOutput,
  publishFocusedTerminal: native.publishFocusedTerminal,
  onRemoteSelectionRequested: native.onRemoteSelectionRequested,
  onWorktreeChanged: vi.fn().mockResolvedValue(() => {}),
  reportDesktopWindowFocus: native.reportDesktopWindowFocus,
  bootTrace: vi.fn(async () => undefined),
  setNativeTerminalDomOverlayInput: vi.fn(async () => undefined),
  getCliLauncherStatus: vi.fn(async () => ({
    launcherPath: "~/.local/bin/ferryx",
    isInstalled: false,
    isSymlink: false,
    currentTarget: null,
    activeExecutable: null,
    isSupported: false,
  })),
  installCliLauncher: vi.fn(async () => ({
    launcherPath: "~/.local/bin/ferryx",
    isInstalled: true,
    isSymlink: true,
    currentTarget: "/Applications/Ferryx.app/Contents/MacOS/ferryx",
    activeExecutable: "/Applications/Ferryx.app/Contents/MacOS/ferryx",
    isSupported: true,
  })),
  observeAttention: native.observeAttention,
  dispatchAttentionAction: native.dispatchAttentionAction,
  getAttentionSnapshot: native.getAttentionSnapshot,
  onAttentionSnapshotUpdated: native.onAttentionSnapshotUpdated,
  onAttentionNavigate: native.onAttentionNavigate,
  markAttentionNavigationReady: native.markAttentionNavigationReady,
  getNotificationSettings: native.getNotificationSettings,
  setNotificationSettings: native.setNotificationSettings,
  onNotificationSettingsChanged: native.onNotificationSettingsChanged,
  acknowledgeAgentOutcome: native.acknowledgeAgentOutcome,
  playNotificationSound: native.playNotificationSound,
  getSupervisorPanel: panel.load,
  getSupervisorPrs: vi.fn(async () => ({ prs: [], outage: null, refreshedAtMs: 0 })),
  onSupervisorPanelEvent: panel.subscribe,
  setGlobalHotkey: vi.fn(async () => ({ status: "unbound" as const })),
  agentControlTeam: vi.fn(async () => ({})),
}));

const workspaceStoreModule = await import("./state/workspaceStore");
const realUseWorkspaceStore = workspaceStoreModule.useWorkspaceStore;
const { workspaceActivityDouble } = await import("./test/workspaceActivityDouble");
const { setLaneLifecycleTransport } = await import("./lib/sidebarPersistence");
const { resetAgentOutcomeAcksForTest } = await import("./lib/agentOutcomeAck");
const { clearHmrWorkspaceState } = await import("./state/hmrWorkspaceState");
const { toast } = await import("sonner");
type WorkspaceState = import("./state/workspaceStore").WorkspaceState;
type LaneLifecycleModel = import("./lib/sidebarPersistence").LaneLifecycleModel;
type LaneLifecycleTransport = import("./lib/sidebarPersistence").LaneLifecycleTransport;

const emptyLaneLifecycleModel: LaneLifecycleModel = { sections: [], revision: 0 };
function laneView(request: { worktreeKey: string; workspaceId: string; path: string }) {
  return {
    worktreeKey: request.worktreeKey,
    workspaceId: request.workspaceId,
    worktreePath: request.path,
    state: "active" as const,
    effectiveState: "active" as const,
    pinnedTabs: [] as string[],
    snoozedUntil: null,
    position: 0,
    revision: 1,
    updatedAt: "2026-11-16T00:00:00Z",
  };
}
const laneLifecycleEndpoint: LaneLifecycleTransport = {
  read: async () => emptyLaneLifecycleModel,
  reconcileIdentities: async () => emptyLaneLifecycleModel,
  write: async (request) => laneView(request),
  writePinTabs: async (request) => laneView(request),
  importOrder: async () => true,
  reorder: async () => undefined,
};

const markSessionActivitySeen = vi.fn();
const dispatchWorkspaceAction = vi.fn();
const adoptBackendSession = vi.fn();
const restoreWorkspace = vi.fn();

const storeState = {
  activeWorktreePath: "/repo/main",
  layout: {
    activeTabId: "tab-1",
    layoutsByTabId: {
      "tab-1": {
        root: { type: "leaf" as const, leafId: "leaf-1" },
        activeLeafId: "leaf-1",
        expandedLeafId: null,
        sessionIdsByLeafId: { "leaf-1": "sess-1" },
      },
    },
    tabs: [
      { id: "tab-1", label: "main", sessionId: "sess-1" },
      { id: "tab-2", label: "feature", sessionId: "sess-2" },
    ],
  },
  sessions: {
    "sess-1": { id: "sess-1", cwd: "/repo/main", worktreePath: "/repo/main", backendSessionId: "backend-sess-1" },
    "sess-2": { id: "sess-2", cwd: "/repo/feature", worktreePath: "/repo/feature" },
  },
  worktrees: [
    { path: "/repo/main", branch: "refs/heads/main" },
    { path: "/repo/feature", branch: "refs/heads/feature" },
  ],
};

let storeSpy: any;

const runtime = {
  refreshWorktrees: vi.fn(),
  reportRuntimeError: vi.fn(),
  runtimeError: null,
};

vi.mock("./state/workspaceRuntime", () => ({
  useWorkspaceRuntime: () => runtime,
}));

let sidebarProps: {
  onResetAgentState?: (worktree: import("./lib/types").Worktree) => Promise<void>;
  onFocusSupervisorSession?: (sessionRef: string) => void;
  inboxCount?: number;
  attention?: unknown;
} = {};
vi.mock("./components/Sidebar", () => ({
  SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY: "ferryx.sidebar.collapsedProjects",
  Sidebar: (props: typeof sidebarProps) => {
    sidebarProps = props;
    return <div data-testid="mock-sidebar" />;
  },
}));

vi.mock("./components/CommandPalette", () => ({
  CommandPalette: () => null,
}));

vi.mock("./components/SettingsDialog", () => ({
  SettingsDialog: () => null,
}));

vi.mock("./components/WorktreeDeleteDialog", () => ({
  WorktreeDeleteDialog: () => null,
}));

let terminalProps: { onResetAgentState?: (tabId: string) => Promise<void> } = {};
vi.mock("./components/TerminalSplitView", () => ({
  TerminalSplitView: (props: typeof terminalProps) => {
    terminalProps = props;
    return <div data-testid="mock-terminal-split-view" />;
  },
}));

vi.mock("./components/OnboardingWizard", () => ({
  OnboardingWizard: () => null,
  isOnboardingCompleted: () => true,
  markOnboardingCompleted: () => {},
}));

vi.mock("./components/ProjectDialogs", () => ({
  AddProjectDialog: () => null,
  AddWorktreeDialog: () => null,
  RemoveProjectDialog: () => null,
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

const flashedSessions = vi.hoisted(() => [] as string[]);
const paneFlashSessions = () => [...flashedSessions];
vi.mock("./lib/paneFlash", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./lib/paneFlash")>()),
  flashPane: (sessionId: string) => { flashedSessions.push(sessionId); },
}));

const { saveNotificationSettings } = await import("./lib/notificationSettings");
const { isMacShortcutPlatform } = await import("./lib/shortcuts");
const { emptyPanelSnapshot } = await import("./lib/supervisorPanel/emptySnapshot");
const { resetAttentionStoreForTests } = await import("./lib/attentionStore");
const { stopNativeWindowFocusTracking } = await import("./lib/nativeWindowFocus");
const { App } = await import("./App");
const { getWorkspaceRestoreStatus, resetWorkspaceRestore } = await import("./state/workspaceRestore");
const { getWorkspaceSnapshot, setWorkspaceSnapshot, clearWorkspaceSnapshot } = await import("./state/workspaceSnapshotCache");
const { PROJECTS_STORAGE_KEY, ACTIVE_PROJECT_STORAGE_KEY } = await import("./lib/storageKeys");

function parkedProjectSnapshot(sessionId: string | null): WorkspaceState {
  const sessions = sessionId
    ? {
        [sessionId]: {
          id: sessionId,
          cwd: "/repo/other",
          worktreePath: "/repo/other",
          workspaceId: "other",
          worktree: null,
          backendSessionId: "backend-other",
          lifecycle: "working" as const,
        },
      }
    : {};
  return {
    workspaceId: "other",
    worktrees: [
      { path: "/repo/other", head: "", branch: "refs/heads/main", bare: false, detached: false, locked: null, prunable: null },
    ],
    activeWorktreePath: "/repo/other",
    sessions,
    layout: {
      tabs: sessionId ? [{ id: "tab-r", label: "r", sessionId }] : [],
      activeTabId: sessionId ? "tab-r" : null,
      layoutsByTabId: sessionId
        ? {
            "tab-r": {
              root: { type: "leaf" as const, leafId: "leaf-r" },
              activeLeafId: "leaf-r",
              expandedLeafId: null,
              sessionIdsByLeafId: { "leaf-r": sessionId },
            },
          }
        : {},
    },
    worktreeLayouts: {},
    activityBySessionId: {},
  } as unknown as WorkspaceState;
}

function seedTwoProjects() {
  localStorage.setItem(
    PROJECTS_STORAGE_KEY,
    JSON.stringify([
      { workspaceId: "default", repoRoot: ".", gitRoot: null },
      { workspaceId: "other", repoRoot: "/repo/other" },
    ]),
  );
  localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "default");
}

function snapshotWithCounts(counts: Partial<AttentionSnapshot["counts"]>, revision = 1): AttentionSnapshot {
  return {
    ...EMPTY_SNAPSHOT,
    revision,
    counts: {
      ...EMPTY_SNAPSHOT.counts,
      ...counts,
    },
  };
}

describe("App notification & attention wiring", () => {
  beforeEach(() => {
    stopNativeWindowFocusTracking();
    resetAttentionStoreForTests();
    resetAgentOutcomeAcksForTest();
    native.acknowledgeAgentOutcome.mockReset().mockResolvedValue(undefined);
    flashedSessions.length = 0;
    resetWorkspaceRestore();
    setLaneLifecycleTransport(laneLifecycleEndpoint);
    localStorage.clear();
    panel.handlers.length = 0;
    panel.load.mockReset();
    panel.load.mockResolvedValue(emptyPanelSnapshot());
    panel.subscribe.mockReset();
    panel.subscribe.mockImplementation(async (handler) => {
      panel.handlers.push(handler);
      return () => undefined;
    });
    sidebarProps = {};
    saveNotificationSettings({ enabled: true, terminalBell: true, agentTaskComplete: true });
    native.isTauriRuntime.mockReset();
    native.isTauriRuntime.mockReturnValue(false);
    native.getInitialProject.mockReset();
    native.getInitialProject.mockResolvedValue({ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite" });
    native.registerProject.mockReset();
    native.registerProject.mockResolvedValue({ workspaceId: "default", repoRoot: "." });
    native.listWorktrees.mockReset();
    native.listWorktrees.mockResolvedValue([]);
    native.loadSession.mockReset();
    native.loadSession.mockResolvedValue(null);
    native.listTerminalSessions.mockReset();
    native.listTerminalSessions.mockResolvedValue([]);
    native.onNewTerminalTabMenu.mockReset().mockResolvedValue(() => {});
    native.onNewWindowMenu.mockReset().mockResolvedValue(() => {});
    native.onCloseTabMenu.mockReset().mockResolvedValue(() => {});
    native.onSelectTabMenu.mockReset().mockResolvedValue(() => {});
    native.onNextTabMenu.mockReset().mockResolvedValue(() => {});
    native.onPrevTabMenu.mockReset().mockResolvedValue(() => {});
    native.onSplitRightMenu.mockReset().mockResolvedValue(() => {});
    native.onSplitDownMenu.mockReset().mockResolvedValue(() => {});
    native.onCommandPaletteMenu.mockReset().mockResolvedValue(() => {});
    native.onToggleSidebarMenu.mockReset().mockResolvedValue(() => {});
    native.onOpenSettingsMenu.mockReset().mockResolvedValue(() => {});
    native.onSelectActivityModeMenu.mockReset().mockResolvedValue(() => {});
    native.onSelectWorktreeMenu.mockReset().mockResolvedValue(() => {});
    native.onTerminalLifecycle.mockReset().mockResolvedValue(() => {});
    native.onTerminalOutput.mockReset().mockResolvedValue(() => {});
    native.onTerminalRemoteStatus.mockReset().mockResolvedValue(() => {});
    native.onRemoteSelectionRequested.mockReset().mockResolvedValue(() => {});
    native.onWorktreeChanged.mockReset().mockResolvedValue(() => {});
    native.reportDesktopWindowFocus.mockReset().mockResolvedValue(undefined);
    native.publishFocusedTerminal.mockReset().mockResolvedValue(undefined);
    native.observeAttention.mockReset().mockResolvedValue(undefined);
    native.dispatchAttentionAction.mockReset().mockResolvedValue(undefined);
    native.getAttentionSnapshot.mockReset().mockResolvedValue(EMPTY_SNAPSHOT);
    native.onAttentionSnapshotUpdated.mockClear();
    native.onAttentionNavigate.mockClear();
    native.markAttentionNavigationReady.mockReset().mockResolvedValue(undefined);
    native.getNotificationSettings.mockReset().mockResolvedValue({});
    native.setNotificationSettings.mockReset().mockImplementation(async (s: unknown) => s);
    native.onNotificationSettingsChanged.mockReset().mockResolvedValue(() => {});
    native.playNotificationSound.mockReset();
    attentionNavigateListener = null;
    attentionSnapshotListener = null;
    nativeFocusChanged = null;
    nativeFocusTrackingReady = new Promise<void>((resolve) => {
      resolveNativeFocusTrackingReady = resolve;
    });
    markSessionActivitySeen.mockReset();
    dispatchWorkspaceAction.mockReset();
    adoptBackendSession.mockReset();
    adoptBackendSession.mockResolvedValue("tab-adopted");
    restoreWorkspace.mockReset();

    vi.spyOn(document, "visibilityState", "get").mockReturnValue("visible");

    let mountedState = storeState as unknown as WorkspaceState;
    const storeActivity = workspaceActivityDouble(() => mountedState);
    storeSpy = vi.spyOn(workspaceStoreModule, "useWorkspaceStore").mockImplementation((options) => ({
      state: mountedState = getWorkspaceSnapshot(options?.workspaceId ?? "default")
        ?? { ...storeState, workspaceId: options?.workspaceId ?? "default" } as unknown as WorkspaceState,
      activity: storeActivity,
      recoveredFromHmr: false,
      agents: [],
      tabActivity: {},
      worktreeActivity: {},
      subscribeSessionActivitySeen: () => () => undefined,
      markSessionActivitySeen,
      activateTab: vi.fn(),
      closeTab: vi.fn(),
      closeOtherTabs: vi.fn(),
      closeTabsToRight: vi.fn(),
      closeTabsToLeft: vi.fn(),
      splitPane: vi.fn(),
      moveTabToGroup: vi.fn(),
      moveTabToSplit: vi.fn(),
      detachPaneToTab: vi.fn(),
      closePane: vi.fn(),
      reorderTab: vi.fn(),
      renameTab: vi.fn(),
      setTabPinned: vi.fn(),
      focusPane: vi.fn(),
      setPaneRatio: vi.fn(),
      setTabGroupRatio: vi.fn(),
      swapPanes: vi.fn(),
      ensureTabForWorktree: vi.fn().mockResolvedValue(undefined),
      ensureSessionBackends: vi.fn().mockResolvedValue(undefined),
      openTab: vi.fn(),
      createBrowserTab: vi.fn().mockResolvedValue("browser-tab-1"),
      navigateBrowserTab: vi.fn().mockResolvedValue(undefined),
      reloadBrowserTab: vi.fn().mockResolvedValue(undefined),
      openWorkspacePortInBrowser: vi.fn().mockResolvedValue("browser-tab-1"),
      syncWorktrees: vi.fn(),
      restoreWorkspace,
      updateSessionTitleActivity: vi.fn(),
      dispatchWorkspaceAction,
      adoptBackendSession,
    } as any));
  });

  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    stopNativeWindowFocusTracking();
    resetAttentionStoreForTests();
    setLaneLifecycleTransport(null);
    clearHmrWorkspaceState();
    clearWorkspaceSnapshot();
    storeSpy?.mockRestore();
  });

  function resetFixture(count: number) {
    clearHmrWorkspaceState();
    native.resetAgentState.mockReset();
    const snapshot = parkedProjectSnapshot("sess-1");
    snapshot.workspaceId = "default";
    snapshot.sessions = Object.fromEntries(Array.from({ length: count }, (_, index) => {
      const id = `sess-${index + 1}`;
      return [id, { ...snapshot.sessions["sess-1"], id, workspaceId: "default", backendSessionId: `backend-${index + 1}` }];
    }));
    const paneLayout = snapshot.layout.layoutsByTabId["tab-r"];
    paneLayout.sessionIdsByLeafId = Object.fromEntries(
      Object.keys(snapshot.sessions).map((id, index) => [`leaf-${index}`, id]),
    );
    paneLayout.activeLeafId = "leaf-0";
    paneLayout.root = { type: "leaf", leafId: "leaf-0" };
    for (let index = 1; index < count; index++) {
      paneLayout.root = {
        type: "split", direction: "horizontal", ratio: 0.5,
        first: paneLayout.root, second: { type: "leaf", leafId: `leaf-${index}` },
      };
    }
    snapshot.activityBySessionId = Object.fromEntries(Object.keys(snapshot.sessions).map((id) => [
      id, { state: "waiting", title: "Claude", isAgent: true, seen: false },
    ]));
    const hook = renderHook(() => realUseWorkspaceStore({
      workspaceId: "default",
      services: {
        ensureTerminalEvents: async () => {},
        spawnTerminal: vi.fn(), getTerminalCwd: vi.fn(), closeTerminal: vi.fn(), waitForTerminalExit: vi.fn(),
      },
    }));
    act(() => hook.result.current.restoreWorkspace(snapshot));
    return hook;
  }

  it.each([false, true])("manual reset outcome store rejection propagates (grouped=%s)", async (grouped) => {
    const hook = resetFixture(grouped ? 3 : 1);
    const failure = { code: "IPC_UNAVAILABLE", message: "offline" };
    let reject!: (reason: unknown) => void;
    const pending = new Promise<void>((_resolve, fail) => { reject = fail; });
    native.resetAgentState.mockImplementation((id) => id === "backend-1" ? pending : Promise.resolve());
    let outcome!: Promise<PromiseSettledResult<void>[]>;
    act(() => {
      outcome = Promise.allSettled([grouped
        ? hook.result.current.resetWorktreeAgentState("/repo/other")
        : hook.result.current.resetAgentState("sess-1")]);
    });
    const retainedWhilePending = hook.result.current.state.activityBySessionId?.["sess-1"];
    let settled!: PromiseSettledResult<void>[];
    await act(async () => { reject(failure); settled = await outcome; });
    expect(settled[0].status).toBe("rejected");
    expect(retainedWhilePending?.state).toBe("waiting");
    expect(hook.result.current.state.activityBySessionId?.["sess-1"]?.state).toBe("waiting");
    if (grouped) {
      if (settled[0].status === "rejected") {
        expect(settled[0].reason.results).toEqual([
          { sessionId: "sess-1", status: "rejected", reason: failure },
          { sessionId: "sess-2", status: "fulfilled", value: undefined },
          { sessionId: "sess-3", status: "fulfilled", value: undefined },
        ]);
      }
      expect(native.resetAgentState.mock.calls.map(([id]) => id)).toEqual(["backend-1", "backend-2", "backend-3"]);
      expect(hook.result.current.state.activityBySessionId?.["sess-2"]).toBeUndefined();
      expect(hook.result.current.state.activityBySessionId?.["sess-3"]).toBeUndefined();
    } else if (settled[0].status === "rejected") {
      expect(settled[0].reason).toBe(failure);
    }
  });

  it.each([
    ["tab", 1, 0], ["tab", 1, 1], ["tab", 3, 1], ["tab", 3, 3], ["tab", 3, 0],
    ["worktree", 1, 0], ["worktree", 1, 1], ["worktree", 3, 1], ["worktree", 3, 3], ["worktree", 3, 0],
  ] as const)("manual reset outcome routes %s notifications (%i sessions, %i failures)", async (surface, count, failures) => {
    const hook = resetFixture(count);
    const original = storeSpy.getMockImplementation();
    storeSpy.mockImplementation((options: { workspaceId: string }) => ({
      ...original(options), state: hook.result.current.state,
      resetAgentState: hook.result.current.resetAgentState,
      resetWorktreeAgentState: hook.result.current.resetWorktreeAgentState,
    }));
    let resolve!: () => void;
    const gate = new Promise<void>((done) => { resolve = done; });
    native.resetAgentState.mockImplementation(async (id) => {
      await gate;
      if (Number(id.split("-")[1]) <= failures) throw { code: "IPC_UNAVAILABLE", message: "offline" };
    });
    const success = vi.spyOn(toast, "success").mockReturnValue("success");
    const error = vi.spyOn(toast, "error").mockReturnValue("error");
    await act(async () => { render(<App />); });
    let operation!: Promise<void>;
    act(() => {
      operation = surface === "tab"
        ? terminalProps.onResetAgentState!("tab-r")
        : sidebarProps.onResetAgentState!(hook.result.current.state.worktrees[0]);
    });
    expect(success).not.toHaveBeenCalled();
    expect(error).not.toHaveBeenCalled();
    await act(async () => { resolve(); await operation; });
    expect(success).toHaveBeenCalledTimes(failures === 0 ? 1 : 0);
    expect(error).toHaveBeenCalledTimes(failures === 0 ? 0 : 1);
    expect(native.resetAgentState).toHaveBeenCalledTimes(count);
    for (let index = 1; index <= count; index++) {
      expect(Boolean(hook.result.current.state.activityBySessionId?.[`sess-${index}`])).toBe(index <= failures);
      expect(hook.result.current.state.sessions[`sess-${index}`].backendSessionId).toBe(`backend-${index}`);
    }
  });

  it("reports window presence and active session to Rust via observeAttention on native focus once per focus event", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    vi.spyOn(document, "hasFocus").mockReturnValue(false);

    await act(async () => { render(<App />); });
    await nativeFocusTrackingReady;

    expect(native.observeAttention).toHaveBeenCalledWith({
      windowLabel: "main",
      activityMode: "worktrees",
      activeSessionRef: "local:backend-sess-1",
      interactedAtMs: null,
    });

    native.observeAttention.mockClear();
    await act(async () => {
      nativeFocusChanged?.({ payload: true });
    });

    expect(native.observeAttention).toHaveBeenCalledTimes(1);
    expect(native.observeAttention).toHaveBeenCalledWith({
      windowLabel: "main",
      activityMode: "worktrees",
      activeSessionRef: "local:backend-sess-1",
      interactedAtMs: expect.any(Number),
    });
  });

  it("keeps reporting the session in front of the user as observed once its shell has ended", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    const original = storeSpy.getMockImplementation();
    storeSpy.mockImplementation((options: { workspaceId: string }) => {
      const store = original(options);
      const ended = {
        ...store.state.sessions["sess-1"],
        backendSessionId: null,
        lastBackendSessionId: "backend-sess-1",
        lifecycle: "exited",
      };
      return { ...store, state: { ...store.state, sessions: { ...store.state.sessions, "sess-1": ended } } };
    });

    await act(async () => { render(<App />); });

    expect(native.observeAttention).toHaveBeenLastCalledWith(
      expect.objectContaining({ activeSessionRef: "local:backend-sess-1" }),
    );
  });

  it("starts DAG subscriptions when the registered project list is remote-only", async () => {
    const dagBridge = await import("./lib/tauri");
    const pairedWorkspace = `daemon:${"a".repeat(64)}`;
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([
      { workspaceId: "ssh:build:dag", repoRoot: "/srv/dag", target: { kind: "ssh", hostId: "build" } },
      { workspaceId: pairedWorkspace, repoRoot: "/srv/paired-dag", remoteWorkspaceId: "remote-dag", target: { kind: "pairedDaemon", hostId: "host" } },
    ]));
    await act(async () => { render(<App />); });
    expect(dagBridge.watchDagSshProject).toHaveBeenCalledWith("ssh:build:dag", "/srv/dag");
    expect(dagBridge.watchDagPairedProject).toHaveBeenCalledWith(pairedWorkspace, "/srv/paired-dag");
  });

  describe("supervisor panel navigation and the collapsed badge", () => {
    const openBackendIds: Record<string, string> = { "default/sess-1": "backend-sess-1", "other/sess-remote": "backend-other" };
    const backendOf = (workspaceId: string, sessionId: string) =>
      openBackendIds[`${workspaceId}/${sessionId}`] ?? `backend-gone-${workspaceId}-${sessionId}`;
    const clickRow = async (workspaceId: string, sessionId: string) => {
      await act(async () => { sidebarProps.onFocusSupervisorSession!(`mac:${backendOf(workspaceId, sessionId)}`); });
    };

    it("focuses the pane behind a clicked panel row", async () => {
      await act(async () => { render(<App />); });
      await clickRow("default", "sess-1");
      expect(dispatchWorkspaceAction).toHaveBeenCalledWith({ type: "FOCUS_EXISTING_SESSION", sessionId: "sess-1" });
      expect(paneFlashSessions()).toEqual(["sess-1"]);
    });

    it.each([ ["ghost", "sess-1"], ["default", "closed"], ["other", "closed"] ])(
      "does not navigate when target %s/%s is gone", async (workspaceId, sessionId) => {
        seedTwoProjects();
        setWorkspaceSnapshot("other", parkedProjectSnapshot(null));
        await act(async () => { render(<App />); });
        dispatchWorkspaceAction.mockClear();
        await clickRow(workspaceId, sessionId);
        expect(dispatchWorkspaceAction).not.toHaveBeenCalled();
        expect(paneFlashSessions()).toEqual([]);
      },
    );

    it("attaches a local daemon session that no pane shows as the active tab", async () => {
      native.listTerminalSessions.mockResolvedValue([{ sessionId: "backend-new", worktreePath: null, running: true }]);
      const info = vi.spyOn(toast, "info");
      seedTwoProjects();
      await act(async () => { render(<App />); });
      await waitFor(() => expect(getWorkspaceRestoreStatus("default")).toBe("restored"));
      await act(async () => { sidebarProps.onFocusSupervisorSession!("local:backend-new"); });
      await waitFor(() => expect(adoptBackendSession).toHaveBeenCalledTimes(1));
      expect(adoptBackendSession).toHaveBeenCalledWith(
        expect.objectContaining({ path: expect.any(String) }),
        expect.objectContaining({ sessionId: "backend-new" }),
        undefined,
        { activate: true },
      );
      expect(info).not.toHaveBeenCalledWith("That session is not open on this computer");
      info.mockRestore();
    });

    it("keeps the dead end for another computer's session that no pane shows", async () => {
      const info = vi.spyOn(toast, "info");
      await act(async () => { render(<App />); });
      await act(async () => { sidebarProps.onFocusSupervisorSession!("mac:backend-elsewhere"); });
      expect(info).toHaveBeenCalledWith("That session is not open on this computer");
      expect(adoptBackendSession).not.toHaveBeenCalled();
      info.mockRestore();
    });

    it("says a project must be open instead of waiting when no worktree can hold the tab", async () => {
      seedTwoProjects();
      setWorkspaceSnapshot("default", { ...parkedProjectSnapshot(null), workspaceId: "default", worktrees: [], activeWorktreePath: null });
      native.listTerminalSessions.mockResolvedValue([{ sessionId: "backend-new", worktreePath: null, running: true }]);
      const info = vi.spyOn(toast, "info");
      await act(async () => { render(<App />); });
      await act(async () => { sidebarProps.onFocusSupervisorSession!("local:backend-new"); });
      expect(info).toHaveBeenCalledWith("Open a project to show this session");
      expect(adoptBackendSession).not.toHaveBeenCalled();
      info.mockRestore();
    });

    it("opens a project of this computer for a local session instead of the SSH project", async () => {
      localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([
        { workspaceId: "default", repoRoot: ".", gitRoot: null },
        { workspaceId: "ssh:build:orca", repoRoot: "/srv/orca", target: { kind: "ssh", hostId: "build" } },
      ]));
      localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "ssh:build:orca");
      native.listTerminalSessions.mockResolvedValue([{ sessionId: "backend-new", worktreePath: null, running: true }]);
      const info = vi.spyOn(toast, "info");
      await act(async () => { render(<App />); });
      await act(async () => { sidebarProps.onFocusSupervisorSession!("local:backend-new"); });
      // placePane: a local session never opens in the SSH project; the local project is opened for it.
      expect(info).toHaveBeenCalledWith("Opening this session…");
      expect(info).not.toHaveBeenCalledWith("Open a project on this computer to show this session");
      info.mockRestore();
    });

    it("says an exited session is no longer running, not that it was moved", async () => {
      native.listTerminalSessions.mockResolvedValue([{ sessionId: "backend-new", worktreePath: null, running: false }]);
      const warning = vi.spyOn(toast, "warning");
      seedTwoProjects();
      await act(async () => { render(<App />); });
      await waitFor(() => expect(getWorkspaceRestoreStatus("default")).toBe("restored"));
      await act(async () => { sidebarProps.onFocusSupervisorSession!("local:backend-new"); });
      await waitFor(() => expect(warning).toHaveBeenCalledWith("That session is no longer running."));
      expect(warning).not.toHaveBeenCalledWith("A terminal moved to this window is no longer running.");
      expect(adoptBackendSession).not.toHaveBeenCalled();
      warning.mockRestore();
    });

    it("focuses a cross-project row after the target workspace mounts", async () => {
      seedTwoProjects();
      setWorkspaceSnapshot("other", parkedProjectSnapshot("sess-remote"));
      await act(async () => { render(<App />); });
      await clickRow("other", "sess-remote");
      expect(localStorage.getItem(ACTIVE_PROJECT_STORAGE_KEY)).toBe("other");
      expect(dispatchWorkspaceAction).toHaveBeenCalledWith({ type: "FOCUS_EXISTING_SESSION", sessionId: "sess-remote" });
    });

    it("does not focus a cross-project row that closed while its workspace was mounting", async () => {
      seedTwoProjects();
      setWorkspaceSnapshot("other", parkedProjectSnapshot("sess-remote"));
      await act(async () => { render(<App />); });
      const original = storeSpy.getMockImplementation();
      let changed = false;
      storeSpy.mockImplementation((options: { workspaceId: string }) => {
        if (options.workspaceId === "other" && !changed) {
          changed = true;
          setWorkspaceSnapshot("other", parkedProjectSnapshot(null));
        }
        return original(options);
      });
      dispatchWorkspaceAction.mockClear();
      await clickRow("other", "sess-remote");
      expect(changed).toBe(true);
      expect(dispatchWorkspaceAction).not.toHaveBeenCalled();
    });

    it("mounts the Supervisor panel as the sidebar and offers no Inbox state", async () => {
      const view = render(<App />);
      expect(typeof sidebarProps.onFocusSupervisorSession).toBe("function");
      expect(sidebarProps.attention).toBeUndefined();
      expect(view.queryByTestId("attention-inbox")).toBeNull();
    });

    it("hands the sidebar the AttentionSnapshot inbox count for its Inbox button", async () => {
      native.isTauriRuntime.mockReturnValue(true);
      render(<App />);
      await waitFor(() => expect(attentionSnapshotListener).not.toBeNull());

      act(() => {
        attentionSnapshotListener?.(snapshotWithCounts({ inboxStage: 2, inboxCenter: 1 }, 2));
      });

      expect(sidebarProps.inboxCount).toBe(3);
    });

    it("reveals the collapsed sidebar with the notifications shortcut instead of opening an inbox", async () => {
      const isMac = isMacShortcutPlatform();
      const view = render(<App />);
      const key = (code: string, shift: boolean) => act(() => {
        window.dispatchEvent(new KeyboardEvent("keydown", {
          key: code.slice(-1).toLowerCase(), code, metaKey: isMac, ctrlKey: !isMac, shiftKey: shift, bubbles: true, cancelable: true,
        }));
      });
      key("KeyB", false);
      expect(view.queryByTestId("mock-sidebar")).toBeNull();

      key("KeyI", true);
      expect(view.getByTestId("desktop-supervisor-workspace")).toBeInTheDocument();

      key("KeyI", true);
      expect(view.getByTestId("desktop-supervisor-workspace")).toBeInTheDocument();
    });

    const collapse = () => act(() => {
      const isMac = isMacShortcutPlatform();
      window.dispatchEvent(new KeyboardEvent("keydown", {
        key: "b", code: "KeyB", metaKey: isMac, ctrlKey: !isMac, bubbles: true, cancelable: true,
      }));
    });

    it("counts attention.counts.supervisorNeedsYou on the Activity Bar and opens the Supervisor workspace from it", async () => {
      native.isTauriRuntime.mockReturnValue(true);
      const view = render(<App />);
      await waitFor(() => expect(attentionSnapshotListener).not.toBeNull());
      act(() => {
        attentionSnapshotListener?.(snapshotWithCounts({ supervisorNeedsYou: 2 }, 3));
      });
      collapse();
      expect(view.queryByTestId("mock-sidebar")).toBeNull();
      expect(view.getByTestId("collapsed-attention-badge")).toHaveTextContent("2");

      fireEvent.click(view.getByRole("tab", { name: "Supervisor" }));

      expect(view.getByTestId("desktop-supervisor-workspace")).toBeInTheDocument();
    });

    it("writes no per-desktop notification history to storage", async () => {
      await act(async () => { render(<App />); });
      window.dispatchEvent(new Event("pagehide"));
      const keys = Array.from({ length: localStorage.length }, (_, i) => localStorage.key(i) ?? "");
      expect(keys.filter((key) => key.includes("notifications.history"))).toEqual([]);
    });
  });

  describe("attention_navigate routing", () => {
    it("registers attention_navigate listener, signals readiness, and navigates on session target", async () => {
      native.isTauriRuntime.mockReturnValue(true);
      await act(async () => { render(<App />); });
      await waitFor(() => expect(attentionNavigateListener).not.toBeNull());
      expect(native.markAttentionNavigationReady).toHaveBeenCalledTimes(1);

      dispatchWorkspaceAction.mockClear();
      await act(async () => {
        attentionNavigateListener?.({
          type: "session",
          hostId: "local",
          backendSessionId: "backend-sess-1",
          workspaceHint: "default",
        });
      });

      expect(native.dispatchAttentionAction).toHaveBeenCalledWith({
        type: "acknowledge",
        key: { type: "session", hostId: "local", backendSessionId: "backend-sess-1" },
      });
      expect(dispatchWorkspaceAction).toHaveBeenCalledWith({
        type: "FOCUS_EXISTING_SESSION",
        sessionId: "sess-1",
      });
      expect(paneFlashSessions()).toContain("sess-1");
    });

    it("switches to a parked project and focuses its target after the workspace mounts", async () => {
      native.isTauriRuntime.mockReturnValue(true);
      seedTwoProjects();
      setWorkspaceSnapshot("other", parkedProjectSnapshot("sess-remote"));
      await act(async () => { render(<App />); });
      await waitFor(() => expect(attentionNavigateListener).not.toBeNull());

      await act(async () => {
        attentionNavigateListener?.({
          type: "session",
          hostId: "local",
          backendSessionId: "backend-other",
          workspaceHint: "other",
        });
      });

      expect(localStorage.getItem(ACTIVE_PROJECT_STORAGE_KEY)).toBe("other");
      expect(dispatchWorkspaceAction).toHaveBeenCalledWith({
        type: "FOCUS_EXISTING_SESSION",
        sessionId: "sess-remote",
      });
    });

    it("routes mail navigation target to Mail mode and acknowledges the key", async () => {
      native.isTauriRuntime.mockReturnValue(true);
      const view = render(<App />);
      await waitFor(() => expect(attentionNavigateListener).not.toBeNull());

      await act(async () => {
        attentionNavigateListener?.({
          type: "mail",
          accountId: "acc-1",
          emailId: "msg-42",
        });
      });

      expect(native.dispatchAttentionAction).toHaveBeenCalledWith({
        type: "acknowledge",
        key: { type: "mail", accountId: "acc-1", emailId: "msg-42" },
      });
      expect(view.getByRole("tab", { name: "Mail" })).toHaveAttribute("aria-selected", "true");
    });
  });
});
