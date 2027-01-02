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
  (window as any).__TAURI_EVENT_PLUGIN_INTERNALS__ = {
    unregisterListener: () => {},
  };
}

// This file exercises the macOS shortcut contract. Its detector reads navigator.platform and
// navigator.userAgent together, and jsdom's user agent interpolates the real process.platform
// ("win32" on a Windows runner), which the classifier tests before Mac - so platform alone left
// the fixture split across hosts and Cmd chords stopped matching. process.platform is left alone
// so the nested Windows cases keep their own override.
const originalNavigatorPlatform = Object.getOwnPropertyDescriptor(globalThis.navigator, "platform");
const originalNavigatorUserAgent = Object.getOwnPropertyDescriptor(globalThis.navigator, "userAgent");
Object.defineProperty(globalThis.navigator, "platform", {
  configurable: true,
  value: "MacIntel",
});
Object.defineProperty(globalThis.navigator, "userAgent", {
  configurable: true,
  value: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko)",
});

const { readFileSync } = await import("node:fs");
const { resolve } = await import("node:path");

const { act, cleanup, fireEvent, render, renderHook, screen, waitFor, within } = await import("@testing-library/react");
const { afterAll, afterEach, beforeEach, describe, expect, it, vi } = await import("vitest");
await import("./test/setup");
// Both are inherited accessors with no own property, so absence must restore by deletion.
afterAll(() => {
  for (const [key, descriptor] of [
    ["platform", originalNavigatorPlatform],
    ["userAgent", originalNavigatorUserAgent],
  ] as const) {
    if (descriptor) Object.defineProperty(globalThis.navigator, key, descriptor);
    else Reflect.deleteProperty(globalThis.navigator, key);
  }
});
import type { LayoutState, PersistedWorkspaceSession, RegisteredProject, TabPaneLayout, Worktree } from "./lib/types";
import type { TerminalActivity } from "./lib/activity";
import { createLayoutState } from "./state/layout";
import { clearWorkspaceSnapshot, getWorkspaceSnapshot, setWorkspaceSnapshot } from "./state/workspaceSnapshotCache";

const { saveBrowserSettings } = await import("./lib/browserSettings");
const { saveAgentSettings } = await import("./lib/agentsSettings");
const {
  ACTIVE_PROJECT_STORAGE_KEY,
  PROJECTS_STORAGE_KEY,
  SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY,
  SIDEBAR_OPEN_STORAGE_KEY,
  SIDEBAR_SHOW_WORKTREES_STORAGE_KEY,
  SIDEBAR_WORKTREE_ORDER_STORAGE_KEY,
} = await import("./lib/storageKeys");

const native = {
  createWorktree: vi.fn(),
  getWorktreeSettings: vi.fn(),
  setWorktreeSettings: vi.fn(),
  getWorktreeStatus: vi.fn(),
  getInitialProject: vi.fn().mockResolvedValue({ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite" }),
  listProjectRefs: vi.fn(),
  listWorktrees: vi.fn().mockResolvedValue([]),
  registerProject: vi.fn(),
  syncDesktopLocalProjects: vi.fn().mockResolvedValue(undefined),
  closeProjectSessions: vi.fn(async (_request: { workspaceId: string }) => undefined),
  projectCloseSessionsSupported: vi.fn(async () => true),
  syncDesktopSidebar: vi.fn().mockResolvedValue(1),
  signalTerminal: vi.fn(),
  saveSession: vi.fn().mockResolvedValue(undefined),
  openNewWindow: vi.fn().mockResolvedValue("ws-clone"),
  isPrimaryWindow: vi.fn(() => true),
  onWorkspaceLayoutChanged: vi.fn<typeof import("./lib/tauri").onWorkspaceLayoutChanged>(async () => () => undefined),
  layoutGet: vi.fn<typeof import("./lib/tauri").layoutGet>(async () => { throw new Error("no document"); }),
  loadSession: vi.fn().mockResolvedValue(null),
  clearSession: vi.fn().mockResolvedValue(undefined),
  listTerminalSessions: vi.fn().mockResolvedValue([]),
  spawnTerminal: vi.fn().mockResolvedValue("mock-spawn-id"),
  spawnTerminalDetailed: vi.fn().mockImplementation(async (req) => ({ sessionId: "mock-backend-id", daemonEpoch: "mock-epoch", session: { cwd: req.cwd } })),
  describeTerminal: vi.fn(async () => null as Awaited<ReturnType<typeof import("./lib/tauri").describeTerminal>>),
  discoverAgentProviderSession: vi.fn(async () => null as string | null),
  detectAgents: vi.fn().mockResolvedValue([]),
  writeTerminal: vi.fn().mockResolvedValue(undefined),
  isTauriRuntime: vi.fn(() => true),
  onNewTerminalTabMenu: vi.fn(),
  onNewWindowMenu: vi.fn(),
  onCloseTabMenu: vi.fn(),
  onSelectWorktreeMenu: vi.fn(),
  onSelectTabMenu: vi.fn().mockResolvedValue(() => {}),
  onNextTabMenu: vi.fn().mockResolvedValue(() => {}),
  onPrevTabMenu: vi.fn().mockResolvedValue(() => {}),
  onSplitRightMenu: vi.fn().mockResolvedValue(() => {}),
  onSplitDownMenu: vi.fn().mockResolvedValue(() => {}),
  onCommandPaletteMenu: vi.fn().mockResolvedValue(() => {}),
  onToggleSidebarMenu: vi.fn().mockResolvedValue(() => {}),
  onOpenSettingsMenu: vi.fn().mockResolvedValue(() => {}),
  onSelectActivityModeMenu: vi.fn().mockResolvedValue(() => {}),
  selectWorktreeMenuHandler: null as ((digit: number) => void) | null,
  onTerminalLifecycle: vi.fn().mockResolvedValue(() => {}),
  onTerminalOutput: vi.fn().mockResolvedValue(() => {}),
  menuHandler: null as null | (() => void),
  closeMenuHandler: null as null | (() => void),
  publishFocusedTerminal: vi.fn().mockResolvedValue(undefined),
  observeAttention: vi.fn().mockResolvedValue(undefined),
  dispatchAttentionAction: vi.fn().mockResolvedValue(undefined),
  getAttentionSnapshot: vi.fn().mockResolvedValue({
    revision: 0,
    items: [],
    stage: [],
    center: [],
    counts: { dockBadge: 0, trayCount: 0, inboxStage: 0, inboxCenter: 0, supervisorNeedsYou: 0, worktreesBadge: 0, mailBadge: 0 },
    chattyPrompt: null,
    mutedSessions: [],
  }),
  onAttentionSnapshotUpdated: vi.fn().mockResolvedValue(() => {}),
  onAttentionNavigate: vi.fn().mockResolvedValue(() => {}),
  markAttentionNavigationReady: vi.fn().mockResolvedValue(undefined),
  onNotificationSettingsChanged: vi.fn().mockResolvedValue(() => {}),
  getNotificationSettings: vi.fn().mockResolvedValue({}),
  setNotificationSettings: vi.fn(async (s: unknown) => s),
  onRemoteSelectionRequested: vi.fn(),
  remoteSelectionHandler: null as null | ((payload: any) => void),
  getSystemPermissionsStatus: vi.fn(async () => ({
    platform: "web",
    allGranted: true,
    fullDiskAccess: { status: "unsupported", granted: false, canRequest: false, description: "" },
    accessibility: { status: "unsupported", granted: false, canRequest: false, description: "" },
    notifications: { status: "unsupported", granted: false, canRequest: false, description: "" },
  })),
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
  getGitHubStarStatus: vi.fn(async () => ({ starred: true, reason: null })),
  starFerryxRepository: vi.fn(async () => undefined),
};

const updater = {
  check: vi.fn(),
  startUpdatePolling: vi.fn(),
  stopUpdatePolling: vi.fn(),
};

const defaultTabPaneLayout: TabPaneLayout = {
  root: { type: "leaf", leafId: "leaf-1" },
  activeLeafId: "leaf-1",
  expandedLeafId: null,
  sessionIdsByLeafId: { "leaf-1": "sess-1" },
};

const workspace = {
  activateTab: vi.fn(),
  activatePrimary: vi.fn(),
  closeTab: vi.fn().mockResolvedValue(undefined),
  splitPane: vi.fn().mockResolvedValue(undefined),
  closePane: vi.fn().mockResolvedValue(undefined),
  focusPane: vi.fn(),
  setPaneRatio: vi.fn(),
  swapPanes: vi.fn(),
  ensureTabForWorktree: vi.fn().mockResolvedValue(undefined),
  ensureTabForNewWorktree: vi.fn().mockResolvedValue({ tabId: "tab-setup", createdBackendSessionId: "setup-backend", typeSetupCommand: false }),
  ensureSessionBackends: vi.fn().mockResolvedValue(undefined),
  openTab: vi.fn(),
  refreshWorktrees: vi.fn(),
  syncWorktrees: vi.fn(),
  markWorktreeDeleted: vi.fn(),
  killSession: vi.fn(),
  restoreWorkspace: vi.fn(),
  createBrowserTab: vi.fn().mockResolvedValue("browser-tab-1"),
  adoptBrowserSession: vi.fn().mockReturnValue("adopted-tab-1"),
  dispatchWorkspaceAction: vi.fn(),
  reportRuntimeError: vi.fn(),
  runtimeError: null as { code: string; message: string; details: Record<string, unknown> } | null,
  storeState: {
    activeWorktreePath: "/repo/main" as string | null,
    layout: {
      activeTabId: "tab-1",
      layoutsByTabId: {
        "tab-1": defaultTabPaneLayout,
      },
      tabs: [
        { id: "tab-1", kind: "terminal", label: "main", sessionId: "sess-1" },
        { id: "tab-2", label: "feature", sessionId: "sess-2" },
        { id: "tab-3", label: "bugfix", sessionId: "sess-3" },
        { id: "tab-4", label: "docs", sessionId: "sess-4" },
      ],
    },
    worktreeLayouts: undefined as Record<string, LayoutState> | undefined,
    sessions: {
      "sess-1": { id: "sess-1", cwd: "/repo/main" },
      "sess-2": { id: "sess-2", cwd: "/repo/feature" },
      "sess-3": { id: "sess-3", cwd: "/repo/bugfix" },
      "sess-4": { id: "sess-4", cwd: "/repo/docs" },
    },
    worktrees: [
      { path: "/repo/main", branch: "refs/heads/main" },
      { path: "/repo/feature", branch: "refs/heads/feature" },
      { path: "/repo/bugfix", branch: "refs/heads/bugfix" },
      { path: "/repo/docs", branch: "refs/heads/docs" },
    ] as Array<{ path: string; branch: string | null }>,
    activityBySessionId: {} as Record<string, TerminalActivity>,
  },
};

const exitApp = vi.fn(async (_code?: number) => undefined);
vi.mock("@tauri-apps/plugin-process", () => ({ exit: (code?: number) => exitApp(code), relaunch: vi.fn() }));

vi.mock("./lib/windowIdentity", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./lib/windowIdentity")>()),
  isPrimaryWindow: native.isPrimaryWindow,
}));

vi.mock("./lib/tauri", () => ({
  listWorkspaceActions: vi.fn(async () => ({ version: 1, actions: [], rootPath: "", sourcePath: null, digest: null })),
  onPairedSessionNotSent: vi.fn(async () => () => undefined),
  workspaceViewGet: vi.fn(async () => null),
  // The checkpoints popover takes these when its module loads.
  listWorktreeCheckpoints: vi.fn(async () => []),
  createWorktreeCheckpoint: vi.fn(),
  restoreWorktreeCheckpoint: vi.fn(),
  deleteWorktreeCheckpoint: vi.fn(),
  onPairedHostPanesChanged: vi.fn(async () => () => undefined),
  onWorkspaceLayoutChanged: native.onWorkspaceLayoutChanged,
  layoutGet: native.layoutGet,
  onPairedCloseRefused: vi.fn(async () => () => {}),
  isDemoMode: vi.fn(async () => false),
  listExternalWorktrees: vi.fn(async () => []),
  discardWindowSession: vi.fn(async () => undefined),
  loadClosedWindowSession: vi.fn(async () => null),
  claimClosedWindowSessions: vi.fn(async () => []),
  onWindowSessionsOrphaned: vi.fn(async () => () => undefined),
  reportDesktopWindowFocus: vi.fn(async () => undefined),
  onSessionCorrupted: vi.fn(async () => () => undefined),
  onWindowSessionsAdopt: vi.fn(async () => () => undefined),
  takePendingWindowAdoptions: vi.fn(async () => []),
  moveSessionsToWindow: vi.fn(async () => ({ targetLabel: "ws-new", moved: [], skipped: [], queued: false })),
  listAppWindows: vi.fn(async () => []),
  openNewWindow: native.openNewWindow,
  DEFAULT_WORKSPACE_ID: "default",
  DEFAULT_TERMINAL_FONT_STACK: "monospace",
  listenDagRunUpdated: vi.fn(() => Promise.resolve(() => undefined)),
  listenDagWatchStatus: vi.fn(() => Promise.resolve(() => undefined)),
  watchDagProject: vi.fn((projectPath: string) => Promise.resolve({ projectPath, runs: [] })),
  watchDagSshProject: vi.fn((workspaceId: string, path: string) => Promise.resolve({ projectPath: `ssh:${workspaceId}:${path}`, runs: [] })),
  watchDagPairedProject: vi.fn((workspaceId: string, path: string) => Promise.resolve({ projectPath: `paired:${workspaceId}:${path}`, runs: [] })),
  unwatchDagProject: vi.fn(async () => undefined),
  discoverDagWatchRoots: vi.fn(() => Promise.resolve([])),
  getTerminalPreferences: () => Promise.resolve({}),
  getAccountEnrollmentStatus: vi.fn(async () => ({ enrolled: false, accountOrigin: null, enrolledAt: null })),
  listRemoteDevices: vi.fn(async () => []),
  getRemoteStatus: vi.fn(async () => ({ enabled: false, mode: "off" as const, port: 43821, boundAddress: null, localIp: null, relayUrl: null })),
  // cc88ddc2 adds account enrollment to the lazily loaded welcome wizard.
  enrollThisMachine: vi.fn(async () => ({ enrolled: true, accountOrigin: "https://account.test", enrolledAt: 1 })),
  createWorktree: native.createWorktree,
  getWorktreeSettings: native.getWorktreeSettings,
  setWorktreeSettings: native.setWorktreeSettings,
  getWorktreeStatus: native.getWorktreeStatus,
  previewWorktreeDelete: vi.fn(),
  deleteWorktree: vi.fn(),
  deleteWorktreeDestructive: vi.fn(),
  unregisterProject: vi.fn(async () => undefined),
  closeProjectSessions: native.closeProjectSessions,
  projectCloseSessionsSupported: native.projectCloseSessionsSupported,
  getInitialProject: native.getInitialProject,
  getSystemPermissionsStatus: native.getSystemPermissionsStatus,
  getCliLauncherStatus: native.getCliLauncherStatus,
  getNotificationPermissionStatus: vi.fn(async () => ({ authorization: "authorized" as const })),
  installCliLauncher: native.installCliLauncher,
  getGitHubStarStatus: native.getGitHubStarStatus,
  starFerryxRepository: native.starFerryxRepository,
  listProjectRefs: native.listProjectRefs,
  listWorktrees: native.listWorktrees,
  registerProject: native.registerProject,
  syncDesktopLocalProjects: native.syncDesktopLocalProjects,
  syncDesktopSidebar: native.syncDesktopSidebar,
  signalTerminal: native.signalTerminal,
  saveSession: native.saveSession,
  loadSession: native.loadSession,
  clearSession: native.clearSession,
  listTerminalSessions: native.listTerminalSessions,
  listTerminalInventory: native.listTerminalSessions,
  getHostBootTimeMs: vi.fn(async () => null),
  spawnTerminal: native.spawnTerminal,
  spawnTerminalsBatch: vi.fn(async () => []),
  spawnTerminalDetailed: native.spawnTerminalDetailed,
  describeTerminal: native.describeTerminal,
  closeTerminal: vi.fn(async () => undefined),
  attachTerminal: vi.fn(async () => undefined),
  getTerminalCwd: vi.fn(),
  resizeTerminal: vi.fn(),
  waitForTerminalExit: vi.fn(),
  discoverAgentProviderSession: native.discoverAgentProviderSession,
  detectAgents: native.detectAgents,
  writeTerminal: native.writeTerminal,
  isTauriRuntime: native.isTauriRuntime,
  onNewTerminalTabMenu: native.onNewTerminalTabMenu,
  onNewWindowMenu: native.onNewWindowMenu,
  onCloseTabMenu: native.onCloseTabMenu,
  onSelectWorktreeMenu: native.onSelectWorktreeMenu,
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
  onTerminalLifecycle: native.onTerminalLifecycle,
  onTerminalOutput: native.onTerminalOutput,
  onTerminalRemoteStatus: vi.fn(async () => () => undefined),
  publishFocusedTerminal: native.publishFocusedTerminal,
  observeAttention: native.observeAttention,
  dispatchAttentionAction: native.dispatchAttentionAction,
  getAttentionSnapshot: native.getAttentionSnapshot,
  onAttentionSnapshotUpdated: native.onAttentionSnapshotUpdated,
  onAttentionNavigate: native.onAttentionNavigate,
  markAttentionNavigationReady: native.markAttentionNavigationReady,
  onNotificationSettingsChanged: native.onNotificationSettingsChanged,
  getNotificationSettings: native.getNotificationSettings,
  setNotificationSettings: native.setNotificationSettings,
  onRemoteSelectionRequested: native.onRemoteSelectionRequested,
  onNativeTerminalAgentState: vi.fn(async () => () => {}),
  onNativeTerminalBell: vi.fn(async () => () => {}),
  onNativeTerminalFocus: vi.fn(async () => () => {}),
  onNativeTerminalTitle: vi.fn(async () => () => {}),
  // Overlay input ownership reaches the host through this bridge; the App shell mounts
  // the visibility provider, so the mock must expose it or every App render throws.
  setNativeTerminalDomOverlayInput: vi.fn(async () => undefined),
  onWorktreeChanged: vi.fn(async () => () => {}),
  bootTrace: vi.fn(async () => undefined),
  toIpcError: (error: unknown) => error,
  isStructuredIpcError: (_error: unknown) => false,
  getSupervisorPanel: vi.fn(async () => ({ decisions: [], handling: [], sessions: [], log: [], rules: [], paused: false, setupRequired: true })),
  onSupervisorPanelEvent: vi.fn(async () => () => undefined),
  // Team-machine desktop APIs: the summon hotkey registers once on mount, and the panel's
  // triage port sends through agent-control team ops.
  setGlobalHotkey: vi.fn(async () => ({ status: "unbound" as const })),
  agentControlTeam: vi.fn(async () => ({})),
}));

vi.mock("./lib/updater", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./lib/updater")>();
  return {
    ...actual,
    startUpdatePolling: (...args: Parameters<typeof actual.startUpdatePolling>) => {
      updater.startUpdatePolling(...args);
      const stop = actual.startUpdatePolling(...args);
      return () => {
        stop();
        updater.stopUpdatePolling();
      };
    },
  };
});

const parkedRemoteRecovery = vi.hoisted(() => ({ start: vi.fn((_options: unknown) => vi.fn()) }));
const sidebarProbe = vi.hoisted(() => ({ reorder: null as null | ((orderedWorkspaceIds: string[]) => void) }));
vi.mock("./lib/browserSync", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./lib/browserSync")>()),
  startBrowserSyncBridge: vi.fn(() => () => {}),
}));

vi.mock("./lib/parkedRemoteRecovery", () => ({
  startParkedRemoteRecovery: (options: unknown) => parkedRemoteRecovery.start(options),
}));

const workspaceStoreModule = await import("./state/workspaceStore");
// Captured before any test spies on it: the account tests spawn through the real store.
const realUseWorkspaceStore = workspaceStoreModule.useWorkspaceStore;
const { workspaceActivityDouble } = await import("./test/workspaceActivityDouble");
const { AUTO_RESUME_STAGGER_INTERVAL_MS, MAX_AUTO_RESUME_CANDIDATES } = await import("./lib/agentAutoResume");
let storeSpy: any;

vi.mock("./state/workspaceRuntime", () => ({
  useWorkspaceRuntime: () => ({
    refreshWorktrees: workspace.refreshWorktrees,
    reportRuntimeError: workspace.reportRuntimeError,
    runtimeError: workspace.runtimeError,
  }),
}));

vi.mock("./components/Sidebar", async () => {
  const { sidebarSyncText } = await import("./components/sidebar/sidebarSyncStatus");
  return {
  SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY: "ferryx.sidebar.collapsedProjects",
  Sidebar: ({
    open = true,
    onAddProject,
    onCreateWorktree,
    onRemoveProject,
    onReorderProjects,
    onSelectWorktree,
    onDeleteWorktree,
    onToggle,
    onOpenSettings,
    onOpenHistory,
    projects = [],
    worktrees = [],
    inactiveProjectWorktrees: _inactiveProjectWorktrees,
    emptyWorkspaceIds,
    activeProjectId,
    syncStatus,
  }: {
    open?: boolean;
    onAddProject?: () => void;
    onCreateWorktree: (project?: { workspaceId: string }) => void;
    onRemoveProject?: (project: { workspaceId: string }) => void;
    onReorderProjects?: (orderedWorkspaceIds: string[]) => void;
    onSelectWorktree?: (worktree: { path: string }) => void;
    onDeleteWorktree?: (worktree: { path: string }) => void;
    onToggle?: () => void;
    onOpenSettings?: () => void;
    onOpenHistory?: (project: { workspaceId: string }) => void;
    projects?: Array<{ workspaceId: string; repoRoot?: string; gitRoot?: string | null }>;
    worktrees?: Array<{ path: string }>;
    inactiveProjectWorktrees?: Record<string, Array<{ path: string }>>;
    emptyWorkspaceIds?: readonly string[];
    activeProjectId?: string;
    syncStatus?: import("./components/sidebar/sidebarSyncStatus").SidebarSyncStatus;
  }) => {
    // The real sidebar sends a drag as the project groups' ids in their new order.
    sidebarProbe.reorder = onReorderProjects ?? null;
    return (
    <div data-testid="mock-sidebar" data-open={open} data-empty-workspaces={JSON.stringify(emptyWorkspaceIds)}>
      {syncStatus ? <p data-testid="sidebar-sync-status">{sidebarSyncText(syncStatus)}</p> : null}
      {onToggle ? (
        <button type="button" onClick={onToggle}>
          {open ? "Hide sidebar" : "Show sidebar"}
        </button>
      ) : null}
      {onOpenSettings ? (
        <button type="button" onClick={() => onOpenSettings()}>
          Open settings
        </button>
      ) : null}
      {open ? (
        <>
          <button type="button" onClick={() => onAddProject?.()}>
            Add project
          </button>
          <span>Active project {activeProjectId}</span>
          {/* Mirrors the real nested tree: every project row, with the active project's worktrees under it. */}
          {projects.map((project) => (
            <div key={project.workspaceId}>
              {/* The real project row only opens and closes its group; it never selects anything. */}
              <button type="button">
                Project {project.workspaceId}
              </button>
              {project.repoRoot ? (
                <button type="button" onClick={() => onSelectWorktree?.({ path: project.repoRoot! })}>
                  Root worktree {project.workspaceId}
                </button>
              ) : null}
              {/* Mirrors the real Sidebar: non-git projects expose no worktree creation. */}
              {project.gitRoot !== null ? (
                <button type="button" onClick={() => onCreateWorktree(project)}>
                  Add worktree to {project.workspaceId}
                </button>
              ) : null}
              <button type="button" onClick={() => onRemoveProject?.(project)}>
                Remove project {project.workspaceId}
              </button>
              <button type="button" onClick={() => onOpenHistory?.(project)}>
                Agent history {project.workspaceId}
              </button>
              {project.workspaceId === activeProjectId
                ? worktrees.map((worktree) => (
                    <div key={worktree.path}>
                      <button key={worktree.path} type="button" onClick={() => onSelectWorktree?.(worktree)}>
                        Worktree {worktree.path}
                      </button>
                      <button type="button" onClick={() => onDeleteWorktree?.(worktree)}>
                        Delete worktree {worktree.path}
                      </button>
                    </div>
                  ))
                : null}
            </div>
          ))}
        </>
      ) : null}
    </div>
    );
  },
  };
});

vi.mock("./components/CommandPalette", () => ({
  CommandPalette: ({ open }: { open: boolean }) =>
    open ? <div data-testid="command-palette" /> : null,
}));
vi.mock("./components/SettingsDialog", () => ({
  SettingsDialog: ({ open, onClose }: any) =>
    open ? (
      <div data-testid="settings-dialog">
        <button onClick={onClose}>Close settings</button>
      </div>
    ) : null,
}));
const reconnectWiring = vi.hoisted(() => ({
  callback: null as ((sessionId: string) => Promise<void>) | null,
  restartCallback: null as ((sessionId: string) => Promise<void> | void) | null,
}));
vi.mock("./components/TerminalSplitView", () => {
  return {
    TerminalSplitView: ({
      searchLeafId,
      agents,
      onLaunchAgent,
      onNewChat,
      onAddBrowserTab,
      onClosePane,
      onCloseTab,
      defaultAgentId,
      onReconnectAgentSession,
      onRestartPane,
      onRatioSettled,
    }: {
      searchLeafId?: string | null;
      agents?: Array<{ name: string; command: string; args: string }>;
      onLaunchAgent?: (agent: { name: string; command: string; args: string }) => void;
      onNewChat?: (agent: { name: string; command: string; args: string }) => void;
      onAddBrowserTab?: (url?: string) => void;
      onClosePane?: (tabId: string, leafId: string) => void;
      onCloseTab?: (tabId: string) => void;
      defaultAgentId?: string | null;
      onReconnectAgentSession: (sessionId: string) => Promise<void>;
      onRestartPane?: (sessionId: string) => Promise<void> | void;
      onRatioSettled?: () => void;
    }) => {
      reconnectWiring.callback = onReconnectAgentSession;
      reconnectWiring.restartCallback = onRestartPane ?? null;
      return (
        <div
          data-testid="terminal-split-view"
          data-search-leaf-id={searchLeafId ?? ""}
          data-default-agent-id={defaultAgentId ?? ""}
        >
          <button type="button" onClick={() => onClosePane?.("tab-1", "leaf-1")}>
            Close fixture pane
          </button>
          <button type="button" onClick={() => onCloseTab?.("tab-1")}>
            Close fixture tab
          </button>
          <button type="button" onClick={() => onAddBrowserTab?.()}>
            New browser tab
          </button>
          <button type="button" onClick={onRatioSettled}>
            Let go of a divider
          </button>
          {agents?.map((agent) => (
            <button key={agent.name} type="button" onClick={() => onLaunchAgent?.(agent)}>
              Launch {agent.name}
            </button>
          ))}
          {onNewChat && agents?.map((agent) => (
            <button key={`chat-${agent.name}`} type="button" onClick={() => onNewChat(agent)}>
              Chat {agent.name}
            </button>
          ))}
        </div>
      );
    },
  };
});
vi.mock("./components/WorktreeDeleteDialog", () => ({
  WorktreeDeleteDialog: ({ workspaceId, worktree, onClose, onDeleted }: any) => (
    <div data-testid="worktree-delete-dialog" data-workspace-id={workspaceId} data-worktree-path={worktree.path}>
      <button type="button" onClick={onClose}>
        Cancel delete
      </button>
      <button type="button" onClick={onDeleted}>
        Confirm delete
      </button>
    </div>
  ),
}));

vi.mock("./components/AgentHistoryDialog", () => ({
  AgentHistoryDialog: ({ onResume }: any) => (
    <button
      type="button"
      onClick={() =>
        void onResume({
          entryKey: "claude:hist-1",
          provider: "claude",
          providerSession: { key: "session_id", id: "hist-1" },
          cwd: "/repo/main",
        })
      }
    >
      Resume history entry
    </button>
  ),
}));

const toastMocks = vi.hoisted(() => ({ error: vi.fn() }));
vi.mock("./components/ui/sonner", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./components/ui/sonner")>();
  const fn = vi.fn((...args: Parameters<typeof actual.toast>) => actual.toast(...args));
  return {
    ...actual,
    toast: Object.assign(fn, {
      error: toastMocks.error,
      success: vi.fn((...args: Parameters<typeof actual.toast.success>) => actual.toast.success(...args)),
      info: vi.fn((...args: Parameters<typeof actual.toast.info>) => actual.toast.info(...args)),
      warning: vi.fn((...args: Parameters<typeof actual.toast.warning>) => actual.toast.warning(...args)),
      message: vi.fn((...args: Parameters<typeof actual.toast.message>) => actual.toast.message(...args)),
      custom: vi.fn((...args: Parameters<typeof actual.toast.custom>) => actual.toast.custom(...args)),
      dismiss: vi.fn((...args: Parameters<typeof actual.toast.dismiss>) => actual.toast.dismiss(...args)),
    }),
  };
});

const defaultStoreState = JSON.parse(JSON.stringify(workspace.storeState));

/** The fixture's worktrees in the order the store lists them. */
const FIXTURE_ROW_ORDER = ["/repo/main", "/repo/feature", "/repo/bugfix", "/repo/docs"];

/**
 * Cmd+1..9 number rows in the sidebar's rendered order, and undragged rows render in path order.
 * Tests that address worktrees by their store index pin the sidebar order to the listed order.
 */
function pinSidebarRowOrder(order: Record<string, readonly string[]>) {
  localStorage.setItem(SIDEBAR_SHOW_WORKTREES_STORAGE_KEY, "true");
  localStorage.setItem(SIDEBAR_WORKTREE_ORDER_STORAGE_KEY, JSON.stringify(order));
}

function seedSidebarBrowserTab(workspaceId: string) {
  setWorkspaceSnapshot(workspaceId, {
    workspaceId,
    activeWorktreePath: null,
    worktrees: [],
    sessions: {},
    layout: createLayoutState([{
      id: `${workspaceId}-browser`,
      kind: "browser",
      label: "Browser",
      url: "about:blank",
      browserId: `${workspaceId}-browser`,
    }]),
  });
}

const { App, ensureLocalProjectsRegistered, createDesktopLocalProjectSync } = await import("./App");
const { OWNER_ANSWER_TIMEOUT_MS, resetWorkspaceRestore } = await import("./state/workspaceRestore");
const { markStartupSettled, resetStartupSettledForTests } = await import("./state/startupSettled");
const { clearStoredAccountSessionToken, getStoredAccount, storeAccountSessionToken } = await import("./remote/accountSession");
const { createAccountSidebarSync, SIDEBAR_RECONNECT_MAX_MS } = await import("./lib/accountSidebarSync");
const { desktopAccountProjectIdentityDependencies } = await import("./lib/accountProjectIdentity");
const { accountSidebarDocStorageKey, accountSidebarPendingKeyPrefix, accountSidebarRejectedStorageKey } = await import("./lib/storageKeys");
const { remoteHostStore } = await import("./state/remoteHostStore");
const { toast: appToast } = await import("./components/ui/sonner");

afterEach(() => {
  appToast.dismiss();
  cleanup();
  storeSpy?.mockRestore();
});

describe("App project workspace flow", () => {
  beforeEach(() => {
    workspace.storeState = JSON.parse(JSON.stringify(defaultStoreState));
    workspace.runtimeError = null;
    resetWorkspaceRestore();
    const storeActivity = workspaceActivityDouble(() => workspace.storeState as never);
    storeSpy = vi.spyOn(workspaceStoreModule, "useWorkspaceStore").mockImplementation((() => ({
      state: workspace.storeState,
      activity: storeActivity,
      recoveredFromHmr: false,
      agents: [],
      activateTab: workspace.activateTab,
      closeTab: workspace.closeTab,
      splitPane: workspace.splitPane,
      closePane: workspace.closePane,
      focusPane: workspace.focusPane,
      setPaneRatio: workspace.setPaneRatio,
      swapPanes: workspace.swapPanes,
      ensureTabForWorktree: workspace.ensureTabForWorktree,
      ensureTabForNewWorktree: workspace.ensureTabForNewWorktree,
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
    localStorage.clear();
    native.createWorktree.mockReset();
    native.getWorktreeSettings.mockReset();
    native.getWorktreeSettings.mockResolvedValue({ workspaceId: "", branchPrefix: "ferryx", worktreeDir: ".ferryx-worktrees", configuredPrefix: null, setupCommand: null });
    native.setWorktreeSettings.mockReset();
    native.getWorktreeStatus.mockReset();
    native.getInitialProject.mockReset();
    native.getInitialProject.mockResolvedValue({ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite" });
    native.listProjectRefs.mockReset();
    native.listWorktrees.mockReset();
    native.listWorktrees.mockResolvedValue([]);
    native.registerProject.mockReset();
    native.registerProject.mockResolvedValue({ workspaceId: "default", repoRoot: "." });
    native.signalTerminal.mockReset();
    native.loadSession.mockReset();
    native.loadSession.mockResolvedValue(null);
    native.listTerminalSessions.mockReset();
    native.listTerminalSessions.mockResolvedValue([]);
    native.spawnTerminal.mockReset();
    native.spawnTerminal.mockResolvedValue("mock-spawn-id");
    native.spawnTerminalDetailed.mockReset();
    native.spawnTerminalDetailed.mockImplementation(async (req) => ({ sessionId: "mock-backend-id", daemonEpoch: "mock-epoch", session: { cwd: req.cwd } }));
    native.onNewTerminalTabMenu.mockReset();
    native.onNewWindowMenu.mockReset();
    native.onNewWindowMenu.mockResolvedValue(() => {});
    native.onSelectWorktreeMenu.mockReset();
    native.selectWorktreeMenuHandler = null;
    native.onSelectWorktreeMenu.mockImplementation(async (handler: (digit: number) => void) => {
      native.selectWorktreeMenuHandler = handler;
      return () => {
        if (native.selectWorktreeMenuHandler === handler) native.selectWorktreeMenuHandler = null;
      };
    });
    native.onCloseTabMenu.mockReset();
    native.menuHandler = null;
    native.closeMenuHandler = null;
    native.onNewTerminalTabMenu.mockImplementation(async (handler: () => void) => {
      native.menuHandler = handler;
      return () => {
        if (native.menuHandler === handler) native.menuHandler = null;
      };
    });
    native.onCloseTabMenu.mockImplementation(async (handler: () => void) => {
      native.closeMenuHandler = handler;
      return () => {
        if (native.closeMenuHandler === handler) native.closeMenuHandler = null;
      };
    });
    native.onSelectTabMenu.mockReset();
    native.onSelectTabMenu.mockResolvedValue(() => {});
    native.onNextTabMenu.mockReset();
    native.onNextTabMenu.mockResolvedValue(() => {});
    native.onPrevTabMenu.mockReset();
    native.onPrevTabMenu.mockResolvedValue(() => {});
    native.onSplitRightMenu.mockReset();
    native.onSplitRightMenu.mockResolvedValue(() => {});
    native.onSplitDownMenu.mockReset();
    native.onSplitDownMenu.mockResolvedValue(() => {});
    native.onCommandPaletteMenu.mockReset();
    native.onCommandPaletteMenu.mockResolvedValue(() => {});
    native.onToggleSidebarMenu.mockReset();
    native.onToggleSidebarMenu.mockResolvedValue(() => {});
    native.onOpenSettingsMenu.mockReset();
    native.onOpenSettingsMenu.mockResolvedValue(() => {});
    native.onSelectActivityModeMenu.mockReset();
    native.onSelectActivityModeMenu.mockResolvedValue(() => {});
    native.onRemoteSelectionRequested.mockReset();
    updater.check.mockReset();
    updater.check.mockResolvedValue(null);
    updater.startUpdatePolling.mockReset();
    updater.stopUpdatePolling.mockReset();
    native.remoteSelectionHandler = null;
    native.onRemoteSelectionRequested.mockImplementation(async (handler: (payload: any) => void) => {
      native.remoteSelectionHandler = handler;
      return () => {
        if (native.remoteSelectionHandler === handler) native.remoteSelectionHandler = null;
      };
    });
    native.publishFocusedTerminal.mockReset();
    native.publishFocusedTerminal.mockResolvedValue(undefined);
    workspace.reportRuntimeError.mockReset();
    workspace.openTab.mockReset();
    workspace.openTab.mockResolvedValue("tab-new");
    workspace.closeTab.mockReset();
    workspace.closeTab.mockResolvedValue(undefined);
    workspace.closePane.mockReset();
    workspace.closePane.mockResolvedValue(undefined);
    workspace.activatePrimary.mockReset();
    workspace.ensureTabForWorktree.mockReset();
    workspace.ensureTabForWorktree.mockResolvedValue(undefined);
    workspace.ensureSessionBackends.mockReset();
    workspace.ensureSessionBackends.mockResolvedValue(undefined);
    workspace.refreshWorktrees.mockReset();
    workspace.restoreWorkspace.mockReset();
    workspace.restoreWorkspace.mockResolvedValue(undefined);
    workspace.createBrowserTab.mockReset();
    workspace.createBrowserTab.mockResolvedValue("browser-tab-1");
    workspace.adoptBrowserSession.mockReset();
    workspace.adoptBrowserSession.mockReturnValue("adopted-tab-1");
    native.detectAgents.mockReset();
    native.detectAgents.mockResolvedValue([]);
    native.writeTerminal.mockReset();
    native.writeTerminal.mockResolvedValue(undefined);
    native.isTauriRuntime.mockReset();
    native.isTauriRuntime.mockReturnValue(false);
    native.getSystemPermissionsStatus.mockReset();
    native.getSystemPermissionsStatus.mockImplementation(async () => ({
      platform: "web",
      allGranted: true,
      fullDiskAccess: { status: "unsupported", granted: false, canRequest: false, description: "" },
      accessibility: { status: "unsupported", granted: false, canRequest: false, description: "" },
      notifications: { status: "unsupported", granted: false, canRequest: false, description: "" },
    }));
    native.getCliLauncherStatus.mockReset();
    native.getCliLauncherStatus.mockImplementation(async () => ({
      launcherPath: "~/.local/bin/ferryx",
      isInstalled: false,
      isSymlink: false,
      currentTarget: null,
      activeExecutable: null,
      isSupported: false,
    }));
    native.installCliLauncher.mockReset();
    native.installCliLauncher.mockImplementation(async () => ({
      launcherPath: "~/.local/bin/ferryx",
      isInstalled: true,
      isSymlink: true,
      currentTarget: "/Applications/Ferryx.app/Contents/MacOS/ferryx",
      activeExecutable: "/Applications/Ferryx.app/Contents/MacOS/ferryx",
      isSupported: true,
    }));
  });

  it("awaits the active local registration heal before publishing the bootstrap in both boot branches", () => {
    const appSource = readFileSync(resolve(import.meta.dirname ?? ".", "App.tsx"), "utf-8");
    const branches = appSource.split("triggerSshRegistrationHeal(prepared.projects);").slice(1);
    expect(branches).toHaveLength(2);
    for (const branch of branches) {
      const upToBootstrap = branch.slice(0, branch.indexOf("setBootstrap(prepared)"));
      // The heal runs beside the snapshot preload, and both are awaited before the bootstrap.
      expect(upToBootstrap).toMatch(/await Promise\.all\(\[[\s\S]*withTimeout\(/);
      expect(upToBootstrap).toContain("ensureLocalProjectsRegistered(prepared.projects.filter((project) => project.workspaceId === prepared.activeProjectId))");
      const afterBootstrap = branch.slice(branch.indexOf("setBootstrap(prepared)"));
      expect(afterBootstrap).toContain("ensureLocalProjectsRegistered(prepared.projects.filter((project) => project.workspaceId !== prepared.activeProjectId), { isListed: true })");
    }
  });

  it("serializes desktop snapshots and sends only the latest queued membership", async () => {
    let release: () => void = () => undefined;
    const blocked = new Promise<void>((resolve) => { release = resolve; });
    native.syncDesktopLocalProjects.mockReset();
    native.syncDesktopLocalProjects.mockImplementationOnce(() => blocked).mockResolvedValue(undefined);
    const send = createDesktopLocalProjectSync();
    const project = (id: string) => ({ workspaceId: id, repoRoot: `/repo/${id}`, gitRoot: null });
    const first = send([project("first")]);
    void send([project("obsolete")]);
    const last = send([project("latest"), project("ssh:excluded"), project("default")]);
    expect(native.syncDesktopLocalProjects).toHaveBeenCalledTimes(1);
    release();
    await Promise.all([first, last]);
    expect(native.syncDesktopLocalProjects.mock.calls).toEqual([
      [[{ workspaceId: "first", repoRoot: "/repo/first" }]],
      [[{ workspaceId: "latest", repoRoot: "/repo/latest" }]],
    ]);
  });

  it("publishes the desktop sidebar model with SSH and paired members and deduplicates storage updates after listener readiness", async () => {
    const pairedId = `daemon:${"a".repeat(64)}`;
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([
      { workspaceId: "publish-local", repoRoot: "/repo/publish-local", gitRoot: "/repo/publish-local" },
      { workspaceId: "ssh:publish-box", repoRoot: "/srv/publish-box", gitRoot: "/srv/publish-box", target: { kind: "ssh", hostId: "box" } },
      { workspaceId: pairedId, repoRoot: "/work/site", gitRoot: "/work/site", target: { kind: "pairedDaemon", hostId: "studio" }, remoteWorkspaceId: "site" },
    ]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "publish-local");
    native.isTauriRuntime.mockReturnValue(true);
    native.getInitialProject.mockResolvedValue({ workspaceId: "publish-local", repoRoot: "/repo/publish-local" });
    native.syncDesktopSidebar.mockReset().mockResolvedValue(1);

    render(<App />);
    // The publisher deliberately resends once when its resync listener becomes ready,
    // closing the event-registration gap. Subsequent unchanged storage updates dedupe.
    await waitFor(() => expect(native.syncDesktopSidebar).toHaveBeenCalledTimes(2));
    await act(async () => { window.dispatchEvent(new StorageEvent("storage")); });

    expect(native.syncDesktopSidebar).toHaveBeenCalledTimes(2);
    const [model] = native.syncDesktopSidebar.mock.calls[0] as [{ source: string; projects: { members: { workspaceId: string; kind: string }[] }[] }];
    expect(model.source).toBe("desktop");
    expect(model.projects.flatMap((node) => node.members.map((member) => [member.workspaceId, member.kind]))).toEqual(
      expect.arrayContaining([["publish-local", "local"], ["ssh:publish-box", "ssh"], [pairedId, "paired"]]),
    );
  });

  it("renders demo mode without loading projects or saving a session", async () => {
    const { isDemoMode } = await import("./lib/tauri");
    vi.mocked(isDemoMode).mockResolvedValueOnce(true);
    native.isTauriRuntime.mockReturnValue(true);
    native.saveSession.mockClear();
    const projects = JSON.stringify([
      { workspaceId: "real-project", repoRoot: "/repo/real-project", gitRoot: "/repo/real-project" },
    ]);
    localStorage.setItem(PROJECTS_STORAGE_KEY, projects);
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "real-project");

    const view = render(<App />);
    expect(await screen.findByTestId("demo-mode-banner")).toBeInTheDocument();
    expect(screen.getByText("ferryx-demo")).toBeInTheDocument();
    view.unmount();

    expect(native.getInitialProject).not.toHaveBeenCalled();
    expect(native.loadSession).not.toHaveBeenCalled();
    expect(native.registerProject).not.toHaveBeenCalled();
    expect(native.saveSession).not.toHaveBeenCalled();
    expect(localStorage.getItem(PROJECTS_STORAGE_KEY)).toBe(projects);
    expect(localStorage.getItem(ACTIVE_PROJECT_STORAGE_KEY)).toBe("real-project");
  });

  it("quits the app from Exit Demo in the native runtime", async () => {
    const { isDemoMode } = await import("./lib/tauri");
    vi.mocked(isDemoMode).mockResolvedValueOnce(true);
    native.isTauriRuntime.mockReturnValue(true);

    render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: "Exit Demo" }));

    expect(exitApp).toHaveBeenCalledWith(0);
  });

  it("does not publish the sidebar model outside the native runtime", async () => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([
      { workspaceId: "web-local", repoRoot: "/repo/web-local", gitRoot: "/repo/web-local" },
    ]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "web-local");
    native.isTauriRuntime.mockReturnValue(false);
    native.syncDesktopSidebar.mockReset().mockResolvedValue(1);

    render(<App />);
    expect(await screen.findByText("Active project web-local")).toBeInTheDocument();
    await act(async () => { window.dispatchEvent(new StorageEvent("storage")); });

    expect(native.syncDesktopSidebar).not.toHaveBeenCalled();
  });

  it("resends unchanged desktop membership after reconnect and includes failed registrations", async () => {
    native.syncDesktopLocalProjects.mockReset().mockResolvedValue(undefined);
    native.registerProject.mockRejectedValueOnce(new Error("missing volume"));
    const saved = [{ workspaceId: "sync-missing", repoRoot: "/offline/repo", gitRoot: null }];
    await ensureLocalProjectsRegistered(saved);
    const send = createDesktopLocalProjectSync();
    await send(saved);
    await send(saved);
    expect(native.syncDesktopLocalProjects.mock.calls).toEqual([
      [[{ workspaceId: "sync-missing", repoRoot: "/offline/repo" }]],
      [[{ workspaceId: "sync-missing", repoRoot: "/offline/repo" }]],
    ]);
  });

  it("dedupes repeated local registration heals and skips placeholder projects", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    native.registerProject.mockClear();
    await ensureLocalProjectsRegistered([
      { workspaceId: "heal-unit-a", repoRoot: "/repo/heal-unit-a", gitRoot: null },
      { workspaceId: "default", repoRoot: ".", gitRoot: null },
    ]);
    await ensureLocalProjectsRegistered([
      { workspaceId: "heal-unit-a", repoRoot: "/repo/heal-unit-a", gitRoot: null },
      { workspaceId: "heal-unit-b", repoRoot: "/repo/heal-unit-b", gitRoot: null },
    ]);
    expect(native.registerProject).toHaveBeenCalledTimes(2);
    expect(native.registerProject).toHaveBeenCalledWith({ workspaceId: "heal-unit-a", repoPath: "/repo/heal-unit-a" });
    expect(native.registerProject).toHaveBeenCalledWith({ workspaceId: "heal-unit-b", repoPath: "/repo/heal-unit-b" });
    expect(native.registerProject).not.toHaveBeenCalledWith(expect.objectContaining({ workspaceId: "default" }));
  });

  it("registers saved projects as listed ones, and adds one again only when a person retries", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    native.registerProject.mockClear();
    const saved = { workspaceId: "heal-removed", repoRoot: "/repo/heal-removed", gitRoot: null };
    native.registerProject.mockRejectedValueOnce(new Error("removed"));
    await ensureLocalProjectsRegistered([saved], { isListed: true });
    expect(native.registerProject.mock.calls).toEqual([
      [{ workspaceId: "heal-removed", repoPath: "/repo/heal-removed", isListed: true }],
    ]);
    await ensureLocalProjectsRegistered([saved]);
    expect(native.registerProject).toHaveBeenLastCalledWith({ workspaceId: "heal-removed", repoPath: "/repo/heal-removed" });
  });

  it("reports a runtime error in plain words, without its code or details", async () => {
    workspace.runtimeError = {
      code: "SSH_NODE_INSTALL_FAILED",
      message: "Installing Ferryx over SSH failed during install",
      details: { stage: "install", exitCode: 126, stderrTail: "refused by the server\n" },
    };
    toastMocks.error.mockClear();
    render(<App />);
    const text = "Ferryx couldn't be installed on that computer.";
    await vi.waitFor(() => expect(toastMocks.error).toHaveBeenCalledWith(text, expect.anything()));
    const options = toastMocks.error.mock.calls.find(([title]) => title === text)?.[1];
    expect(options).not.toHaveProperty("description");
    expect(options.action.label).toBe("Copy");
  });

  it("shows a retryable error when a stored project fails to register at startup", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    native.registerProject.mockReset();
    native.registerProject.mockRejectedValueOnce(new Error("repo path is gone"));
    toastMocks.error.mockClear();

    await ensureLocalProjectsRegistered([
      { workspaceId: "heal-fail-a", repoRoot: "/repo/heal-fail-a", gitRoot: null },
    ]);

    expect(toastMocks.error).toHaveBeenCalledTimes(1);
    const [title, options] = toastMocks.error.mock.calls[0] as [string, { description: string; action: { label: string; onClick: () => void } }];
    expect(title).toBe('Couldn\'t open project "heal-fail-a"');
    expect(options.description).not.toContain("repo path is gone");
    expect(options.description).toContain("Something went wrong.");
    expect(options.action.label).toBe("Retry");

    // Retry registers again, and a success clears the need to report.
    native.registerProject.mockResolvedValueOnce({ workspaceId: "heal-fail-a", repoRoot: "/repo/heal-fail-a" });
    options.action.onClick();
    await vi.waitFor(() => expect(native.registerProject).toHaveBeenCalledTimes(2));
    expect(toastMocks.error).toHaveBeenCalledTimes(1);
  });

  describe("P05 focused browser shortcut targeting on Windows", () => {
    it.each(["nested", "flat", "top-level", "terminal", "missing-content"])("routes mounted receivers for %s content", async (mode) => {
      const browser = await import("./lib/browserTauri");
      const { BrowserPane } = await import("./components/BrowserPane");
      const platform = Object.getOwnPropertyDescriptor(navigator, "platform")!;
      const userAgent = Object.getOwnPropertyDescriptor(navigator, "userAgent")!;
      const processPlatform = Object.getOwnPropertyDescriptor(process, "platform")!;
      Object.defineProperty(navigator, "platform", { configurable: true, value: "Win32" });
      Object.defineProperty(navigator, "userAgent", { configurable: true, value: "Mozilla/5.0 (Windows NT 10.0; Win64; x64)" });
      Object.defineProperty(process, "platform", { configurable: true, value: "win32" });
      const back = vi.spyOn(browser, "goBackBrowser").mockResolvedValue();
      const forward = vi.spyOn(browser, "goForwardBrowser").mockResolvedValue();
      const find = vi.spyOn(browser, "findBrowser").mockResolvedValue({ matchCount: 1, found: true });
      const bounds = vi.spyOn(browser, "setBrowserBounds").mockResolvedValue();
      const visibility = vi.spyOn(browser, "setBrowserVisible").mockResolvedValue();
      let ready!: () => void;
      const subscribed = new Promise<void>((resolve) => { ready = resolve; });
      let subscriptions = 0;
      const shortcut = vi.spyOn(browser, "onBrowserShortcutRequested").mockImplementation(async () => {
        if (++subscriptions === 5) ready(); // App plus two real pane/toolbar pairs.
        return () => undefined;
      });
      const download = vi.spyOn(browser, "onBrowserDownloadRequested").mockResolvedValue(() => undefined);
      const selected = { id: "tab-1", kind: "browser" as const, label: "Selected", browserId: "selected", url: "https://selected.test" };
      const sibling = { ...selected, id: "tab-sibling", browserId: "sibling", url: "https://sibling.test" };
      const shortcutTabs: import("./lib/types").WorkspaceTab[] = mode === "top-level" ? [selected] : [{ id: "tab-1", label: "Mixed", sessionId: "sess-1" }];
      Object.assign(workspace.storeState.layout, { tabs: shortcutTabs });
      workspace.storeState.layout.activeTabId = "tab-1";
      workspace.storeState.layout.layoutsByTabId["tab-1"] = {
        root: { type: "split", direction: "horizontal", ratio: 0.5, first: { type: "leaf", leafId: "a" }, second: { type: "leaf", leafId: "b" } },
        activeLeafId: "b", expandedLeafId: null, sessionIdsByLeafId: { a: "sess-1", b: "sess-2" },
        contentsByLeafId: mode === "top-level" || mode === "missing-content" ? {} : {
          a: { kind: "browser", browser: { browserId: "sibling", url: sibling.url } },
          b: mode === "terminal" ? { kind: "terminal", sessionId: "sess-2" } : mode === "flat"
            ? { kind: "browser", browserId: "selected", url: selected.url }
            : { kind: "browser", browser: { browserId: "selected", url: selected.url }, browserId: "wrong-flat-id" },
        },
      };
      const reload = vi.fn();
      const siblingReload = vi.fn();
      let deadline: ReturnType<typeof setTimeout> | undefined;
      const timeout = new Promise<never>((_, reject) => { deadline = setTimeout(() => reject(new Error("browser receivers not subscribed")), 2000); });
      try {
        await act(async () => {
          render(<><App /><section data-testid="selected-browser"><BrowserPane tab={selected} onNavigate={vi.fn()} onReload={reload} /></section><section data-testid="sibling-browser"><BrowserPane tab={sibling} onNavigate={vi.fn()} onReload={siblingReload} /></section></>);
        });
        await Promise.race([subscribed, timeout]);
        const enabled = mode !== "terminal" && mode !== "missing-content";
        const key = async (value: string, altKey = false) => {
          await act(async () => { fireEvent.keyDown(window, { key: value, ctrlKey: !altKey, altKey }); });
        };
        await key("l");
        const selectedView = within(screen.getByTestId("selected-browser"));
        const siblingView = within(screen.getByTestId("sibling-browser"));
        expect(document.activeElement === selectedView.getByLabelText("URL address bar")).toBe(enabled);
        expect(document.activeElement).not.toBe(siblingView.getByLabelText("URL address bar"));
        await key("r");
        await key("[");
        await key("]");
        await key("ArrowLeft", true);
        await key("ArrowRight", true);
        expect(reload).toHaveBeenCalledTimes(enabled ? 1 : 0);
        expect(siblingReload).not.toHaveBeenCalled();
        expect(back.mock.calls).toEqual(enabled ? [["selected"], ["selected"]] : []);
        expect(forward.mock.calls).toEqual(enabled ? [["selected"], ["selected"]] : []);
        await key("f");
        expect(siblingView.queryByLabelText("Find in page")).toBeNull();
        if (enabled) {
          await act(async () => { fireEvent.change(selectedView.getByLabelText("Find in page"), { target: { value: "needle" } }); });
          expect(find).toHaveBeenCalledExactlyOnceWith("selected", "needle", false);
        } else {
          expect(selectedView.queryByLabelText("Find in page")).toBeNull();
          expect(find).not.toHaveBeenCalled();
        }
      } finally {
        clearTimeout(deadline);
        cleanup();
        for (const spy of [back, forward, find, bounds, visibility, shortcut, download]) spy.mockRestore();
        Object.defineProperty(navigator, "platform", platform);
        Object.defineProperty(navigator, "userAgent", userAgent);
        Object.defineProperty(process, "platform", processPlatform);
      }
    });
  });

  // Mounted App wiring coverage: mocked store actions do not prove PTY teardown or sibling survival.
  describe("P05 optional-kind focused close wiring on Windows", () => {
    let platformDescriptor: PropertyDescriptor | undefined;
    let userAgentDescriptor: PropertyDescriptor | undefined;
    let processPlatformDescriptor: PropertyDescriptor | undefined;

    beforeEach(() => {
      platformDescriptor = Object.getOwnPropertyDescriptor(navigator, "platform");
      userAgentDescriptor = Object.getOwnPropertyDescriptor(navigator, "userAgent");
      processPlatformDescriptor = Object.getOwnPropertyDescriptor(process, "platform");
      Object.defineProperty(navigator, "platform", { configurable: true, value: "Win32" });
      Object.defineProperty(navigator, "userAgent", { configurable: true, value: "Mozilla/5.0 (Windows NT 10.0; Win64; x64)" });
      Object.defineProperty(process, "platform", { configurable: true, value: "win32" });
    });

    afterEach(() => {
      cleanup();
      for (const [target, key, descriptor] of [
        [navigator, "platform", platformDescriptor],
        [navigator, "userAgent", userAgentDescriptor],
        [process, "platform", processPlatformDescriptor],
      ] as const) {
        if (descriptor) Object.defineProperty(target, key, descriptor);
        else Reflect.deleteProperty(target, key);
      }
    });

    async function mountCloseAction(route: "Ctrl+W" | "native menu") {
      // Subscribe before mounting to the actual production menu registration, not a timer tick.
      let registered!: (handler: () => void) => void;
      const ready = new Promise<() => void>((resolve) => { registered = resolve; });
      native.onCloseTabMenu.mockImplementation(async (handler: () => void) => {
        native.closeMenuHandler = handler;
        registered(handler);
        return () => {
          if (native.closeMenuHandler === handler) native.closeMenuHandler = null;
        };
      });
      let deadline: ReturnType<typeof setTimeout> | undefined;
      const failure = new Promise<never>((_, reject) => {
        deadline = setTimeout(() => reject(new Error("App close-menu subscription missing")), 2000);
      });
      try {
        await act(async () => { render(<App />); });
        const handler = await Promise.race([ready, failure]);
        return () => {
          if (route === "native menu") act(() => { handler(); });
          else {
            const event = new KeyboardEvent("keydown", {
              key: "w", code: "KeyW", ctrlKey: true, metaKey: false, bubbles: true, cancelable: true,
            });
            act(() => { window.dispatchEvent(event); });
            expect(event.defaultPrevented).toBe(true);
          }
        };
      } finally {
        clearTimeout(deadline);
      }
    }

    function seedCloseLayout(tagged: boolean, pinned: boolean, split: boolean) {
      const tab = {
        id: "tab-1", label: "main", sessionId: "sess-1", pinned,
        ...(tagged ? { kind: "terminal" } : {}),
      };
      workspace.storeState.layout.tabs = [tab];
      workspace.storeState.layout.layoutsByTabId["tab-1"] = {
        root: split ? {
          type: "split", direction: "horizontal", ratio: 0.5,
          first: { type: "leaf", leafId: "leaf-1" },
          second: { type: "leaf", leafId: "leaf-2" },
        } : { type: "leaf", leafId: "leaf-2" },
        activeLeafId: split ? "leaf-2" : null,
        expandedLeafId: null,
        sessionIdsByLeafId: split ? { "leaf-1": "sess-1", "leaf-2": "sess-2" } : { "leaf-2": "sess-2" },
      };
    }

    describe.each(["Ctrl+W", "native menu"] as const)("%s", (route) => {
      it.each([true, false].flatMap((tagged) => [true, false].flatMap((pinned) =>
        [true, false].map((split) => ({ tagged, pinned, split })),
      )))("targets only the focused pane: tagged=$tagged pinned=$pinned split=$split", async ({ tagged, pinned, split }) => {
        seedCloseLayout(tagged, pinned, split);
        const close = await mountCloseAction(route);
        close();
        expect(workspace.closePane).toHaveBeenCalledExactlyOnceWith("tab-1", "leaf-2");
        expect(workspace.closeTab).not.toHaveBeenCalled();
        expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
      });

      it.each(["working", "waiting"] as const)("closes focused %s agent pane in a split without confirmation", async (state) => {
        seedCloseLayout(false, false, true);
        workspace.storeState.activityBySessionId["sess-2"] = { state, title: "agent", isAgent: true };
        const close = await mountCloseAction(route);
        close();
        expect(workspace.closePane).toHaveBeenCalledExactlyOnceWith("tab-1", "leaf-2");
        expect(workspace.closeTab).not.toHaveBeenCalled();
        expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
      });

      it("does not ask for confirmation for an untagged pane's busy sibling", async () => {
        seedCloseLayout(false, false, true);
        workspace.storeState.activityBySessionId["sess-1"] = { state: "working", title: "agent", isAgent: true };
        const close = await mountCloseAction(route);
        close();
        expect(workspace.closePane).toHaveBeenCalledExactlyOnceWith("tab-1", "leaf-2");
        expect(workspace.closeTab).not.toHaveBeenCalled();
        expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
      });

      it.each([false, true])("preserves browser whole-tab guard with pinned=%s even with a layout", async (pinned) => {
        seedCloseLayout(true, pinned, true);
        workspace.storeState.layout.tabs = [{
          id: "tab-1", kind: "browser", label: "Browser", pinned, url: "about:blank", browserId: "browser-1",
        }] as any;
        const close = await mountCloseAction(route);
        close();
        expect(workspace.closePane).not.toHaveBeenCalled();
        if (pinned) expect(workspace.closeTab).not.toHaveBeenCalled();
        else expect(workspace.closeTab).toHaveBeenCalledExactlyOnceWith("tab-1");
      });

      it("ignores a nonexistent active tab even with a leftover layout", async () => {
        workspace.storeState.layout.tabs = [];
        const close = await mountCloseAction(route);
        close();
        expect(workspace.closePane).not.toHaveBeenCalled();
        expect(workspace.closeTab).not.toHaveBeenCalled();
      });
    });
  });

  it("passes live tabless workspace state to the sidebar", async () => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "default", repoRoot: "." }]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "default");
    workspace.storeState.layout.tabs = [];
    await act(async () => { render(<App />); });

    expect(screen.getByTestId("mock-sidebar")).toHaveAttribute("data-empty-workspaces", '["default"]');
  });

  it("selects a tabless workspace row through Cmd+digit", async () => {
    pinSidebarRowOrder({ default: FIXTURE_ROW_ORDER });
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "default", repoRoot: "/repo", gitRoot: "/repo" }]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "default");
    localStorage.setItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, JSON.stringify([]));
    workspace.storeState.layout.tabs = [];
    await act(async () => { render(<App />); });

    fireEvent.keyDown(window, { key: "1", metaKey: true });

    // Selecting a tabless row opens a tab; a digit never has to be silent.
    await waitFor(() => expect(workspace.ensureTabForWorktree).toHaveBeenCalledWith(workspace.storeState.worktrees[0]));
  });

  it("keeps Cmd+N indices stable for tabless background worktrees", async () => {
    pinSidebarRowOrder({ default: FIXTURE_ROW_ORDER });
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "default", repoRoot: "/repo", gitRoot: "/repo" }]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "default");
    localStorage.setItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, JSON.stringify([]));
    await act(async () => { render(<App />); });

    // /repo/main is active with tabs; /repo/feature has no parked tabs. The ladder must not
    // shift, so Cmd+2 still means /repo/feature and selecting it opens a tab there.
    fireEvent.keyDown(window, { key: "2", metaKey: true });
    await waitFor(() => expect(workspace.ensureTabForWorktree).toHaveBeenCalledWith(workspace.storeState.worktrees[1]));
  });

  it("returns reconnect failure to the pane instead of discarding its promise", async () => {
    reconnectWiring.callback = null;
    await act(async () => { render(<App />); });
    expect(reconnectWiring.callback).toBeTypeOf("function");
    await act(async () => {
      await expect(reconnectWiring.callback!("missing-reconnect-session")).rejects.toMatchObject({
        code: "AGENT_RESUME_INVALID",
      });
    });
  });

  it("queries daemon describeTerminal before opening RestartPaneDialog so an agent without frontend providerSession can resume", async () => {
    const provider = { key: "session_id" as const, id: "1908f6de-ef1d-424b-8f89-d66be0db44b5" };
    native.describeTerminal.mockResolvedValueOnce({
      sessionId: "backend-agy-1",
      cols: 80,
      rows: 24,
      running: true,
      agentType: "antigravity",
      providerSession: provider,
      agentReleased: false,
    });
    workspace.storeState.sessions["sess-1"] = {
      id: "sess-1",
      cwd: "/repo/main",
      workspaceId: "orca-lite",
      backendSessionId: "backend-agy-1",
      agentType: "antigravity",
      providerSession: null,
    } as any;
    reconnectWiring.restartCallback = null;
    await act(async () => { render(<App />); });
    expect(reconnectWiring.restartCallback).toBeTypeOf("function");
    await act(async () => {
      await reconnectWiring.restartCallback!("sess-1");
    });
    expect(native.describeTerminal).toHaveBeenCalledWith("backend-agy-1");
    expect(workspace.dispatchWorkspaceAction).toHaveBeenCalledWith(expect.objectContaining({
      type: "APPLY_PROVIDER_SESSION",
      sessionId: "sess-1",
      providerSession: provider,
      agentType: "antigravity",
    }));
    expect(screen.getByTestId("restart-pane-resume")).toBeTruthy();
  });

  it("falls back to discoverAgentProviderSession on restart when daemon describeTerminal has no providerSession yet", async () => {
    native.describeTerminal.mockResolvedValueOnce({
      sessionId: "backend-agy-2",
      cols: 80,
      rows: 24,
      running: true,
      agentType: "antigravity",
      providerSession: null,
      agentReleased: false,
    });
    native.discoverAgentProviderSession.mockResolvedValueOnce("019ec598-c800-7000-8000-000000000042");
    workspace.storeState.sessions["sess-1"] = {
      id: "sess-1",
      cwd: "/repo/main",
      workspaceId: "orca-lite",
      backendSessionId: "backend-agy-2",
      agentType: "antigravity",
      providerSession: null,
    } as any;
    reconnectWiring.restartCallback = null;
    await act(async () => { render(<App />); });
    await act(async () => {
      await reconnectWiring.restartCallback!("sess-1");
    });
    expect(native.discoverAgentProviderSession).toHaveBeenCalledWith("backend-agy-2", "antigravity");
    expect(screen.getByTestId("restart-pane-resume")).toBeTruthy();
  });

  it("restarts directly as a plain shell without dialog when daemon reports agentReleased", async () => {
    native.describeTerminal.mockResolvedValueOnce({
      sessionId: "backend-agy-3",
      cols: 80,
      rows: 24,
      running: true,
      agentReleased: true,
    });
    workspace.storeState.sessions["sess-1"] = {
      id: "sess-1",
      cwd: "/repo/main",
      workspaceId: "orca-lite",
      backendSessionId: "backend-agy-3",
      agentType: "antigravity",
      providerSession: null,
    } as any;
    reconnectWiring.restartCallback = null;
    await act(async () => { render(<App />); });
    await act(async () => {
      await reconnectWiring.restartCallback!("sess-1");
    });
    expect(screen.queryByRole("dialog", { name: "Restart pane" })).toBeNull();
    expect(native.spawnTerminalDetailed).toHaveBeenCalled();
  });

  it("drops stale providerSession when daemon reports a replaced agent family on restart", async () => {
    native.describeTerminal.mockResolvedValueOnce({
      sessionId: "backend-replaced-agy",
      cols: 80,
      rows: 24,
      running: true,
      agentType: "antigravity",
      providerSession: null,
      agentReleased: false,
    });
    native.discoverAgentProviderSession.mockResolvedValueOnce(null);
    workspace.storeState.sessions["sess-1"] = {
      id: "sess-1",
      cwd: "/repo/main",
      workspaceId: "orca-lite",
      backendSessionId: "backend-replaced-agy",
      agentType: "claude",
      providerSession: { key: "session_id", id: "d49fdc31-682a-40b4-811a-eea8a17f6cf9" },
    } as any;
    reconnectWiring.restartCallback = null;
    await act(async () => { render(<App />); });
    await act(async () => {
      await reconnectWiring.restartCallback!("sess-1");
    });
    expect(workspace.dispatchWorkspaceAction).toHaveBeenCalledWith(expect.objectContaining({
      type: "APPLY_PROVIDER_SESSION",
      sessionId: "sess-1",
      agentType: "antigravity",
      providerSession: null,
      authoritative: true,
    }));
    // Dialog names Antigravity and does NOT offer to resume Claude's old conversation id.
    expect(screen.getByRole("dialog", { name: "Restart pane" }).textContent).toContain("Antigravity");
    expect(screen.getByTestId("restart-pane-drop-notice").textContent).toContain("Antigravity");
    expect(screen.queryByTestId("restart-pane-resume")).toBeNull();
  });

  it("deduplicates concurrent handleRestartPane invocations while describeTerminal is in flight", async () => {
    let resolveDescribe!: (value: any) => void;
    native.describeTerminal.mockImplementationOnce(
      () => new Promise((resolve) => { resolveDescribe = resolve; }),
    );
    workspace.storeState.sessions["sess-1"] = {
      id: "sess-1",
      cwd: "/repo/main",
      workspaceId: "orca-lite",
      backendSessionId: "backend-inflight-1",
      agentType: "antigravity",
      providerSession: null,
    } as any;
    native.describeTerminal.mockClear();
    reconnectWiring.restartCallback = null;
    await act(async () => { render(<App />); });
    const first = reconnectWiring.restartCallback!("sess-1");
    const second = reconnectWiring.restartCallback!("sess-1");
    await act(async () => {
      resolveDescribe({
        sessionId: "backend-inflight-1",
        cols: 80,
        rows: 24,
        running: true,
        agentReleased: true,
      });
      await Promise.all([first, second]);
    });
    expect(native.describeTerminal).toHaveBeenCalledTimes(1);
  });

  it("opens and closes RestartPaneDialog via the terminal.restart keyboard shortcut without letting Cmd+W close underneath", async () => {
    const provider = { key: "session_id" as const, id: "1908f6de-ef1d-424b-8f89-d66be0db44b5" };
    native.describeTerminal.mockResolvedValueOnce({
      sessionId: "backend-agy-toggle",
      cols: 80,
      rows: 24,
      running: true,
      agentType: "antigravity",
      providerSession: provider,
      agentReleased: false,
    });
    workspace.storeState.sessions["sess-1"] = {
      id: "sess-1",
      cwd: "/repo/main",
      workspaceId: "orca-lite",
      backendSessionId: "backend-agy-toggle",
      agentType: "antigravity",
      providerSession: provider,
    } as any;
    await act(async () => { render(<App />); });

    const chord = { key: "r", code: "KeyR", metaKey: true, shiftKey: true, ctrlKey: false };
    await act(async () => {
      fireEvent.keyDown(window, chord);
    });
    const dialog = await screen.findByRole("dialog", { name: "Restart pane" });
    expect(document.activeElement).toBe(within(dialog).getByTestId("restart-pane-resume"));

    // Cmd+W must not close the pane behind an open RestartPaneDialog.
    await act(async () => {
      native.closeMenuHandler?.();
    });
    expect(workspace.closePane).not.toHaveBeenCalled();
    expect(workspace.closeTab).not.toHaveBeenCalled();
    expect(screen.getByRole("dialog", { name: "Restart pane" })).toBeTruthy();

    // Pressing the restart shortcut again closes the dialog instead of re-querying.
    await act(async () => {
      fireEvent.keyDown(window, chord);
    });
    expect(screen.queryByRole("dialog", { name: "Restart pane" })).toBeNull();
    expect(native.describeTerminal).toHaveBeenCalledTimes(1);
  });

  it("routes the native Cmd+T menu accelerator through the normal new-terminal callback", async () => {
    render(<App />);

    await waitFor(() => expect(native.onNewTerminalTabMenu).toHaveBeenCalledOnce());
    expect(native.menuHandler).toBeTypeOf("function");
    native.menuHandler?.();

    await waitFor(() =>
      expect(workspace.openTab).toHaveBeenCalledWith(
        expect.objectContaining({ path: "/repo/main" }),
        undefined,
        undefined,
        undefined,
      ),
    );
  });

  it("routes the native Cmd+W menu accelerator to close the active tab", async () => {
    await act(async () => { render(<App />); });
    expect(native.closeMenuHandler).toBeTypeOf("function");
    act(() => { native.closeMenuHandler?.(); });
    expect(workspace.closePane).toHaveBeenCalledWith("tab-1", "leaf-1");
    expect(workspace.closeTab).not.toHaveBeenCalled();
  });

  it("routes web Cmd+W on a leaf-root terminal tab to its pane when focus is unset", async () => {
    workspace.storeState.layout.layoutsByTabId["tab-1"].activeLeafId = null;
    await act(async () => { render(<App />); });
    fireEvent.keyDown(window, { key: "w", metaKey: true });
    expect(workspace.closePane).toHaveBeenCalledWith("tab-1", "leaf-1");
    expect(workspace.closeTab).not.toHaveBeenCalled();
  });

  it.each(["working", "waiting"] as const)("closes a single-pane tab with a %s agent without confirmation when confirmCloseTab is disabled", async (state) => {
    workspace.storeState.activityBySessionId["sess-1"] = { state, title: "agent", isAgent: true };
    await act(async () => { render(<App />); });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Close fixture pane" }));
    });
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(workspace.closePane).toHaveBeenCalledExactlyOnceWith("tab-1", "leaf-1");
    expect(workspace.closeTab).not.toHaveBeenCalled();

    workspace.closePane.mockClear();
    await act(async () => { native.closeMenuHandler?.(); });
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(workspace.closePane).toHaveBeenCalledExactlyOnceWith("tab-1", "leaf-1");
    expect(workspace.closeTab).not.toHaveBeenCalled();
  });

  it.each(["working", "waiting"] as const)("closes a single pane in a split view with a %s agent without confirmation", async (state) => {
    workspace.storeState.layout.layoutsByTabId["tab-1"] = {
      root: {
        type: "split",
        direction: "horizontal",
        first: { type: "leaf", leafId: "leaf-1" },
        second: { type: "leaf", leafId: "leaf-2" },
        ratio: 0.5,
      },
      activeLeafId: "leaf-1",
      expandedLeafId: null,
      sessionIdsByLeafId: { "leaf-1": "sess-1", "leaf-2": "sess-2" },
    };
    workspace.storeState.activityBySessionId["sess-1"] = { state, title: "agent", isAgent: true };
    await act(async () => { render(<App />); });
    fireEvent.click(screen.getByRole("button", { name: "Close fixture pane" }));
    expect(workspace.closePane).toHaveBeenCalledWith("tab-1", "leaf-1");
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
  });

  it.each(["working", "waiting"] as const)("closes a single-pane tab via tab close without confirmation even for a %s agent when confirmCloseTab is disabled", async (state) => {
    localStorage.setItem("ferryx.settings.general", JSON.stringify({ confirmCloseTab: false }));
    workspace.storeState.activityBySessionId["sess-1"] = { state, title: "agent", isAgent: true };
    await act(async () => { render(<App />); });
    fireEvent.click(screen.getByRole("button", { name: "Close fixture tab" }));
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(workspace.closeTab).toHaveBeenCalledExactlyOnceWith("tab-1");
    expect(workspace.closePane).not.toHaveBeenCalled();
  });

  it("closes an idle focused pane through native Cmd+W without confirming for a busy sibling", async () => {
    workspace.storeState.layout.layoutsByTabId["tab-1"] = {
      root: {
        type: "split",
        direction: "horizontal",
        first: { type: "leaf", leafId: "leaf-1" },
        second: { type: "leaf", leafId: "leaf-2" },
        ratio: 0.5,
      },
      activeLeafId: "leaf-1",
      expandedLeafId: null,
      sessionIdsByLeafId: { "leaf-1": "sess-1", "leaf-2": "sess-2" },
    };
    workspace.storeState.activityBySessionId["sess-2"] = {
      state: "working", title: "agent", isAgent: true,
    };
    await act(async () => { render(<App />); });

    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(native.closeMenuHandler).toBeTypeOf("function");
    act(() => { native.closeMenuHandler?.(); });

    expect(workspace.closePane).toHaveBeenCalledExactlyOnceWith("tab-1", "leaf-1");
    expect(workspace.closeTab).not.toHaveBeenCalled();
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();

    // The mocked close leaves the split intact; closing the whole tab includes the busy sibling.
    fireEvent.click(screen.getByRole("button", { name: "Close fixture tab" }));
    expect(screen.getByRole("dialog")).toBeInTheDocument();
    expect(workspace.closeTab).not.toHaveBeenCalled();
  });

  it("routes the native Cmd+W menu accelerator to close the focused pane in a split terminal tab", async () => {
    const previousLayout = workspace.storeState.layout;
    workspace.storeState.layout = {
      ...previousLayout,
      tabs: previousLayout.tabs.map((tab) => (tab.id === "tab-1" ? { ...tab, kind: "terminal" } : tab)),
      layoutsByTabId: {
        ...previousLayout.layoutsByTabId,
        "tab-1": {
          root: {
            type: "split",
            direction: "horizontal",
            first: { type: "leaf", leafId: "leaf-1" },
            second: { type: "leaf", leafId: "leaf-2" },
            ratio: 0.5,
          },
          activeLeafId: "leaf-2",
          expandedLeafId: null,
          sessionIdsByLeafId: { "leaf-1": "sess-1", "leaf-2": "sess-2" },
        },
      },
    } as any;

    try {
      render(<App />);

      await waitFor(() => expect(native.onCloseTabMenu).toHaveBeenCalledOnce());
      native.closeMenuHandler?.();

      await waitFor(() => expect(workspace.closePane).toHaveBeenCalledWith("tab-1", "leaf-2"));
      expect(workspace.closeTab).not.toHaveBeenCalled();
    } finally {
      workspace.storeState.layout = previousLayout;
    }
  });

  it("reopens a closed browser split pane through the reopen-closed shortcut", async () => {
    const browser = await import("./lib/browserTauri");
    let shortcut!: (payload: import("./lib/browserTauri").BrowserShortcutRequestedPayload) => void;
    const subscribed = vi.spyOn(browser, "onBrowserShortcutRequested").mockImplementation(async (next) => {
      shortcut = next;
      return () => undefined;
    });
    const previousLayout = workspace.storeState.layout;
    workspace.storeState.layout = {
      ...previousLayout,
      tabs: previousLayout.tabs.map((tab) => (tab.id === "tab-1" ? { ...tab, kind: "terminal" } : tab)),
      layoutsByTabId: {
        ...previousLayout.layoutsByTabId,
        "tab-1": {
          root: { type: "split", direction: "horizontal", first: { type: "leaf", leafId: "leaf-1" }, second: { type: "leaf", leafId: "leaf-2" }, ratio: 0.5 },
          activeLeafId: "leaf-2",
          expandedLeafId: null,
          sessionIdsByLeafId: { "leaf-1": "sess-1" },
          contentsByLeafId: {
            "leaf-1": { kind: "terminal", sessionId: "sess-1" },
            "leaf-2": { kind: "browser", browser: { browserId: "pane-browser", url: "https://split.test/page", profileId: "work", worktreePath: "/repo" } },
          },
        },
      },
    } as any;
    try {
      render(<App />);
      await waitFor(() => expect(native.onCloseTabMenu).toHaveBeenCalledOnce());
      await waitFor(() => expect(subscribed).toHaveBeenCalled());
      native.closeMenuHandler?.();
      await waitFor(() => expect(workspace.closePane).toHaveBeenCalledWith("tab-1", "leaf-2"));
      act(() => shortcut({ browserId: "", action: "tab-reopen-closed" } as never));
      expect(workspace.createBrowserTab).toHaveBeenCalledWith("https://split.test/page", undefined, { profileId: "work", worktreePath: "/repo" });
    } finally {
      workspace.storeState.layout = previousLayout;
      subscribed.mockRestore();
    }
  });

  it("reopens into the Maho Space in Browser mode instead of the worktree layout", async () => {
    const browser = await import("./lib/browserTauri");
    const maho = await import("./components/browser/maho/MahoBrowserShell");
    const { sharedClosedTabStack } = await import("./lib/closedTabStack");
    localStorage.setItem("ferryx.activity.mode", "browser");
    sharedClosedTabStack().push({ kind: "browser", url: "https://maho.test/closed" });
    let shortcut!: (payload: import("./lib/browserTauri").BrowserShortcutRequestedPayload) => void;
    const subscribed = vi.spyOn(browser, "onBrowserShortcutRequested").mockImplementation(async (next) => {
      shortcut = next;
      return () => undefined;
    });
    const reopen = vi.spyOn(maho, "reopenClosedTabInBrowserMode").mockResolvedValue(true);
    try {
      render(<App />);
      await waitFor(() => expect(subscribed).toHaveBeenCalled());
      act(() => shortcut({ browserId: "", action: "tab-reopen-closed" } as never));
      expect(reopen).toHaveBeenCalledTimes(1);
      expect(workspace.createBrowserTab).not.toHaveBeenCalledWith("https://maho.test/closed", undefined, expect.anything());
      // The worktree path did not consume the entry; the Maho reopen owns it.
      expect(sharedClosedTabStack().pop()).toEqual({ kind: "browser", url: "https://maho.test/closed" });
    } finally {
      reopen.mockRestore();
      subscribed.mockRestore();
    }
  });

  it("routes the web Cmd+W shortcut to close the focused pane in a split terminal tab", async () => {
    const previousLayout = workspace.storeState.layout;
    workspace.storeState.layout = {
      ...previousLayout,
      tabs: previousLayout.tabs.map((tab) => (tab.id === "tab-1" ? { ...tab, kind: "terminal" } : tab)),
      layoutsByTabId: {
        ...previousLayout.layoutsByTabId,
        "tab-1": {
          root: {
            type: "split",
            direction: "horizontal",
            first: { type: "leaf", leafId: "leaf-1" },
            second: { type: "leaf", leafId: "leaf-2" },
            ratio: 0.5,
          },
          activeLeafId: "leaf-2",
          expandedLeafId: null,
          sessionIdsByLeafId: { "leaf-1": "sess-1", "leaf-2": "sess-2" },
        },
      },
    } as any;

    try {
      render(<App />);

      fireEvent.keyDown(window, { key: "w", metaKey: true });

      await waitFor(() => expect(workspace.closePane).toHaveBeenCalledWith("tab-1", "leaf-2"));
      expect(workspace.closeTab).not.toHaveBeenCalled();
    } finally {
      workspace.storeState.layout = previousLayout;
    }
  });

  it("routes the native Cmd+W menu accelerator to close an active browser tab", async () => {
    const prevLayout = workspace.storeState.layout;
    workspace.storeState.layout = {
      ...prevLayout,
      activeTabId: "browser-tab-1",
      tabs: [
        {
          id: "browser-tab-1",
          kind: "browser",
          label: "Ferryx Docs",
          url: "https://example.com",
          browserId: "browser-1",
        },
        ...prevLayout.tabs,
      ],
    } as any;

    try {
      render(<App />);

      await waitFor(() => expect(native.onCloseTabMenu).toHaveBeenCalledOnce());
      expect(native.closeMenuHandler).toBeTypeOf("function");
      native.closeMenuHandler?.();

      await waitFor(() => expect(workspace.closeTab).toHaveBeenCalledWith("browser-tab-1"));
    } finally {
      workspace.storeState.layout = prevLayout;
    }
  });

  it("routes http links to a built-in browser tab through the app-registered opener", async () => {
    const browserTauriModule = await import("./lib/browserTauri");
    const openExternalUrlSpy = vi.spyOn(browserTauriModule, "openExternalUrl").mockResolvedValue();
    try {
      render(<App />);

      await waitFor(() => expect(native.onNewTerminalTabMenu).toHaveBeenCalledOnce());

      // No test-side registerBuiltInBrowserLinkOpener call: the opener must come from App.
      const { routeHttpLink } = await import("./lib/linkRouting");
      await expect(
        routeHttpLink("https://example.com/from-terminal", { source: "terminal" }),
      ).resolves.toBe("builtin");
      expect(workspace.createBrowserTab).toHaveBeenCalledWith("https://example.com/from-terminal");
      expect(openExternalUrlSpy).not.toHaveBeenCalled();
    } finally {
      openExternalUrlSpy.mockRestore();
    }
  });

  it("routes a page-focused native Cmd+W to the Maho tab in Browser mode, not the hidden worktree pane", async () => {
    const browser = await import("./lib/browserTauri");
    const { BROWSER_MODE_SHORTCUT_EVENT } = await import("./components/browser/maho/MahoBrowserShell");
    localStorage.setItem("ferryx.activity.mode", "browser");
    let listener!: (payload: import("./lib/browserTauri").BrowserShortcutRequestedPayload) => void;
    const subscribed = vi.spyOn(browser, "onBrowserShortcutRequested").mockImplementation(async (next) => {
      listener = next;
      return () => undefined;
    });
    const actions: string[] = [];
    const record = (event: Event) => actions.push((event as CustomEvent<{ action: string }>).detail.action);
    window.addEventListener(BROWSER_MODE_SHORTCUT_EVENT, record);
    try {
      render(<App />);
      await waitFor(() => expect(subscribed).toHaveBeenCalled());
      act(() => listener({ browserId: "browser-1", action: "tab-close" } as never));
      expect(actions).toEqual(["close-tab"]);
      expect(workspace.closePane).not.toHaveBeenCalled();
      expect(workspace.closeTab).not.toHaveBeenCalled();
    } finally {
      window.removeEventListener(BROWSER_MODE_SHORTCUT_EVENT, record);
      subscribed.mockRestore();
    }
  });

  describe("page link clicks", () => {
    const base = { browserId: "browser-1", targetUrl: "https://example.com/next", modifier: false, profileId: "default", worktreePath: "/repo" };

    async function deliverLinkClick(payload: import("./lib/browserTauri").BrowserLinkClickedPayload) {
      const browser = await import("./lib/browserTauri");
      let listener!: (payload: import("./lib/browserTauri").BrowserLinkClickedPayload) => void;
      const subscribed = vi.spyOn(browser, "onBrowserLinkClicked").mockImplementation(async (next) => {
        listener = next;
        return () => undefined;
      });
      const navigate = vi.spyOn(browser, "navigateBrowser").mockResolvedValue(undefined as never);
      const external = vi.spyOn(browser, "openExternalUrl").mockResolvedValue();
      try {
        render(<App />);
        await waitFor(() => expect(subscribed).toHaveBeenCalled());
        act(() => listener(payload));
        return { navigate: [...navigate.mock.calls], external: [...external.mock.calls] };
      } finally {
        for (const spy of [subscribed, navigate, external]) spy.mockRestore();
      }
    }

    it("opens a _blank link in a new built-in tab", async () => {
      const calls = await deliverLinkClick({ ...base, blank: true });
      expect(workspace.createBrowserTab).toHaveBeenCalledWith(base.targetUrl, undefined, { profileId: "default", worktreePath: "/repo", background: false });
      expect(calls.navigate).toEqual([]);
      expect(calls.external).toEqual([]);
    });

    it("opens a middle-clicked link in a background built-in tab", async () => {
      await deliverLinkClick({ ...base, modifier: true, background: true });
      expect(workspace.createBrowserTab).toHaveBeenCalledWith(base.targetUrl, undefined, { profileId: "default", worktreePath: "/repo", background: true });
    });

    it("navigates the same tab on a plain click", async () => {
      const calls = await deliverLinkClick(base);
      expect(calls.navigate).toEqual([["browser-1", base.targetUrl]]);
      expect(workspace.createBrowserTab).not.toHaveBeenCalledWith(base.targetUrl, expect.anything(), expect.anything());
    });

    it("opens the system browser when the user chose it for modifier clicks", async () => {
      const { saveBrowserSettings } = await import("./lib/browserSettings");
      saveBrowserSettings({ modifierClickTarget: "external" });
      const calls = await deliverLinkClick({ ...base, modifier: true });
      expect(calls.external).toEqual([[base.targetUrl]]);
      expect(calls.navigate).toEqual([]);
    });
  });

  describe("browser new-window and external-scheme offers", () => {
    type Offer = import("./lib/browserTauri").BrowserNewWindowOffer;
    type ToastOptions = { action: { label: string; onClick: () => void }; onDismiss: () => void };

    async function renderWithOffers() {
      const browser = await import("./lib/browserTauri");
      const { toast } = await import("./components/ui/sonner");
      let listener!: (offer: Offer) => void;
      const subscribed = vi.spyOn(browser, "onBrowserNewWindowOffer").mockImplementation(async (next) => {
        listener = next;
        return () => undefined;
      });
      const scheme = vi.spyOn(browser, "openExternalScheme").mockResolvedValue();
      const dismissed = vi.spyOn(browser, "dismissNewWindowOffer").mockResolvedValue();
      const toastMock = vi.mocked(toast);
      toastMock.mockClear();
      const view = render(<App />);
      await waitFor(() => expect(subscribed).toHaveBeenCalled());
      const offerCalls = () => toastMock.mock.calls.filter(([, options]) =>
        String((options as { id?: string } | undefined)?.id ?? "").startsWith("browser-offer:"));
      return {
        deliver: (offer: Offer) => act(() => listener(offer)),
        offerCalls,
        options: (index: number) => offerCalls()[index][1] as unknown as ToastOptions,
        scheme,
        dismissed,
        unmount: () => view.unmount(),
        restore: () => { subscribed.mockRestore(); scheme.mockRestore(); dismissed.mockRestore(); },
      };
    }

    // F_links r7 N2: a settled prompt's late onDismiss (sonner runs it a frame after
    // toast.dismiss) must not free the host slot a same-URL re-offer now holds.
    it("keeps a same-URL re-offer's host slot when the settled prompt dismisses late", async () => {
      const browser = await import("./lib/browserTauri");
      let openListener!: Parameters<typeof browser.onBrowserOpenRequested>[0];
      const opens = vi.spyOn(browser, "onBrowserOpenRequested").mockImplementation(async (next) => {
        openListener = next;
        return () => undefined;
      });
      const harness = await renderWithOffers();
      try {
        await waitFor(() => expect(opens).toHaveBeenCalled());
        const url = "https://popup.test/";
        harness.deliver({ browserId: "browser-1", url, schemeKind: "web" });
        // The page's popup for that URL settles prompt 0; the tab then offers the same URL again.
        act(() => openListener({ browserId: "browser-1", targetUrl: url, profileId: "default", openerBrowserId: "browser-1", popupHandle: "h1" } as Parameters<typeof openListener>[0]));
        harness.deliver({ browserId: "browser-1", url, schemeKind: "web" });
        expect(harness.offerCalls()).toHaveLength(2);
        harness.dismissed.mockClear();
        act(() => harness.options(0).onDismiss());
        expect(harness.dismissed).not.toHaveBeenCalled();
        // Prompt 1 still holds the tab's slot, so a further offer is dropped.
        harness.deliver({ browserId: "browser-1", url: "https://other.test/", schemeKind: "web" });
        expect(harness.offerCalls()).toHaveLength(2);
        // Dismissing prompt 1 itself frees the host slot, and the next offer is shown.
        act(() => harness.options(1).onDismiss());
        expect(harness.dismissed.mock.calls).toEqual([["browser-1", url]]);
        harness.deliver({ browserId: "browser-1", url: "https://next.test/", schemeKind: "web" });
        expect(harness.offerCalls()).toHaveLength(3);
      } finally {
        harness.restore();
        opens.mockRestore();
      }
    });

    it("frees the host's pending offers when the listener is torn down", async () => {
      const harness = await renderWithOffers();
      try {
        harness.deliver({ browserId: "browser-1", url: "https://popup.test/", schemeKind: "web" });
        harness.deliver({ browserId: "browser-2", url: "mailto:a@b.test", schemeKind: "external" });
        harness.deliver({ browserId: "browser-3", url: "https://settled.test/", schemeKind: "web" });
        act(() => harness.options(2).onDismiss());
        harness.dismissed.mockClear();
        harness.unmount();
        expect(harness.dismissed.mock.calls).toEqual([
          ["browser-1", "https://popup.test/"],
          ["browser-2", "mailto:a@b.test"],
        ]);
      } finally {
        harness.restore();
      }
    });

    it("creates a native new-window tab with the id the host bound its popup handle to", async () => {
      const browser = await import("./lib/browserTauri");
      let openListener!: Parameters<typeof browser.onBrowserOpenRequested>[0];
      const subscribed = vi.spyOn(browser, "onBrowserOpenRequested").mockImplementation(async (next) => {
        openListener = next;
        return () => undefined;
      });
      try {
        render(<App />);
        await waitFor(() => expect(subscribed).toHaveBeenCalled());
        act(() => openListener({ browserId: "opener-1", targetUrl: "https://popup.test/", profileId: "default", newBrowserId: "native-tab-1" }));
        expect(workspace.createBrowserTab).toHaveBeenCalledWith("https://popup.test/", undefined, {
          profileId: "default",
          worktreePath: undefined,
          browserId: "native-tab-1",
          opener: undefined,
        });
      } finally {
        subscribed.mockRestore();
      }
    });

    it("creates nothing while a remote host is active and has the host drop the native tab's link", async () => {
      const browser = await import("./lib/browserTauri");
      const { remoteHostStore } = await import("./state/remoteHostStore");
      let openListener!: Parameters<typeof browser.onBrowserOpenRequested>[0];
      const subscribed = vi.spyOn(browser, "onBrowserOpenRequested").mockImplementation(async (next) => {
        openListener = next;
        return () => undefined;
      });
      const declined = vi.spyOn(browser, "declineNativePopup").mockResolvedValue();
      remoteHostStore.setHosts([{
        hostId: "open-remote-host",
        name: "Studio Mac",
        address: "100.64.0.12",
        transport: "tailscale",
        authStatus: "paired",
        online: true,
      }]);
      remoteHostStore.setActiveHost("open-remote-host");
      try {
        render(<App />);
        await waitFor(() => expect(subscribed).toHaveBeenCalled());
        workspace.createBrowserTab.mockClear();
        act(() => openListener({ browserId: "opener-1", targetUrl: "https://popup.test/", profileId: "default", newBrowserId: "native-tab-1" }));
        // A broker popup carries no host-made tab id, so there is nothing to drop.
        act(() => openListener({ browserId: "opener-1", targetUrl: "https://other.test/", profileId: "default" }));
        expect(workspace.createBrowserTab).not.toHaveBeenCalled();
        expect(declined.mock.calls).toEqual([["opener-1", "native-tab-1"]]);
      } finally {
        subscribed.mockRestore();
        declined.mockRestore();
        remoteHostStore.reset();
      }
    });

    it("has the host drop a native tab's link when creating that tab fails", async () => {
      const browser = await import("./lib/browserTauri");
      let openListener!: Parameters<typeof browser.onBrowserOpenRequested>[0];
      const subscribed = vi.spyOn(browser, "onBrowserOpenRequested").mockImplementation(async (next) => {
        openListener = next;
        return () => undefined;
      });
      const declined = vi.spyOn(browser, "declineNativePopup").mockResolvedValue();
      try {
        render(<App />);
        await waitFor(() => expect(subscribed).toHaveBeenCalled());
        workspace.createBrowserTab.mockRejectedValueOnce(new Error("create failed"));
        act(() => openListener({ browserId: "opener-1", targetUrl: "https://popup.test/", profileId: "default", newBrowserId: "native-tab-1" }));
        await waitFor(() => expect(declined.mock.calls).toEqual([["opener-1", "native-tab-1"]]));
        // A failed broker popup has no host-made id, so there is nothing to drop.
        const brokerFailure = new Error("broker create failed");
        workspace.createBrowserTab.mockRejectedValueOnce(brokerFailure);
        act(() => openListener({ browserId: "opener-1", targetUrl: "https://other.test/", profileId: "default" }));
        await waitFor(() => expect(workspace.reportRuntimeError).toHaveBeenCalledWith(brokerFailure));
        expect(declined).toHaveBeenCalledTimes(1);
      } finally {
        subscribed.mockRestore();
        declined.mockRestore();
      }
    });

    it("takes down a tab's offer prompt when the page's popup for that URL opens", async () => {
      const browser = await import("./lib/browserTauri");
      const { toast } = await import("./components/ui/sonner");
      let openListener!: Parameters<typeof browser.onBrowserOpenRequested>[0];
      const opens = vi.spyOn(browser, "onBrowserOpenRequested").mockImplementation(async (next) => {
        openListener = next;
        return () => undefined;
      });
      const harness = await renderWithOffers();
      try {
        await waitFor(() => expect(opens).toHaveBeenCalled());
        harness.deliver({ browserId: "browser-1", url: "https://popup.test/", schemeKind: "web" });
        harness.deliver({ browserId: "browser-2", url: "https://keep.test/", schemeKind: "web" });
        vi.mocked(toast.dismiss).mockClear();
        act(() => openListener({ browserId: "browser-1", targetUrl: "https://popup.test/", profileId: "default", openerBrowserId: "browser-1", popupHandle: "h1" } as Parameters<typeof openListener>[0]));
        // Another URL from the same tab, and another tab's prompt, stay up.
        act(() => openListener({ browserId: "browser-2", targetUrl: "https://elsewhere.test/", profileId: "default" }));
        expect(vi.mocked(toast.dismiss).mock.calls).toEqual([[(harness.options(0) as unknown as { id: string }).id]]);
        // The prompt is settled: the tab may offer again at once.
        harness.deliver({ browserId: "browser-1", url: "https://next.test/", schemeKind: "web" });
        // r6 D4: the next prompt has its own id, and the settled prompt's late onDismiss (sonner
        // runs it a frame after toast.dismiss) neither frees the new slot nor takes the new prompt.
        const next = harness.options(2) as unknown as { id: string };
        expect(next.id).not.toBe((harness.options(0) as unknown as { id: string }).id);
        harness.dismissed.mockClear();
        act(() => harness.options(0).onDismiss());
        harness.deliver({ browserId: "browser-1", url: "https://swap.test/", schemeKind: "web" });
        expect(harness.offerCalls()).toHaveLength(3);
        expect(harness.offerCalls().map(([, options]) => (options as unknown as { description: string }).description))
          .toEqual(["https://popup.test/", "https://keep.test/", "https://next.test/"]);
      } finally {
        harness.restore();
        opens.mockRestore();
      }
    });

    it("frees the host's pending offer when a web offer is accepted", async () => {
      const harness = await renderWithOffers();
      try {
        harness.deliver({ browserId: "browser-1", url: "https://popup.test/", schemeKind: "web" });
        act(() => harness.options(0).action.onClick());
        expect(harness.dismissed.mock.calls).toEqual([["browser-1", "https://popup.test/"]]);
        // An external confirm takes the offer itself, so it is not dismissed as well.
        harness.deliver({ browserId: "browser-2", url: "mailto:a@b.test", schemeKind: "external" });
        act(() => harness.options(1).action.onClick());
        expect(harness.dismissed.mock.calls).toEqual([["browser-1", "https://popup.test/"]]);
      } finally {
        harness.restore();
      }
    });

    it("frees the host's pending offer without a prompt while a remote host is active", async () => {
      const { remoteHostStore } = await import("./state/remoteHostStore");
      remoteHostStore.setHosts([{
        hostId: "offer-remote-host",
        name: "Studio Mac",
        address: "100.64.0.12",
        transport: "tailscale",
        authStatus: "paired",
        online: true,
      }]);
      remoteHostStore.setActiveHost("offer-remote-host");
      const harness = await renderWithOffers();
      try {
        harness.deliver({ browserId: "browser-1", url: "https://popup.test/", schemeKind: "web" });
        expect(harness.offerCalls()).toHaveLength(0);
        expect(harness.dismissed.mock.calls).toEqual([["browser-1", "https://popup.test/"]]);
      } finally {
        harness.restore();
        remoteHostStore.reset();
      }
    });

    it("opens an offered web window in a new tab only after Open is clicked", async () => {
      const harness = await renderWithOffers();
      try {
        harness.deliver({ browserId: "browser-1", url: "https://popup.test/", schemeKind: "web" });
        expect(harness.offerCalls()).toHaveLength(1);
        expect(harness.offerCalls()[0][0]).toBe("Open in new tab?");
        expect(workspace.createBrowserTab).not.toHaveBeenCalledWith("https://popup.test/", expect.anything(), expect.anything());
        act(() => harness.options(0).action.onClick());
        expect(harness.options(0).action.label).toBe("Open");
        expect(workspace.createBrowserTab).toHaveBeenCalledWith("https://popup.test/", undefined, { profileId: undefined, worktreePath: undefined });
        expect(harness.scheme).not.toHaveBeenCalled();
      } finally {
        harness.restore();
      }
    });

    it("hands a confirmed external scheme to the OS through openExternalScheme", async () => {
      const harness = await renderWithOffers();
      try {
        harness.deliver({ browserId: "browser-1", url: "mailto:a@b.test", schemeKind: "external" });
        expect(harness.offerCalls()[0][0]).toBe("Open this link in another app?");
        act(() => harness.options(0).action.onClick());
        expect(harness.scheme).toHaveBeenCalledWith("browser-1", "mailto:a@b.test");
        expect(workspace.createBrowserTab).not.toHaveBeenCalledWith("mailto:a@b.test", expect.anything(), expect.anything());
      } finally {
        harness.restore();
      }
    });

    it("keeps one pending prompt per tab until it is settled", async () => {
      const harness = await renderWithOffers();
      try {
        harness.deliver({ browserId: "browser-1", url: "https://one.test/", schemeKind: "web" });
        harness.deliver({ browserId: "browser-1", url: "https://two.test/", schemeKind: "web" });
        harness.deliver({ browserId: "browser-2", url: "https://other.test/", schemeKind: "web" });
        expect(harness.offerCalls().map(([, options]) => (options as unknown as { description: string }).description))
          .toEqual(["https://one.test/", "https://other.test/"]);
        act(() => harness.options(0).onDismiss());
        harness.deliver({ browserId: "browser-1", url: "https://three.test/", schemeKind: "web" });
        expect(harness.offerCalls()).toHaveLength(3);
      } finally {
        harness.restore();
      }
    });

    it("frees the host's pending offer when a prompt is dismissed or expires", async () => {
      const harness = await renderWithOffers();
      try {
        harness.deliver({ browserId: "browser-1", url: "mailto:a@b.test", schemeKind: "external" });
        harness.deliver({ browserId: "browser-2", url: "https://two.test/", schemeKind: "web" });
        act(() => harness.options(0).onDismiss());
        act(() => (harness.options(1) as unknown as { onAutoClose: () => void }).onAutoClose());
        expect(harness.dismissed.mock.calls).toEqual([
          ["browser-1", "mailto:a@b.test"],
          ["browser-2", "https://two.test/"],
        ]);
        expect(harness.scheme).not.toHaveBeenCalled();
      } finally {
        harness.restore();
      }
    });
  });

  it("shows tab close confirmation when confirmCloseTab is enabled, cancelling on reject and closing on confirm", async () => {
    localStorage.setItem("ferryx.settings.general", JSON.stringify({ confirmCloseTab: true }));
    await act(async () => { render(<App />); });
    fireEvent.click(screen.getByRole("button", { name: "Close fixture tab" }));

    // Dialog appears
    const dialog = await screen.findByRole("dialog", { name: /close tab/i });
    expect(dialog).toBeInTheDocument();
    expect(workspace.closeTab).not.toHaveBeenCalled();

    // Cancel does not close
    const cancelButton = screen.getByRole("button", { name: /cancel/i });
    fireEvent.click(cancelButton);
    expect(screen.queryByRole("dialog", { name: /close tab/i })).not.toBeInTheDocument();
    expect(workspace.closeTab).not.toHaveBeenCalled();

    // Trigger again and confirm
    fireEvent.click(screen.getByRole("button", { name: "Close fixture tab" }));
    const dialog2 = await screen.findByRole("dialog", { name: /close tab/i });
    expect(dialog2).toBeInTheDocument();

    const confirmButton = within(dialog2).getByRole("button", { name: /close tab/i });
    fireEvent.click(confirmButton);

    await waitFor(() => expect(workspace.closeTab).toHaveBeenCalledWith("tab-1"));
  });

  it("uses the canonical folder-derived project on an empty native startup", async () => {
    native.isTauriRuntime.mockReturnValue(true);

    render(<App />);

    await waitFor(() => expect(native.getInitialProject).toHaveBeenCalledOnce());
    expect(await screen.findByText("Active project orca-lite")).toBeInTheDocument();
    expect(localStorage.getItem(PROJECTS_STORAGE_KEY)).toBe(JSON.stringify([{ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite" }]));
    expect(localStorage.getItem(ACTIVE_PROJECT_STORAGE_KEY)).toBe("orca-lite");
  });

  it("falls back to stored projects and initializes bootstrap when getInitialProject rejects", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "my-project", repoRoot: "/repo/my-project" }]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "my-project");
    native.getInitialProject.mockRejectedValue(new Error("Repository root invalid or not found at '/'"));

    render(<App />);

    expect(await screen.findByText("Active project my-project")).toBeInTheDocument();
  });

  it("starts update polling on native mount and stops it on unmount", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    let view!: ReturnType<typeof render>;
    await act(async () => { view = render(<App />); });
    expect(updater.startUpdatePolling).toHaveBeenCalledOnce();
    view.unmount();
    expect(updater.stopUpdatePolling).toHaveBeenCalledOnce();
  });

  it("renders genuine empty state and does not create phantom default workspace when getInitialProject rejects without stored projects", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    native.getInitialProject.mockRejectedValue(new Error("filesystem root cannot be registered as a startup workspace"));

    render(<App />);

    expect(await screen.findByTestId("no-projects-view")).toBeInTheDocument();
    expect(screen.getByText("No projects")).toBeInTheDocument();
    expect(screen.queryByText("default")).not.toBeInTheDocument();
    expect(native.spawnTerminal).not.toHaveBeenCalled();
    expect(native.spawnTerminalDetailed).not.toHaveBeenCalled();
  });

  it("checks for a signed update when the native app starts", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    const runtimeDescriptor = Object.getOwnPropertyDescriptor(globalThis, "isTauri");
    Object.defineProperty(globalThis, "isTauri", { configurable: true, value: true });
    // The availability check is the Rust `cmd_updater_check` command.
    const internals = (window as any).__TAURI_INTERNALS__;
    const originalInvoke = internals.invoke;
    internals.invoke = (cmd: string, ...rest: unknown[]) =>
      cmd === "cmd_updater_check" ? updater.check() : originalInvoke(cmd, ...rest);
    let checked!: () => void;
    const request = new Promise<void>((resolve) => { checked = resolve; });
    updater.check.mockImplementation(async () => {
      checked();
      return null;
    });
    let deadline: ReturnType<typeof setTimeout> | undefined;
    const failure = new Promise<never>((_, reject) => {
      deadline = setTimeout(() => reject(new Error("Startup update check not received")), 5000);
    });
    try {
      await act(async () => {
        render(<App />);
      });
      await Promise.race([request, failure]);
      expect(updater.check).toHaveBeenCalledOnce();
    } finally {
      clearTimeout(deadline);
      cleanup();
      internals.invoke = originalInvoke;
      if (runtimeDescriptor) Object.defineProperty(globalThis, "isTauri", runtimeDescriptor);
      else Reflect.deleteProperty(globalThis, "isTauri");
    }
  });

  it("restores projects lost from WebView storage using the native session catalog", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite" }]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "orca-lite");
    native.loadSession.mockResolvedValue({
      version: 2,
      timestamp: Date.now(),
      activeWorkspaceId: "beta",
      workspaces: {
        alpha: {
          workspaceId: "alpha",
          repoRoot: "/repos/alpha",
          worktrees: [],
          activeWorktreePath: "/repos/alpha",
          layout: {
            splitMode: "none",
            primaryTabId: null,
            secondaryTabId: null,
            activeTabId: null,
            tabs: [],
          },
          terminalSessions: {},
        },
        beta: {
          workspaceId: "beta",
          repoRoot: "/repos/beta",
          worktrees: [],
          activeWorktreePath: "/repos/beta",
          layout: {
            splitMode: "none",
            primaryTabId: null,
            secondaryTabId: null,
            activeTabId: null,
            tabs: [],
          },
          terminalSessions: {},
        },
      },
    });

    render(<App />);

    expect(await screen.findByText("Active project beta")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Project alpha" })).toBeInTheDocument();
    expect(JSON.parse(localStorage.getItem(PROJECTS_STORAGE_KEY) ?? "[]")).toEqual(
      expect.arrayContaining([
        expect.objectContaining({ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite" }),
        expect.objectContaining({ workspaceId: "alpha", repoRoot: "/repos/alpha" }),
        expect.objectContaining({ workspaceId: "beta", repoRoot: "/repos/beta" }),
      ]),
    );
    expect(localStorage.getItem(ACTIVE_PROJECT_STORAGE_KEY)).toBe("beta");
  });

  it("restores multi-project native session catalog when single persisted project differs from startup", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    native.getInitialProject.mockResolvedValue({ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite" });
    localStorage.setItem(
      PROJECTS_STORAGE_KEY,
      JSON.stringify([{ workspaceId: "orca-lite-release-verify-13768", repoRoot: "/repo/orca-lite-release-verify-13768" }]),
    );
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "orca-lite-release-verify-13768");
    native.loadSession.mockResolvedValue({
      version: 2,
      timestamp: Date.now(),
      activeWorkspaceId: "orca-lite-release-verify-13768",
      workspaces: {
        "orca-lite-release-verify-13768": {
          workspaceId: "orca-lite-release-verify-13768",
          repoRoot: "/repo/orca-lite-release-verify-13768",
          worktrees: [],
          activeWorktreePath: "/repo/orca-lite-release-verify-13768",
          layout: { splitMode: "none", primaryTabId: null, secondaryTabId: null, activeTabId: null, tabs: [] },
          terminalSessions: {},
        },
        "superwiki-mail-otp": {
          workspaceId: "superwiki-mail-otp",
          repoRoot: "/repo/superwiki-mail-otp",
          worktrees: [],
          activeWorktreePath: "/repo/superwiki-mail-otp",
          layout: { splitMode: "none", primaryTabId: null, secondaryTabId: null, activeTabId: null, tabs: [] },
          terminalSessions: {},
        },
      },
    });

    render(<App />);

    expect(await screen.findByText("Active project orca-lite-release-verify-13768")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Project superwiki-mail-otp" })).toBeInTheDocument();
    expect(localStorage.getItem(ACTIVE_PROJECT_STORAGE_KEY)).toBe("orca-lite-release-verify-13768");
  });

  it("does not restore historical projects into an existing multi-project catalog", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    localStorage.setItem(
      PROJECTS_STORAGE_KEY,
      JSON.stringify([
        { workspaceId: "orca-lite", repoRoot: "/repo/orca-lite" },
        { workspaceId: "current", repoRoot: "/repos/current" },
      ]),
    );
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "current");
    native.loadSession.mockResolvedValue({
      version: 2,
      timestamp: Date.now(),
      activeWorkspaceId: "historical",
      workspaces: {
        historical: {
          workspaceId: "historical",
          repoRoot: "/repos/historical",
          worktrees: [],
          activeWorktreePath: "/repos/historical",
          layout: {
            splitMode: "none",
            primaryTabId: null,
            secondaryTabId: null,
            activeTabId: null,
            tabs: [],
          },
          terminalSessions: {},
        },
      },
    });

    render(<App />);

    expect(await screen.findByText("Active project current")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Project historical" })).not.toBeInTheDocument();
    expect(localStorage.getItem(ACTIVE_PROJECT_STORAGE_KEY)).toBe("current");
  });

  it("keeps the native shell initializing until persisted workspace tabs are preloaded", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    let resolveSession!: (session: null) => void;
    const sessionPromise = new Promise<null>((resolve) => {
      resolveSession = resolve;
    });
    native.loadSession.mockImplementation(() => sessionPromise);

    render(<App />);

    await waitFor(() => expect(native.loadSession).toHaveBeenCalled());
    expect(screen.getByLabelText("Initializing project")).toBeInTheDocument();
    expect(screen.queryByText("Active project orca-lite")).not.toBeInTheDocument();

    await act(async () => {
      resolveSession(null);
      await sessionPromise;
    });

    expect(await screen.findByText("Active project orca-lite")).toBeInTheDocument();
  });

  it("migrates the legacy default placeholder to the canonical native project", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "default", repoRoot: "." }]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "default");

    render(<App />);

    expect(await screen.findByText("Active project orca-lite")).toBeInTheDocument();
    expect(localStorage.getItem(PROJECTS_STORAGE_KEY)).toBe(JSON.stringify([{ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite" }]));
    expect(localStorage.getItem(ACTIVE_PROJECT_STORAGE_KEY)).toBe("orca-lite");
  });

  it("removes a project via RemoveProjectDialog and switches active project when removing the active one", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    const projects = [
      { workspaceId: "project-1", repoRoot: "/repos/project-1" },
      { workspaceId: "project-2", repoRoot: "/repos/project-2" },
    ];
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify(projects));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "project-1");

    render(<App />);

    expect(await screen.findByText("Active project project-1")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Remove project project-1" })).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Remove project project-1" }));

    const dialog = await screen.findByRole("dialog", { name: "Remove Project" });
    expect(dialog).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Remove Project" }));

    await waitFor(() => {
      expect(screen.queryByRole("dialog", { name: "Remove Project" })).not.toBeInTheDocument();
    });

    expect(await screen.findByText("Active project project-2")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Project project-1" })).not.toBeInTheDocument();
  });

  it("names a removed remote project by its folder and host, not by its id", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    const { toast } = await import("./components/ui/sonner");
    vi.mocked(toast.success).mockClear();
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([
      { workspaceId: "project-1", repoRoot: "/repos/project-1" },
      { workspaceId: "ssh:0123abcd", repoRoot: "/srv/api", gitRoot: null, target: { kind: "ssh", hostId: "build" } },
    ]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "project-1");

    render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: "Remove project ssh:0123abcd" }));
    fireEvent.click(await screen.findByRole("button", { name: "Remove Project" }));

    await waitFor(() => expect(toast.success).toHaveBeenCalledWith("Removed project api (build)"));
  });

  it("shows a genuine empty state and does not re-register the default project after removing the last project", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "only-project", repoRoot: "/repos/only" }]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "only-project");
    native.registerProject.mockClear();

    render(<App />);

    expect(await screen.findByText("Active project only-project")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Remove project only-project" }));
    fireEvent.click(await screen.findByRole("button", { name: "Remove Project" }));

    // Genuine empty state: no-projects prompt instead of a resurrected default workspace.
    expect(await screen.findByTestId("no-projects-view")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Add Project" })).toBeInTheDocument();

    // The empty catalog is persisted verbatim and the default (".") is never registered.
    await waitFor(() => {
      expect(localStorage.getItem(PROJECTS_STORAGE_KEY)).toBe("[]");
    });
    // The boot heal and the active-project registration may both target the boot project,
    // but the default (".") must never be registered after removal.
    expect(native.registerProject.mock.calls.length).toBeGreaterThanOrEqual(1);
    for (const [request] of native.registerProject.mock.calls) {
      expect(request).toEqual({ workspaceId: "only-project", repoPath: "/repos/only" });
    }
  });

  it("scopes WorktreeDeleteDialog workspaceId to the owning project of the deleted worktree", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    const projects = [
      { workspaceId: "project-1", repoRoot: "/repos/project-1" },
      { workspaceId: "project-2", repoRoot: "/repos/project-2" },
    ];
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify(projects));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "project-1");

    const worktreeProj2: Worktree = {
      path: "/repos/project-2/.orca-worktrees/project-2/feature-x",
      head: "def456",
      branch: "refs/heads/orca/project-2/feature-x",
      bare: false,
      detached: false,
      locked: null,
      prunable: null,
    };

    workspace.storeState = {
      ...workspace.storeState,
      worktrees: [worktreeProj2],
    };

    render(<App />);

    expect(await screen.findByText("Active project project-1")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: `Delete worktree ${worktreeProj2.path}` })).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: `Delete worktree ${worktreeProj2.path}` }));

    const deleteDialog = await screen.findByTestId("worktree-delete-dialog");
    expect(deleteDialog).toHaveAttribute("data-workspace-id", "project-2");
    expect(deleteDialog).toHaveAttribute("data-worktree-path", worktreeProj2.path);
  });

  it("detaches worktree browser splits only after deletion is confirmed, never when the dialog is cancelled", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    const project = { workspaceId: "project-del", repoRoot: "/repos/project-del" };
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([project]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, project.workspaceId);
    native.registerProject.mockResolvedValue(project);

    const worktree: Worktree = {
      path: "/repos/project-del/.orca-worktrees/project-del/feature-del",
      head: "abc123",
      branch: "refs/heads/orca/project-del/feature-del",
      bare: false,
      detached: false,
      locked: null,
      prunable: null,
    };
    workspace.storeState = { ...workspace.storeState, worktrees: [worktree] };

    const { browserStore } = await import("./state/browserStore");
    const detachSpy = vi.spyOn(browserStore, "detachAllForWorkspace");

    try {
      render(<App />);
      expect(await screen.findByText("Active project project-del")).toBeInTheDocument();

      // Opening the dialog must not detach anything: cancelling has to leave splits intact.
      fireEvent.click(screen.getByRole("button", { name: `Delete worktree ${worktree.path}` }));
      expect(await screen.findByTestId("worktree-delete-dialog")).toBeInTheDocument();
      expect(detachSpy).not.toHaveBeenCalled();

      fireEvent.click(screen.getByRole("button", { name: "Cancel delete" }));
      await waitFor(() => expect(screen.queryByTestId("worktree-delete-dialog")).toBeNull());
      expect(detachSpy).not.toHaveBeenCalled();

      // Confirming is the only path that drops this worktree's split references.
      fireEvent.click(screen.getByRole("button", { name: `Delete worktree ${worktree.path}` }));
      expect(await screen.findByTestId("worktree-delete-dialog")).toBeInTheDocument();
      expect(detachSpy).not.toHaveBeenCalled();

      fireEvent.click(screen.getByRole("button", { name: "Confirm delete" }));
      await waitFor(() => expect(detachSpy).toHaveBeenCalled());
      expect(detachSpy).toHaveBeenCalledWith("project-del");
    } finally {
      detachSpy.mockRestore();
    }
  });

  it("migrates legacy rorca/orca storage keys to ferryx namespace on startup (F10)", async () => {
    const project = { workspaceId: "migrated-proj", repoRoot: "/repos/migrated" };
    localStorage.setItem("rorca.projects", JSON.stringify([project]));
    localStorage.setItem("rorca.active-project", project.workspaceId);
    localStorage.setItem("orca.sidebar.open", "false");
    native.registerProject.mockResolvedValue(project);

    render(<App />);

    await waitFor(() =>
      expect(native.registerProject).toHaveBeenCalledWith({
        workspaceId: project.workspaceId,
        repoPath: project.repoRoot,
      }),
    );

    expect(localStorage.getItem(PROJECTS_STORAGE_KEY)).toBe(JSON.stringify([project]));
    expect(localStorage.getItem(ACTIVE_PROJECT_STORAGE_KEY)).toBe(project.workspaceId);
    expect(localStorage.getItem(SIDEBAR_OPEN_STORAGE_KEY)).toBe("false");
  });

  it("heals a legacy project entry (no gitRoot) into a git-backed project on startup", async () => {
    const legacy = { workspaceId: "legacy-git", repoRoot: "/repos/legacy-git" };
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([legacy]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, legacy.workspaceId);
    native.registerProject.mockResolvedValue({
      workspaceId: legacy.workspaceId,
      repoRoot: legacy.repoRoot,
      gitRoot: legacy.repoRoot,
    });

    render(<App />);

    expect(await screen.findByText("Active project legacy-git")).toBeInTheDocument();
    expect(screen.queryByText("Worktrees are unavailable for non-Git projects.")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Add worktree to legacy-git" })).toBeInTheDocument();
    const persisted = JSON.parse(localStorage.getItem(PROJECTS_STORAGE_KEY) ?? "[]");
    expect(persisted).toEqual([legacy]);
  });

  it("re-registers the active persisted project before refreshing its worktrees", async () => {
    const project = { workspaceId: "rorca", repoRoot: "/repos/rorca" };
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([project]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, project.workspaceId);
    native.registerProject.mockResolvedValue(project);

    render(<App />);

    await waitFor(() =>
      expect(native.registerProject).toHaveBeenCalledWith({
        workspaceId: project.workspaceId,
        repoPath: project.repoRoot,
      }),
    );
    await waitFor(() => expect(workspace.refreshWorktrees).toHaveBeenCalled());
  });

  it("opens a registered project's real branch-dropdown worktree flow", async () => {
    const registration = Promise.resolve({ workspaceId: "rorca", repoRoot: "/repos/rorca" });
    const branches = Promise.resolve({ branches: [{ name: "main", isCurrent: true }], tags: [] });
    native.registerProject.mockReturnValue(registration);
    native.listProjectRefs.mockReturnValue(branches);

    await act(async () => { render(<App />); });

    fireEvent.click(screen.getByRole("button", { name: "Add project" }));
    fireEvent.click(screen.getByTestId("project-type-local"));
    expect(screen.getByRole("dialog", { name: "Add Project" })).toBeInTheDocument();
    fireEvent.change(screen.getByRole("textbox", { name: "Workspace id" }), { target: { value: "rorca" } });
    fireEvent.change(screen.getByRole("textbox", { name: "Repository path" }), { target: { value: "/repos/rorca" } });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Add Project" }));
      await registration;
    });

    expect(screen.getByText("Project rorca")).toBeInTheDocument();
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Add worktree to rorca" }));
      await branches;
    });

    expect(screen.getByRole("form", { name: "Add Worktree" })).toBeInTheDocument();
    expect(native.listProjectRefs).toHaveBeenCalledWith("rorca");
    expect(screen.getByRole("combobox", { name: "Base ref" })).toBeInTheDocument();
  });

  it("opens worktree creation for the clicked non-active project", async () => {
    const projects = [
      { workspaceId: "alpha", repoRoot: "/repos/alpha" },
      { workspaceId: "beta", repoRoot: "/repos/beta" },
    ];
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify(projects));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "alpha");
    native.registerProject.mockImplementation(async ({ workspaceId }: { workspaceId: string }) => ({
      workspaceId,
      repoRoot: `/repos/${workspaceId}`,
    }));
    native.listProjectRefs.mockResolvedValue({ branches: [{ name: "beta-main", isCurrent: true }], tags: [] });

    render(<App />);

    fireEvent.click(screen.getByRole("button", { name: "Add worktree to beta" }));

    expect(await screen.findByRole("heading", { name: "Add Worktree · beta" })).toBeInTheDocument();
    await waitFor(() => expect(native.listProjectRefs).toHaveBeenCalledWith("beta"));
  });

  it("switches to the non-active project before opening its created worktree", async () => {
    const projects = [
      { workspaceId: "alpha", repoRoot: "/repos/alpha" },
      { workspaceId: "beta", repoRoot: "/repos/beta" },
    ];
    const betaWorktree = { path: "/repos/beta/.orca-worktrees/beta/new-worktree", branch: "refs/heads/orca/beta/new-worktree" };
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify(projects));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "alpha");
    native.registerProject.mockImplementation(async ({ workspaceId }: { workspaceId: string }) => ({
      workspaceId,
      repoRoot: `/repos/${workspaceId}`,
    }));
    native.listProjectRefs.mockResolvedValue({ branches: [{ name: "beta-main", isCurrent: true }], tags: [] });
    native.createWorktree.mockResolvedValue(betaWorktree);
    workspace.refreshWorktrees.mockImplementation(() => {
      if (!workspace.storeState.worktrees.some((worktree: { path: string }) => worktree.path === betaWorktree.path)) {
        workspace.storeState.worktrees.push(betaWorktree);
      }
    });

    try {
      render(<App />);
      fireEvent.click(screen.getByRole("button", { name: "Add worktree to beta" }));
      await screen.findByRole("heading", { name: "Add Worktree · beta" });

      fireEvent.change(screen.getByRole("textbox", { name: "Worktree slug" }), { target: { value: "new-worktree" } });
      fireEvent.click(screen.getByRole("button", { name: "Create Worktree" }));

      await waitFor(() =>
        expect(native.createWorktree).toHaveBeenCalledWith({
          workspaceId: "beta",
          worktree: { wsId: "beta", slug: "new-worktree" },
          baseRef: "beta-main",
        }),
      );
      expect(await screen.findByText("Active project beta")).toBeInTheDocument();
      await waitFor(() => expect(workspace.ensureTabForWorktree).toHaveBeenCalledWith(betaWorktree));
    } finally {
      workspace.storeState.worktrees = workspace.storeState.worktrees.filter(
        (worktree: { path: string }) => worktree.path !== betaWorktree.path,
      );
    }
  });

  it("starts the agent chosen for a worktree created in a non-active project after the switch", async () => {
    const projects = [
      { workspaceId: "alpha", repoRoot: "/repos/alpha" },
      { workspaceId: "beta", repoRoot: "/repos/beta" },
    ];
    const betaWorktree = {
      path: "/repos/beta/.orca-worktrees/beta/agent-beta",
      head: "abc1234",
      branch: "refs/heads/orca/beta/agent-beta",
      bare: false,
      detached: false,
      locked: null,
      prunable: null,
    };
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify(projects));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "alpha");
    native.isTauriRuntime.mockReturnValue(true);
    native.registerProject.mockImplementation(async ({ workspaceId }: { workspaceId: string }) => ({
      workspaceId,
      repoRoot: `/repos/${workspaceId}`,
    }));
    native.detectAgents.mockResolvedValue([{ name: "claude", available: true }]);
    native.listProjectRefs.mockResolvedValue({ branches: [{ name: "beta-main", isCurrent: true }], tags: [] });
    native.createWorktree.mockResolvedValue(betaWorktree);
    native.spawnTerminalDetailed.mockImplementation(async (req) => ({
      sessionId: "spawn-beta-agent",
      daemonEpoch: "epoch-beta",
      session: { cwd: req.cwd, incarnation: "inc-beta" },
    }));

    render(<App />);
    await waitFor(() => expect(screen.getByRole("button", { name: "Launch claude" })).toBeInTheDocument());
    fireEvent.click(screen.getByRole("button", { name: "Add worktree to beta" }));
    await screen.findByRole("heading", { name: "Add Worktree · beta" });
    fireEvent.change(screen.getByRole("textbox", { name: "Worktree slug" }), { target: { value: "agent-beta" } });
    fireEvent.change(screen.getByRole("combobox", { name: "Agent" }), { target: { value: "claude" } });
    fireEvent.click(screen.getByRole("button", { name: "Create Worktree" }));

    expect(await screen.findByText("Active project beta")).toBeInTheDocument();
    await waitFor(() =>
      expect(workspace.openTab).toHaveBeenCalledWith(
        betaWorktree,
        "Claude",
        undefined,
        undefined,
        undefined,
        {
          startup: { kind: "agentLaunch", command: "claude", args: [] },
          fallbackCommand: "claude",
        },
      ),
    );
    expect(native.writeTerminal).not.toHaveBeenCalled();
  });

  it("creates try-ferryx from the setup wizard and starts the default agent through the Add Worktree path", async () => {
    const projects = [{ workspaceId: "alpha", repoRoot: "/repos/alpha", gitRoot: "/repos/alpha" }];
    const created = {
      workspaceId: "alpha",
      path: "/repos/alpha/.orca-worktrees/alpha/try-ferryx",
      head: "abc1234",
      branch: "refs/heads/orca/alpha/try-ferryx",
      bare: false,
      detached: false,
      locked: null,
      prunable: null,
    };
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify(projects));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "alpha");
    native.isTauriRuntime.mockReturnValue(true);
    native.registerProject.mockImplementation(async ({ workspaceId }: { workspaceId: string }) => ({
      workspaceId,
      repoRoot: `/repos/${workspaceId}`,
      gitRoot: `/repos/${workspaceId}`,
    }));
    native.detectAgents.mockResolvedValue([{ name: "claude", available: true }]);
    native.createWorktree.mockResolvedValue(created);
    native.spawnTerminalDetailed.mockImplementation(async (req) => ({
      sessionId: "spawn-try-agent",
      daemonEpoch: "epoch-try",
      session: { cwd: req.cwd, incarnation: "inc-try" },
    }));

    render(<App />);
    await waitFor(() => expect(screen.getByRole("button", { name: "Launch claude" })).toBeInTheDocument());
    act(() => {
      window.dispatchEvent(new Event("ferryx:open-onboarding"));
    });
    await screen.findByRole("dialog", { name: "Welcome to Ferryx" }, { timeout: 8000 });
    while (!screen.queryByTestId("onboarding-try-create")) {
      fireEvent.click(screen.getByTestId("onboarding-next"));
    }
    expect(native.createWorktree).not.toHaveBeenCalled();
    fireEvent.click(screen.getByTestId("onboarding-try-create"));

    await waitFor(() =>
      expect(workspace.openTab).toHaveBeenCalledWith(
        created,
        "Claude",
        undefined,
        undefined,
        undefined,
        {
          startup: { kind: "agentLaunch", command: "claude", args: [] },
          fallbackCommand: "claude",
        },
      ),
    );
    expect(native.createWorktree).toHaveBeenCalledWith({
      workspaceId: "alpha",
      worktree: { wsId: "alpha", slug: "try-ferryx" },
      baseRef: "HEAD",
    });
    expect(workspace.ensureTabForWorktree).toHaveBeenCalledWith(created);
    // The try step is not the last one: the wizard moves on to pairing a phone and closes from there.
    expect(await screen.findByRole("heading", { name: "Connect your phone" })).toBeInTheDocument();
    while (!screen.queryByTestId("onboarding-finish")) {
      fireEvent.click(screen.getByTestId("onboarding-next"));
    }
    fireEvent.click(screen.getByTestId("onboarding-finish"));
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "Welcome to Ferryx" })).toBeNull());
  }, 15000);

  it("starts a new worktree's shell with the repository setup command, then the chosen agent", async () => {
    const projects = [{ workspaceId: "alpha", repoRoot: "/repos/alpha", gitRoot: "/repos/alpha" }];
    const created = {
      workspaceId: "alpha",
      path: "/repos/alpha/.ferryx-worktrees/alpha/setup-wt",
      head: "abc1234",
      branch: "refs/heads/ferryx/alpha/setup-wt",
      bare: false,
      detached: false,
      locked: null,
      prunable: null,
    };
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify(projects));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "alpha");
    native.isTauriRuntime.mockReturnValue(true);
    native.registerProject.mockImplementation(async ({ workspaceId }: { workspaceId: string }) => ({
      workspaceId,
      repoRoot: `/repos/${workspaceId}`,
      gitRoot: `/repos/${workspaceId}`,
    }));
    native.detectAgents.mockResolvedValue([{ name: "claude", available: true }]);
    native.listProjectRefs.mockResolvedValue({ branches: [{ name: "main", isCurrent: true }], tags: [] });
    native.getWorktreeSettings.mockResolvedValue({ workspaceId: "alpha", branchPrefix: "ferryx", worktreeDir: ".ferryx-worktrees", configuredPrefix: null, setupCommand: "bun install" });
    native.createWorktree.mockResolvedValue(created);
    native.spawnTerminalDetailed.mockImplementation(async (req) => ({
      sessionId: "spawn-setup-agent",
      daemonEpoch: "epoch-setup",
      session: { cwd: req.cwd, incarnation: "inc-setup" },
    }));
    workspace.ensureTabForNewWorktree.mockClear();

    render(<App />);
    await waitFor(() => expect(screen.getByRole("button", { name: "Launch claude" })).toBeInTheDocument());
    fireEvent.click(screen.getByRole("button", { name: "Add worktree to alpha" }));
    await screen.findByRole("heading", { name: "Add Worktree · alpha" });
    await waitFor(() => expect(screen.getByRole("combobox", { name: "Base ref" })).toHaveValue("main"));
    expect(await screen.findByRole("textbox", { name: "Setup command" })).toHaveValue("bun install");
    fireEvent.change(screen.getByRole("textbox", { name: "Worktree slug" }), { target: { value: "setup-wt" } });
    fireEvent.change(screen.getByRole("combobox", { name: "Agent" }), { target: { value: "claude" } });
    fireEvent.click(screen.getByRole("button", { name: "Create Worktree" }));

    await waitFor(() =>
      expect(workspace.openTab).toHaveBeenCalledWith(
        created,
        "Claude",
        undefined,
        undefined,
        undefined,
        {
          startup: { kind: "agentLaunch", command: "claude", args: [] },
          fallbackCommand: "claude",
        },
      ),
    );
    expect(workspace.ensureTabForNewWorktree).toHaveBeenCalledExactlyOnceWith(created, {
      command: "bun install",
      startup: expect.objectContaining({ kind: "agentLaunch" }),
    });
    expect(workspace.ensureTabForNewWorktree.mock.invocationCallOrder[0]).toBeLessThan(workspace.openTab.mock.invocationCallOrder[0]);
    expect(native.writeTerminal).not.toHaveBeenCalled();
  });

  it("starts the agent chosen in Add Worktree in the new worktree, not the active one", async () => {
    const projects = [{ workspaceId: "alpha", repoRoot: "/repos/alpha" }];
    const created = {
      workspaceId: "alpha",
      path: "/repos/alpha/.orca-worktrees/alpha/agent-wt",
      head: "abc1234",
      branch: "refs/heads/orca/alpha/agent-wt",
      bare: false,
      detached: false,
      locked: null,
      prunable: null,
    };
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify(projects));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "alpha");
    native.isTauriRuntime.mockReturnValue(true);
    native.registerProject.mockImplementation(async ({ workspaceId }: { workspaceId: string }) => ({
      workspaceId,
      repoRoot: `/repos/${workspaceId}`,
    }));
    native.detectAgents.mockResolvedValue([{ name: "claude", available: true }]);
    native.listProjectRefs.mockResolvedValue({ branches: [{ name: "main", isCurrent: true }], tags: ["v1.0"] });
    native.createWorktree.mockResolvedValue(created);
    native.spawnTerminalDetailed.mockImplementation(async (req) => ({
      sessionId: "spawn-new-worktree-agent",
      daemonEpoch: "epoch-wt",
      session: { cwd: req.cwd, incarnation: "inc-wt" },
    }));

    render(<App />);
    await waitFor(() => expect(screen.getByRole("button", { name: "Launch claude" })).toBeInTheDocument());

    fireEvent.click(screen.getByRole("button", { name: "Add worktree to alpha" }));
    await screen.findByRole("heading", { name: "Add Worktree · alpha" });
    await waitFor(() => expect(screen.getByRole("combobox", { name: "Base ref" })).toHaveValue("main"));
    fireEvent.change(screen.getByRole("textbox", { name: "Worktree slug" }), { target: { value: "agent-wt" } });
    fireEvent.change(screen.getByRole("combobox", { name: "Base ref" }), { target: { value: "v1.0" } });
    fireEvent.change(screen.getByRole("combobox", { name: "Agent" }), { target: { value: "claude" } });
    fireEvent.click(screen.getByRole("button", { name: "Create Worktree" }));

    await waitFor(() =>
      expect(workspace.openTab).toHaveBeenCalledWith(
        created,
        "Claude",
        undefined,
        undefined,
        undefined,
        {
          startup: { kind: "agentLaunch", command: "claude", args: [] },
          fallbackCommand: "claude",
        },
      ),
    );
    expect(native.writeTerminal).not.toHaveBeenCalled();
    expect(native.createWorktree).toHaveBeenCalledWith({
      workspaceId: "alpha",
      worktree: { wsId: "alpha", slug: "agent-wt" },
      baseRef: "v1.0",
    });
    expect(workspace.ensureTabForWorktree).toHaveBeenCalledWith(created);
    expect(workspace.openTab).not.toHaveBeenCalledWith(expect.objectContaining({ path: "/repo/main" }), expect.anything(), expect.anything(), expect.anything(), expect.anything(), expect.anything());
  });

  it("switches the active project when selecting another project's worktree", async () => {
    const projects = [
      { workspaceId: "alpha", repoRoot: "/repos/alpha" },
      { workspaceId: "beta", repoRoot: "/repos/beta" },
    ];
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify(projects));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "alpha");
    native.registerProject.mockImplementation(async ({ workspaceId }: { workspaceId: string }) => ({
      workspaceId,
      repoRoot: `/repos/${workspaceId}`,
    }));

    render(<App />);

    expect(screen.getByText("Active project alpha")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Root worktree beta" }));

    await waitFor(() => expect(screen.getByText("Active project beta")).toBeInTheDocument());
    expect(localStorage.getItem(ACTIVE_PROJECT_STORAGE_KEY)).toBe("beta");
    // Switching projects re-registers the newly selected project so its worktrees load.
    await waitFor(() =>
      expect(native.registerProject).toHaveBeenCalledWith({ workspaceId: "beta", repoPath: "/repos/beta" }),
    );
  });

  it("shows the original project's worktrees again after switching away and clicking back", async () => {
    const projects = [
      { workspaceId: "alpha", repoRoot: "/repos/alpha", gitRoot: "/repos/alpha" },
      { workspaceId: "beta", repoRoot: "/repos/beta", gitRoot: "/repos/beta" },
    ];
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify(projects));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "alpha");
    native.registerProject.mockImplementation(async ({ workspaceId }: { workspaceId: string }) => ({
      workspaceId,
      repoRoot: `/repos/${workspaceId}`,
      gitRoot: `/repos/${workspaceId}`,
    }));

    const listedByWorkspace: Record<string, Array<{ path: string; branch: string }>> = {
      alpha: [{ path: "/repos/alpha", branch: "refs/heads/main" }],
      beta: [{ path: "/repos/beta", branch: "refs/heads/main" }],
    };
    const original = workspace.storeState.worktrees;
    workspace.refreshWorktrees.mockImplementation(async () => {
      const active = screen.queryByText(/^Active project /)?.textContent?.replace("Active project ", "") ?? "alpha";
      workspace.storeState.worktrees = listedByWorkspace[active] ?? [];
    });

    try {
      render(<App />);
      await waitFor(() => expect(screen.getByRole("button", { name: "Worktree /repos/alpha" })).toBeInTheDocument());

      fireEvent.click(screen.getByRole("button", { name: "Root worktree beta" }));
      await waitFor(() => expect(screen.getByText("Active project beta")).toBeInTheDocument());

      fireEvent.click(screen.getByRole("button", { name: "Root worktree alpha" }));
      await waitFor(() => expect(screen.getByText("Active project alpha")).toBeInTheDocument());

      await waitFor(() =>
        expect(screen.getByRole("button", { name: "Worktree /repos/alpha" })).toBeInTheDocument(),
      );
    } finally {
      workspace.storeState.worktrees = original;
      workspace.refreshWorktrees.mockReset();
    }
  });

  it("adopts the canonical workspaceId the backend returns for an already-registered root", async () => {
    const stale = { workspaceId: "default", repoRoot: "/repos/alpha", gitRoot: "/repos/alpha" };
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([stale]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "default");
    native.registerProject.mockResolvedValue({
      workspaceId: "alpha",
      repoRoot: "/repos/alpha",
      gitRoot: "/repos/alpha",
    });

    render(<App />);

    await waitFor(() => expect(screen.getByText("Active project alpha")).toBeInTheDocument());
    expect(localStorage.getItem(ACTIVE_PROJECT_STORAGE_KEY)).toBe("alpha");
    const persisted = JSON.parse(localStorage.getItem(PROJECTS_STORAGE_KEY) ?? "[]");
    expect(persisted.map((project: { workspaceId: string }) => project.workspaceId)).toEqual(["alpha"]);
  });

  it("retries registration on window focus after a transient failure instead of gating forever", async () => {
    const project = { workspaceId: "alpha", repoRoot: "/repos/alpha", gitRoot: "/repos/alpha" };
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([project]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "alpha");
    native.registerProject.mockRejectedValueOnce({ code: "DAEMON_UNAVAILABLE", message: "daemon down" });
    native.registerProject.mockResolvedValue(project);

    render(<App />);

    await waitFor(() => expect(native.registerProject).toHaveBeenCalledTimes(1));

    fireEvent(window, new Event("focus"));

    await waitFor(() => expect(native.registerProject).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(workspace.refreshWorktrees).toHaveBeenCalled());
  });

  it("persists the outgoing project's session when switching away", async () => {
    const projects = [
      { workspaceId: "alpha", repoRoot: "/repos/alpha", gitRoot: "/repos/alpha" },
      { workspaceId: "beta", repoRoot: "/repos/beta", gitRoot: "/repos/beta" },
    ];
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify(projects));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "alpha");
    native.registerProject.mockImplementation(async ({ workspaceId }: { workspaceId: string }) => ({
      workspaceId,
      repoRoot: `/repos/${workspaceId}`,
      gitRoot: `/repos/${workspaceId}`,
    }));
    (workspace.storeState as { workspaceId?: string }).workspaceId = "alpha";

    try {
      render(<App />);
      await waitFor(() => expect(screen.getByText("Active project alpha")).toBeInTheDocument());
      native.saveSession.mockClear();

      fireEvent.click(screen.getByRole("button", { name: "Root worktree beta" }));

      await waitFor(() =>
        expect(native.saveSession).toHaveBeenCalledWith(
          expect.objectContaining({ activeWorkspaceId: "alpha" }),
        ),
      );
    } finally {
      delete (workspace.storeState as { workspaceId?: string }).workspaceId;
    }
  });

  it("discards a parked worktree selection that belongs to a project no longer active", async () => {
    const projects = [
      { workspaceId: "alpha", repoRoot: "/repos/alpha", gitRoot: "/repos/alpha" },
      { workspaceId: "beta", repoRoot: "/repos/beta", gitRoot: "/repos/beta" },
    ];
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify(projects));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "alpha");
    native.registerProject.mockImplementation(async ({ workspaceId }: { workspaceId: string }) => ({
      workspaceId,
      repoRoot: `/repos/${workspaceId}`,
      gitRoot: `/repos/${workspaceId}`,
    }));

    workspace.storeState.worktrees.push({ path: "/repos/beta/feature", branch: "refs/heads/orca/beta/feature" });

    try {
      render(<App />);

      fireEvent.click(screen.getByRole("button", { name: "Worktree /repos/beta/feature" }));
      await waitFor(() => expect(screen.getByText("Active project beta")).toBeInTheDocument());

      workspace.ensureTabForWorktree.mockClear();
      fireEvent.click(screen.getByRole("button", { name: "Root worktree alpha" }));
      await waitFor(() => expect(screen.getByText("Active project alpha")).toBeInTheDocument());

      expect(workspace.ensureTabForWorktree).not.toHaveBeenCalledWith(
        expect.objectContaining({ path: "/repos/beta/feature" }),
      );
    } finally {
      workspace.storeState.worktrees.pop();
    }
  });

  it("surfaces a genuine same-id different-root registration conflict instead of silently listing", async () => {
    const project = { workspaceId: "alpha", repoRoot: "/repos/alpha", gitRoot: "/repos/alpha" };
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([project]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "alpha");
    native.registerProject.mockRejectedValue({
      code: "WORKSPACE_ALREADY_REGISTERED",
      message: "Workspace 'alpha' is already registered",
    });

    render(<App />);

    await waitFor(() =>
      expect(workspace.reportRuntimeError).toHaveBeenCalledWith(
        expect.objectContaining({ code: "WORKSPACE_ALREADY_REGISTERED" }),
      ),
    );
    expect(workspace.refreshWorktrees).not.toHaveBeenCalled();
  });

  it("switches project instead of activating when the worktree belongs to another project", async () => {
    const projects = [
      { workspaceId: "alpha", repoRoot: "/repos/alpha" },
      { workspaceId: "beta", repoRoot: "/repos/beta" },
    ];
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify(projects));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "alpha");
    native.registerProject.mockImplementation(async ({ workspaceId }: { workspaceId: string }) => ({
      workspaceId,
      repoRoot: `/repos/${workspaceId}`,
    }));

    // A worktree owned by "beta" surfaced while "alpha" is active.
    workspace.storeState.worktrees.push({ path: "/repo/beta-feature", branch: "refs/heads/orca/beta/feature" });

    try {
      render(<App />);

      fireEvent.click(screen.getByRole("button", { name: "Worktree /repo/beta-feature" }));

      await waitFor(() => expect(screen.getByText("Active project beta")).toBeInTheDocument());
      // Once its owning project is active, the parked selection focuses that worktree's tab.
      await waitFor(() =>
        expect(workspace.ensureTabForWorktree).toHaveBeenCalledWith({
          path: "/repo/beta-feature",
          branch: "refs/heads/orca/beta/feature",
        }),
      );
    } finally {
      workspace.storeState.worktrees.pop();
    }
  });

  it("switches project for a branch-less worktree nested under another project's root", async () => {
    const projects = [
      { workspaceId: "alpha", repoRoot: "/repos/alpha", gitRoot: "/repos/alpha" },
      { workspaceId: "beta", repoRoot: "/repos/beta", gitRoot: null },
    ];
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify(projects));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "alpha");
    native.registerProject.mockImplementation(async ({ workspaceId }: { workspaceId: string }) => ({
      workspaceId,
      repoRoot: `/repos/${workspaceId}`,
      gitRoot: workspaceId === "alpha" ? `/repos/${workspaceId}` : null,
    }));

    workspace.storeState.worktrees.push({ path: "/repos/beta/nested", branch: null });

    try {
      render(<App />);

      fireEvent.click(screen.getByRole("button", { name: "Worktree /repos/beta/nested" }));

      await waitFor(() => expect(screen.getByText("Active project beta")).toBeInTheDocument());
    } finally {
      workspace.storeState.worktrees.pop();
    }
  });

  it("activates a worktree directly when it belongs to the active project", async () => {
    const project = { workspaceId: "alpha", repoRoot: "/repos/alpha" };
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([project]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "alpha");
    native.registerProject.mockResolvedValue(project);

    render(<App />);

    fireEvent.click(screen.getByRole("button", { name: "Worktree /repo/feature" }));

    await waitFor(() =>
      expect(workspace.ensureTabForWorktree).toHaveBeenCalledWith(workspace.storeState.worktrees[1]),
    );
  });

  it("walks visible worktrees top to bottom across expanded projects with Cmd+1..", async () => {
    seedSidebarBrowserTab("beta");
    const projects = [
      { workspaceId: "alpha", repoRoot: "/repos/alpha" },
      { workspaceId: "beta", repoRoot: "/repos/beta" },
    ];
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify(projects));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "alpha");
    // Both projects expanded in the sidebar accordion.
    localStorage.setItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, JSON.stringify([]));
    native.registerProject.mockImplementation(async ({ workspaceId }: { workspaceId: string }) => ({
      workspaceId,
      repoRoot: `/repos/${workspaceId}`,
    }));

    // "alpha" owns the four unbranded worktrees (the active project's own list); the last two
    // belong to "beta" and render below them in the tree.
    const betaFeature = { path: "/repo/beta-feature", branch: "refs/heads/orca/beta/feature" };
    const betaDocs = { path: "/repo/beta-docs", branch: "refs/heads/orca/beta/docs" };
    workspace.storeState.worktrees.push(betaFeature, betaDocs);
    pinSidebarRowOrder({ alpha: FIXTURE_ROW_ORDER, beta: [betaFeature.path, betaDocs.path] });
    workspace.storeState.worktreeLayouts = {
      "/repo/feature": createLayoutState([{ id: "tab-feature", label: "feature", sessionId: "sess-2" }]),
      "/repo/bugfix": createLayoutState([{ id: "tab-bugfix", label: "bugfix", sessionId: "sess-3" }]),
      "/repo/docs": createLayoutState([{ id: "tab-docs", label: "docs", sessionId: "sess-4" }]),
    };

    try {
      render(<App />);

      // Indexes 1..4 stay inside the first (active) project, which is listed first.
      fireEvent.keyDown(window, { key: "1", metaKey: true });
      expect(workspace.ensureTabForWorktree).toHaveBeenCalledWith(workspace.storeState.worktrees[0]);

      fireEvent.keyDown(window, { key: "4", metaKey: true });
      expect(workspace.ensureTabForWorktree).toHaveBeenCalledWith(workspace.storeState.worktrees[3]);

      cleanup();
      workspace.ensureTabForWorktree.mockClear();

      // Collapsing "alpha" hides its rows from the sidebar, so Cmd+1..2 move to "beta"'s visible rows.
      localStorage.setItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, JSON.stringify(["alpha"]));
      render(<App />);

      fireEvent.keyDown(window, { key: "1", metaKey: true });
      await waitFor(() => expect(screen.getByText("Active project beta")).toBeInTheDocument());
      await waitFor(() => expect(workspace.ensureTabForWorktree).toHaveBeenCalledWith(betaFeature));

      workspace.ensureTabForWorktree.mockClear();
      fireEvent.keyDown(window, { key: "2", metaKey: true });
      await waitFor(() => expect(workspace.ensureTabForWorktree).toHaveBeenCalledWith(betaDocs));
    } finally {
      workspace.storeState.worktrees.length = 4;
      clearWorkspaceSnapshot("beta");
    }
  });

  it("excludes collapsed projects and hidden child worktrees from Cmd+1..9", async () => {
    seedSidebarBrowserTab("beta");
    const projects = [
      { workspaceId: "alpha", repoRoot: "/repos/alpha", gitRoot: "/repos/alpha" },
      { workspaceId: "beta", repoRoot: "/repos/beta", gitRoot: "/repos/beta" },
    ];
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify(projects));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "alpha");
    // beta expanded, alpha collapsed: only beta's rows are visible.
    localStorage.setItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, JSON.stringify(["alpha"]));
    native.registerProject.mockImplementation(async ({ workspaceId }: { workspaceId: string }) => ({
      workspaceId,
      repoRoot: `/repos/${workspaceId}`,
      gitRoot: `/repos/${workspaceId}`,
    }));

    const betaCheckout = { path: "/repos/beta", branch: "refs/heads/main" };
    // A branch-less child row living under beta's root: only path-based / sidebar-group ownership
    // attributes it to beta.
    const betaNested = { path: "/repos/beta/nested", branch: null };
    workspace.storeState.worktrees.push(betaCheckout, betaNested);
    pinSidebarRowOrder({ alpha: FIXTURE_ROW_ORDER });

    try {
      render(<App />);

      // alpha is collapsed and showWorktrees is true, so beta's two rows take Cmd+1 and Cmd+2.
      const handler = native.selectWorktreeMenuHandler;
      if (!handler) throw new Error("Expected selectWorktreeMenuHandler to be registered");
      await waitFor(() => expect(native.listWorktrees).toHaveBeenCalledWith("beta"));
      act(() => {
        handler(2);
      });

      await waitFor(() => expect(screen.getByText("Active project beta")).toBeInTheDocument());
      await waitFor(() =>
        expect(workspace.ensureTabForWorktree).toHaveBeenCalledWith(
          expect.objectContaining({ path: "/repos/beta/nested" }),
        ),
      );

      cleanup();
      workspace.ensureTabForWorktree.mockClear();

      // With both projects expanded and showWorktrees disabled, alpha shows only its active row
      // (/repo/main) at Cmd+1 while hiding its inactive child rows behind `> N worktrees`; beta
      // likewise shows only its root checkout (/repos/beta) at Cmd+2 and hides /repos/beta/nested.
      localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "alpha");
      localStorage.setItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, JSON.stringify([]));
      localStorage.setItem(SIDEBAR_SHOW_WORKTREES_STORAGE_KEY, "false");
      render(<App />);
      await waitFor(() => expect(native.listWorktrees).toHaveBeenCalledWith("beta"));

      // Cmd+3 is out of range because both projects' inactive child worktrees are hidden.
      fireEvent.keyDown(window, { key: "3", metaKey: true });
      expect(workspace.ensureTabForWorktree).not.toHaveBeenCalled();

      fireEvent.keyDown(window, { key: "2", metaKey: true });
      await waitFor(() => expect(screen.getByText("Active project beta")).toBeInTheDocument());
      await waitFor(() =>
        expect(workspace.ensureTabForWorktree).toHaveBeenCalledWith(
          expect.objectContaining({ path: "/repos/beta" }),
        ),
      );
    } finally {
      workspace.storeState.worktrees.length = 4;
      clearWorkspaceSnapshot("beta");
    }
  });

  it("selects a worktree when macOS forwards Cmd+N through the native key monitor", async () => {
    pinSidebarRowOrder({ "orca-lite": FIXTURE_ROW_ORDER });
    localStorage.setItem(
      PROJECTS_STORAGE_KEY,
      JSON.stringify([{ workspaceId: "orca-lite", repoRoot: "/repo", gitRoot: "/repo" }]),
    );
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "orca-lite");
    localStorage.setItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, JSON.stringify([]));
    native.registerProject.mockResolvedValue({
      workspaceId: "orca-lite",
      repoRoot: "/repo",
      gitRoot: "/repo",
    });
    workspace.storeState.worktreeLayouts = {
      "/repo/feature": createLayoutState([{ id: "tab-feature", label: "feature", sessionId: "sess-2" }]),
    };

    render(<App />);
    await waitFor(() => expect(native.onSelectWorktreeMenu).toHaveBeenCalled());

    // The Window menu swallows the keydown, so the digit arrives as a native event.
    act(() => {
      native.selectWorktreeMenuHandler!(2);
    });

    await waitFor(() =>
      expect(workspace.ensureTabForWorktree).toHaveBeenCalledWith(
        expect.objectContaining({ path: "/repo/feature" }),
      ),
    );
  });

  it("targets the synthesized root row of a visible non-Git project via native Cmd+digit", async () => {
    seedSidebarBrowserTab("plain-docs");
    const originalWorktrees = [...workspace.storeState.worktrees];
    const originalActiveWorktreePath = workspace.storeState.activeWorktreePath;
    const projects = [
      { workspaceId: "alpha", repoRoot: "/repos/alpha", gitRoot: "/repos/alpha" },
      { workspaceId: "plain-docs", repoRoot: "/notes/docs", gitRoot: null },
    ];
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify(projects));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "alpha");
    localStorage.setItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, JSON.stringify([]));

    native.registerProject.mockImplementation(async ({ workspaceId }: { workspaceId: string }) => ({
      workspaceId,
      repoRoot: workspaceId === "alpha" ? "/repos/alpha" : "/notes/docs",
      gitRoot: workspaceId === "alpha" ? "/repos/alpha" : null,
    }));

    const alphaMain = {
      path: "/repos/alpha/main",
      branch: "refs/heads/main",
      head: "",
      bare: false,
      detached: false,
      locked: null,
      prunable: null,
    };
    workspace.storeState.worktrees = [alphaMain];
    workspace.storeState.activeWorktreePath = alphaMain.path;

    try {
      render(<App />);
      await waitFor(() => expect(native.onSelectWorktreeMenu).toHaveBeenCalled());

      // alpha has 1 row (digit 1). plain-docs is visible with no git worktrees,
      // so its synthesized folder root is row 2 (digit 2).
      const handler = native.selectWorktreeMenuHandler;
      if (!handler) throw new Error("Expected selectWorktreeMenuHandler to be registered");
      act(() => {
        handler(2);
      });

      // Targeting the synthesized plain-folder root switches to the plain project.
      await waitFor(() => expect(screen.getByText("Active project plain-docs")).toBeInTheDocument());

      cleanup();
      workspace.ensureTabForWorktree.mockClear();

      // When the non-Git project is active and has no git rows, digit 1 targets its synthesized root row directly.
      localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "plain-docs");
      workspace.storeState.worktrees = [];
      workspace.storeState.activeWorktreePath = null;
      render(<App />);
      await waitFor(() => expect(native.onSelectWorktreeMenu).toHaveBeenCalled());

      const activeHandler = native.selectWorktreeMenuHandler;
      if (!activeHandler) throw new Error("Expected selectWorktreeMenuHandler to be registered");
      act(() => {
        activeHandler(1);
      });

      await waitFor(() =>
        expect(workspace.ensureTabForWorktree).toHaveBeenCalledWith(
          expect.objectContaining({ path: "/notes/docs", branch: null }),
        ),
      );
    } finally {
      workspace.storeState.worktrees = originalWorktrees;
      workspace.storeState.activeWorktreePath = originalActiveWorktreePath;
      clearWorkspaceSnapshot("plain-docs");
    }
  });

  it("targets inactive cached rows before extra owned rows matching Sidebar top-to-bottom order via native Cmd+digit", async () => {
    seedSidebarBrowserTab("beta");
    const originalWorktrees = [...workspace.storeState.worktrees];
    const originalActiveWorktreePath = workspace.storeState.activeWorktreePath;
    const projects = [
      { workspaceId: "alpha", repoRoot: "/repos/alpha", gitRoot: "/repos/alpha" },
      { workspaceId: "beta", repoRoot: "/repos/beta", gitRoot: "/repos/beta" },
    ];
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify(projects));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "alpha");
    localStorage.setItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, JSON.stringify([]));
    localStorage.setItem(SIDEBAR_SHOW_WORKTREES_STORAGE_KEY, "true");

    native.registerProject.mockImplementation(async ({ workspaceId }: { workspaceId: string }) => ({
      workspaceId,
      repoRoot: `/repos/${workspaceId}`,
      gitRoot: `/repos/${workspaceId}`,
    }));

    const alphaMain = {
      path: "/repos/alpha/main",
      branch: "refs/heads/main",
      head: "",
      bare: false,
      detached: false,
      locked: null,
      prunable: null,
    };
    const betaExtra = {
      path: "/repos/beta/extra-owned",
      branch: "refs/heads/orca/beta/extra-owned",
      head: "",
      bare: false,
      detached: false,
      locked: null,
      prunable: null,
    };
    const betaCached1 = {
      path: "/repos/beta/cached-first",
      branch: "refs/heads/cached-1",
      head: "",
      bare: false,
      detached: false,
      locked: null,
      prunable: null,
    };
    const betaCached2 = {
      path: "/repos/beta/cached-second",
      branch: "refs/heads/cached-2",
      head: "",
      bare: false,
      detached: false,
      locked: null,
      prunable: null,
    };
    workspace.storeState.worktrees = [alphaMain, betaExtra, betaCached1, betaCached2];
    workspace.storeState.activeWorktreePath = alphaMain.path;

    native.listWorktrees.mockImplementation(async (workspaceId: string) => {
      if (workspaceId === "beta") return [betaCached1, betaCached2];
      return [];
    });

    try {
      render(<App />);
      await waitFor(() => expect(native.onSelectWorktreeMenu).toHaveBeenCalled());
      await waitFor(() => expect(native.listWorktrees).toHaveBeenCalledWith("beta"));

      // Top-to-bottom Sidebar order is:
      // Digit 1: alpha -> /repos/alpha/main
      // Digit 2: beta  -> /repos/beta/cached-first  (cached row 1)
      // Digit 3: beta  -> /repos/beta/cached-second (cached row 2)
      // Digit 4: beta  -> /repos/beta/extra-owned   (extra owned row)
      const handler = native.selectWorktreeMenuHandler;
      if (!handler) throw new Error("Expected selectWorktreeMenuHandler to be registered");
      act(() => {
        handler(2);
      });

      await waitFor(() => expect(screen.getByText("Active project beta")).toBeInTheDocument());
      await waitFor(() =>
        expect(workspace.ensureTabForWorktree).toHaveBeenCalledWith(
          expect.objectContaining({ path: "/repos/beta/cached-first" }),
        ),
      );
    } finally {
      workspace.storeState.worktrees = originalWorktrees;
      workspace.storeState.activeWorktreePath = originalActiveWorktreePath;
      clearWorkspaceSnapshot("beta");
    }
  });

  it("keeps out-of-range Cmd+N presses a no-op", async () => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "default", repoRoot: "." }]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "default");
    native.registerProject.mockResolvedValue({ workspaceId: "default", repoRoot: "." });
    render(<App />);

    // Only four worktrees are visible, so Cmd+5..9 target nothing.
    for (const key of ["5", "6", "7", "8", "9"]) {
      fireEvent.keyDown(window, { key, metaKey: true });
    }

    expect(workspace.ensureTabForWorktree).not.toHaveBeenCalled();
    expect(workspace.activatePrimary).not.toHaveBeenCalled();
  });

  it("navigates workspaces with Cmd+1..4 and terminal tabs with Ctrl+1..4 ignoring out-of-range keys", async () => {
    pinSidebarRowOrder({ default: FIXTURE_ROW_ORDER });
    native.registerProject.mockResolvedValue({ workspaceId: "default", repoRoot: "." });
    workspace.storeState.worktreeLayouts = {
      "/repo/feature": createLayoutState([{ id: "tab-feature", label: "feature", sessionId: "sess-2" }]),
      "/repo/bugfix": createLayoutState([{ id: "tab-bugfix", label: "bugfix", sessionId: "sess-3" }]),
      "/repo/docs": createLayoutState([{ id: "tab-docs", label: "docs", sessionId: "sess-4" }]),
    };
    render(<App />);

    // Cmd+1..4 selects workspace indexes 1..4 (worktrees 0..3)
    fireEvent.keyDown(window, { key: "1", metaKey: true });
    expect(workspace.ensureTabForWorktree).toHaveBeenCalledWith(workspace.storeState.worktrees[0]);

    fireEvent.keyDown(window, { key: "2", metaKey: true });
    expect(workspace.ensureTabForWorktree).toHaveBeenCalledWith(workspace.storeState.worktrees[1]);

    fireEvent.keyDown(window, { key: "3", metaKey: true });
    expect(workspace.ensureTabForWorktree).toHaveBeenCalledWith(workspace.storeState.worktrees[2]);

    fireEvent.keyDown(window, { key: "4", metaKey: true });
    expect(workspace.ensureTabForWorktree).toHaveBeenCalledWith(workspace.storeState.worktrees[3]);

    // Ctrl+1..4 selects terminal tab indexes 1..4
    workspace.activatePrimary.mockClear();
    workspace.ensureTabForWorktree.mockClear();

    // Tab 1 is currently active worktree ("/repo/main"), so it directly activates primary tab
    fireEvent.keyDown(window, { key: "1", ctrlKey: true });
    expect(workspace.activateTab).toHaveBeenCalledWith("tab-1");

    // Tab 2 has cwd "/repo/feature", so handleSelectTerminalTab ensures tab for worktree and activates
    fireEvent.keyDown(window, { key: "2", ctrlKey: true });
    expect(workspace.ensureTabForWorktree).toHaveBeenCalledWith(workspace.storeState.worktrees[1]);

    fireEvent.keyDown(window, { key: "3", ctrlKey: true });
    expect(workspace.ensureTabForWorktree).toHaveBeenCalledWith(workspace.storeState.worktrees[2]);

    fireEvent.keyDown(window, { key: "4", ctrlKey: true });
    expect(workspace.ensureTabForWorktree).toHaveBeenCalledWith(workspace.storeState.worktrees[3]);

    // Out of range (index 5) or unmodified number typing is harmless
    workspace.activatePrimary.mockClear();
    workspace.ensureTabForWorktree.mockClear();

    fireEvent.keyDown(window, { key: "5", metaKey: true });
    fireEvent.keyDown(window, { key: "5", ctrlKey: true });
    fireEvent.keyDown(window, { key: "1" });
    fireEvent.keyDown(window, { key: "2" });

    expect(workspace.activatePrimary).not.toHaveBeenCalled();
    expect(workspace.ensureTabForWorktree).not.toHaveBeenCalled();
  });

  it("toggles sidebar visibility with Cmd+B and persists state across mounts", async () => {
    native.registerProject.mockResolvedValue({ workspaceId: "default", repoRoot: "." });
    const { unmount } = render(<App />);

    expect(screen.getByTestId("mock-sidebar")).toHaveAttribute("data-open", "true");
    expect(screen.queryByRole("button", { name: "Hide sidebar" })).toBeNull();
    expect(screen.getByRole("button", { name: "Collapse sidebar" })).toBeInTheDocument();

    // Toggle off via Cmd+B shortcut; the Activity Bar rail stays put.
    fireEvent.keyDown(window, { key: "b", metaKey: true });
    expect(screen.queryByTestId("mock-sidebar")).not.toBeInTheDocument();
    expect(screen.getByTestId("desktop-activity-bar")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Show sidebar" })).toBeInTheDocument();
    expect(localStorage.getItem(SIDEBAR_OPEN_STORAGE_KEY)).toBe("false");

    // Toggle on from the rail's own drawer toggle
    fireEvent.click(screen.getByRole("button", { name: "Show sidebar" }));
    expect(screen.getByTestId("mock-sidebar")).toBeInTheDocument();
    expect(localStorage.getItem(SIDEBAR_OPEN_STORAGE_KEY)).toBe("true");

    // Toggle off via the rail's drawer toggle
    fireEvent.click(screen.getByRole("button", { name: "Collapse sidebar" }));
    expect(screen.queryByTestId("mock-sidebar")).not.toBeInTheDocument();
    expect(localStorage.getItem(SIDEBAR_OPEN_STORAGE_KEY)).toBe("false");

    unmount();

    // Rerender loads persisted false state
    render(<App />);
    expect(screen.queryByTestId("mock-sidebar")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Show sidebar" })).toBeInTheDocument();
  });

  it("starts parked SSH and paired recovery once, after the mounted project restores", async () => {
    const pairedId = `daemon:${"b".repeat(64)}`;
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([
      { workspaceId: "default", repoRoot: "/repo/main" },
      { workspaceId: "ssh:parked-box", repoRoot: "/srv/box", target: { kind: "ssh", hostId: "box" } },
      { workspaceId: pairedId, repoRoot: "/work/site", target: { kind: "pairedDaemon", hostId: "studio" }, remoteWorkspaceId: "site" },
    ]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "default");
    native.registerProject.mockResolvedValue({ workspaceId: "default", repoRoot: "/repo/main" });
    native.loadSession.mockResolvedValue(null);
    native.listTerminalSessions.mockResolvedValue([]);
    parkedRemoteRecovery.start.mockClear();

    const view = render(<App />);
    await waitFor(() => expect(parkedRemoteRecovery.start).toHaveBeenCalledTimes(1));
    const options = parkedRemoteRecovery.start.mock.calls[0]?.[0] as {
      projects: Array<{ workspaceId: string }>;
      isMounted: (workspaceId: string) => boolean;
      startSsh: unknown;
      refreshPaired: unknown;
    };
    expect(options.projects.map((project) => project.workspaceId)).toEqual(["default", "ssh:parked-box", pairedId]);
    expect(options.isMounted("default")).toBe(true);
    expect(options.isMounted("ssh:parked-box")).toBe(false);
    expect(typeof options.startSsh).toBe("function");
    expect(typeof options.refreshPaired).toBe("function");

    const stop = parkedRemoteRecovery.start.mock.results[0]?.value as ReturnType<typeof vi.fn>;
    expect(stop).not.toHaveBeenCalled();
    view.unmount();
    expect(stop).toHaveBeenCalledTimes(1);
    expect(parkedRemoteRecovery.start).toHaveBeenCalledTimes(1);
  });

  it("keeps restored missing sessions in standby under the default Lazy policy", async () => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "default", repoRoot: "/repo/main" }]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "default");
    native.registerProject.mockResolvedValue({ workspaceId: "default", repoRoot: "/repo/main" });
    native.listTerminalSessions.mockResolvedValue([
      {
        sessionId: "dead-sess-1",
        running: false,
        daemonEpoch: "epoch-1",
        incarnation: "pty-1",
        recoveryAuthority: {
          status: "affirmative_exit",
          daemonEpoch: "epoch-1",
          incarnation: "pty-1",
        },
      },
    ]);
    native.spawnTerminal.mockResolvedValue("new-spawned-session-id");

    const savedSession = {
      version: 1,
      timestamp: Date.now(),
      activeWorkspaceId: "default",
      workspaces: {
        default: {
          workspaceId: "orca-lite",
          repoRoot: ".",
          worktrees: [{ path: "/repo/main", branch: "main", head: "abc", isMain: true, isLocked: false }],
          activeWorktreePath: "/repo/main",
          layout: {
            splitMode: "none" as const,
            primaryTabId: "tab-1",
            secondaryTabId: null,
            activeTabId: "tab-1",
            tabs: [{ id: "tab-1", sessionId: "dead-sess-1", label: "main", worktreePath: "/repo/main" }],
          },
          terminalSessions: {
            "dead-sess-1": {
              sessionId: "dead-sess-1",
              daemonEpoch: "epoch-1",
              incarnation: "pty-1",
              worktreePath: "/repo/main",
              cwd: "/repo/main",
              createdAt: Date.now(),
            },
          },
        },
      },
    };
    native.loadSession.mockResolvedValue(savedSession as any);

    render(<App />);

    await waitFor(() => expect(workspace.restoreWorkspace).toHaveBeenCalled());
    expect(workspace.ensureSessionBackends).not.toHaveBeenCalled();
    expect(native.spawnTerminal).not.toHaveBeenCalled();

    const restoredState = workspace.restoreWorkspace.mock.calls[0]?.[0];
    expect(restoredState).toBeDefined();
    expect(restoredState.sessions["dead-sess-1"]).toMatchObject({
      id: "dead-sess-1",
      backendSessionId: "dead-sess-1",
      lifecycle: "working",
      remoteConnectionState: "reconnecting",
      cwd: "/repo/main",
    });
  });

  it("waits until registration and worktree refresh complete before restoring Lazy standby sessions", async () => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "default", repoRoot: "/repo/main" }]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "default");
    let resolveRegister!: (value: any) => void;
    const registerPromise = new Promise((resolve) => {
      resolveRegister = resolve;
    });
    native.registerProject.mockImplementation(() => registerPromise);

    let resolveRefreshWorktrees!: () => void;
    const refreshWorktreesPromise = new Promise<void>((resolve) => {
      resolveRefreshWorktrees = resolve;
    });
    workspace.refreshWorktrees.mockImplementation(() => refreshWorktreesPromise);

    const savedSession = {
      version: 2,
      timestamp: Date.now(),
      activeWorkspaceId: "default",
      workspaces: {
        default: {
          workspaceId: "default",
          repoRoot: ".",
          worktrees: [{ path: "/repo/main", branch: "main", head: "abc", isMain: true, isLocked: false }],
          activeWorktreePath: "/repo/main",
          layout: {
            splitMode: "none" as const,
            primaryTabId: "tab-1",
            secondaryTabId: null,
            activeTabId: "tab-1",
            tabs: [{ id: "tab-1", sessionId: "dead-sess-1", label: "main", worktreePath: "/repo/main" }],
          },
          terminalSessions: {
            "dead-sess-1": {
              sessionId: "dead-sess-1",
              worktreePath: "/repo/main",
              cwd: "/repo/main",
              createdAt: Date.now(),
            },
          },
        },
      },
    };
    native.loadSession.mockResolvedValue(savedSession as any);
    native.listTerminalSessions.mockResolvedValue([]);
    workspace.restoreWorkspace.mockClear();
    workspace.ensureSessionBackends.mockClear();

    render(<App />);

    // 1. While project registration is in flight, restore must not begin
    expect(native.registerProject).toHaveBeenCalled();
    expect(workspace.refreshWorktrees).not.toHaveBeenCalled();
    expect(workspace.restoreWorkspace).not.toHaveBeenCalled();
    expect(workspace.ensureSessionBackends).not.toHaveBeenCalled();

    // 2. Resolve project registration - worktree refresh begins, but restore must still wait
    await act(async () => {
      resolveRegister({ workspaceId: "default", repoRoot: "/repo/main" });
    });
    expect(workspace.refreshWorktrees).toHaveBeenCalled();
    expect(workspace.restoreWorkspace).not.toHaveBeenCalled();
    expect(workspace.ensureSessionBackends).not.toHaveBeenCalled();

    // 3. Resolve worktree refresh - now readiness gate is satisfied and restore + session recovery execute
    await act(async () => {
      resolveRefreshWorktrees();
    });

    await waitFor(() => expect(workspace.restoreWorkspace).toHaveBeenCalled());
    expect(workspace.ensureSessionBackends).not.toHaveBeenCalled();

    const restoredState = workspace.restoreWorkspace.mock.calls[0]?.[0];
    expect(restoredState).toBeDefined();
    expect(restoredState.sessions["dead-sess-1"]).toMatchObject({
      id: "dead-sess-1",
      backendSessionId: "standby:dead-sess-1",
      lifecycle: "exited",
    });
  });

  it("restores persisted terminal sessions only once when restored state changes effect dependencies", async () => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "default", repoRoot: "/repo/main" }]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "default");
    native.registerProject.mockResolvedValue({ workspaceId: "default", repoRoot: "/repo/main" });
    native.listTerminalSessions.mockResolvedValue([]);
    native.spawnTerminal.mockResolvedValue("new-spawned-session-id");
    native.loadSession.mockResolvedValue({
      version: 1,
      timestamp: Date.now(),
      activeWorkspaceId: "default",
      workspaces: {
        default: {
          workspaceId: "default",
          repoRoot: ".",
          worktrees: [{ path: "/repo/main", branch: "main", head: "abc", isMain: true, isLocked: false }],
          activeWorktreePath: "/repo/main",
          layout: {
            splitMode: "none",
            primaryTabId: "tab-1",
            secondaryTabId: null,
            activeTabId: "tab-1",
            tabs: [{ id: "tab-1", sessionId: "dead-sess-1", label: "main", worktreePath: "/repo/main" }],
          },
          terminalSessions: {
            "dead-sess-1": {
              sessionId: "dead-sess-1",
              worktreePath: "/repo/main",
              cwd: "/repo/main",
              createdAt: Date.now(),
            },
          },
        },
      },
    });

    const { rerender } = render(<App />);
    await waitFor(() => expect(workspace.restoreWorkspace).toHaveBeenCalledTimes(1));
    expect(native.spawnTerminal).not.toHaveBeenCalled();

    workspace.storeState.layout = { ...workspace.storeState.layout, tabs: [...workspace.storeState.layout.tabs] };
    workspace.storeState.sessions = { ...workspace.storeState.sessions };
    rerender(<App />);
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(native.loadSession).toHaveBeenCalledTimes(1);
    expect(workspace.restoreWorkspace).toHaveBeenCalledTimes(1);
    expect(native.spawnTerminal).not.toHaveBeenCalled();
  });

  it("preserves live backend sessions when restoring during dev/HMR", async () => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "default", repoRoot: "/repo/main" }]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "default");
    native.registerProject.mockResolvedValue({ workspaceId: "default", repoRoot: "/repo/main" });
    native.listTerminalSessions.mockResolvedValue([{ sessionId: "live-sess-1", worktreePath: "/repo/main" }]);
    native.spawnTerminal.mockClear();

    const savedSession = {
      version: 1,
      timestamp: Date.now(),
      activeWorkspaceId: "default",
      workspaces: {
        default: {
          workspaceId: "default",
          repoRoot: ".",
          worktrees: [{ path: "/repo/main", branch: "main", head: "abc", isMain: true, isLocked: false }],
          activeWorktreePath: "/repo/main",
          layout: {
            splitMode: "none" as const,
            primaryTabId: "tab-1",
            secondaryTabId: null,
            activeTabId: "tab-1",
            tabs: [{ id: "tab-1", sessionId: "live-sess-1", label: "main", worktreePath: "/repo/main" }],
          },
          terminalSessions: {
            "live-sess-1": {
              sessionId: "live-sess-1",
              worktreePath: "/repo/main",
              cwd: "/repo/main",
              createdAt: Date.now(),
            },
          },
        },
      },
    };
    native.loadSession.mockResolvedValue(savedSession as any);

    render(<App />);

    await waitFor(() => expect(workspace.restoreWorkspace).toHaveBeenCalled());
    expect(native.spawnTerminal).not.toHaveBeenCalled();
  });

  it("reconciles live and missing sessions across split panes without auto-respawning dead sessions", async () => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "default", repoRoot: "/repo/main" }]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "default");
    native.registerProject.mockResolvedValue({ workspaceId: "default", repoRoot: "/repo/main" });
    native.listTerminalSessions.mockResolvedValue([
      { sessionId: "live-sess-1", daemonEpoch: "epoch-1", incarnation: "pty-live-1", running: true, worktreePath: "/repo/main" },
      { sessionId: "dead-sess-2", daemonEpoch: "epoch-1", incarnation: "pty-dead-2", running: false, worktreePath: "/repo/main", recoveryAuthority: { status: "affirmative_exit", daemonEpoch: "epoch-1", incarnation: "pty-dead-2" } },
    ]);
    native.spawnTerminal.mockClear();
    native.spawnTerminal.mockResolvedValue("respawned-sess-2");

    const savedSession = {
      version: 1,
      timestamp: Date.now(),
      activeWorkspaceId: "default",
      workspaces: {
        default: {
          workspaceId: "default",
          repoRoot: ".",
          worktrees: [{ path: "/repo/main", branch: "main", head: "abc", isMain: true, isLocked: false }],
          activeWorktreePath: "/repo/main",
          layout: {
            splitMode: "horizontal" as const,
            primaryTabId: "tab-1",
            secondaryTabId: null,
            activeTabId: "tab-1",
            tabs: [{ id: "tab-1", sessionId: "live-sess-1", label: "main", worktreePath: "/repo/main" }],
            layoutsByTabId: {
              "tab-1": {
                root: {
                  type: "split",
                  direction: "horizontal",
                  first: { type: "leaf", leafId: "leaf-1" },
                  second: { type: "leaf", leafId: "leaf-2" },
                  ratio: 0.5,
                },
                activeLeafId: "leaf-1",
                sessionIdsByLeafId: {
                  "leaf-1": "live-sess-1",
                  "leaf-2": "dead-sess-2",
                },
              },
            },
          },
          terminalSessions: {
            "live-sess-1": {
              sessionId: "live-sess-1",
              daemonEpoch: "epoch-1",
              incarnation: "pty-live-1",
              worktreePath: "/repo/main",
              cwd: "/repo/main",
              createdAt: Date.now(),
            },
            "dead-sess-2": {
              sessionId: "dead-sess-2",
              daemonEpoch: "epoch-1",
              incarnation: "pty-dead-2",
              worktreePath: "/repo/main",
              cwd: "/repo/main",
              createdAt: Date.now(),
            },
          },
        },
      },
    };
    native.loadSession.mockResolvedValue(savedSession as any);

    render(<App />);

    await waitFor(() => expect(workspace.restoreWorkspace).toHaveBeenCalled());
    expect(native.spawnTerminal).not.toHaveBeenCalled();

    const restoredState = workspace.restoreWorkspace.mock.calls[0]?.[0];
    expect(restoredState).toBeDefined();
    expect(restoredState.sessions["live-sess-1"]).toMatchObject({
      id: "live-sess-1",
      backendSessionId: "live-sess-1",
      lifecycle: "working",
    });
    expect(restoredState.sessions["dead-sess-2"]).toMatchObject({
      id: "dead-sess-2",
      backendSessionId: "dead-sess-2",
      lifecycle: "working",
      remoteConnectionState: "reconnecting",
    });
  });

  it("reconciles daemonEpoch and lastOutputSequence on startup, marking epoch mismatch as exited", async () => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "default", repoRoot: "/repo/main" }]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "default");
    native.registerProject.mockResolvedValue({ workspaceId: "default", repoRoot: "/repo/main" });
    native.listTerminalSessions.mockResolvedValue([
      { sessionId: "live-backend-1", daemonEpoch: "epoch-10", incarnation: "matching-pty", running: true },
      {
        sessionId: "live-backend-2",
        daemonEpoch: "epoch-OLD",
        incarnation: "old-pty",
        running: false,
        recoveryAuthority: {
          status: "affirmative_exit",
          daemonEpoch: "epoch-OLD",
          incarnation: "old-pty",
        },
      },
    ]);
    native.spawnTerminal.mockClear();

    const savedSession = {
      version: 2,
      timestamp: Date.now(),
      activeWorkspaceId: "default",
      workspaces: {
        default: {
          workspaceId: "default",
          repoRoot: ".",
          worktrees: [{ path: "/repo/main", branch: "main", head: "abc", isMain: true, isLocked: false }],
          activeWorktreePath: "/repo/main",
          layout: {
            splitMode: "none" as const,
            primaryTabId: "tab-1",
            secondaryTabId: null,
            activeTabId: "tab-1",
            tabs: [
              { id: "tab-1", sessionId: "sess-matching", label: "main", kind: "terminal" as const },
              { id: "tab-2", sessionId: "sess-mismatch", label: "feat", kind: "terminal" as const },
            ],
          },
          terminalSessions: {
            "sess-matching": {
              localSessionId: "sess-matching",
              backendSessionId: "live-backend-1",
              daemonEpoch: "epoch-10",
              incarnation: "matching-pty",
              lastOutputSequence: "777",
              worktreePath: "/repo/main",
              cwd: "/repo/main",
              createdAt: Date.now(),
            },
            "sess-mismatch": {
              localSessionId: "sess-mismatch",
              backendSessionId: "live-backend-2",
              daemonEpoch: "epoch-OLD",
              incarnation: "old-pty",
              lastOutputSequence: "100",
              worktreePath: "/repo/main",
              cwd: "/repo/main",
              createdAt: Date.now(),
            },
          },
        },
      },
    };
    native.loadSession.mockResolvedValue(savedSession as any);

    render(<App />);

    await waitFor(() => expect(workspace.restoreWorkspace).toHaveBeenCalled());
    expect(native.spawnTerminal).not.toHaveBeenCalled();

    const restoredState = workspace.restoreWorkspace.mock.calls[0]?.[0];
    expect(restoredState).toBeDefined();
    // Matching epoch + live backend ID -> preserved
    expect(restoredState.sessions["sess-matching"]).toMatchObject({
      id: "sess-matching",
      backendSessionId: "live-backend-1",
      lifecycle: "working",
      daemonEpoch: "epoch-10",
      // Cold restore starts with an empty terminal; replay must not be suppressed.
      lastOutputSequence: null,
    });
    expect(restoredState.sessions["sess-mismatch"]).toMatchObject({
      id: "sess-mismatch",
      backendSessionId: "live-backend-2",
      lifecycle: "working",
      daemonEpoch: "epoch-OLD",
      lastOutputSequence: null,
    });
  });

  it("toggles the settings dialog with Cmd+,", async () => {
    native.registerProject.mockResolvedValue({ workspaceId: "default", repoRoot: "." });
    render(<App />);

    expect(screen.queryByTestId("settings-dialog")).not.toBeInTheDocument();

    fireEvent.keyDown(window, { key: ",", metaKey: true });
    expect(await screen.findByTestId("settings-dialog")).toBeInTheDocument();

    fireEvent.keyDown(window, { key: ",", metaKey: true });
    await waitFor(() => expect(screen.queryByTestId("settings-dialog")).not.toBeInTheDocument());
  });

  it("activates in-terminal search on active pane with Cmd+F", async () => {
    native.registerProject.mockResolvedValue({ workspaceId: "default", repoRoot: "." });
    render(<App />);

    expect(screen.getByTestId("terminal-split-view")).toHaveAttribute("data-search-leaf-id", "");

    fireEvent.keyDown(window, { key: "f", metaKey: true });
    expect(screen.getByTestId("terminal-split-view")).toHaveAttribute("data-search-leaf-id", "leaf-1");
  });

  it("moves pane focus next and previous with Cmd+] and Cmd+[", async () => {
    native.registerProject.mockResolvedValue({ workspaceId: "default", repoRoot: "." });
    // Configure storeState with a split layout of two leaves
    const prevLayout = workspace.storeState.layout;
    workspace.storeState.layout = {
      ...prevLayout,
      layoutsByTabId: {
        "tab-1": {
          root: {
            type: "split",
            direction: "horizontal",
            first: { type: "leaf", leafId: "leaf-1" },
            second: { type: "leaf", leafId: "leaf-2" },
            ratio: 0.5,
          },
          activeLeafId: "leaf-1",
          expandedLeafId: null,
          sessionIdsByLeafId: { "leaf-1": "sess-1", "leaf-2": "sess-2" },
        },
      },
    } as any;

    render(<App />);

    workspace.focusPane.mockClear();
    fireEvent.keyDown(window, { key: "]", metaKey: true });
    expect(workspace.focusPane).toHaveBeenCalledWith("tab-1", "leaf-2");

    workspace.focusPane.mockClear();
    fireEvent.keyDown(window, { key: "[", metaKey: true });
    expect(workspace.focusPane).toHaveBeenCalledWith("tab-1", "leaf-2");

    // Restore storeState
    workspace.storeState.layout = prevLayout;
  });

  it("detects agents on mount and launches the agent as the spawned pane's startup command", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    native.detectAgents.mockResolvedValue([
      { name: "claude", available: true },
      { name: "codex", available: false },
    ]);
    native.spawnTerminalDetailed.mockImplementation(async (req) => ({
      sessionId: "spawn-claude-session",
      daemonEpoch: "epoch-claude",
      session: { cwd: req.cwd, incarnation: "inc-claude" },
    }));

    render(<App />);

    await waitFor(() => expect(native.detectAgents).toHaveBeenCalled());
    await waitFor(() => expect(screen.getByRole("button", { name: "Launch claude" })).toBeInTheDocument());

    fireEvent.click(screen.getByRole("button", { name: "Launch claude" }));

    // openTab creates the tab immediately and owns spawning with the agentLaunch startup.
    await waitFor(() => {
      expect(workspace.openTab).toHaveBeenCalledWith(
        expect.objectContaining({ path: "/repo/main" }),
        "Claude",
        undefined,
        undefined,
        undefined,
        {
          startup: { kind: "agentLaunch", command: "claude", args: [] },
          fallbackCommand: "claude",
        },
      );
    });

    // Typing the command raced shell startup on Windows; the agent must never be typed in directly.
    expect(native.writeTerminal).not.toHaveBeenCalled();
    expect(workspace.openTab).toHaveBeenCalledTimes(1);
  });

  it("opens a new chat with its initial view and agent startup in one optimistic openTab call", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    native.detectAgents.mockResolvedValue([{ name: "claude", available: true }]);
    render(<App />);
    const button = await screen.findByRole("button", { name: "Chat claude" });
    fireEvent.click(button);
    await waitFor(() => expect(workspace.openTab).toHaveBeenCalledWith(
      expect.objectContaining({ path: "/repo/main" }),
      "Claude",
      undefined,
      undefined,
      "chat",
      {
        startup: { kind: "agentLaunch", command: "claude", args: [] },
        agentType: "claude",
        fallbackCommand: "claude",
      },
    ));
    expect(workspace.openTab).toHaveBeenCalledTimes(1);
    expect(native.writeTerminal).not.toHaveBeenCalled();
  });

  it("warns when an agent tab is discarded mid-spawn", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    native.detectAgents.mockResolvedValue([{ name: "claude", available: true }]);
    workspace.openTab.mockResolvedValue(null);

    render(<App />);
    await waitFor(() => expect(screen.getByRole("button", { name: "Launch claude" })).toBeInTheDocument());
    fireEvent.click(screen.getByRole("button", { name: "Launch claude" }));

    await waitFor(() => expect(workspace.openTab).toHaveBeenCalledTimes(1));
    expect(native.writeTerminal).not.toHaveBeenCalled();
  });

  it("keeps a quoted agent argument as one argv entry", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    native.detectAgents.mockResolvedValue([{ name: "claude", available: true }]);
    saveAgentSettings({
      version: 1,
      defaultAgentId: null,
      overrides: { claude: { args: `--append-system-prompt "a b" --name 'c d'` } },
      custom: [],
    });

    render(<App />);
    await waitFor(() => expect(screen.getByRole("button", { name: "Launch claude" })).toBeInTheDocument());
    fireEvent.click(screen.getByRole("button", { name: "Launch claude" }));

    await waitFor(() =>
      expect(workspace.openTab).toHaveBeenCalledWith(
        expect.objectContaining({ path: "/repo/main" }),
        "Claude",
        undefined,
        undefined,
        undefined,
        expect.objectContaining({
          startup: {
            kind: "agentLaunch",
            command: "claude",
            args: ["--append-system-prompt", "a b", "--name", "c d"],
          },
        }),
      ),
    );
  });

  it.each([
    {
      command: "C:\\Program Files\\X\\agent.exe",
      args: `--name "c d"`,
      argv: ["--name", "c d"],
    },
    { command: "/opt/my tools/claude", args: "", argv: [] },
    {
      command: "C:\\Users\\me\\bin\\claude.exe",
      args: `--config C:\\Users\\me\\cfg.toml`,
      argv: ["--config", "C:\\Users\\me\\cfg.toml"],
    },
  ])("launches $command verbatim as argv[0] and splits only its args", async ({ command, args, argv }) => {
    native.isTauriRuntime.mockReturnValue(true);
    native.detectAgents.mockResolvedValue([{ name: command, available: true }]);
    saveAgentSettings({ version: 1, defaultAgentId: null, overrides: {}, custom: [{ name: "mine", command, args }] });

    render(<App />);
    await waitFor(() => expect(screen.getByRole("button", { name: "Launch mine" })).toBeInTheDocument());
    fireEvent.click(screen.getByRole("button", { name: "Launch mine" }));

    await waitFor(() =>
      expect(workspace.openTab).toHaveBeenCalledWith(
        expect.objectContaining({ path: "/repo/main" }),
        "Mine",
        undefined,
        undefined,
        undefined,
        expect.objectContaining({ startup: { kind: "agentLaunch", command, args: argv } }),
      ),
    );
    expect(native.writeTerminal).not.toHaveBeenCalled();
  });

  it("passes fallbackCommand to openTab for plain agent launches so unsupported daemons fall back cleanly", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    native.detectAgents.mockResolvedValue([{ name: "claude", available: true }]);

    render(<App />);
    await waitFor(() => expect(screen.getByRole("button", { name: "Launch claude" })).toBeInTheDocument());
    fireEvent.click(screen.getByRole("button", { name: "Launch claude" }));

    await waitFor(() =>
      expect(workspace.openTab).toHaveBeenCalledWith(
        expect.objectContaining({ path: "/repo/main" }),
        "Claude",
        undefined,
        undefined,
        undefined,
        {
          startup: { kind: "agentLaunch", command: "claude", args: [] },
          fallbackCommand: "claude",
        },
      ),
    );
  });

  it("surfaces a structured error from openTab without falling back to typed input", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    native.detectAgents.mockResolvedValue([{ name: "claude", available: true }]);
    workspace.openTab.mockRejectedValueOnce({
      code: "AGENT_RESUME_INVALID",
      message: "Malformed request: unknown variant `agentLaunch`",
      details: {},
    });

    render(<App />);
    await waitFor(() => expect(screen.getByRole("button", { name: "Launch claude" })).toBeInTheDocument());
    fireEvent.click(screen.getByRole("button", { name: "Launch claude" }));

    await waitFor(() =>
      expect(workspace.reportRuntimeError).toHaveBeenCalledWith(expect.objectContaining({ code: "AGENT_RESUME_INVALID" })),
    );
    expect(native.writeTerminal).not.toHaveBeenCalled();
  });

  it("resumes an agent history entry via optimistic openTab with agentResume startup", async () => {
    native.isTauriRuntime.mockReturnValue(true);

    render(<App />);

    fireEvent.click(await screen.findByRole("button", { name: "Agent history orca-lite" }));
    fireEvent.click(await screen.findByRole("button", { name: "Resume history entry" }));

    await waitFor(() =>
      expect(workspace.openTab).toHaveBeenCalledWith(
        expect.objectContaining({ path: "/repo/main" }),
        "Claude",
        undefined,
        undefined,
        undefined,
        {
          cwd: "/repo/main",
          startup: expect.objectContaining({
            kind: "agentResume",
            agentType: "claude",
            providerSession: { key: "session_id", id: "hist-1" },
          }),
        },
      ),
    );
  });

  it("surfaces the stored defaultAgentId first with a Default label in the New Tab agent list", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    native.detectAgents.mockResolvedValue([
      { name: "claude", available: true },
      { name: "aider", available: true },
    ]);
    saveAgentSettings({ version: 1, defaultAgentId: "aider", overrides: {}, custom: [] });

    render(<App />);

    await waitFor(() => expect(native.detectAgents).toHaveBeenCalled());
    await waitFor(() => expect(screen.getByRole("button", { name: "Launch aider" })).toBeInTheDocument());

    const splitView = await screen.findByTestId("terminal-split-view");
    expect(splitView).toHaveAttribute("data-default-agent-id", "aider");
    expect(screen.getByRole("button", { name: "Launch aider" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Launch claude" })).toBeInTheDocument();
  });

  it("opens a browser tab at the configured homepage from the new-tab menu", async () => {
    saveBrowserSettings({ homePage: "https://example.com/start" });
    render(<App />);

    fireEvent.click(await screen.findByRole("button", { name: "New browser tab" }));

    await waitFor(() => {
      expect(workspace.createBrowserTab).toHaveBeenCalledWith("https://example.com/start");
    });
  });

  it("opens a blank browser tab from the new-tab menu when no homepage is set", async () => {
    render(<App />);

    fireEvent.click(await screen.findByRole("button", { name: "New browser tab" }));

    await waitFor(() => {
      expect(workspace.createBrowserTab).toHaveBeenCalledWith("about:blank");
    });
  });

  it("preserves every registered workspace when saving session instead of clobbering inactive workspaces", async () => {
    const projects = [
      { workspaceId: "alpha", repoRoot: "/repos/alpha" },
      { workspaceId: "beta", repoRoot: "/repos/beta" },
    ];
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify(projects));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "beta");
    native.registerProject.mockImplementation(async ({ workspaceId }: { workspaceId: string }) => ({
      workspaceId,
      repoRoot: `/repos/${workspaceId}`,
    }));

    const preloadedSession = {
      version: 2,
      timestamp: Date.now(),
      activeWorkspaceId: "alpha",
      workspaces: {
        alpha: {
          workspaceId: "alpha",
          repoRoot: "/repos/alpha",
          worktrees: [{ path: "/repos/alpha", branch: "main", head: "111", isMain: true, isLocked: false }],
          activeWorktreePath: "/repos/alpha",
          layout: {
            splitMode: "none" as const,
            primaryTabId: "tab-alpha-1",
            secondaryTabId: null,
            activeTabId: "tab-alpha-1",
            tabs: [{ id: "tab-alpha-1", sessionId: "sess-alpha-1", label: "main", worktreePath: "/repos/alpha" }],
          },
          terminalSessions: {
            "sess-alpha-1": {
              localSessionId: "sess-alpha-1",
              backendSessionId: "backend-alpha-1",
              worktreePath: "/repos/alpha",
              cwd: "/repos/alpha",
              createdAt: Date.now(),
            },
          },
        },
      },
    };
    native.loadSession.mockResolvedValue(preloadedSession as any);
    native.saveSession.mockClear();

    const { flushCloseGuards } = await import("./lib/updater");

    render(<App />);

    expect(await screen.findByText("Active project beta")).toBeInTheDocument();

    await act(async () => {
      await flushCloseGuards();
    });

    expect(native.saveSession).toHaveBeenCalled();
    const lastSaved = native.saveSession.mock.lastCall?.[0];
    expect(lastSaved?.workspaces).toHaveProperty("alpha");
    expect(lastSaved?.workspaces).toHaveProperty("beta");

    // Nothing changed since that save, so a second close guard writes nothing.
    const saves = native.saveSession.mock.calls.length;
    await act(async () => {
      await flushCloseGuards();
    });
    expect(native.saveSession).toHaveBeenCalledTimes(saves);
  });

  /** A document no loop of the App reads, so only this test changes what is known about it. */
  const layoutMemoryAt = async (workspaceId: string) => {
    const { runDocumentLoop } = await import("./state/layoutMemories");
    let revision = 1;
    // Without a path: a worktree that is in no listing is not saved.
    const leave = runDocumentLoop({ workspaceId, worktreeKey: "wt:elsewhere" }, null, {
      memory: () => ({
        known: { workspaceId, worktreeKey: "wt:elsewhere", revision, tabs: [] }, seen: [], unanswered: [], mine: [],
        doubted: new Set(), named: new Set(), unshown: [], daemonEpoch: null,
      }),
      localChanged: () => {},
    });
    return { leave, become: (next: number) => { revision = next; } };
  };
  const savedRevision = (workspaceId: string) =>
    native.saveSession.mock.lastCall?.[0].workspaces[workspaceId]?.layoutMemory?.["wt:elsewhere"]?.known.revision;

  it("saves the unsent layout edits as they were when the save was asked for", async () => {
    native.registerProject.mockResolvedValue({ workspaceId: "default", repoRoot: "/repo/main" });
    const { flushCloseGuards } = await import("./lib/updater");
    const memory = await layoutMemoryAt("default");
    render(<App />);
    await act(async () => { await flushCloseGuards(); });

    let finishSave!: () => void;
    native.saveSession.mockClear();
    native.saveSession.mockImplementationOnce(() => new Promise<void>((resolve) => { finishSave = resolve; }));
    let saves!: Promise<unknown>;
    await act(async () => {
      memory.become(2);
      const first = flushCloseGuards();
      await waitFor(() => expect(native.saveSession).toHaveBeenCalledTimes(1));
      memory.become(3);
      saves = Promise.all([first, flushCloseGuards()]);
      memory.become(4);
      finishSave();
      await saves;
    });
    expect(savedRevision("default")).toBe(3);
    memory.leave();
  });

  it("saves the unsent layout edits of a parked project without opening it next", async () => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([
      { workspaceId: "default", repoRoot: "/repo/main" }, { workspaceId: "parked", repoRoot: "/repo/parked" },
    ]));
    native.registerProject.mockImplementation(async ({ workspaceId, repoPath }: { workspaceId: string; repoPath: string }) => ({ workspaceId, repoRoot: repoPath }));
    const { flushCloseGuards } = await import("./lib/updater");
    const { requestLayoutSave } = await import("./state/layoutMemories");
    render(<App />);
    await act(async () => { await flushCloseGuards(); });
    const memory = await layoutMemoryAt("parked");
    setWorkspaceSnapshot("parked", {
      workspaceId: "parked", activeWorktreePath: "/repo/parked", sessions: {},
      layout: createLayoutState([{ id: "mail", kind: "mail", label: "Mail", sessionId: "" }]),
      worktrees: [{ path: "/repo/parked", head: "", branch: "refs/heads/main", bare: false, detached: false, locked: null, prunable: null }],
    });
    act(() => requestLayoutSave("parked"));
    // A project that is not open is saved after 2 s.
    await waitFor(() => expect(savedRevision("parked")).toBe(1), { timeout: 5_000 });
    expect(native.saveSession.mock.lastCall?.[0].activeWorkspaceId).toBe("default");
    // An app that closes earlier does not wait for that.
    memory.become(2);
    act(() => requestLayoutSave("parked"));
    await act(async () => { await flushCloseGuards(); });
    expect(savedRevision("parked")).toBe(2);
    expect(native.saveSession.mock.lastCall?.[0].activeWorkspaceId).toBe("default");
    memory.leave();
  });

  describe("a project that is not open", () => {
    const main = { path: "/repo/parked", head: "", branch: "refs/heads/main", bare: false, detached: false, locked: null, prunable: null };
    const tab = (id: string) => ({
      id, kind: "browser", label: id, pinned: false, paneTree: null, content: { paneKind: "browser", url: `https://${id}.test/` },
    });

    async function startWithParked() {
      native.isTauriRuntime.mockReturnValue(true);
      localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([
        { workspaceId: "default", repoRoot: "/repo/main" }, { workspaceId: "parked", repoRoot: "/repo/parked" },
      ]));
      native.registerProject.mockImplementation(async ({ workspaceId, repoPath }: { workspaceId: string; repoPath: string }) => ({ workspaceId, repoRoot: repoPath }));
      native.listWorktrees.mockResolvedValue([main]);
      let document = { workspaceId: "parked", worktreeKey: "main", revision: 1, tabs: [tab("a")] };
      const listeners = new Set<Parameters<typeof import("./lib/tauri").onWorkspaceLayoutChanged>[0]>();
      native.onWorkspaceLayoutChanged.mockImplementation(async (listener) => {
        listeners.add(listener);
        return () => { listeners.delete(listener); };
      });
      native.layoutGet.mockImplementation(async (workspaceId, _after, worktreeKey) => {
        if (workspaceId !== "parked" || worktreeKey !== "main") throw new Error("no document");
        return document as never;
      });
      render(<App />);
      const parkedIds = () => getWorkspaceSnapshot("parked")?.layout.tabs.map((shown) => shown.id);
      await waitFor(() => expect(parkedIds()).toEqual(["a"]));
      return {
        parkedIds,
        write: (...ids: string[]) => act(() => {
          document = { ...document, revision: document.revision + 1, tabs: ids.map(tab) };
          // The event reaches everyone who listens, the open project's loop too.
          for (const announce of listeners) announce({ hostId: null, workspaceId: "parked", worktreeKey: "main", revision: document.revision });
        }),
      };
    }

    afterEach(() => {
      native.layoutGet.mockReset().mockRejectedValue(new Error("no document"));
      native.listWorktrees.mockReset().mockResolvedValue([]);
      native.onWorkspaceLayoutChanged.mockReset().mockImplementation(async () => () => undefined);
      clearWorkspaceSnapshot("parked");
      native.isPrimaryWindow.mockReturnValue(true);
    });

    it("follows its document and is saved without being opened next", async () => {
      const app = await startWithParked();
      app.write("a", "b");
      await waitFor(() => expect(app.parkedIds()).toEqual(["a", "b"]));
      await waitFor(() => expect(native.saveSession.mock.lastCall?.[0].workspaces.parked?.layout.tabs
        .map((saved: { id: string }) => saved.id)).toEqual(["a", "b"]), { timeout: 5_000 });
      expect(native.saveSession.mock.lastCall?.[0].activeWorkspaceId).toBe("default");
    });

    const savedIds = () => native.saveSession.mock.lastCall?.[0].workspaces.parked?.layout.tabs.map((saved: { id: string }) => saved.id);
    async function closeBrowserTab(id: string) {
      const { createOwnedWorkspaceAccess } = await import("./state/workspaceOwnerAccess");
      const access = createOwnedWorkspaceAccess("parked", {
        isMounted: () => false, getState: () => { throw new Error("not mounted"); }, dispatch: () => { throw new Error("not mounted"); },
      });
      await act(async () => access.dispatch({ type: "BROWSER_SESSION_GONE", browserId: `browser-shared-${id}` }));
    }

    it("is saved at once when a person closes a tab while its owner does not answer", async () => {
      const { flushCloseGuards } = await import("./lib/updater");
      const app = await startWithParked();
      app.write("a", "b", "c");
      await waitFor(() => expect(app.parkedIds()).toEqual(["a", "b", "c"]));
      await act(async () => { await flushCloseGuards(); });
      expect(savedIds()).toEqual(["a", "b", "c"]);

      let asked = 0;
      native.layoutGet.mockImplementation(() => { asked += 1; return new Promise<never>(() => {}); });
      app.write("a", "b", "c");
      await waitFor(() => expect(asked).toBeGreaterThan(0));
      const waits = vi.spyOn(globalThis, "setTimeout");
      try {
        await closeBrowserTab("a");
        expect(savedIds()).toEqual(["b", "c"]);
        expect(waits.mock.calls.filter(([, ms]) => ms === 2_000)).toEqual([]);
      } finally {
        waits.mockRestore();
      }
      expect(native.saveSession.mock.lastCall?.[0].activeWorkspaceId).toBe("default");
    });

    it("leaves the last position of a divider to one save when it is let go", async () => {
      const { flushCloseGuards } = await import("./lib/updater");
      await startWithParked();
      await act(async () => { await flushCloseGuards(); });
      const { layout } = workspace.storeState;
      layout.layoutsByTabId["tab-1"] = { ...layout.layoutsByTabId["tab-1"], root: {
        type: "split", direction: "horizontal", ratio: 0.7, first: { type: "leaf", leafId: "leaf-1" }, second: { type: "leaf", leafId: "leaf-2" },
      } };
      native.saveSession.mockClear();
      const waits = vi.spyOn(globalThis, "setTimeout");
      try {
        await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Let go of a divider" })); });
        expect(waits.mock.calls.filter(([, ms]) => ms === 500)).toEqual([]);
      } finally {
        waits.mockRestore();
      }
      expect(native.saveSession).toHaveBeenCalledTimes(1);
      expect(JSON.stringify(native.saveSession.mock.lastCall?.[0].workspaces.default.layout)).toContain('"ratio":0.7');
    });

    it("is written once more, not once per edit, for the edits made during a write", async () => {
      const { flushCloseGuards } = await import("./lib/updater");
      const app = await startWithParked();
      app.write("a", "b", "c", "d", "e");
      await waitFor(() => expect(app.parkedIds()).toHaveLength(5));
      await act(async () => { await flushCloseGuards(); });
      let finish!: () => void;
      native.saveSession.mockClear();
      native.saveSession.mockImplementationOnce(() => new Promise<void>((resolve) => { finish = resolve; }));
      for (const id of ["a", "b", "c", "d"]) await closeBrowserTab(id);
      expect(native.saveSession).toHaveBeenCalledTimes(1);
      expect(savedIds()).toEqual(["b", "c", "d", "e"]);
      await act(async () => { finish(); });
      expect(native.saveSession).toHaveBeenCalledTimes(2);
      expect(savedIds()).toEqual(["e"]);
    });

    it("follows its document in a second window, which leaves the save to the first", async () => {
      native.isPrimaryWindow.mockReturnValue(false);
      const { flushCloseGuards } = await import("./lib/updater");
      const from = native.saveSession.mock.calls.length;
      const app = await startWithParked();
      app.write("a", "b");
      await waitFor(() => expect(app.parkedIds()).toEqual(["a", "b"]));
      await closeBrowserTab("a");
      expect(app.parkedIds()).toEqual(["b"]);
      // This writes whatever still waits for its time.
      await act(async () => { await flushCloseGuards(); });
      const saved = native.saveSession.mock.calls.slice(from).map(([session]) => session);
      expect(saved.length).toBeGreaterThan(0);
      expect(saved.filter((session) => session.workspaces.parked)).toEqual([]);
    });
  });

  it("conditionally mounts SettingsDialog and CommandPalette only when open", () => {
    native.registerProject.mockResolvedValue({ workspaceId: "default", repoRoot: "." });
    render(<App />);

    expect(screen.queryByTestId("settings-dialog")).not.toBeInTheDocument();
    expect(screen.queryByTestId("command-palette")).not.toBeInTheDocument();
  });

  it("lazy-loads SettingsDialog via React.lazy with Suspense", () => {
    const appSource = readFileSync(resolve(import.meta.dirname ?? ".", "App.tsx"), "utf-8");
    expect(appSource).toMatch(/lazy\(/);
    expect(appSource).toMatch(/import\(\s*["']\.\/components\/SettingsDialog["']\s*\)/);
    expect(appSource).not.toMatch(/^import\s+\{[^}]*SettingsDialog[^}]*\}\s+from\s+["']\.\/components\/SettingsDialog["']/m);
  });

  it("does not list state in registerWindowCloseGuard effect dependencies", () => {
    const hookSource = readFileSync(resolve(import.meta.dirname ?? ".", "lib/useWindowCloseGuard.ts"), "utf-8");
    const match = hookSource.match(/useEffect\(\(\) => registerWindowCloseGuard\([\s\S]*?, \[([\s\S]*?)\]\);/);
    expect(match).toBeTruthy();
    const deps = match ? match[1] : "";
    expect(deps).not.toMatch(/\bstate\b/);
  });

  it("saves the complete current layout before cloning through the native new-window menu", async () => {
    native.registerProject.mockResolvedValue({ workspaceId: "default", repoRoot: "/repo/main" });
    render(<App />);
    await waitFor(() => expect(native.onNewWindowMenu).toHaveBeenCalled());
    const newWindow = native.onNewWindowMenu.mock.calls[0]?.[0] as (() => void) | undefined;
    expect(newWindow).toBeTypeOf("function");

    let finishSave!: () => void;
    native.saveSession.mockClear();
    native.saveSession.mockImplementationOnce(() => new Promise<void>((resolve) => { finishSave = resolve; }));
    native.openNewWindow.mockClear();
    act(() => newWindow!());

    await waitFor(() => expect(native.saveSession).toHaveBeenCalled());
    expect(native.openNewWindow).not.toHaveBeenCalled();
    const saved = native.saveSession.mock.lastCall?.[0];
    expect(saved?.activeWorkspaceId).toBe("default");
    expect(saved?.workspaces.default.layout.tabs.map((tab: { id: string }) => tab.id)).toEqual(
      workspace.storeState.layout.tabs.map((tab) => tab.id),
    );

    act(() => finishSave());

    await waitFor(() => expect(native.openNewWindow).toHaveBeenCalledWith("main"));
  });

  const closedWindowFile = (workspaces: Record<string, string | null>) => ({
    version: 3, timestamp: 1, activeWorkspaceId: "default",
    workspaces: Object.fromEntries(Object.entries(workspaces).map(([workspaceId, backendSessionId]) => [workspaceId, {
      workspaceId, repoRoot: "/repo/main", activeWorktreePath: "/repo/main",
      worktrees: [{ path: "/repo/main", branch: "main", head: "", isMain: true, isLocked: false }],
      layout: { splitMode: "none", primaryTabId: "tab-w", secondaryTabId: null, activeTabId: "tab-w",
        tabs: [{ id: "tab-w", kind: "terminal", label: "waiting", sessionId: "pane-w" }] },
      terminalSessions: { "pane-w": { localSessionId: "pane-w", backendSessionId, worktreePath: "/repo/main", cwd: "/repo/main", createdAt: 1 } },
    }])),
  });
  const movedPane = (backendSessionId: string) => expect.objectContaining({
    type: "ADD_TAB_WITH_SESSION", targetWorktreePath: "/repo/main", activate: false,
    session: expect.objectContaining({ backendSessionId }),
  });
  const closedWindowMocks = async () => {
    const tauri = await import("./lib/tauri");
    const mocks = {
      claim: tauri.claimClosedWindowSessions as unknown as ReturnType<typeof vi.fn>,
      load: tauri.loadClosedWindowSession as unknown as ReturnType<typeof vi.fn>,
      discard: tauri.discardWindowSession as unknown as ReturnType<typeof vi.fn>,
      orphaned: tauri.onWindowSessionsOrphaned as unknown as ReturnType<typeof vi.fn>,
    };
    // Reset, not clear: an answer queued by a test that failed early must not reach the next one.
    for (const mock of Object.values(mocks)) mock.mockReset();
    // The takeover is gated on the native runtime, which beforeEach stubs off.
    native.isTauriRuntime.mockReturnValue(true);
    native.registerProject.mockResolvedValue({ workspaceId: "default", repoRoot: "/repo/main" });
    // The closed window's project has to be a registered one, and the one this window restores.
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "default", repoRoot: "/repo/main" }]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "default");
    workspace.dispatchWorkspaceAction.mockClear();
    return mocks;
  };

  it("moves the panes of a window closed now here, and discards its file only after they are saved", async () => {
    const { claim, load, discard, orphaned } = await closedWindowMocks();
    let emitOrphaned!: (payload: { fromLabel: string; sessionIds: string[] }) => void;
    orphaned.mockImplementationOnce(async (handler: typeof emitOrphaned) => {
      emitOrphaned = handler;
      return () => {};
    });
    render(<App />);
    await waitFor(() => expect(claim).toHaveBeenCalled());

    claim.mockResolvedValueOnce([{ label: "ws-gone", closedNow: true }]);
    load.mockResolvedValueOnce(closedWindowFile({ default: "still-restoring" }));
    native.saveSession.mockClear();
    act(() => emitOrphaned({ fromLabel: "ws-gone", sessionIds: [] }));

    await waitFor(() => expect(discard).toHaveBeenCalledWith("ws-gone"));
    expect(workspace.dispatchWorkspaceAction).toHaveBeenCalledWith(movedPane("still-restoring"));
    expect(native.saveSession.mock.invocationCallOrder[0]).toBeLessThan(discard.mock.invocationCallOrder[0]!);
  });

  it("forgets taken projects once a closed window file is discarded so a later flush for the same label is read", async () => {
    const { claim, load, discard, orphaned } = await closedWindowMocks();
    let emitOrphaned!: (payload: { fromLabel: string; sessionIds: string[] }) => void;
    orphaned.mockImplementationOnce(async (handler: typeof emitOrphaned) => {
      emitOrphaned = handler;
      return () => {};
    });
    render(<App />);
    await waitFor(() => expect(claim).toHaveBeenCalled());

    claim.mockResolvedValueOnce([{ label: "ws-reuse", closedNow: true }]);
    load.mockResolvedValueOnce(closedWindowFile({ default: "first-pane" }));
    act(() => emitOrphaned({ fromLabel: "ws-reuse", sessionIds: [] }));
    await waitFor(() => expect(discard).toHaveBeenCalledWith("ws-reuse"));
    expect(workspace.dispatchWorkspaceAction).toHaveBeenCalledWith(movedPane("first-pane"));

    discard.mockClear();
    workspace.dispatchWorkspaceAction.mockClear();
    claim.mockResolvedValueOnce([{ label: "ws-reuse", closedNow: true }]);
    load.mockResolvedValueOnce(closedWindowFile({ default: "second-pane" }));
    act(() => emitOrphaned({ fromLabel: "ws-reuse", sessionIds: [] }));
    await waitFor(() => expect(discard).toHaveBeenCalledWith("ws-reuse"));
    expect(workspace.dispatchWorkspaceAction).toHaveBeenCalledWith(movedPane("second-pane"));
  });

  it("settles a retried takeover without throwing when its project was removed before the retry", async () => {
    const { claim, load, discard } = await closedWindowMocks();
    const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    const error = vi.spyOn(console, "error").mockImplementation(() => undefined);
    try {
      const file = closedWindowFile({ default: "kept" });
      const waiting = [{ label: "ws-removed", closedNow: false, askOwners: false }];
      // The file is there until it is discarded: a takeover may run any number of times until then.
      let isDiscarded = false;
      claim.mockImplementation(async () => (isDiscarded ? [] : waiting));
      load.mockImplementation(async () => file);
      discard.mockImplementation(async (_label: string, kept?: string[]) => { if (!kept) isDiscarded = true; });
      native.saveSession.mockRejectedValue(new Error("disk full"));
      render(<App />);
      await waitFor(() => expect(warn).toHaveBeenCalledWith("window-takeover-waiting", "ws-removed", expect.anything()));
      expect(discard).not.toHaveBeenCalled();

      warn.mockClear();
      localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([]));
      native.saveSession.mockReset();
      native.saveSession.mockResolvedValue(undefined);
      act(() => { window.dispatchEvent(new Event("focus")); });
      await waitFor(() => expect(discard).toHaveBeenCalledWith("ws-removed"));
      expect(warn).not.toHaveBeenCalledWith("window-takeover-waiting", "ws-removed", expect.anything());
    } finally {
      native.saveSession.mockReset();
      native.saveSession.mockResolvedValue(undefined);
      warn.mockRestore();
      error.mockRestore();
    }
  });

  it("keeps a file found at start until its panes are saved, and adds nothing of a removed project", async () => {
    const { claim, load, discard } = await closedWindowMocks();
    const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    const error = vi.spyOn(console, "error").mockImplementation(() => undefined);
    try {
      native.listTerminalSessions.mockResolvedValue([{ sessionId: "kept", worktreePath: "/repo/main", running: true }]);
      const file = closedWindowFile({ default: "kept", removed: "kept-elsewhere" });
      const left = [{ label: "ws-left", closedNow: false, askOwners: true }];
      let isDiscarded = false;
      claim.mockImplementation(async () => (isDiscarded ? [] : left));
      load.mockImplementation(async () => file);
      discard.mockImplementation(async (_label: string, kept?: string[]) => { if (!kept) isDiscarded = true; });
      native.saveSession.mockRejectedValue(new Error("disk full"));
      render(<App />);
      await waitFor(() => expect(warn).toHaveBeenCalledWith("window-takeover-waiting", "ws-left", expect.anything()));
      // Only the removed project leaves the file; the unsaved one stays in it.
      await waitFor(() => expect(discard).toHaveBeenCalled());
      for (const call of discard.mock.calls) expect(call).toEqual(["ws-left", ["default"]]);
      discard.mockClear();

      native.saveSession.mockReset();
      native.saveSession.mockResolvedValue(undefined);
      act(() => { window.dispatchEvent(new Event("focus")); });
      await waitFor(() => expect(discard).toHaveBeenCalledWith("ws-left"));
      expect(native.saveSession.mock.invocationCallOrder[0]).toBeLessThan(discard.mock.invocationCallOrder[0]!);
      expect(native.saveSession.mock.calls.some(([saved]) => "removed" in saved.workspaces)).toBe(false);
      expect(localStorage.getItem(PROJECTS_STORAGE_KEY) ?? "").not.toContain("removed");
    } finally {
      native.saveSession.mockReset();
      native.saveSession.mockResolvedValue(undefined);
      warn.mockRestore();
      error.mockRestore();
    }
  });

  it("takes over another project's panes while the open project cannot be registered", async () => {
    const { claim, load, discard } = await closedWindowMocks();
    resetStartupSettledForTests({ reveal: async () => undefined, scheduleFrame: () => undefined });
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([
      { workspaceId: "default", repoRoot: "/repo/main" }, { workspaceId: "other", repoRoot: "/repo/main" },
    ]));
    native.registerProject.mockImplementation(async ({ workspaceId }: { workspaceId: string }) => {
      // The shape every failed command has: `invokeCommand` turns whatever it caught into it.
      if (workspaceId === "default") throw { code: "UNKNOWN", message: "missing volume", details: {} };
      return { workspaceId, repoRoot: "/repo/main" };
    });
    claim.mockResolvedValueOnce([{ label: "ws-gone", closedNow: true }]);
    load.mockResolvedValueOnce(closedWindowFile({ other: "still-running" }));
    native.saveSession.mockClear();
    try {
      render(<App />);
      await waitFor(() => expect(native.registerProject).toHaveBeenCalledWith({ workspaceId: "default", repoPath: "/repo/main" }));
      expect(claim).not.toHaveBeenCalled();
      act(() => { markStartupSettled("deadline"); });

      await waitFor(() => expect(discard).toHaveBeenCalledWith("ws-gone"));
      expect(JSON.stringify(native.saveSession.mock.lastCall?.[0].workspaces.other)).toContain("still-running");
    } finally {
      cleanup();
      clearWorkspaceSnapshot("other");
      resetStartupSettledForTests();
    }
  });

  it("leaves a closed window's file alone until the open project's own tabs were read", async () => {
    const { claim, load, discard } = await closedWindowMocks();
    resetStartupSettledForTests({ reveal: async () => undefined, scheduleFrame: () => undefined });
    const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    let register!: (project: RegisteredProject) => void;
    native.registerProject.mockReturnValue(new Promise<RegisteredProject>((resolve) => { register = resolve; }));
    native.loadSession.mockRejectedValue(new Error("disk is not ready"));
    native.listTerminalSessions.mockResolvedValue([{ sessionId: "still-running", worktreePath: "/repo/main", running: true }]);
    claim.mockResolvedValue([{ label: "ws-gone", closedNow: true, askOwners: true }]);
    claim.mockResolvedValueOnce([{ label: "ws-gone", closedNow: true, askOwners: false }]);
    load.mockResolvedValue(closedWindowFile({ default: "still-running" }));
    try {
      render(<App />);
      await waitFor(() => expect(native.registerProject).toHaveBeenCalled());
      act(() => { markStartupSettled("deadline"); });
      await waitFor(() => expect(warn).toHaveBeenCalledWith("window-takeover-waiting", "ws-gone", ""));
      expect(workspace.dispatchWorkspaceAction).not.toHaveBeenCalledWith(movedPane("still-running"));
      expect(discard).not.toHaveBeenCalled();

      native.loadSession.mockResolvedValue(null);
      await act(async () => { register({ workspaceId: "default", repoRoot: "/repo/main" }); });
      await waitFor(() => expect(discard).toHaveBeenCalledWith("ws-gone"));
      expect(workspace.dispatchWorkspaceAction).toHaveBeenCalledWith(movedPane("still-running"));
    } finally {
      cleanup();
      claim.mockResolvedValue([]);
      load.mockResolvedValue(null);
      clearWorkspaceSnapshot();
      resetStartupSettledForTests();
      warn.mockRestore();
    }
  });

  it("keeps the file when the user switches to its unread project during the takeover", async () => {
    const { claim, load, discard } = await closedWindowMocks();
    const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([
      { workspaceId: "default", repoRoot: "/repo/main" }, { workspaceId: "other", repoRoot: "/repo/other" },
    ]));
    let register!: (project: RegisteredProject) => void;
    const registered = new Promise<RegisteredProject>((resolve) => { register = resolve; });
    native.registerProject.mockImplementation(async ({ workspaceId, repoPath }: { workspaceId: string; repoPath: string }) =>
      workspaceId === "other" ? registered : { workspaceId, repoRoot: repoPath });
    // The start cannot read the saved tabs, so "other" is not loaded.
    native.loadSession.mockRejectedValue(new Error("disk is not ready"));
    let answer!: (sessions: never[]) => void;
    claim.mockResolvedValue([{ label: "ws-gone", closedNow: true, askOwners: true }]);
    claim.mockResolvedValueOnce([{ label: "ws-gone", closedNow: true, askOwners: false }]);
    load.mockImplementation(async () => closedWindowFile({ other: "still-running" }));
    load.mockImplementationOnce(async () => {
      native.listTerminalSessions.mockReturnValue(new Promise((resolve) => { answer = resolve; }));
      return closedWindowFile({ other: "still-running" });
    });
    try {
      render(<App />);
      await waitFor(() => expect(answer).toBeTypeOf("function"));
      fireEvent.click(screen.getByRole("button", { name: "Root worktree other" }));
      await waitFor(() => expect(screen.getByText("Active project other")).toBeInTheDocument());

      native.loadSession.mockResolvedValue(closedWindowFile({ other: "own-pane" }));
      native.listTerminalSessions.mockResolvedValue([{ sessionId: "still-running", worktreePath: "/repo/main", running: true }]);
      await act(async () => { answer([]); });
      await waitFor(() => expect(warn).toHaveBeenCalledWith("window-takeover-waiting", "ws-gone", ""));
      expect(workspace.dispatchWorkspaceAction).not.toHaveBeenCalledWith(movedPane("still-running"));
      expect(discard).not.toHaveBeenCalled();

      await act(async () => { register({ workspaceId: "other", repoRoot: "/repo/other" }); });
      await waitFor(() => expect(discard).toHaveBeenCalledWith("ws-gone"));
      expect(workspace.dispatchWorkspaceAction).toHaveBeenCalledWith(movedPane("still-running"));
    } finally {
      cleanup();
      claim.mockResolvedValue([]);
      load.mockResolvedValue(null);
      clearWorkspaceSnapshot();
      warn.mockRestore();
    }
  });

  /** A closed window's file as the backend keeps it; while `trimFails`, it stays whole after the save. */
  const waitingFile = async (panes: Record<string, string>, trimFails: boolean) => {
    const mocks = await closedWindowMocks();
    const project = (workspaceId: string) => ({ workspaceId, repoRoot: "/repo/main" });
    const list = (...projects: object[]) => localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([project("default"), project("other"), ...projects]));
    const stored = { file: closedWindowFile(panes) as ReturnType<typeof closedWindowFile> | null, closedNow: true, looks: 0, trimFails };
    list();
    // The git root as stored: a registration that changes a project makes the app write its own list
    // over the one below, without the machine's project.
    native.registerProject.mockImplementation(async ({ workspaceId, repoPath }: { workspaceId: string; repoPath: string }) => ({ workspaceId, repoRoot: repoPath, gitRoot: repoPath }));
    mocks.claim.mockImplementation(async () => stored.file
      ? [{ label: "ws-gone", closedNow: stored.closedNow, askOwners: stored.looks++ > 0 }] : []);
    mocks.load.mockImplementation(async () => {
      // The account names the machine's project before this desktop can open it.
      if (stored.looks === 1) list({ workspaceId: "account:machine/there", repoRoot: "" });
      return stored.file;
    });
    mocks.discard.mockImplementation(async (_label: string, keep: string[] = []) => {
      if (stored.trimFails) throw new Error("the file could not be written");
      const kept = Object.entries(stored.file!.workspaces).filter(([workspaceId]) => keep.includes(workspaceId));
      stored.file = kept.length > 0 ? { ...stored.file!, workspaces: Object.fromEntries(kept) } : null;
    });
    native.saveSession.mockClear();
    return { ...mocks, stored, listMachineProject: () => list(project("there")) };
  };
  const savedBackends = (workspaceId: string) =>
    Object.values<{ backendSessionId: string }>(native.saveSession.mock.lastCall![0].workspaces[workspaceId]?.terminalSessions ?? {})
      .map((session) => session.backendSessionId);

  it.each([["moved", false], ["moved but the file could not be shortened", true]])(
    "keeps a pane closed that was %s while another project of its file waited", async (_, trimFails) => {
      const { discard, stored, listMachineProject } = await waitingFile({ other: "closed-later", there: "on-machine" }, trimFails);
      const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
      try {
        render(<App />);
        await waitFor(() => expect(discard).toHaveBeenCalledWith("ws-gone", ["there"]));
        expect(savedBackends("other")).toEqual(["closed-later"]);
        expect(native.saveSession.mock.invocationCallOrder[0]).toBeLessThan(discard.mock.invocationCallOrder[0]!);

        // The person closes the pane; then the machine comes back.
        stored.trimFails = false;
        clearWorkspaceSnapshot("other");
        native.listTerminalSessions.mockResolvedValue([{ sessionId: "on-machine", worktreePath: "/repo/main", running: true }]);
        listMachineProject();
        act(() => { window.dispatchEvent(new Event("focus")); });
        await waitFor(() => expect(discard).toHaveBeenCalledWith("ws-gone"));
        expect(getWorkspaceSnapshot("other")).toBeNull();
        expect(savedBackends("there")).toEqual(["on-machine"]);
        expect(stored.file).toBeNull();
      } finally {
        cleanup();
        clearWorkspaceSnapshot();
        warn.mockRestore();
      }
    });

  it("saves a taken-over project that another window added with its git data and host", async () => {
    const { discard } = await waitingFile({ other: "kept", there: "on-machine" }, false);
    const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    try {
      render(<App />);
      await waitFor(() => expect(discard).toHaveBeenCalledWith("ws-gone", ["there"]));
      native.listTerminalSessions.mockResolvedValue([{ sessionId: "on-machine", worktreePath: "/repo/main", running: true }]);
      const added = { workspaceId: "there", repoRoot: "/repo/main", gitRemote: "git@example.test:there.git", hostLabel: "There" };
      localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([...["default", "other"].map((workspaceId) => ({ workspaceId, repoRoot: "/repo/main" })), added]));
      native.saveSession.mockClear();
      const shorten = discard.getMockImplementation() as (label: string, keep?: string[]) => Promise<void>;
      const settled = new Promise<void>((resolve) => {
        discard.mockImplementation(async (label: string, keep?: string[]) => {
          await shorten(label, keep);
          if (!keep) resolve();
        });
      });
      act(() => { window.dispatchEvent(new Event("focus")); });
      // Nothing renders before this ends, so the save cannot read a list that a render brought up to date.
      await act(() => settled);
      const [first] = native.saveSession.mock.calls.flatMap(([session]) => session.workspaces.there ?? []);
      expect(first).toMatchObject({ gitRemote: added.gitRemote, hostLabel: added.hostLabel });
    } finally {
      cleanup();
      clearWorkspaceSnapshot();
      warn.mockRestore();
    }
  });

  it("neither loses nor doubles a pane when the app quit after saving it but before shortening the file", async () => {
    const { discard, stored, listMachineProject } = await waitingFile({ other: "kept", there: "on-machine" }, true);
    const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    try {
      const view = render(<App />);
      await waitFor(() => expect(discard).toHaveBeenCalledWith("ws-gone", ["there"]));
      expect(Object.keys(stored.file!.workspaces)).toEqual(["other", "there"]);

      view.unmount();
      clearWorkspaceSnapshot();
      resetWorkspaceRestore();
      stored.closedNow = false;
      stored.trimFails = false;
      native.loadSession.mockResolvedValue(native.saveSession.mock.lastCall![0]);
      native.listTerminalSessions.mockResolvedValue(["kept", "on-machine"].map((sessionId) => ({ sessionId, worktreePath: "/repo/main", running: true })));
      listMachineProject();
      render(<App />);
      await waitFor(() => expect(discard).toHaveBeenCalledWith("ws-gone"));
      expect(savedBackends("other")).toEqual(["kept"]);
      expect(savedBackends("there")).toEqual(["on-machine"]);
    } finally {
      cleanup();
      clearWorkspaceSnapshot();
      warn.mockRestore();
    }
  });

  it.each([
    ["keeps the sleeping pane of a file that still waited when the app quit", { closedByUser: true }, ["pane-w"]],
    ["leaves out the sleeping pane of a file an older version abandoned", {}, []],
  ])("%s", async (_, mark, kept) => {
    const { claim, load, discard } = await closedWindowMocks();
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify(
      ["default", "other"].map((workspaceId) => ({ workspaceId, repoRoot: "/repo/main" }))));
    claim.mockResolvedValueOnce([{ label: "ws-left", closedNow: false, askOwners: true }]);
    load.mockResolvedValueOnce({ ...closedWindowFile({ other: null }), ...mark });
    try {
      render(<App />);
      await waitFor(() => expect(discard).toHaveBeenCalledWith("ws-left"));
      expect(Object.keys(getWorkspaceSnapshot("other")?.sessions ?? {})).toEqual(kept);
    } finally {
      cleanup();
      clearWorkspaceSnapshot();
    }
  });

  it("says where a closed window's unreadable file was kept", async () => {
    const { claim } = await closedWindowMocks();
    claim.mockResolvedValueOnce([{ label: "ws-left", closedNow: false, askOwners: true, keptAt: "/data/session-ws-left.json.corrupted" }]);
    render(<App />);
    await waitFor(() => expect(appToast.warning).toHaveBeenCalledWith(expect.any(String),
      expect.objectContaining({ description: expect.stringContaining("/data/session-ws-left.json.corrupted") })));
  });

  it("moves and saves the other projects while one owner never answers", async () => {
    const { claim, load, discard } = await closedWindowMocks();
    const owners = await import("./state/ownerHeldSessions");
    const ask = owners.ownerHeldSessions;
    const silent = vi.spyOn(owners, "ownerHeldSessions").mockImplementation((workspaceId, ...rest) =>
      workspaceId === "silent" ? new Promise(() => undefined) : ask(workspaceId, ...rest));
    const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify(
      ["default", "silent", "other"].map((workspaceId) => ({ workspaceId, repoRoot: "/repo/main" }))));
    native.listTerminalSessions.mockResolvedValue([{ sessionId: "kept", worktreePath: "/repo/main", running: true }]);
    claim.mockResolvedValueOnce([{ label: "ws-gone", closedNow: false, askOwners: true }]);
    load.mockResolvedValueOnce(closedWindowFile({ silent: "unanswered", other: "kept" }));
    native.saveSession.mockClear();
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      render(<App />);
      await waitFor(() => expect(native.saveSession.mock.lastCall?.[0].workspaces.other).toBeDefined());
      expect(savedBackends("other")).toEqual(["kept"]);
      expect(discard).not.toHaveBeenCalled();

      await act(async () => { await vi.advanceTimersByTimeAsync(OWNER_ANSWER_TIMEOUT_MS); });
      expect(discard.mock.calls).toEqual([["ws-gone", ["silent"]]]);
      expect(getWorkspaceSnapshot("silent")).toBeNull();
    } finally {
      cleanup();
      vi.useRealTimers();
      silent.mockRestore();
      clearWorkspaceSnapshot();
      warn.mockRestore();
    }
  });

  it("looks for closed windows' files from a secondary window once it listens for closes", async () => {
    const { claim } = await closedWindowMocks();
    const url = window.location.href;
    window.history.replaceState(null, "", "?window=ws-late");
    try {
      render(<App />);
      await waitFor(() => expect(claim).toHaveBeenCalled());
    } finally {
      cleanup();
      window.history.replaceState(null, "", url);
    }
  });

  it("does not starve debounced session persistence when transient title/activity ticks arrive faster than debounce interval", async () => {
    vi.useFakeTimers();
    try {
      native.registerProject.mockResolvedValue({ workspaceId: "default", repoRoot: "/repo/main" });
      native.saveSession.mockClear();

      let currentState = {
        ...workspace.storeState,
        workspaceId: "default",
        activityBySessionId: {} as Record<string, { state: "working"; title: string; isAgent: boolean; agentType?: string }>,
      };

      const currentActivity = workspaceActivityDouble(() => currentState as never);
      storeSpy = vi.spyOn(workspaceStoreModule, "useWorkspaceStore").mockImplementation(() => ({
        state: currentState as unknown as typeof workspace.storeState,
        activity: currentActivity,
        recoveredFromHmr: false,
        agents: [],
        activateTab: workspace.activateTab,
        closeTab: workspace.closeTab,
        splitPane: workspace.splitPane,
        closePane: workspace.closePane,
        focusPane: workspace.focusPane,
        setPaneRatio: workspace.setPaneRatio,
        swapPanes: workspace.swapPanes,
        ensureTabForWorktree: workspace.ensureTabForWorktree,
        ensureTabForNewWorktree: workspace.ensureTabForNewWorktree,
        ensureSessionBackends: workspace.ensureSessionBackends,
        openTab: workspace.openTab,
        syncWorktrees: workspace.syncWorktrees,
        markWorktreeDeleted: workspace.markWorktreeDeleted,
        killSession: workspace.killSession,
        restoreWorkspace: workspace.restoreWorkspace,
        createBrowserTab: workspace.createBrowserTab,
        subscribeTerminalBell: () => () => undefined,
        subscribeActivityNotification: () => () => undefined,
      }) as unknown as ReturnType<typeof workspaceStoreModule.useWorkspaceStore>);

      const { rerender } = render(<App />);

      await act(async () => {
        await vi.advanceTimersByTimeAsync(0);
      });

      native.saveSession.mockClear();

      // Emit rapid transient activity updates every 100ms for 800ms
      // Structural fields (layout, worktrees, sessions) remain unchanged, only activityBySessionId changes
      for (let i = 0; i < 8; i++) {
        await act(async () => {
          await vi.advanceTimersByTimeAsync(100);
          currentState = {
            ...currentState,
            activityBySessionId: {
              ...currentState.activityBySessionId,
              "sess-1": {
                state: "working",
                title: `title-update-${i}`,
                isAgent: true,
                agentType: "omo",
              },
            },
          };
          rerender(<App />);
        });
      }

      // 800ms has elapsed. Since initial layout was stable, the 500ms debounce should have fired and saved session,
      // NOT been starved / reset every 100ms by transient activity updates.
      expect(native.saveSession).toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
    }
  });

  it("does not pass inline arrow functions for onOpenSettings or onCloseSearch", () => {
    const appSource = readFileSync(resolve(import.meta.dirname ?? ".", "App.tsx"), "utf-8");
    expect(appSource).not.toMatch(/onOpenSettings=\{\(\)\s*=>/);
    expect(appSource).not.toMatch(/onCloseSearch=\{\(\)\s*=>/);
  });

  it("preserves layout ownership and marks dead sessions exited across active and parked layouts without auto-respawning", async () => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "default", repoRoot: "/repo/main" }]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "default");
    native.registerProject.mockResolvedValue({ workspaceId: "default", repoRoot: "/repo/main" });
    native.listTerminalSessions.mockResolvedValue([]);
    const spawnedSessions: Record<string, string> = {
      "/repo/main/backend": "respawned-main-pty",
      "/repo/feature/packages/ui": "respawned-feature-pty",
    };
    native.spawnTerminal.mockImplementation(async ({ cwd }: { cwd: string }) => {
      return spawnedSessions[cwd] ?? "respawned-fallback-pty";
    });

    let resolveSession!: (session: any) => void;
    const sessionPromise = new Promise((resolve) => {
      resolveSession = resolve;
    });
    native.loadSession.mockImplementation(() => sessionPromise);

    const persistedSession = {
      version: 2,
      timestamp: Date.now(),
      activeWorkspaceId: "default",
      workspaces: {
        default: {
          workspaceId: "default",
          repoRoot: "/repo/main",
          worktrees: [
            { path: "/repo/main", branch: "refs/heads/main", head: "111", isMain: true, isLocked: false },
            { path: "/repo/feature", branch: "refs/heads/orca/default/feature-branch", head: "222", isMain: false, isLocked: false },
          ],
          activeWorktreePath: "/repo/main",
          layout: {
            splitMode: "none" as const,
            primaryTabId: "tab-main",
            secondaryTabId: null,
            activeTabId: "tab-main",
            tabs: [
              {
                id: "tab-main",
                label: "main-term",
                kind: "terminal" as const,
                terminal: {
                  primarySessionId: "sess-main-dead",
                  paneTree: { type: "leaf" as const, leafId: "leaf-main" },
                  sessionIdsByLeafId: { "leaf-main": "sess-main-dead" },
                  activeLeafId: "leaf-main",
                  expandedLeafId: null,
                },
              },
            ],
          },
          worktreeLayouts: {
            "/repo/feature": {
              splitMode: "none" as const,
              primaryTabId: "tab-feature",
              secondaryTabId: null,
              activeTabId: "tab-feature",
              tabs: [
                {
                  id: "tab-feature",
                  label: "feature-term",
                  kind: "terminal" as const,
                  terminal: {
                    primarySessionId: "sess-feature-dead",
                    paneTree: { type: "leaf" as const, leafId: "leaf-feature" },
                    sessionIdsByLeafId: { "leaf-feature": "sess-feature-dead" },
                    activeLeafId: "leaf-feature",
                    expandedLeafId: null,
                  },
                },
              ],
            },
          },
          terminalSessions: {
            "sess-main-dead": {
              localSessionId: "sess-main-dead",
              backendSessionId: null,
              worktreePath: "/repo/main",
              cwd: "/repo/main/backend",
              createdAt: Date.now(),
            },
            "sess-feature-dead": {
              localSessionId: "sess-feature-dead",
              backendSessionId: null,
              worktreePath: "/repo/feature",
              cwd: "/repo/feature/packages/ui",
              createdAt: Date.now(),
            },
          },
        },
      },
    };

    render(<App />);

    // Establish exact baseline after non-restore mount effects settle
    await waitFor(() => expect(native.registerProject).toHaveBeenCalled());
    native.spawnTerminal.mockClear();
    workspace.restoreWorkspace.mockClear();

    // Trigger the controlled restore seam
    resolveSession(persistedSession);

    await waitFor(() => expect(workspace.restoreWorkspace).toHaveBeenCalledTimes(1));
    expect(native.spawnTerminal).not.toHaveBeenCalled();

    const finalRestoreCall = workspace.restoreWorkspace.mock.calls[0]?.[0];
    expect(finalRestoreCall).toBeDefined();
    expect(finalRestoreCall.activeWorktreePath).toBe("/repo/main");

    // Verify layout ownership is preserved across active and parked layouts
    expect(finalRestoreCall.layout.tabs[0].id).toBe("tab-main");
    expect(finalRestoreCall.layout.layoutsByTabId["tab-main"].sessionIdsByLeafId).toEqual({
      "leaf-main": "sess-main-dead",
    });
    expect(finalRestoreCall.worktreeLayouts["/repo/feature"].tabs[0].id).toBe("tab-feature");
    expect(finalRestoreCall.worktreeLayouts["/repo/feature"].layoutsByTabId["tab-feature"].sessionIdsByLeafId).toEqual({
      "leaf-feature": "sess-feature-dead",
    });

    // Verify both dead sessions were preserved as Lazy standby metadata without respawn
    expect(finalRestoreCall.sessions["sess-main-dead"]).toMatchObject({
      id: "sess-main-dead",
      cwd: "/repo/main/backend",
      worktreePath: "/repo/main",
      worktree: null,
      backendSessionId: "standby:sess-main-dead",
      lifecycle: "exited",
    });
    expect(finalRestoreCall.sessions["sess-feature-dead"]).toMatchObject({
      id: "sess-feature-dead",
      cwd: "/repo/feature/packages/ui",
      worktreePath: "/repo/feature",
      worktree: { wsId: "default", slug: "feature-branch" },
      backendSessionId: "standby:sess-feature-dead",
      lifecycle: "exited",
    });
  });

  it("successfully completes session restore under React StrictMode double-mount without skipping", async () => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "default", repoRoot: "/repo/main" }]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "default");
    const { StrictMode } = await import("react");
    native.registerProject.mockResolvedValue({ workspaceId: "default", repoRoot: "/repo/main" });
    native.listTerminalSessions.mockResolvedValue([]);
    native.spawnTerminal.mockClear();

    let resolveSession!: (session: any) => void;
    const sessionPromise = new Promise((resolve) => {
      resolveSession = resolve;
    });
    native.loadSession.mockImplementation(() => sessionPromise);

    const savedSession = {
      version: 2,
      timestamp: Date.now(),
      activeWorkspaceId: "default",
      workspaces: {
        default: {
          workspaceId: "default",
          repoRoot: ".",
          worktrees: [{ path: "/repo/main", branch: "main", head: "abc", isMain: true, isLocked: false }],
          activeWorktreePath: "/repo/main",
          layout: {
            splitMode: "none" as const,
            primaryTabId: "tab-1",
            secondaryTabId: null,
            activeTabId: "tab-1",
            tabs: [{ id: "tab-1", sessionId: "sess-1", label: "main", kind: "terminal" as const }],
          },
          terminalSessions: {
            "sess-1": {
              localSessionId: "sess-1",
              backendSessionId: null,
              worktreePath: "/repo/main",
              cwd: "/repo/main",
              createdAt: Date.now(),
            },
          },
        },
      },
    };

    render(
      <StrictMode>
        <App />
      </StrictMode>,
    );

    // In StrictMode, mount 1 starts async loadSession, cleanup cancels mount 1, mount 2 starts.
    // When loadSession resolves, mount 2 must complete restore and invoke restoreWorkspace.
    resolveSession(savedSession);

    await waitFor(() => expect(workspace.restoreWorkspace).toHaveBeenCalled());
    expect(native.spawnTerminal).not.toHaveBeenCalled();
  });

  it("skips native disk session restore when store was hydrated from HMR handoff and no HMR state exists", async () => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "default", repoRoot: "/repo/main" }]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "default");
    native.registerProject.mockResolvedValue({ workspaceId: "default", repoRoot: "/repo/main" });
    native.loadSession.mockClear();
    workspace.restoreWorkspace.mockClear();

    const hydratedActivity = workspaceActivityDouble(() => workspace.storeState as never);
    storeSpy.mockImplementation((() => ({
      state: workspace.storeState,
      activity: hydratedActivity,
      recoveredFromHmr: true,
      agents: [],
      activateTab: workspace.activateTab,
      closeTab: workspace.closeTab,
      splitPane: workspace.splitPane,
      closePane: workspace.closePane,
      focusPane: workspace.focusPane,
      setPaneRatio: workspace.setPaneRatio,
      swapPanes: workspace.swapPanes,
      ensureTabForWorktree: workspace.ensureTabForWorktree,
      ensureTabForNewWorktree: workspace.ensureTabForNewWorktree,
      openTab: workspace.openTab,
      syncWorktrees: workspace.syncWorktrees,
      markWorktreeDeleted: workspace.markWorktreeDeleted,
      killSession: workspace.killSession,
      restoreWorkspace: workspace.restoreWorkspace,
      ensureSessionBackends: workspace.ensureSessionBackends,
      createBrowserTab: workspace.createBrowserTab,
      subscribeTerminalBell: () => () => undefined,
      subscribeActivityNotification: () => () => undefined,
    })) as any);

    render(<App />);

    await waitFor(() => expect(native.registerProject).toHaveBeenCalled());
    expect(native.loadSession).not.toHaveBeenCalled();
    expect(workspace.restoreWorkspace).not.toHaveBeenCalled();
  });

  it("reconciles missing HMR sessions without automatically spawning replacements", async () => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "default", repoRoot: "/repo/main" }]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "default");
    const { setHmrWorkspaceState, clearHmrWorkspaceState } = await import("./state/hmrWorkspaceState");
    const workspaceId = "default";
    const hmrState = {
      ...workspace.storeState,
      sessions: {
        "dead-sess-1": {
          id: "dead-sess-1",
          backendSessionId: "stale-backend-pty-888",
          worktreePath: "/repo/main",
          cwd: "/repo/main",
          lifecycle: "working" as const,
        },
      },
      layout: {
        ...workspace.storeState.layout,
        tabs: [{ id: "tab-1", sessionId: "dead-sess-1", label: "main" }],
        layoutsByTabId: {
          "tab-1": {
            root: { type: "leaf" as const, leafId: "leaf-1" },
            activeLeafId: "leaf-1",
            expandedLeafId: null,
            sessionIdsByLeafId: { "leaf-1": "dead-sess-1" },
            contentsByLeafId: {
              "leaf-1": { kind: "terminal" as const, sessionId: "dead-sess-1" },
            },
          },
        },
      },
    };

    setHmrWorkspaceState(workspaceId, hmrState as any);
    native.registerProject.mockResolvedValue({ workspaceId: "default", repoRoot: "/repo/main" });
    native.listTerminalSessions.mockResolvedValue([
      {
        sessionId: "stale-backend-pty-888",
        running: false,
        daemonEpoch: "epoch-old",
        incarnation: "pty-888",
        recoveryAuthority: {
          status: "affirmative_exit",
          daemonEpoch: "epoch-old",
          incarnation: "pty-888",
        },
      },
    ]);
    native.loadSession.mockClear();
    workspace.restoreWorkspace.mockClear();
    workspace.ensureSessionBackends.mockClear();

    const hmrActivity = workspaceActivityDouble(() => hmrState as never);
    storeSpy.mockImplementation((() => ({
      state: hmrState,
      activity: hmrActivity,
      recoveredFromHmr: true,
      agents: [],
      activateTab: workspace.activateTab,
      closeTab: workspace.closeTab,
      splitPane: workspace.splitPane,
      closePane: workspace.closePane,
      focusPane: workspace.focusPane,
      setPaneRatio: workspace.setPaneRatio,
      swapPanes: workspace.swapPanes,
      ensureTabForWorktree: workspace.ensureTabForWorktree,
      ensureTabForNewWorktree: workspace.ensureTabForNewWorktree,
      openTab: workspace.openTab,
      syncWorktrees: workspace.syncWorktrees,
      markWorktreeDeleted: workspace.markWorktreeDeleted,
      killSession: workspace.killSession,
      restoreWorkspace: workspace.restoreWorkspace,
      ensureSessionBackends: workspace.ensureSessionBackends,
      createBrowserTab: workspace.createBrowserTab,
      subscribeTerminalBell: () => () => undefined,
      subscribeActivityNotification: () => () => undefined,
    })) as any);

    try {
      render(<App />);

      await waitFor(() => expect(workspace.restoreWorkspace).toHaveBeenCalled());
      expect(workspace.ensureSessionBackends).not.toHaveBeenCalled();
      expect(native.spawnTerminal).not.toHaveBeenCalled();
      expect(native.loadSession).not.toHaveBeenCalled();

      const restoredState = workspace.restoreWorkspace.mock.calls[0]?.[0];
      expect(restoredState).toBeDefined();
      expect(restoredState.sessions["dead-sess-1"]).toMatchObject({
        id: "dead-sess-1",
        backendSessionId: "stale-backend-pty-888",
        lifecycle: "working",
        remoteConnectionState: "reconnecting",
      });
    } finally {
      clearHmrWorkspaceState(workspaceId);
    }
  });

  describe("Ferryx desktop focused-terminal publisher and remote selection listener", () => {
    describe("continuity selection across a project switch", () => {
      const load = () => import("./lib/continuitySelection");
      const outgoingState = {
        workspaceId: "project-1",
        activeWorktreePath: "/repo/p1",
        layout: {
          activeTabId: "tab-old",
          tabs: [{ id: "tab-old", label: "old", sessionId: "sess-old" }],
          layoutsByTabId: {},
        },
        sessions: {
          "sess-old": { id: "sess-old", backendSessionId: "backend-old", cwd: "/repo/p1", worktreePath: "/repo/p1" },
        },
        worktrees: [{ path: "/repo/p1", branch: "refs/heads/main" }],
      } as any;
      const incomingState = {
        workspaceId: "project-2",
        activeWorktreePath: "/repo/p2",
        layout: {
          activeTabId: "tab-new",
          tabs: [{ id: "tab-new", label: "new", sessionId: "sess-new" }],
          layoutsByTabId: {},
        },
        sessions: {
          "sess-new": { id: "sess-new", backendSessionId: "backend-new", cwd: "/repo/p2", worktreePath: "/repo/p2" },
        },
        worktrees: [{ path: "/repo/p2", branch: "refs/heads/main" }],
      } as any;
      const project1 = { workspaceId: "project-1", repoRoot: "/repo/p1", gitRoot: "/repo/p1" } as any;
      const project2 = { workspaceId: "project-2", repoRoot: "/repo/p2", gitRoot: "/repo/p2" } as any;

      it("labels a mismatched store with the mounted workspace and reports nothing publishable", async () => {
        const { deriveContinuitySelection } = await load();
        const selection = deriveContinuitySelection(outgoingState, project2, null);
        expect(selection).toEqual({
          workspaceId: "project-1",
          tabId: null,
          leafId: null,
          worktreePath: null,
          worktreeSlug: null,
          sessionId: null,
          local: false,
        });
        expect(selection.sessionId).not.toBe("backend-old");
      });

      it("publishes the incoming workspace session once the swapped state carries a tab", async () => {
        const { deriveContinuitySelection } = await load();
        const selection = deriveContinuitySelection(incomingState, project2, null);
        expect(selection).toMatchObject({
          workspaceId: "project-2",
          tabId: "tab-new",
          sessionId: "backend-new",
          worktreePath: "/repo/p2",
          local: true,
        });
      });

      it("derives a normal selection for the active project's own state", async () => {
        const { deriveContinuitySelection } = await load();
        expect(deriveContinuitySelection(outgoingState, project1, null)).toMatchObject({
          workspaceId: "project-1",
          tabId: "tab-old",
          sessionId: "backend-old",
          local: true,
        });
      });
    });

    it("derives focused terminal payload through focused group -> active tab -> active leaf -> session -> backendSessionId", async () => {
      const { deriveFocusedTerminal } = await import("./App");
      const sampleState: any = {
        activeWorktreePath: "/repo/main",
        layout: {
          focusedGroupId: "group-2",
          tabGroups: {
            "group-1": { id: "group-1", tabIds: ["tab-1"], activeTabId: "tab-1" },
            "group-2": { id: "group-2", tabIds: ["tab-2", "tab-3"], activeTabId: "tab-3" },
          },
          activeTabId: "tab-1",
          tabs: [
            { id: "tab-1", label: "main", sessionId: "sess-1" },
            { id: "tab-2", label: "feature", sessionId: "sess-2" },
            { id: "tab-3", label: "split-term", sessionId: "sess-3" },
          ],
          layoutsByTabId: {
            "tab-3": {
              root: {
                type: "split",
                direction: "horizontal",
                first: { type: "leaf", leafId: "leaf-left" },
                second: { type: "leaf", leafId: "leaf-right" },
                ratio: 0.5,
              },
              activeLeafId: "leaf-right",
              expandedLeafId: null,
              sessionIdsByLeafId: {
                "leaf-left": "sess-3a",
                "leaf-right": "sess-3b",
              },
            },
          },
        },
        sessions: {
          "sess-1": { id: "sess-1", backendSessionId: "backend-pty-1", cwd: "/repo/main", worktreePath: "/repo/main" },
          "sess-2": { id: "sess-2", backendSessionId: "backend-pty-2", cwd: "/repo/feature", worktreePath: "/repo/feature" },
          "sess-3a": { id: "sess-3a", backendSessionId: "backend-pty-3a", cwd: "/repo/main", worktreePath: "/repo/main" },
          "sess-3b": { id: "sess-3b", backendSessionId: "backend-pty-3b", cwd: "/repo/feature", worktreePath: "/repo/feature" },
        },
        worktrees: [
          { path: "/repo/main", branch: "refs/heads/main" },
          { path: "/repo/feature", branch: "refs/heads/orca/orca-lite/feature-branch" },
        ],
      };

      const result = deriveFocusedTerminal("orca-lite", sampleState);
      expect(result).toEqual({
        workspaceId: "orca-lite",
        attentionInventory: [
          { workspaceId: "orca-lite", worktreeSlug: null, worktreeLabel: "main", state: null },
          { workspaceId: "orca-lite", worktreeSlug: "feature-branch", worktreeLabel: "orca/orca-lite/feature-branch", state: null },
        ],
        worktreeSlug: "feature-branch",
        worktreeLabel: "orca/orca-lite/feature-branch",
        backendSessionId: "backend-pty-3b",
        activeTabId: "tab-3::leaf-right",
        tabId: "tab-3::leaf-right",
        // Every terminal pane is listed, each carrying its own worktree, so the remote can
        // select across worktrees without the desktop having to focus them first.
        tabs: [
          { id: "tab-1", label: "main", worktreeLabel: "main", sessionId: "backend-pty-1" },
          { id: "tab-2", label: "feature", worktreeSlug: "feature-branch", worktreeLabel: "orca/orca-lite/feature-branch", sessionId: "backend-pty-2" },
          { id: "tab-3::leaf-left", label: "split-term (1)", worktreeLabel: "main", sessionId: "backend-pty-3a" },
          {
            id: "tab-3::leaf-right",
            label: "split-term (2)",
            worktreeSlug: "feature-branch",
            worktreeLabel: "orca/orca-lite/feature-branch",
            sessionId: "backend-pty-3b",
          },
        ],
        terminalTabs: [
          { id: "tab-1", label: "main", worktreeLabel: "main", sessionId: "backend-pty-1" },
          { id: "tab-2", label: "feature", worktreeSlug: "feature-branch", worktreeLabel: "orca/orca-lite/feature-branch", sessionId: "backend-pty-2" },
          { id: "tab-3::leaf-left", label: "split-term (1)", worktreeLabel: "main", sessionId: "backend-pty-3a" },
          {
            id: "tab-3::leaf-right",
            label: "split-term (2)",
            worktreeSlug: "feature-branch",
            worktreeLabel: "orca/orca-lite/feature-branch",
            sessionId: "backend-pty-3b",
          },
        ],
      });

      // Verify no absolute paths in derived result
      const serialized = JSON.stringify(result);
      expect(serialized).not.toContain("/repo/");
    });

    it("publishes terminal tabs from every worktree with safe labels", async () => {
      const { deriveFocusedTerminal } = await import("./App");
      const result = deriveFocusedTerminal("orca-lite", {
        activeWorktreePath: "/repo/main",
        layout: {
          activeTabId: "tab-active",
          tabs: [
            { id: "tab-active", label: "Editor", sessionId: "session-active" },
            { id: "tab-sibling", label: "/Users/alice/private", sessionId: "session-sibling" },
            { id: "tab-other-worktree", label: "Other worktree", sessionId: "session-other" },
            { id: "browser-tab", label: "Browser", kind: "browser" },
          ],
          layoutsByTabId: {},
        },
        sessions: {
          "session-active": { id: "session-active", backendSessionId: "pty-active", worktreePath: "/repo/main" },
          "session-sibling": { id: "session-sibling", backendSessionId: "pty-sibling", worktreePath: "/repo/main" },
          "session-other": { id: "session-other", backendSessionId: "pty-other", worktreePath: "/repo/feature" },
        },
        worktrees: [
          { path: "/repo/main", branch: "refs/heads/main" },
          { path: "/repo/feature", branch: "refs/heads/orca/orca-lite/feature" },
        ],
      } as any);

      expect(result?.terminalTabs).toEqual([
        { id: "tab-active", label: "Editor", worktreeLabel: "main", sessionId: "pty-active" },
        { id: "tab-sibling", label: "Terminal", worktreeLabel: "main", sessionId: "pty-sibling" },
        {
          id: "tab-other-worktree",
          label: "Other worktree",
          worktreeSlug: "feature",
          worktreeLabel: "orca/orca-lite/feature",
          sessionId: "pty-other",
        },
      ]);
      expect(JSON.stringify(result)).not.toContain("/Users/alice/private");
      expect(JSON.stringify(result)).not.toContain("/repo/");
      // Browser tabs stay private even though every terminal pane is listed.
      expect(JSON.stringify(result)).not.toContain("browser-tab");
    });

    it("publishes the primary worktree with no managed slug", async () => {
      const { deriveFocusedTerminal } = await import("./App");
      const result = deriveFocusedTerminal("orca-lite", {
        activeWorktreePath: "/repo/main",
        layout: {
          activeTabId: "tab-main",
          tabs: [{ id: "tab-main", label: "main", sessionId: "session-main" }],
          layoutsByTabId: {},
        },
        sessions: {
          "session-main": { id: "session-main", backendSessionId: "pty-main", worktreePath: "/repo/main" },
        },
        worktrees: [{ path: "/repo/main", branch: "refs/heads/main" }],
      } as any);

      expect(result?.worktreeSlug).toBeNull();
      expect(result?.worktreeLabel).toBe("main");
    });

    it("activates the exact pane when a remote selection names a leaf-addressed entry", async () => {
      localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite" }]));
      localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "orca-lite");
      native.registerProject.mockResolvedValue({ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite" });

      render(<App />);
      await waitFor(() => expect(native.onRemoteSelectionRequested).toHaveBeenCalled());
      expect(native.remoteSelectionHandler).toBeTypeOf("function");

      workspace.activateTab.mockClear();
      workspace.focusPane.mockClear();

      // Give tab-1 a second pane in the active worktree so it has a leaf-addressed entry.
      const previousTabLayout = workspace.storeState.layout.layoutsByTabId["tab-1"];
      workspace.storeState.layout.layoutsByTabId["tab-1"] = {
        root: {
          type: "split" as const,
          direction: "horizontal" as const,
          first: { type: "leaf" as const, leafId: "leaf-1" },
          second: { type: "leaf" as const, leafId: "leaf-1b" },
          ratio: 0.5,
        },
        activeLeafId: "leaf-1",
        expandedLeafId: null,
        sessionIdsByLeafId: { "leaf-1": "sess-1", "leaf-1b": "sess-1b" },
      } as any;
      const mutableSessions = workspace.storeState.sessions as Record<string, unknown>;
      mutableSessions["sess-1b"] = { id: "sess-1b", cwd: "/repo/main" };

      try {
        act(() => {
          native.remoteSelectionHandler!({
            workspaceId: "orca-lite",
            worktreeSlug: "main",
            tabId: "tab-1::leaf-1b",
          });
        });

        // The pane the remote named must be focused, not just its owning tab.
        await waitFor(() => expect(workspace.focusPane).toHaveBeenCalledWith("tab-1", "leaf-1b"));
        expect(workspace.activateTab).toHaveBeenCalledWith("tab-1");
      } finally {
        workspace.storeState.layout.layoutsByTabId["tab-1"] = previousTabLayout;
        delete mutableSessions["sess-1b"];
      }
    });

    it("exposes every split pane of a tab as its own remote entry addressed by leaf", async () => {
      const { deriveFocusedTerminal } = await import("./App");
      const splitState: any = {
        activeWorktreePath: "/repo/main",
        layout: {
          activeTabId: "tab-1",
          tabs: [{ id: "tab-1", kind: "terminal", label: "main", sessionId: "sess-a" }],
          layoutsByTabId: {
            "tab-1": {
              root: {
                type: "split",
                direction: "horizontal",
                first: { type: "leaf", leafId: "leaf-a" },
                second: { type: "leaf", leafId: "leaf-b" },
                ratio: 0.5,
              },
              activeLeafId: "leaf-b",
              expandedLeafId: null,
              sessionIdsByLeafId: { "leaf-a": "sess-a", "leaf-b": "sess-b" },
            },
          },
        },
        sessions: {
          "sess-a": { id: "sess-a", backendSessionId: "pty-a", cwd: "/repo/main" },
          "sess-b": { id: "sess-b", backendSessionId: "pty-b", cwd: "/repo/main" },
        },
        worktrees: [{ path: "/repo/main", branch: "refs/heads/main" }],
        activityBySessionId: {
          "sess-a": { state: "working", title: "Antigravity", isAgent: true, agentType: "antigravity" },
          "sess-b": { state: "waiting", title: "Claude", isAgent: true, agentType: "claude" },
        },
      };

      const result = deriveFocusedTerminal("orca-lite", splitState);

      // Both panes of the single tab must be individually selectable from remote.
      expect(result?.terminalTabs).toHaveLength(2);
      expect(result?.terminalTabs?.[0]).toEqual({
        id: "tab-1::leaf-a",
        label: "main (1)",
        activityState: "working",
        agentType: "antigravity",
        worktreeLabel: "main",
        sessionId: "pty-a",
      });
      expect(result?.terminalTabs?.[1]).toEqual({
        id: "tab-1::leaf-b",
        label: "main (2)",
        activityState: "waiting",
        agentType: "claude",
        worktreeLabel: "main",
        sessionId: "pty-b",
      });
      // The focused entry is the active leaf, and the published session is that leaf's PTY.
      expect(result?.tabId).toBe("tab-1::leaf-b");
      expect(result?.activeTabId).toBe("tab-1::leaf-b");
      expect(result?.backendSessionId).toBe("pty-b");
    });

    it("keeps a single-pane tab addressed by its plain tab id", async () => {
      const { deriveFocusedTerminal } = await import("./App");
      const singleState: any = {
        activeWorktreePath: "/repo/main",
        layout: {
          activeTabId: "tab-1",
          tabs: [{ id: "tab-1", kind: "terminal", label: "main", sessionId: "sess-a" }],
          layoutsByTabId: {
            "tab-1": {
              root: { type: "leaf", leafId: "leaf-a" },
              activeLeafId: "leaf-a",
              expandedLeafId: null,
              sessionIdsByLeafId: { "leaf-a": "sess-a" },
            },
          },
        },
        sessions: { "sess-a": { id: "sess-a", backendSessionId: "pty-a", cwd: "/repo/main" } },
        worktrees: [{ path: "/repo/main", branch: "refs/heads/main" }],
        activityBySessionId: {},
      };

      const result = deriveFocusedTerminal("orca-lite", singleState);
      expect(result?.terminalTabs).toEqual([{ id: "tab-1", label: "main", worktreeLabel: "main", sessionId: "pty-a" }]);
      expect(result?.tabId).toBe("tab-1");
    });

    it("derives per-tab activityState and agentType when present in activityBySessionId", async () => {
      const { deriveFocusedTerminal } = await import("./App");
      const sampleState: any = {
        activeWorktreePath: "/repo/main",
        layout: {
          activeTabId: "tab-1",
          tabs: [
            { id: "tab-1", label: "main", sessionId: "sess-1" },
            { id: "tab-2", label: "feature", sessionId: "sess-2" },
            { id: "tab-3", label: "plain", sessionId: "sess-3" },
          ],
          layoutsByTabId: {},
        },
        sessions: {
          "sess-1": { id: "sess-1", backendSessionId: "pty-1", cwd: "/repo/main" },
          "sess-2": { id: "sess-2", backendSessionId: "pty-2", cwd: "/repo/main" },
          "sess-3": { id: "sess-3", backendSessionId: "pty-3", cwd: "/repo/main" },
        },
        worktrees: [{ path: "/repo/main", branch: "refs/heads/main" }],
        activityBySessionId: {
          "sess-1": {
            state: "waiting",
            title: "Claude Waiting",
            isAgent: true,
            agentType: "claude",
          },
          "sess-2": {
            state: "working",
            title: "Codex Working",
            isAgent: true,
            agentType: "codex",
          },
        },
      };

      const result = deriveFocusedTerminal("orca-lite", sampleState);
      expect(result?.terminalTabs).toEqual([
        { id: "tab-1", label: "main", activityState: "waiting", agentType: "claude", worktreeLabel: "main", sessionId: "pty-1" },
        { id: "tab-2", label: "feature", activityState: "working", agentType: "codex", worktreeLabel: "main", sessionId: "pty-2" },
        { id: "tab-3", label: "plain", worktreeLabel: "main", sessionId: "pty-3" },
      ]);
      expect(result?.tabs).toEqual(result?.terminalTabs);
      expect(result?.terminalTabs?.[2]?.activityState).toBeUndefined();
      expect(result?.terminalTabs?.[2]?.agentType).toBeUndefined();
      expect(result?.terminalTabs?.[2] ? "activityState" in result.terminalTabs[2] : true).toBe(false);
      expect(result?.terminalTabs?.[2] ? "agentType" in result.terminalTabs[2] : true).toBe(false);
    });

    it("publishes running false and the provider session for an exited agent pane", async () => {
      const { deriveFocusedTerminal } = await import("./App");
      const { fillExitedAgentTab } = await import("../../scripts/qa/fixtures/exited-agent-tab.mjs");
      const { workspaceReducer } = await import("./state/workspaceStore");
      const running: any = {
        activeWorktreePath: "/repo/main",
        layout: {
          activeTabId: "tab-1",
          tabs: [
            { id: "tab-1", label: "claude", sessionId: "sess-exited" },
            { id: "tab-2", label: "live", sessionId: "sess-live" },
          ],
          layoutsByTabId: {},
        },
        sessions: {
          "sess-exited": {
            id: "sess-exited",
            backendSessionId: "pty-real",
            cwd: "/repo/main",
            lifecycle: "running",
            incarnation: "inc-exited",
            daemonEpoch: "epoch-exited",
            agentType: "claude",
            providerSession: { key: "session_id", id: "prov-exited" },
          },
          "sess-live": {
            id: "sess-live",
            backendSessionId: "pty-live",
            cwd: "/repo/main",
            lifecycle: "running",
            agentType: "claude",
            providerSession: { key: "session_id", id: "prov-live" },
          },
        },
        worktrees: [{ path: "/repo/main", branch: "refs/heads/main" }],
      };
      const exited = workspaceReducer(running, {
        type: "SESSION_LIFECYCLE",
        backendSessionId: "pty-real",
        lifecycle: "exited",
        incarnation: "inc-exited",
        daemonEpoch: "epoch-exited",
      });
      expect(exited.sessions["sess-exited"].backendSessionId).toBeNull();
      expect(exited.sessions["sess-exited"].lastBackendSessionId).toBe("pty-real");
      const result = deriveFocusedTerminal("orca-lite", exited);
      expect(result?.backendSessionId).toBeNull();
      expect(result?.terminalTabs?.[0]).toEqual(fillExitedAgentTab({
        tabId: "tab-1",
        label: "claude",
        agentType: "claude",
        worktreeLabel: "main",
        sessionId: "pty-real",
        providerKey: "session_id",
        providerSessionId: "prov-exited",
      }));
      expect(result?.terminalTabs?.[1]).toEqual({
        id: "tab-2",
        label: "live",
        worktreeLabel: "main",
        sessionId: "pty-live",
      });
      expect(result?.terminalTabs?.[1] ? "running" in result.terminalTabs[1] : true).toBe(false);
      expect(result?.terminalTabs?.[1] ? "providerSession" in result.terminalTabs[1] : true).toBe(false);
      const standby: any = {
        ...running,
        layout: { ...running.layout, tabs: [{ id: "tab-standby", label: "claude", sessionId: "sess-standby" }], activeTabId: "tab-standby" },
        sessions: {
          "sess-standby": {
            id: "sess-standby",
            backendSessionId: "standby:sess-standby",
            lastBackendSessionId: "standby:sess-standby",
            cwd: "/repo/main",
            lifecycle: "exited",
            agentType: "claude",
            providerSession: { key: "session_id", id: "prov-standby" },
          },
        },
      };
      const standbyResult = deriveFocusedTerminal("orca-lite", standby);
      expect(standbyResult?.backendSessionId).toBeNull();
      expect(standbyResult?.terminalTabs?.[0]?.sessionId).toBeUndefined();
      expect(JSON.stringify(standbyResult?.terminalTabs?.[0])).not.toContain("standby:");
      const restored = deriveFocusedTerminal("orca-lite", {
        ...standby,
        sessions: {
          "sess-standby": {
            ...standby.sessions["sess-standby"],
            lastBackendSessionId: "pty-real",
          },
        },
      });
      expect(restored?.backendSessionId).toBeNull();
      expect(restored?.terminalTabs?.[0]?.sessionId).toBe("pty-real");
      expect(JSON.stringify(restored?.terminalTabs)).not.toContain("standby:");
    });

    it("keeps publishing the terminal inventory with an empty focus when a browser tab is active", async () => {
      const { deriveFocusedTerminal } = await import("./App");
      const sampleState: any = {
        activeWorktreePath: "/repo/main",
        layout: {
          activeTabId: "browser-tab-1",
          tabs: [
            { id: "tab-1", label: "main", sessionId: "sess-1" },
            { id: "browser-tab-1", label: "Web Preview", kind: "browser", browserId: "b-1", url: "http://localhost:3000" },
          ],
          layoutsByTabId: {},
        },
        sessions: {
          "sess-1": { id: "sess-1", backendSessionId: "backend-pty-1", cwd: "/repo/main" },
        },
        worktrees: [{ path: "/repo/main", branch: "refs/heads/main" }],
      };

      const result = deriveFocusedTerminal("orca-lite", sampleState);
      // The remote list must survive a browser tab being focused - only the mirrored terminal clears.
      expect(result?.terminalTabs).toEqual([{ id: "tab-1", label: "main", worktreeLabel: "main", sessionId: "backend-pty-1" }]);
      expect(result?.activeTabId).toBeNull();
      expect(result?.tabId).toBeNull();
      expect(result?.backendSessionId).toBeNull();
    });

    it("returns null only when the desktop has no terminal tab at all", async () => {
      const { deriveFocusedTerminal } = await import("./App");
      const result = deriveFocusedTerminal("orca-lite", {
        activeWorktreePath: "/repo/main",
        layout: {
          activeTabId: "browser-tab-1",
          tabs: [{ id: "browser-tab-1", label: "Web Preview", kind: "browser", browserId: "b-1" }],
          layoutsByTabId: {},
        },
        sessions: {},
        worktrees: [{ path: "/repo/main", branch: "refs/heads/main" }],
      } as any);

      expect(result).toBeNull();
    });

    it("does not republish unchanged terminal inventory on unrelated workspace renders", async () => {
      let view: ReturnType<typeof render> | undefined;
      await act(async () => { view = render(<App />); });
      const count = native.publishFocusedTerminal.mock.calls.length;
      expect(count).toBeGreaterThan(0);
      const previous = workspace.storeState;
      try {
        workspace.storeState = { ...previous, worktrees: [...previous.worktrees] };
        await act(async () => { view?.rerender(<App />); });
        expect(native.publishFocusedTerminal).toHaveBeenCalledTimes(count);
        workspace.storeState = { ...workspace.storeState, layout: { ...previous.layout, activeTabId: "tab-2" } };
        await act(async () => { view?.rerender(<App />); });
        expect(native.publishFocusedTerminal).toHaveBeenCalledTimes(count + 1);
      } finally {
        workspace.storeState = previous;
      }
    });

    it("publishes focused terminal to native IPC on mount and layout changes", async () => {
      localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite" }]));
      localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "orca-lite");
      native.registerProject.mockResolvedValue({ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite" });
      const storeWithSession = {
        ...workspace.storeState,
        sessions: {
          "sess-1": {
            id: "sess-1",
            backendSessionId: "pty-focused-live",
            cwd: "/repo/main",
            worktreePath: "/repo/main",
          },
        },
      };

      const sessionActivity = workspaceActivityDouble(() => storeWithSession as never);
      storeSpy.mockImplementation((() => ({
        state: storeWithSession,
        activity: sessionActivity,
        recoveredFromHmr: false,
        agents: [],
        activateTab: workspace.activateTab,
        closeTab: workspace.closeTab,
        splitPane: workspace.splitPane,
        closePane: workspace.closePane,
        focusPane: workspace.focusPane,
        setPaneRatio: workspace.setPaneRatio,
        swapPanes: workspace.swapPanes,
        ensureTabForWorktree: workspace.ensureTabForWorktree,
        ensureTabForNewWorktree: workspace.ensureTabForNewWorktree,
        openTab: workspace.openTab,
        syncWorktrees: workspace.syncWorktrees,
        markWorktreeDeleted: workspace.markWorktreeDeleted,
        killSession: workspace.killSession,
        restoreWorkspace: workspace.restoreWorkspace,
        createBrowserTab: workspace.createBrowserTab,
        subscribeTerminalBell: () => () => undefined,
        subscribeActivityNotification: () => () => undefined,
      })) as any);

      render(<App />);

      await waitFor(() => expect(native.publishFocusedTerminal).toHaveBeenCalled());
      const lastCall = native.publishFocusedTerminal.mock.calls.at(-1)?.[0];
      expect(lastCall).toEqual({
        workspaceId: "orca-lite",
        attentionInventory: [
          { workspaceId: "orca-lite", worktreeSlug: null, worktreeLabel: "main", state: null },
          { workspaceId: "orca-lite", worktreeSlug: null, worktreeLabel: "feature", state: null },
          { workspaceId: "orca-lite", worktreeSlug: null, worktreeLabel: "bugfix", state: null },
          { workspaceId: "orca-lite", worktreeSlug: null, worktreeLabel: "docs", state: null },
        ],
        worktreeSlug: null,
        worktreeLabel: "main",
        backendSessionId: "pty-focused-live",
        activeTabId: "tab-1",
        tabId: "tab-1",
        // Tabs without a resolvable session are still listed - the remote shows the whole desktop
        // inventory, not just the panes sharing the focused worktree.
        tabs: [
          { id: "tab-1", label: "main", worktreeLabel: "main", sessionId: "pty-focused-live" },
          { id: "tab-2", label: "feature" },
          { id: "tab-3", label: "bugfix" },
          { id: "tab-4", label: "docs" },
        ],
        terminalTabs: [
          { id: "tab-1", label: "main", worktreeLabel: "main", sessionId: "pty-focused-live" },
          { id: "tab-2", label: "feature" },
          { id: "tab-3", label: "bugfix" },
          { id: "tab-4", label: "docs" },
        ],
      });
      // Absolute path must not leak
      expect(JSON.stringify(lastCall)).not.toContain("/repo/");
    });

    it("publishes per-tab agent activity state and agent type to native IPC", async () => {
      localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite" }]));
      localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "orca-lite");
      native.registerProject.mockResolvedValue({ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite" });

      const storeWithActivity = {
        ...workspace.storeState,
        layout: {
          ...workspace.storeState.layout,
          tabs: [
            { id: "tab-1", label: "main", sessionId: "sess-1" },
            { id: "tab-2", label: "feature", sessionId: "sess-2" },
            { id: "tab-3", label: "docs", sessionId: "sess-3" },
          ],
        },
        sessions: {
          "sess-1": {
            id: "sess-1",
            backendSessionId: "pty-1",
            cwd: "/repo/main",
            worktreePath: "/repo/main",
          },
          "sess-2": {
            id: "sess-2",
            backendSessionId: "pty-2",
            cwd: "/repo/main",
            worktreePath: "/repo/main",
          },
          "sess-3": {
            id: "sess-3",
            backendSessionId: "pty-3",
            cwd: "/repo/main",
            worktreePath: "/repo/main",
          },
        },
        activityBySessionId: {
          "sess-1": {
            state: "waiting" as const,
            title: "Claude Waiting",
            isAgent: true,
            agentType: "claude",
          },
          "sess-2": {
            state: "working" as const,
            title: "Codex Working",
            isAgent: true,
            agentType: "codex",
          },
        },
      };

      const agentActivity = workspaceActivityDouble(() => storeWithActivity as never);
      storeSpy.mockImplementation(() => ({
        state: storeWithActivity,
        activity: agentActivity,
        recoveredFromHmr: false,
        agents: [],
        activateTab: workspace.activateTab,
        closeTab: workspace.closeTab,
        splitPane: workspace.splitPane,
        closePane: workspace.closePane,
        focusPane: workspace.focusPane,
        setPaneRatio: workspace.setPaneRatio,
        swapPanes: workspace.swapPanes,
        ensureTabForWorktree: workspace.ensureTabForWorktree,
        ensureTabForNewWorktree: workspace.ensureTabForNewWorktree,
        ensureSessionBackends: workspace.ensureSessionBackends,
        openTab: workspace.openTab,
        syncWorktrees: workspace.syncWorktrees,
        markWorktreeDeleted: workspace.markWorktreeDeleted,
        killSession: workspace.killSession,
        restoreWorkspace: workspace.restoreWorkspace,
        createBrowserTab: workspace.createBrowserTab,
        subscribeTerminalBell: () => () => undefined,
        subscribeActivityNotification: () => () => undefined,
      }));

      render(<App />);

      await waitFor(() => expect(native.publishFocusedTerminal).toHaveBeenCalled());
      const lastCall = native.publishFocusedTerminal.mock.calls.at(-1)?.[0];
      expect(lastCall).toEqual({
        workspaceId: "orca-lite",
        attentionInventory: [
          { workspaceId: "orca-lite", worktreeSlug: null, worktreeLabel: "main", state: "waiting" },
          { workspaceId: "orca-lite", worktreeSlug: null, worktreeLabel: "feature", state: null },
          { workspaceId: "orca-lite", worktreeSlug: null, worktreeLabel: "bugfix", state: null },
          { workspaceId: "orca-lite", worktreeSlug: null, worktreeLabel: "docs", state: null },
        ],
        sessionAttention: [
          { backendSessionId: "pty-1", workspaceId: "orca-lite", worktreeSlug: null, agentType: "claude", state: "waiting" },
        ],
        worktreeSlug: null,
        worktreeLabel: "main",
        backendSessionId: "pty-1",
        activeTabId: "tab-1",
        tabId: "tab-1",
        tabs: [
          { id: "tab-1", label: "main", activityState: "waiting", agentType: "claude", worktreeLabel: "main", sessionId: "pty-1" },
          { id: "tab-2", label: "feature", activityState: "working", agentType: "codex", worktreeLabel: "main", sessionId: "pty-2" },
          { id: "tab-3", label: "docs", worktreeLabel: "main", sessionId: "pty-3" },
        ],
        terminalTabs: [
          { id: "tab-1", label: "main", activityState: "waiting", agentType: "claude", worktreeLabel: "main", sessionId: "pty-1" },
          { id: "tab-2", label: "feature", activityState: "working", agentType: "codex", worktreeLabel: "main", sessionId: "pty-2" },
          { id: "tab-3", label: "docs", worktreeLabel: "main", sessionId: "pty-3" },
        ],
      });
      expect(lastCall?.terminalTabs?.[0]?.activityState).toBe("waiting");
      expect(lastCall?.terminalTabs?.[0]?.agentType).toBe("claude");
      expect(lastCall?.terminalTabs?.[1]?.activityState).toBe("working");
      expect(lastCall?.terminalTabs?.[1]?.agentType).toBe("codex");
      expect(lastCall?.terminalTabs?.[2]?.activityState).toBeUndefined();
      expect(lastCall?.terminalTabs?.[2]?.agentType).toBeUndefined();
      expect(lastCall?.terminalTabs?.[2] ? "activityState" in lastCall.terminalTabs[2] : true).toBe(false);
      expect(lastCall?.terminalTabs?.[2] ? "agentType" in lastCall.terminalTabs[2] : true).toBe(false);
    });

    it("publishes real backendSessionId after session backend is bound or rebound", async () => {
      localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite" }]));
      localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "orca-lite");
      native.registerProject.mockResolvedValue({ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite" });

      let currentStoreState = {
        ...workspace.storeState,
        sessions: {
          "sess-1": {
            id: "sess-1",
            backendSessionId: null as string | null,
            cwd: "/repo/main",
            worktreePath: "/repo/main",
          },
        },
      };

      const currentActivity = workspaceActivityDouble(() => currentStoreState as never);
      const mockStore = () => ({
        state: currentStoreState,
        activity: currentActivity,
        recoveredFromHmr: false,
        agents: [],
        activateTab: workspace.activateTab,
        closeTab: workspace.closeTab,
        splitPane: workspace.splitPane,
        closePane: workspace.closePane,
        focusPane: workspace.focusPane,
        setPaneRatio: workspace.setPaneRatio,
        swapPanes: workspace.swapPanes,
        ensureTabForWorktree: workspace.ensureTabForWorktree,
        ensureTabForNewWorktree: workspace.ensureTabForNewWorktree,
        ensureSessionBackends: workspace.ensureSessionBackends,
        openTab: workspace.openTab,
        syncWorktrees: workspace.syncWorktrees,
        markWorktreeDeleted: workspace.markWorktreeDeleted,
        killSession: workspace.killSession,
        restoreWorkspace: workspace.restoreWorkspace,
        createBrowserTab: workspace.createBrowserTab,
        subscribeTerminalBell: () => () => undefined,
        subscribeActivityNotification: () => () => undefined,
      });

      storeSpy.mockImplementation(mockStore);

      const { rerender } = render(<App />);

      await waitFor(() => expect(native.publishFocusedTerminal).toHaveBeenCalled());
      expect(native.publishFocusedTerminal.mock.calls.at(-1)?.[0]?.backendSessionId).toBeNull();

      // Simulate backend binding/rebinding (e.g. ensureSessionBackends or REBIND_SESSION_BACKEND)
      currentStoreState = {
        ...currentStoreState,
        sessions: {
          "sess-1": {
            id: "sess-1",
            backendSessionId: "pty-rebound-live-123",
            cwd: "/repo/main",
            worktreePath: "/repo/main",
          },
        },
      };

      rerender(<App />);

      await waitFor(() => {
        const lastCall = native.publishFocusedTerminal.mock.calls.at(-1)?.[0];
        expect(lastCall?.backendSessionId).toBe("pty-rebound-live-123");
      });
      expect(native.publishFocusedTerminal.mock.calls.at(-1)?.[0]?.backendSessionId).not.toBeNull();
    });

    it("routes publishFocusedTerminal rejection to reportRuntimeError", async () => {
      localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite" }]));
      localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "orca-lite");
      native.registerProject.mockResolvedValue({ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite" });
      const publishError = new Error("Gateway publish rejected");
      native.publishFocusedTerminal.mockRejectedValue(publishError);

      render(<App />);

      await waitFor(() => expect(workspace.reportRuntimeError).toHaveBeenCalledWith(publishError));
    });

    it("creates a new remote terminal through openTab instead of reusing an existing worktree tab", async () => {
      localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite" }]));
      localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "orca-lite");
      native.registerProject.mockResolvedValue({ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite" });
      await act(async () => { render(<App />); });
      workspace.openTab.mockClear();
      workspace.ensureTabForWorktree.mockClear();
      await act(async () => {
        native.remoteSelectionHandler?.({ workspaceId: "orca-lite", worktreeSlug: "feature", createTerminal: true });
      });
      expect(workspace.openTab).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ path: "/repo/feature" }));
      expect(workspace.ensureTabForWorktree).not.toHaveBeenCalled();
    });

    it("handles native remote_selection_requested and activates requested worktree context", async () => {
      localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite" }]));
      localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "orca-lite");
      native.registerProject.mockResolvedValue({ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite" });

      render(<App />);

      await waitFor(() => expect(native.onRemoteSelectionRequested).toHaveBeenCalled());
      expect(native.remoteSelectionHandler).toBeTypeOf("function");

      // Dispatch remote selection for worktree slug 'feature'
      act(() => {
        native.remoteSelectionHandler!({
          workspaceId: "orca-lite",
          worktreeSlug: "feature",
        });
      });

      await waitFor(() => {
        expect(workspace.ensureTabForWorktree).toHaveBeenCalledWith(
          expect.objectContaining({ path: "/repo/feature" }),
        );
      });
    });

    it("handles same-worktree tab selection request and activates exact tab", async () => {
      localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite" }]));
      localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "orca-lite");
      native.registerProject.mockResolvedValue({ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite" });

      render(<App />);

      await waitFor(() => expect(native.onRemoteSelectionRequested).toHaveBeenCalled());
      expect(native.remoteSelectionHandler).toBeTypeOf("function");

      workspace.activateTab.mockClear();
      const previousCwd = workspace.storeState.sessions["sess-2"].cwd;
      workspace.storeState.sessions["sess-2"].cwd = "/repo/main";

      // Dispatch remote selection for same active worktree with specific tabId
      act(() => {
        native.remoteSelectionHandler!({
          workspaceId: "orca-lite",
          worktreeSlug: "main",
          tabId: "tab-2",
        });
      });

      await waitFor(() => {
        expect(workspace.activateTab).toHaveBeenCalledWith("tab-2");
      });
      workspace.storeState.sessions["sess-2"].cwd = previousCwd;
    });

    it("handles primary worktree selection within current project when on secondary worktree", async () => {
      localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite" }]));
      localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "orca-lite");
      native.registerProject.mockResolvedValue({ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite" });

      // Simulate currently active on secondary worktree
      const prevActivePath = workspace.storeState.activeWorktreePath;
      workspace.storeState.activeWorktreePath = "/repo/feature";

      render(<App />);

      await waitFor(() => expect(native.onRemoteSelectionRequested).toHaveBeenCalled());
      workspace.ensureTabForWorktree.mockClear();
      workspace.activateTab.mockClear();

      // Dispatch remote selection for project without worktreeSlug (selecting primary worktree) and with tabId
      act(() => {
        native.remoteSelectionHandler!({
          workspaceId: "orca-lite",
          tabId: "tab-1",
        });
      });

      await waitFor(() => {
        expect(workspace.ensureTabForWorktree).toHaveBeenCalledWith(
          expect.objectContaining({ path: "/repo/main" }),
        );
      });

      workspace.storeState.activeWorktreePath = prevActivePath;
    });

    it("handles cross-worktree selection with tabId activating tab after worktree switch", async () => {
      localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite" }]));
      localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "orca-lite");
      native.registerProject.mockResolvedValue({ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite" });

      render(<App />);

      await waitFor(() => expect(native.onRemoteSelectionRequested).toHaveBeenCalled());
      workspace.ensureTabForWorktree.mockClear();
      workspace.activateTab.mockClear();

      act(() => {
        native.remoteSelectionHandler!({
          workspaceId: "orca-lite",
          worktreeSlug: "feature",
          tabId: "tab-2",
        });
      });

      await waitFor(() => {
        expect(workspace.ensureTabForWorktree).toHaveBeenCalledWith(
          expect.objectContaining({ path: "/repo/feature" }),
        );
        expect(workspace.activateTab).toHaveBeenCalledWith("tab-2");
      });
    });

    it("handles cross-project remote selection by switching project and then activating worktree", async () => {
      localStorage.setItem(
        PROJECTS_STORAGE_KEY,
        JSON.stringify([
          { workspaceId: "project-1", repoRoot: "/repo/p1" },
          { workspaceId: "project-2", repoRoot: "/repo/p2" },
        ]),
      );
      localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "project-1");

      render(<App />);

      await waitFor(() => expect(native.onRemoteSelectionRequested).toHaveBeenCalled());

      act(() => {
        native.remoteSelectionHandler!({
          workspaceId: "project-2",
        });
      });

      await waitFor(() => {
        expect(localStorage.getItem(ACTIVE_PROJECT_STORAGE_KEY)).toBe("project-2");
      });
    });

    it("drops a queued remote slug when the user switches to a third project first", async () => {
      localStorage.setItem(
        PROJECTS_STORAGE_KEY,
        JSON.stringify([
          { workspaceId: "project-1", repoRoot: "/repo/p1" },
          { workspaceId: "project-2", repoRoot: "/repo/p2" },
          { workspaceId: "project-3", repoRoot: "/repo/p3" },
        ]),
      );
      localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "project-1");

      render(<App />);
      await waitFor(() => expect(native.onRemoteSelectionRequested).toHaveBeenCalled());
      workspace.ensureTabForWorktree.mockClear();

      // Remote asks for project-2's "feature" worktree, so the slug is queued
      // while project-2 registers. Before that queue drains the user lands on
      // project-3, which happens to own a worktree with the same slug. Both
      // land in one batch, so the queued slug is already stale when the effect
      // that consumes it first runs.
      await act(async () => {
        native.remoteSelectionHandler!({ workspaceId: "project-2", worktreeSlug: "feature" });
        native.remoteSelectionHandler!({ workspaceId: "project-3" });
      });

      await waitFor(() => expect(localStorage.getItem(ACTIVE_PROJECT_STORAGE_KEY)).toBe("project-3"));

      expect(workspace.ensureTabForWorktree).not.toHaveBeenCalledWith(
        expect.objectContaining({ path: "/repo/feature" }),
      );
    });

    it("activates the exact pane after a queued cross-project selection names a leaf entry", async () => {
      localStorage.setItem(
        PROJECTS_STORAGE_KEY,
        JSON.stringify([
          { workspaceId: "project-1", repoRoot: "/repo/p1" },
          { workspaceId: "project-2", repoRoot: "/repo/p2" },
        ]),
      );
      localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "project-1");

      render(<App />);
      await waitFor(() => expect(native.onRemoteSelectionRequested).toHaveBeenCalled());

      workspace.activateTab.mockClear();
      workspace.focusPane.mockClear();

      const previousTabLayout = workspace.storeState.layout.layoutsByTabId["tab-1"];
      workspace.storeState.layout.layoutsByTabId["tab-1"] = {
        root: {
          type: "split" as const,
          direction: "horizontal" as const,
          first: { type: "leaf" as const, leafId: "leaf-1" },
          second: { type: "leaf" as const, leafId: "leaf-1b" },
          ratio: 0.5,
        },
        activeLeafId: "leaf-1",
        expandedLeafId: null,
        sessionIdsByLeafId: { "leaf-1": "sess-1", "leaf-1b": "sess-1b" },
      } as any;
      const mutableSessions = workspace.storeState.sessions as Record<string, unknown>;
      mutableSessions["sess-1b"] = { id: "sess-1b", cwd: "/repo/main" };

      try {
        // The selection targets another project, so it drains through the queued-slug
        // effect rather than the direct handler path.
        act(() => {
          native.remoteSelectionHandler!({
            workspaceId: "project-2",
            worktreeSlug: "main",
            tabId: "tab-1::leaf-1b",
          });
        });

        await waitFor(() => expect(workspace.focusPane).toHaveBeenCalledWith("tab-1", "leaf-1b"));
        expect(workspace.activateTab).toHaveBeenCalledWith("tab-1");
      } finally {
        workspace.storeState.layout.layoutsByTabId["tab-1"] = previousTabLayout;
        delete mutableSessions["sess-1b"];
      }
    });
  });

  describe("Automatic agent session resume on workspace restore", () => {
    it("auto-resumes exited agent sessions in staggered order, while plain shell sessions and unsupported agents are not auto-resumed", async () => {
      // Fake timers that still follow wall time, so waitFor keeps working while the stagger window
      // can be flushed deterministically at the end.
      vi.useFakeTimers({ shouldAdvanceTime: true });
      try {
      localStorage.setItem("ferryx.settings.general", JSON.stringify({ confirmCloseTab: false, sessionRestorePolicy: "eager" }));
      localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "default", repoRoot: "/repo/main" }]));
      localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "default");
      native.getInitialProject.mockResolvedValue({ workspaceId: "default", repoRoot: "/repo/main" });
      native.registerProject.mockResolvedValue({ workspaceId: "default", repoRoot: "/repo/main" });

      const savedSession = {
        version: 2,
        timestamp: Date.now(),
        activeWorkspaceId: "default",
        workspaces: {
          default: {
            workspaceId: "default",
            repoRoot: ".",
            worktrees: [{ path: "/repo/main", branch: "main", head: "abc", isMain: true, isLocked: false }],
            activeWorktreePath: "/repo/main",
            layout: {
              splitMode: "none" as const,
              primaryTabId: "tab-1",
              secondaryTabId: null,
              activeTabId: "tab-1",
              tabs: [
                { id: "tab-1", sessionId: "agent-sess-1", label: "Agent 1", worktreePath: "/repo/main" },
                { id: "tab-2", sessionId: "agent-sess-2", label: "Agent 2", worktreePath: "/repo/main" },
                { id: "tab-3", sessionId: "plain-shell-sess", label: "Shell", worktreePath: "/repo/main" },
                { id: "tab-4", sessionId: "unsupported-agent-sess", label: "Unsupported", worktreePath: "/repo/main" },
              ],
            },
            terminalSessions: {
              "agent-sess-1": {
                sessionId: "agent-sess-1",
                worktreePath: "/repo/main",
                cwd: "/repo/main",
                createdAt: Date.now(),
                agentType: "claude",
                providerSession: { key: "session_id", id: "uuid-claude-1" },
              },
              "agent-sess-2": {
                sessionId: "agent-sess-2",
                worktreePath: "/repo/main",
                cwd: "/repo/main",
                createdAt: Date.now(),
                agentType: "claude",
                providerSession: { key: "session_id", id: "uuid-claude-2" },
              },
              "plain-shell-sess": {
                sessionId: "plain-shell-sess",
                worktreePath: "/repo/main",
                cwd: "/repo/main",
                createdAt: Date.now(),
              },
              "unsupported-agent-sess": {
                sessionId: "unsupported-agent-sess",
                worktreePath: "/repo/main",
                cwd: "/repo/main",
                createdAt: Date.now(),
                agentType: "unsupported-agent-xyz",
                providerSession: { key: "session_id", id: "uuid-unsupported" },
              },
            },
          },
        },
      };

      native.loadSession.mockResolvedValue(savedSession as any);
      native.listTerminalSessions.mockResolvedValue([]);

      render(<App />);

      await waitFor(() => expect(workspace.restoreWorkspace).toHaveBeenCalled());

      // At t = 0: agent 1 should be initiated immediately
      await waitFor(() => expect(native.spawnTerminalDetailed).toHaveBeenCalledTimes(1));
      expect(native.spawnTerminalDetailed).toHaveBeenCalledWith(
        expect.objectContaining({
          clientRequestId: expect.any(String),
          startup: expect.objectContaining({
            kind: "agentResume",
            agentType: "claude",
            providerSession: expect.objectContaining({ id: "uuid-claude-1" }),
          }),
        }),
      );

      // At t = 400ms: agent 2 is initiated
      await waitFor(
        () => {
          expect(native.spawnTerminalDetailed).toHaveBeenCalledTimes(2);
        },
        { timeout: 1500 },
      );
      expect(native.spawnTerminalDetailed).toHaveBeenLastCalledWith(
        expect.objectContaining({
          startup: expect.objectContaining({
            kind: "agentResume",
            agentType: "claude",
            providerSession: expect.objectContaining({ id: "uuid-claude-2" }),
          }),
        }),
      );

      // Plain-shell and unsupported-agent are NOT auto-resumed. Every resume is scheduled up front at
      // index * stagger, so running the whole candidate window fires any third resume if one existed.
      await act(async () => {
        await vi.advanceTimersByTimeAsync(AUTO_RESUME_STAGGER_INTERVAL_MS * MAX_AUTO_RESUME_CANDIDATES);
      });
      expect(native.spawnTerminalDetailed).toHaveBeenCalledTimes(2);
      expect(
        native.spawnTerminalDetailed.mock.calls.map(([req]) => (req as { startup?: { providerSession?: { id?: string } } }).startup?.providerSession?.id),
      ).toEqual(["uuid-claude-1", "uuid-claude-2"]);
      } finally {
        vi.useRealTimers();
      }
    });

    it("does not crash and degrades silently when auto-resume spawn fails", async () => {
      localStorage.setItem("ferryx.settings.general", JSON.stringify({ confirmCloseTab: false, sessionRestorePolicy: "eager" }));
      localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "default", repoRoot: "/repo/main" }]));
      localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "default");
      native.getInitialProject.mockResolvedValue({ workspaceId: "default", repoRoot: "/repo/main" });
      native.registerProject.mockResolvedValue({ workspaceId: "default", repoRoot: "/repo/main" });

      const savedSession = {
        version: 2,
        timestamp: Date.now(),
        activeWorkspaceId: "default",
        workspaces: {
          default: {
            workspaceId: "default",
            repoRoot: ".",
            worktrees: [{ path: "/repo/main", branch: "main", head: "abc", isMain: true, isLocked: false }],
            activeWorktreePath: "/repo/main",
            layout: {
              splitMode: "none" as const,
              primaryTabId: "tab-1",
              secondaryTabId: null,
              activeTabId: "tab-1",
              tabs: [{ id: "tab-1", sessionId: "failing-agent-sess", label: "Agent", worktreePath: "/repo/main" }],
            },
            terminalSessions: {
              "failing-agent-sess": {
                sessionId: "failing-agent-sess",
                worktreePath: "/repo/main",
                cwd: "/repo/main",
                createdAt: Date.now(),
                agentType: "claude",
                providerSession: { key: "session_id", id: "uuid-fail" },
              },
            },
          },
        },
      };

      native.loadSession.mockResolvedValue(savedSession as any);
      native.listTerminalSessions.mockResolvedValue([]);
      native.spawnTerminalDetailed.mockRejectedValue(new Error("Daemon failed to spawn"));

      render(<App />);

      await waitFor(() => expect(workspace.restoreWorkspace).toHaveBeenCalled());
      await waitFor(() => expect(native.spawnTerminalDetailed).toHaveBeenCalledTimes(1));

      // Must degrade silently: no reportRuntimeError calls from auto-resume failure
      expect(workspace.reportRuntimeError).not.toHaveBeenCalled();
    });
  });

  describe("T2 onBrowserSessionCreated skipped adoption notifications", () => {
    const samplePayload = {
      browser: {
        browserId: "browser-session-1",
        webviewLabel: "browser-view-1",
        workspaceId: "orca-lite",
        worktreePath: "/repo/main",
        profileId: "default",
        generation: 1,
        url: "https://example.com",
        title: "Example",
        loading: false,
        canGoBack: false,
        canGoForward: false,
        zoomFactor: 1,
        loadError: null,
        visible: true,
      },
      workspaceId: "orca-lite",
    };

    function makeHost(overrides: Partial<import("./state/remoteHostStore").HostEndpoint> = {}): import("./state/remoteHostStore").HostEndpoint {
      return {
        hostId: "host-1",
        name: "Studio Mac",
        address: "100.64.0.12",
        transport: "tailscale",
        authStatus: "paired",
        online: true,
        ...overrides,
      };
    }

    it("(1) when a remote host is active, calls toast.warning exactly once and adoptBrowserSession zero times", async () => {
      const browser = await import("./lib/browserTauri");
      const { toast } = await import("./components/ui/sonner");
      const { remoteHostStore, selectActiveHost } = await import("./state/remoteHostStore");

      let sessionCreatedListener!: (payload: typeof samplePayload) => void;
      const onCreatedSpy = vi.spyOn(browser, "onBrowserSessionCreated").mockImplementation(async (listener) => {
        sessionCreatedListener = listener;
        return () => undefined;
      });
      const toastWarningSpy = vi.spyOn(toast, "warning").mockImplementation(() => "toast-id" as any);

      remoteHostStore.setHosts([makeHost({ hostId: "t2-remote-host-1", name: "Remote One" })]);
      remoteHostStore.setActiveHost("t2-remote-host-1");
      expect(selectActiveHost(remoteHostStore.getState())).not.toBeNull();

      try {
        render(<App />);
        await waitFor(() => expect(onCreatedSpy).toHaveBeenCalled());

        act(() => {
          sessionCreatedListener(samplePayload);
        });

        expect(toastWarningSpy).toHaveBeenCalledTimes(1);
        expect(toastWarningSpy).toHaveBeenCalledWith("Browser tab was not shown because a remote host is active.");
        expect(workspace.adoptBrowserSession).not.toHaveBeenCalled();
      } finally {
        remoteHostStore.reset();
        toastWarningSpy.mockRestore();
        onCreatedSpy.mockRestore();
      }
    });

    it("(2) when no remote host is active and adoptBrowserSession returns null, calls the second toast warning exactly once", async () => {
      const browser = await import("./lib/browserTauri");
      const { toast } = await import("./components/ui/sonner");
      const { remoteHostStore, selectActiveHost } = await import("./state/remoteHostStore");

      let sessionCreatedListener!: (payload: typeof samplePayload) => void;
      const onCreatedSpy = vi.spyOn(browser, "onBrowserSessionCreated").mockImplementation(async (listener) => {
        sessionCreatedListener = listener;
        return () => undefined;
      });
      const toastWarningSpy = vi.spyOn(toast, "warning").mockImplementation(() => "toast-id" as any);

      remoteHostStore.reset();
      expect(selectActiveHost(remoteHostStore.getState())).toBeNull();
      workspace.adoptBrowserSession.mockReturnValue(null);

      try {
        render(<App />);
        await waitFor(() => expect(onCreatedSpy).toHaveBeenCalled());

        act(() => {
          sessionCreatedListener(samplePayload);
        });

        expect(workspace.adoptBrowserSession).toHaveBeenCalledTimes(1);
        expect(workspace.adoptBrowserSession).toHaveBeenCalledWith(samplePayload.browser, "orca-lite");
        expect(toastWarningSpy).toHaveBeenCalledTimes(1);
        expect(toastWarningSpy).toHaveBeenCalledWith("Browser tab was not shown: session could not be adopted.");
      } finally {
        remoteHostStore.reset();
        toastWarningSpy.mockRestore();
        onCreatedSpy.mockRestore();
      }
    });

    it("(3) when no remote host is active and adoptBrowserSession returns a tab id, no toast warning fires", async () => {
      const browser = await import("./lib/browserTauri");
      const { toast } = await import("./components/ui/sonner");
      const { remoteHostStore, selectActiveHost } = await import("./state/remoteHostStore");

      let sessionCreatedListener!: (payload: typeof samplePayload) => void;
      const onCreatedSpy = vi.spyOn(browser, "onBrowserSessionCreated").mockImplementation(async (listener) => {
        sessionCreatedListener = listener;
        return () => undefined;
      });
      const toastWarningSpy = vi.spyOn(toast, "warning").mockImplementation(() => "toast-id" as any);

      remoteHostStore.reset();
      expect(selectActiveHost(remoteHostStore.getState())).toBeNull();
      workspace.adoptBrowserSession.mockReturnValue("tab-browser-adopted");

      try {
        render(<App />);
        await waitFor(() => expect(onCreatedSpy).toHaveBeenCalled());

        act(() => {
          sessionCreatedListener(samplePayload);
        });

        expect(workspace.adoptBrowserSession).toHaveBeenCalledTimes(1);
        expect(workspace.adoptBrowserSession).toHaveBeenCalledWith(samplePayload.browser, "orca-lite");
        expect(toastWarningSpy).not.toHaveBeenCalled();
      } finally {
        remoteHostStore.reset();
        toastWarningSpy.mockRestore();
        onCreatedSpy.mockRestore();
      }
    });

    it("(4) adopts a background popup without activating or focusing it", async () => {
      const browser = await import("./lib/browserTauri");
      const { remoteHostStore } = await import("./state/remoteHostStore");
      const { browserStore } = await import("./state/browserStore");

      let sessionCreatedListener!: (payload: typeof samplePayload & { background?: boolean }) => void;
      const onCreatedSpy = vi.spyOn(browser, "onBrowserSessionCreated").mockImplementation(async (listener) => {
        sessionCreatedListener = listener;
        return () => undefined;
      });
      const touchSpy = vi.spyOn(browserStore, "touch");
      remoteHostStore.reset();
      workspace.adoptBrowserSession.mockReturnValue("tab-browser-adopted");

      try {
        render(<App />);
        await waitFor(() => expect(onCreatedSpy).toHaveBeenCalled());

        act(() => {
          sessionCreatedListener({ ...samplePayload, background: true });
        });
        expect(workspace.adoptBrowserSession).toHaveBeenCalledWith(samplePayload.browser, "orca-lite", { activate: false });
        expect(touchSpy).not.toHaveBeenCalledWith(samplePayload.browser.browserId);

        act(() => {
          sessionCreatedListener({ ...samplePayload, browser: { ...samplePayload.browser, browserId: "browser-session-2" } });
        });
        expect(touchSpy).toHaveBeenCalledWith("browser-session-2");
      } finally {
        remoteHostStore.reset();
        touchSpy.mockRestore();
        onCreatedSpy.mockRestore();
      }
    });
  });

  describe("T2 clause (a) adoption reporting reaches the CLI", () => {
    const samplePayload = {
      browser: {
        browserId: "browser-session-1",
        webviewLabel: "browser-view-1",
        workspaceId: "orca-lite",
        worktreePath: "/repo/main",
        profileId: "default",
        generation: 1,
        url: "https://example.com",
        title: "Example",
        loading: false,
        canGoBack: false,
        canGoForward: false,
        zoomFactor: 1,
        loadError: null,
        visible: true,
      },
      workspaceId: "orca-lite",
    };

    function makeHost(): import("./state/remoteHostStore").HostEndpoint {
      return {
        hostId: "t2-adoption-host",
        name: "Studio Mac",
        address: "100.64.0.12",
        transport: "tailscale",
        authStatus: "paired",
        online: true,
      };
    }

    async function mountAdoptionListener() {
      const browser = await import("./lib/browserTauri");
      let sessionCreatedListener!: (payload: typeof samplePayload) => void;
      const onCreatedSpy = vi.spyOn(browser, "onBrowserSessionCreated").mockImplementation(async (listener) => {
        sessionCreatedListener = listener as typeof sessionCreatedListener;
        return () => undefined;
      });
      const reportSpy = vi.spyOn(browser, "reportBrowserAdoption").mockResolvedValue(true);
      return { sessionCreatedListener: () => sessionCreatedListener, onCreatedSpy, reportSpy };
    }

    it("reports adopted=false with remote-host-active when a remote host owns the window", async () => {
      const { remoteHostStore } = await import("./state/remoteHostStore");
      const { sessionCreatedListener, onCreatedSpy, reportSpy } = await mountAdoptionListener();

      remoteHostStore.setHosts([makeHost()]);
      remoteHostStore.setActiveHost("t2-adoption-host");

      try {
        render(<App />);
        await waitFor(() => expect(onCreatedSpy).toHaveBeenCalled());

        act(() => {
          sessionCreatedListener()(samplePayload);
        });

        await waitFor(() =>
          expect(reportSpy).toHaveBeenCalledWith("browser-session-1", false, "remote-host-active"),
        );
        expect(workspace.adoptBrowserSession).not.toHaveBeenCalled();
      } finally {
        remoteHostStore.reset();
        reportSpy.mockRestore();
        onCreatedSpy.mockRestore();
      }
    });

    it("reports adopted=false with adopt-failed when the session could not be adopted", async () => {
      const { remoteHostStore } = await import("./state/remoteHostStore");
      const { sessionCreatedListener, onCreatedSpy, reportSpy } = await mountAdoptionListener();

      remoteHostStore.reset();
      workspace.adoptBrowserSession.mockReturnValue(null);

      try {
        render(<App />);
        await waitFor(() => expect(onCreatedSpy).toHaveBeenCalled());

        act(() => {
          sessionCreatedListener()(samplePayload);
        });

        await waitFor(() =>
          expect(reportSpy).toHaveBeenCalledWith("browser-session-1", false, "adopt-failed"),
        );
      } finally {
        remoteHostStore.reset();
        reportSpy.mockRestore();
        onCreatedSpy.mockRestore();
      }
    });

    it("reports adopted=true when the tab was shown", async () => {
      const { remoteHostStore } = await import("./state/remoteHostStore");
      const { sessionCreatedListener, onCreatedSpy, reportSpy } = await mountAdoptionListener();

      remoteHostStore.reset();
      workspace.adoptBrowserSession.mockReturnValue("tab-browser-adopted");

      try {
        render(<App />);
        await waitFor(() => expect(onCreatedSpy).toHaveBeenCalled());

        act(() => {
          sessionCreatedListener()(samplePayload);
        });

        await waitFor(() => expect(reportSpy).toHaveBeenCalledWith("browser-session-1", true));
      } finally {
        remoteHostStore.reset();
        reportSpy.mockRestore();
        onCreatedSpy.mockRestore();
      }
    });

    it("drops a CLI-closed tab from Browser mode so selection falls back to the surviving tab", async () => {
      const browser = await import("./lib/browserTauri");
      const { remoteHostStore } = await import("./state/remoteHostStore");
      const { browserStore, selectActiveBrowserId, selectMruTabs } = await import("./state/browserStore");
      const { sessionCreatedListener, onCreatedSpy, reportSpy } = await mountAdoptionListener();
      let closeRequested!: (payload: { browserId: string }) => void;
      const onCloseSpy = vi.spyOn(browser, "onBrowserPopupCloseRequested").mockImplementation(async (listener) => {
        closeRequested = listener;
        return () => undefined;
      });
      const closeBrowserSpy = vi.spyOn(browser, "closeBrowser").mockResolvedValue();

      remoteHostStore.reset();
      browserStore.reset();
      workspace.adoptBrowserSession.mockReturnValue("tab-browser-adopted");

      try {
        render(<App />);
        await waitFor(() => expect(onCreatedSpy).toHaveBeenCalled());
        await waitFor(() => expect(onCloseSpy).toHaveBeenCalled());

        act(() => {
          sessionCreatedListener()(samplePayload);
          sessionCreatedListener()({ ...samplePayload, browser: { ...samplePayload.browser, browserId: "cli-tab-b" } });
        });
        expect(selectActiveBrowserId(browserStore.getState())).toBe("cli-tab-b");

        // `ferryx browser close --browser-id cli-tab-b`: the host already ended the session.
        act(() => closeRequested({ browserId: "cli-tab-b" }));

        const state = browserStore.getState();
        expect(state.tabs["cli-tab-b"]).toBeUndefined();
        expect(selectActiveBrowserId(state)).toBeNull();
        expect(selectMruTabs(state).map((tab) => tab.browserId)).toEqual(["browser-session-1"]);
        expect(closeBrowserSpy).toHaveBeenCalledWith("cli-tab-b", undefined);
        expect(workspace.closeTab).not.toHaveBeenCalled();
      } finally {
        browserStore.reset();
        remoteHostStore.reset();
        closeBrowserSpy.mockRestore();
        onCloseSpy.mockRestore();
        reportSpy.mockRestore();
        onCreatedSpy.mockRestore();
      }
    });

    async function mountCloseRequestListener() {
      const browser = await import("./lib/browserTauri");
      let closeRequested!: (payload: import("./lib/browserTauri").BrowserCloseRequestedPayload) => void;
      const onCloseSpy = vi.spyOn(browser, "onBrowserPopupCloseRequested").mockImplementation(async (listener) => {
        closeRequested = listener;
        return () => undefined;
      });
      const closeBrowserSpy = vi.spyOn(browser, "closeBrowser").mockResolvedValue();
      render(<App />);
      await waitFor(() => expect(onCloseSpy).toHaveBeenCalled());
      return { closeRequested: () => closeRequested, onCloseSpy, closeBrowserSpy };
    }

    it("ends the session and drops it from every layout even when a layout tab owns it", async () => {
      const { browserStore } = await import("./state/browserStore");
      browserStore.reset();
      workspace.dispatchWorkspaceAction.mockClear();
      // A browser tab parked in another worktree: a WebKit popup there called window.close().
      workspace.storeState.worktreeLayouts = {
        "/repo/feature": {
          tabs: [{ id: "tab-parked", kind: "browser", label: "Popup", url: "https://example.com", browserId: "popup-1" }],
          activeTabId: "tab-parked",
          layoutsByTabId: {},
        } as any,
      };
      const { closeRequested, onCloseSpy, closeBrowserSpy } = await mountCloseRequestListener();
      try {
        act(() => closeRequested()({ browserId: "popup-1" }));

        expect(closeBrowserSpy).toHaveBeenCalledWith("popup-1", undefined);
        expect(workspace.dispatchWorkspaceAction).toHaveBeenCalledWith({ type: "BROWSER_SESSION_GONE", browserId: "popup-1" });
      } finally {
        browserStore.reset();
        closeBrowserSpy.mockRestore();
        onCloseSpy.mockRestore();
      }
    });

    it("still releases the local Browser mode row while a paired host is on screen", async () => {
      const { remoteHostStore } = await import("./state/remoteHostStore");
      const { browserStore } = await import("./state/browserStore");
      browserStore.reset();
      browserStore.upsertTab({ browserId: "cli-local", url: "https://example.com/local" });
      remoteHostStore.setHosts([makeHost()]);
      remoteHostStore.setActiveHost("t2-adoption-host");
      workspace.dispatchWorkspaceAction.mockClear();
      const { closeRequested, onCloseSpy, closeBrowserSpy } = await mountCloseRequestListener();
      try {
        act(() => closeRequested()({ browserId: "cli-local" }));

        expect(browserStore.getState().tabs["cli-local"]).toBeUndefined();
        expect(closeBrowserSpy).toHaveBeenCalledWith("cli-local", undefined);
        // The paired host's layout lives in RemoteHostConnection; the workspace store is still this
        // machine's, so its layout drops the session too instead of keeping a dead tab.
        expect(workspace.dispatchWorkspaceAction).toHaveBeenCalledWith({ type: "BROWSER_SESSION_GONE", browserId: "cli-local" });
      } finally {
        browserStore.reset();
        remoteHostStore.reset();
        closeBrowserSpy.mockRestore();
        onCloseSpy.mockRestore();
      }
    });

    it.each([
      ["createFailed", "BROWSER_CREATE_FAILED"],
      ["engineExited", "BROWSER_HOST_UNAVAILABLE"],
    ] as const)("keeps the row and the panes of a tab whose session %s, with its error", async (reason, code) => {
      const { browserStore } = await import("./state/browserStore");
      browserStore.reset();
      browserStore.upsertTab({ browserId: "today-1", url: "https://example.com/today" });
      workspace.dispatchWorkspaceAction.mockClear();
      const { closeRequested, onCloseSpy, closeBrowserSpy } = await mountCloseRequestListener();
      try {
        act(() => closeRequested()({ browserId: "today-1", reason }));

        const tab = browserStore.getState().tabs["today-1"];
        expect(tab).toBeDefined();
        expect(tab?.hydrationError).toBe(code);
        expect(browserStore.getState().archive).toHaveLength(0);
        expect(workspace.dispatchWorkspaceAction).not.toHaveBeenCalledWith(
          expect.objectContaining({ type: "BROWSER_SESSION_GONE" }),
        );
        // The dead host session still ends, so the next open creates it again.
        expect(closeBrowserSpy).toHaveBeenCalledWith("today-1", undefined);
      } finally {
        browserStore.reset();
        closeBrowserSpy.mockRestore();
        onCloseSpy.mockRestore();
      }
    });

    it("keeps a workspace pane with no Browser-mode row in place with the failure when its session never came up", async () => {
      const { browserStore } = await import("./state/browserStore");
      const { useBrowserSessionFailure } = await import("./state/browserSessionFailures");
      browserStore.reset();
      workspace.dispatchWorkspaceAction.mockClear();
      const { closeRequested, onCloseSpy, closeBrowserSpy } = await mountCloseRequestListener();
      const failure = { current: null as string | null };
      function Probe() {
        failure.current = useBrowserSessionFailure("split-only");
        return null;
      }
      render(<Probe />);
      try {
        act(() => closeRequested()({ browserId: "split-only", reason: "createFailed" }));

        expect(failure.current).toBe("BROWSER_CREATE_FAILED");
        expect(workspace.dispatchWorkspaceAction).not.toHaveBeenCalledWith(
          expect.objectContaining({ type: "BROWSER_SESSION_GONE" }),
        );
        expect(closeBrowserSpy).toHaveBeenCalledWith("split-only", undefined);
      } finally {
        browserStore.reset();
        closeBrowserSpy.mockRestore();
        onCloseSpy.mockRestore();
      }
    });

    it("handles a close waiting on a create after the listener is gone, and stops waiting on a create that never answers", async () => {
      const browser = await import("./lib/browserTauri");
      const { browserStore } = await import("./state/browserStore");
      browserStore.reset();
      browserStore.upsertTab({ browserId: "racing", url: "https://example.com/racing" });
      browserStore.upsertTab({ browserId: "stuck", url: "https://example.com/stuck" });
      let answerCreate!: () => void;
      const pendingSpy = vi.spyOn(browser, "pendingBrowserCreate").mockImplementation((browserId) => (
        browserId === "racing" ? new Promise<void>((resolve) => { answerCreate = resolve; }) : new Promise<never>(() => undefined)
      ));
      const { closeRequested, onCloseSpy, closeBrowserSpy } = await mountCloseRequestListener();
      vi.useFakeTimers();
      try {
        act(() => {
          closeRequested()({ browserId: "racing", reason: "closed" });
          closeRequested()({ browserId: "stuck", reason: "closed" });
        });
        cleanup();
        await act(async () => { answerCreate(); });
        expect(browserStore.getState().tabs["racing"]).toBeUndefined();
        expect(closeBrowserSpy).toHaveBeenCalledWith("racing", undefined);

        expect(closeBrowserSpy).not.toHaveBeenCalledWith("stuck", undefined);
        await act(async () => { await vi.advanceTimersByTimeAsync(10_000); });
        expect(browserStore.getState().tabs["stuck"]).toBeUndefined();
        expect(closeBrowserSpy).toHaveBeenCalledWith("stuck", undefined);
      } finally {
        vi.useRealTimers();
        browserStore.reset();
        pendingSpy.mockRestore();
        closeBrowserSpy.mockRestore();
        onCloseSpy.mockRestore();
      }
    });

    it("names the event's session when a close times out waiting on a create, so the host keeps a newer one", async () => {
      const browser = await import("./lib/browserTauri");
      const { browserStore } = await import("./state/browserStore");
      browserStore.reset();
      browserStore.upsertTab({ browserId: "slow", url: "https://example.com/slow" });
      const pendingSpy = vi.spyOn(browser, "pendingBrowserCreate").mockImplementation(() => new Promise<never>(() => undefined));
      const { closeRequested, onCloseSpy, closeBrowserSpy } = await mountCloseRequestListener();
      vi.useFakeTimers();
      try {
        act(() => closeRequested()({ browserId: "slow", reason: "closed", sessionSequence: 3 }));
        await act(async () => { await vi.advanceTimersByTimeAsync(10_000); });
        // The create is still on its way, so the UI cannot tell whether it replaced session 3;
        // the host can, because the close names session 3.
        expect(closeBrowserSpy).toHaveBeenCalledWith("slow", 3);
      } finally {
        vi.useRealTimers();
        browserStore.reset();
        pendingSpy.mockRestore();
        closeBrowserSpy.mockRestore();
        onCloseSpy.mockRestore();
      }
    });

    it("ignores a close for a session that was re-created under the same id", async () => {
      const browser = await import("./lib/browserTauri");
      const { browserStore } = await import("./state/browserStore");
      browserStore.reset();
      browserStore.upsertTab({ browserId: "reborn", url: "https://example.com/reborn" });
      // The row was reactivated: the host registered a newer session for the same id.
      browser.noteBrowserSession({ browserId: "reborn", sessionSequence: 9 });
      workspace.dispatchWorkspaceAction.mockClear();
      const { closeRequested, onCloseSpy, closeBrowserSpy } = await mountCloseRequestListener();
      try {
        act(() => closeRequested()({ browserId: "reborn", reason: "closed", sessionSequence: 4 }));

        expect(browserStore.getState().tabs["reborn"]).toBeDefined();
        expect(closeBrowserSpy).not.toHaveBeenCalled();
        expect(workspace.dispatchWorkspaceAction).not.toHaveBeenCalledWith(
          expect.objectContaining({ type: "BROWSER_SESSION_GONE" }),
        );

        // The current session's own close still goes through.
        act(() => closeRequested()({ browserId: "reborn", reason: "closed", sessionSequence: 9 }));
        expect(browserStore.getState().tabs["reborn"]).toBeUndefined();
        expect(closeBrowserSpy).toHaveBeenCalledWith("reborn", 9);
      } finally {
        browserStore.reset();
        closeBrowserSpy.mockRestore();
        onCloseSpy.mockRestore();
      }
    });
  });

  describe("T9 browser_tab_switch activates the owning layout tab", () => {
    type TabSwitchPayload = { browserId: string };

    async function mountTabSwitchListener() {
      const browser = await import("./lib/browserTauri");
      let tabSwitchListener!: (payload: TabSwitchPayload) => void;
      const onTabSwitchSpy = vi.spyOn(browser, "onBrowserTabSwitch").mockImplementation(async (listener) => {
        tabSwitchListener = listener as typeof tabSwitchListener;
        return () => undefined;
      });
      return { listener: () => tabSwitchListener, onTabSwitchSpy };
    }

    it("activates the tab owning the browserId, not the tab at the CLI index", async () => {
      workspace.storeState.layout = {
        ...workspace.storeState.layout,
        activeTabId: "tab-1",
        tabs: [
          { id: "tab-1", label: "main", sessionId: "sess-1" },
          { id: "tab-browser-second", kind: "browser", label: "Second", browserId: "browser-second", url: "https://second.test" },
          { id: "tab-browser-third", kind: "browser", label: "Third", browserId: "browser-third", url: "https://third.test" },
        ],
      } as any;
      const { listener, onTabSwitchSpy } = await mountTabSwitchListener();

      try {
        render(<App />);
        await waitFor(() => expect(onTabSwitchSpy).toHaveBeenCalled());
        workspace.activateTab.mockClear();

        act(() => {
          listener()({ browserId: "browser-third" });
        });

        expect(workspace.activateTab).toHaveBeenCalledWith("tab-browser-third");
        expect(workspace.activateTab).not.toHaveBeenCalledWith("tab-1");
      } finally {
        onTabSwitchSpy.mockRestore();
      }
    });

    it("activates the terminal tab that hosts the browser in a pane", async () => {
      workspace.storeState.layout = {
        ...workspace.storeState.layout,
        activeTabId: "tab-2",
        tabs: [
          { id: "tab-1", label: "main", sessionId: "sess-1" },
          { id: "tab-2", kind: "browser", label: "Second", browserId: "browser-second", url: "https://second.test" },
        ],
        layoutsByTabId: {
          ...workspace.storeState.layout.layoutsByTabId,
          "tab-1": {
            root: { type: "leaf", leafId: "leaf-1" },
            activeLeafId: "leaf-1",
            expandedLeafId: null,
            sessionIdsByLeafId: { "leaf-1": "sess-1" },
            contentsByLeafId: {
              "leaf-1": { kind: "browser", browser: { browserId: "browser-in-pane", url: "https://pane.test" } },
            },
          },
        },
      } as any;
      const { listener, onTabSwitchSpy } = await mountTabSwitchListener();

      try {
        render(<App />);
        await waitFor(() => expect(onTabSwitchSpy).toHaveBeenCalled());
        workspace.activateTab.mockClear();

        act(() => {
          listener()({ browserId: "browser-in-pane" });
        });

        expect(workspace.activateTab).toHaveBeenCalledWith("tab-1");
        expect(workspace.activateTab).not.toHaveBeenCalledWith("tab-2");
      } finally {
        onTabSwitchSpy.mockRestore();
      }
    });

    it("leaves Browser mode for Worktrees when only a worktree layout shows the browser", async () => {
      const { browserStore } = await import("./state/browserStore");
      browserStore.reset();
      localStorage.setItem("ferryx.activity.mode", "browser");
      workspace.storeState.layout = {
        ...workspace.storeState.layout,
        activeTabId: "tab-1",
        tabs: [
          { id: "tab-1", label: "main", sessionId: "sess-1" },
          { id: "tab-browser-split", kind: "browser", label: "Split", browserId: "browser-split-only", url: "https://split.test" },
        ],
      } as any;
      const { listener, onTabSwitchSpy } = await mountTabSwitchListener();

      try {
        render(<App />);
        await waitFor(() => expect(onTabSwitchSpy).toHaveBeenCalled());
        workspace.activateTab.mockClear();

        act(() => {
          listener()({ browserId: "browser-split-only" });
        });

        expect(workspace.activateTab).toHaveBeenCalledWith("tab-browser-split");
        expect(localStorage.getItem("ferryx.activity.mode")).toBe("worktrees");
      } finally {
        onTabSwitchSpy.mockRestore();
      }
    });

    it("warns instead of staying silent when no tab owns the browserId", async () => {
      const { toast } = await import("./components/ui/sonner");
      workspace.storeState.layout = {
        ...workspace.storeState.layout,
        activeTabId: "tab-1",
        tabs: [{ id: "tab-1", label: "main", sessionId: "sess-1" }],
      } as any;
      const { listener, onTabSwitchSpy } = await mountTabSwitchListener();
      const toastWarningSpy = vi.spyOn(toast, "warning").mockImplementation(() => "toast-id" as any);

      try {
        render(<App />);
        await waitFor(() => expect(onTabSwitchSpy).toHaveBeenCalled());
        workspace.activateTab.mockClear();

        act(() => {
          listener()({ browserId: "browser-absent" });
        });

        expect(toastWarningSpy).toHaveBeenCalledWith(
          expect.stringContaining("browser-absent"),
        );
        expect(workspace.activateTab).not.toHaveBeenCalled();
      } finally {
        toastWarningSpy.mockRestore();
        onTabSwitchSpy.mockRestore();
      }
    });

    it("hides the page Browser mode was showing when it switches to a background tab", async () => {
      const browser = await import("./lib/browserTauri");
      const { browserStore } = await import("./state/browserStore");
      browserStore.reset();
      browserStore.upsertTab({ browserId: "browser-front", url: "https://front.test/" });
      browserStore.upsertTab({ browserId: "browser-back", url: "https://back.test/" });
      browserStore.touch("browser-front");
      localStorage.setItem("ferryx.activity.mode", "browser");
      const bounds = vi.spyOn(browser, "setBrowserBounds").mockResolvedValue();
      const visibility = vi.spyOn(browser, "setBrowserVisible").mockResolvedValue();
      const { listener, onTabSwitchSpy } = await mountTabSwitchListener();

      try {
        render(<App />);
        await waitFor(() => expect(onTabSwitchSpy).toHaveBeenCalled());
        await waitFor(() => expect(visibility).toHaveBeenLastCalledWith("browser-front", true));
        visibility.mockClear();

        act(() => {
          listener()({ browserId: "browser-back" });
        });

        await waitFor(() => expect(visibility).toHaveBeenCalledWith("browser-back", true));
        const frontCalls = visibility.mock.calls.filter(([browserId]) => browserId === "browser-front");
        expect(frontCalls.at(-1)).toEqual(["browser-front", false]);
      } finally {
        browserStore.reset();
        bounds.mockRestore();
        visibility.mockRestore();
        onTabSwitchSpy.mockRestore();
      }
    });

    it("brings an errored background tab back before showing it, as a click on its row does", async () => {
      const browser = await import("./lib/browserTauri");
      const { browserStore } = await import("./state/browserStore");
      const { markBrowserSessionFailure } = await import("./state/browserSessionFailures");
      browserStore.reset();
      browserStore.upsertTab({ browserId: "browser-front", url: "https://front.test/" });
      browserStore.upsertTab({ browserId: "browser-back", url: "https://back.test/" });
      browserStore.touch("browser-front");
      // The host still has the session (the CLI just found it), but its row reports a failure.
      markBrowserSessionFailure(browserStore, "browser-back", "WEBVIEW_NOT_FOUND");
      localStorage.setItem("ferryx.activity.mode", "browser");
      const bounds = vi.spyOn(browser, "setBrowserBounds").mockResolvedValue();
      const visibility = vi.spyOn(browser, "setBrowserVisible").mockResolvedValue();
      const ensure = vi.spyOn(browser, "ensureBrowser").mockResolvedValue({ browserId: "browser-back" } as any);
      const { listener, onTabSwitchSpy } = await mountTabSwitchListener();

      try {
        render(<App />);
        await waitFor(() => expect(onTabSwitchSpy).toHaveBeenCalled());
        await waitFor(() => expect(visibility).toHaveBeenLastCalledWith("browser-front", true));
        visibility.mockClear();

        act(() => {
          listener()({ browserId: "browser-back" });
        });

        await waitFor(() => expect(visibility).toHaveBeenCalledWith("browser-back", true));
        expect(ensure).toHaveBeenCalledWith(expect.objectContaining({ browserId: "browser-back", visible: false }));
        expect(browserStore.getState().tabs["browser-back"]?.hydrationError).toBeUndefined();
        const frontCalls = visibility.mock.calls.filter(([browserId]) => browserId === "browser-front");
        expect(frontCalls.at(-1)).toEqual(["browser-front", false]);
      } finally {
        browserStore.reset();
        bounds.mockRestore();
        visibility.mockRestore();
        ensure.mockRestore();
        onTabSwitchSpy.mockRestore();
      }
    });
  });

  describe("Wave 3a Onboarding and Welcome", () => {
    // 11.a: wizard auto-opens for a macOS status with missing permissions and zero projects
    it("auto-opens WelcomeWizard for a macOS status with missing permissions and zero projects", async () => {
      try {
        native.isTauriRuntime.mockReturnValue(true);
        native.getInitialProject.mockRejectedValue(new Error("no startup project"));
        localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([]));
        localStorage.removeItem("ferryx.onboarding.v1");
        localStorage.removeItem("ferryx.onboarding.permissionsDismissed");

        native.getSystemPermissionsStatus.mockImplementation(async () => ({
          platform: "macos",
          allGranted: false,
          fullDiskAccess: {
            status: "denied",
            granted: false,
            canRequest: false,
            canOpenSettings: true,
            description: "Full disk access needed",
          },
          accessibility: {
            status: "denied",
            granted: false,
            canRequest: true,
            canOpenSettings: false,
            description: "Accessibility needed",
          },
          notifications: {
            status: "not_determined",
            granted: false,
            canRequest: true,
            canOpenSettings: false,
            description: "Notifications needed",
          },
        }));

        native.getCliLauncherStatus.mockImplementation(async () => ({
          launcherPath: "~/.local/bin/ferryx",
          isInstalled: false,
          isSymlink: false,
          currentTarget: null,
          activeExecutable: null,
          isSupported: true,
        }));

        render(<App />);

        // Real timers: the auto-open check is scheduled 1200ms after mount and the
        // WelcomeWizard chunk is lazy-loaded, so wait for the dialog with a bounded timeout.
        expect(
          await screen.findByRole("dialog", { name: "Welcome to Ferryx" }, { timeout: 8000 })
        ).toBeInTheDocument();
      } finally {
        vi.useRealTimers();
      }
    }, 15000);

    it("does not auto-open WelcomeWizard for platform web", async () => {
      vi.useFakeTimers();
      try {
        native.isTauriRuntime.mockReturnValue(false);
        localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([]));
        native.getSystemPermissionsStatus.mockImplementation(async () => ({
          platform: "web",
          allGranted: false,
          fullDiskAccess: { status: "unsupported", granted: false, canRequest: false, canOpenSettings: false, description: "" },
          accessibility: { status: "unsupported", granted: false, canRequest: false, canOpenSettings: false, description: "" },
          notifications: { status: "unsupported", granted: false, canRequest: false, description: "" },
        }));

        render(<App />);

        await act(async () => {
          await vi.advanceTimersByTimeAsync(1300);
        });

        expect(screen.queryByRole("dialog", { name: "Welcome to Ferryx" })).toBeNull();
      } finally {
        vi.useRealTimers();
      }
    });

    it("renders GettingStartedChecklist with 'No projects' and 'Add Project' button when projects list is empty", async () => {
      localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([]));
      native.getInitialProject.mockRejectedValue(new Error("no startup project"));
      render(<App />);

      expect(await screen.findByTestId("no-projects-view")).toBeInTheDocument();
      expect(screen.getByText("No projects")).toBeInTheDocument();
      expect(screen.getByRole("button", { name: "Add Project" })).toBeInTheDocument();
    });

    it("renders DaemonConnectionBanner on local project registration failure with DAEMON_ACCESS_DENIED", async () => {
      localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "default", repoRoot: "/repo/main" }]));
      localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "default");
      native.getInitialProject.mockResolvedValue({ workspaceId: "default", repoRoot: "/repo/main" });
      native.registerProject.mockRejectedValue({
        code: "DAEMON_ACCESS_DENIED",
        message: "socket owned by another user",
      });

      render(<App />);

      expect(await screen.findByTestId("daemon-connection-banner")).toBeInTheDocument();
      expect(
        screen.getByText(
          "Ferryx doesn't have permission to use its background service—check that it belongs to your user account, then try again.",
        ),
      ).toBeInTheDocument();
      expect(screen.getByTestId("daemon-connection-retry")).toBeInTheDocument();
    });

    it("automatically retries local project registration on HOST_UNAVAILABLE until the background service answers", async () => {
      vi.useFakeTimers();
      try {
        localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "default", repoRoot: "/repo/main" }]));
        localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "default");
        native.getInitialProject.mockResolvedValue({ workspaceId: "default", repoRoot: "/repo/main" });
        native.registerProject
          .mockRejectedValueOnce({ code: "HOST_UNAVAILABLE", message: "background service is unreachable" })
          .mockResolvedValueOnce({ workspaceId: "default", repoRoot: "/repo/main" });

        render(<App />);

        // vi.waitFor steps the fake clock, which the toaster needs to put a notice on screen.
        const banner = await vi.waitFor(() => screen.getByTestId("daemon-connection-banner"));
        expect(banner).toBeInTheDocument();
        expect(banner).toHaveAttribute("role", "status");
        expect(banner).toHaveTextContent("Reconnecting…");
        expect(screen.queryByTestId("daemon-connection-retry")).not.toBeInTheDocument();
        expect(native.registerProject).toHaveBeenCalledTimes(1);

        await act(async () => { await vi.advanceTimersByTimeAsync(3_000); });
        expect(native.registerProject).toHaveBeenCalledTimes(2);
        await vi.waitFor(() => expect(screen.queryByTestId("daemon-connection-banner")).not.toBeInTheDocument());
      } finally {
        vi.useRealTimers();
      }
    });
  });

  describe("account sidebar document across two machines", () => {
    const ORIGIN = "https://account.test";
    const ACCOUNT_1 = { token: "token-1", accountId: "acct-1" };
    const ACCOUNT_2 = { token: "token-2", accountId: "acct-2" };
    const REMOTE = "git@github.com:acme/app.git";
    const alpha: RegisteredProject = { workspaceId: "alpha", repoRoot: "/repo/alpha", gitRoot: "/repo/alpha", gitRemote: REMOTE };
    const apex: RegisteredProject = { workspaceId: "apex", repoRoot: "/repo/apex", gitRoot: "/repo/apex" };
    const beta: RegisteredProject = { workspaceId: "beta", repoRoot: "/work/beta", gitRoot: "/work/beta" };
    // Same remote as alpha on the other machine, so the two form one sidebar group.
    const gamma: RegisteredProject = { workspaceId: "gamma", repoRoot: "/work/gamma", gitRoot: "/work/gamma", gitRemote: REMOTE };
    const PAIRED_HOST_ID = "https://relay.test/host/m-a";
    /** What this desktop's daemon names a paired project of machine m-a. */
    const pairedWorkspaceId = (remoteWorkspaceId: string) => `daemon:${(remoteWorkspaceId === "alpha" ? "a" : "e").repeat(64)}`;
    const PAIRED_ALPHA = pairedWorkspaceId("alpha");
    const pairedAlpha: RegisteredProject = {
      workspaceId: PAIRED_ALPHA, repoRoot: "/repo/alpha", gitRoot: "/repo/alpha",
      target: { kind: "pairedDaemon", hostId: PAIRED_HOST_ID }, remoteWorkspaceId: "alpha",
    };

    type SidebarDoc = import("./remote/accountSession").AccountSidebarDocument;
    type Machine = { id: string; projects: RegisteredProject[]; storage: Map<string, string> };

    function reply(status: number, body: unknown): Response {
      return { ok: status >= 200 && status < 300, status, json: async () => JSON.parse(JSON.stringify(body)) } as unknown as Response;
    }

    /** The account server's sidebar route, one document per session token, behind a mocked `fetch`. */
    function createAccountServer() {
      const accounts = new Map<string, { revision: number; document: SidebarDoc | null }>();
      const parked = new Set<() => void>();
      const server = {
        offline: false,
        failStatus: null as number | null,
        /** Refuses every PUT with this status (400 or 413) while GETs still answer. */
        putRefusal: null as 400 | 413 | null,
        requests: 0,
        puts: [] as unknown[],
        state(token: string) {
          let state = accounts.get(token);
          if (!state) {
            state = { revision: 0, document: null };
            accounts.set(token, state);
          }
          return state;
        },
        keys(token: string): string[] {
          return server.state(token).document?.projects.map((project) => project.key) ?? [];
        },
        /** A write from a machine that is not running here. */
        edit(token: string, change: (document: SidebarDoc) => SidebarDoc) {
          const state = server.state(token);
          state.revision += 1;
          state.document = change(state.document!);
          for (const wake of [...parked]) wake();
        },
      };
      vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = new URL(String(input));
        if (url.pathname !== "/api/account/v1/sidebar") return reply(404, { code: "NOT_FOUND", message: "not served here" });
        server.requests += 1;
        if (server.offline) throw new TypeError("Failed to fetch");
        if (server.failStatus !== null) return reply(server.failStatus, { code: "INTERNAL", message: "account server failed" });
        const token = String((init?.headers as Record<string, string>).Authorization).replace(/^Bearer /, "");
        const state = server.state(token);
        if (init?.method === "PUT") {
          const body = JSON.parse(String(init.body));
          server.puts.push(body);
          if (server.putRefusal !== null) {
            return reply(server.putRefusal, { code: server.putRefusal === 413 ? "SIDEBAR_TOO_LARGE" : "INVALID_SIDEBAR", message: "refused" });
          }
          if (body.expectedRevision !== state.revision) {
            return reply(409, { code: "SIDEBAR_CONFLICT", message: "newer document", details: { current: { revision: state.revision, document: state.document } } });
          }
          state.revision += 1;
          state.document = body.document;
          for (const wake of [...parked]) wake();
          return reply(200, { revision: state.revision, document: state.document });
        }
        const after = url.searchParams.get("afterRevision");
        if (after === null || Number(after) !== state.revision) return reply(200, { revision: state.revision, document: state.document });
        // A long-poll parks until a write or until the client aborts it.
        return new Promise<Response>((resolve, reject) => {
          const signal = init?.signal ?? null;
          const wake = () => {
            parked.delete(wake);
            signal?.removeEventListener("abort", abort);
            resolve(reply(200, { revision: state.revision, document: state.document }));
          };
          const abort = () => {
            parked.delete(wake);
            reject(new DOMException("The operation was aborted.", "AbortError"));
          };
          parked.add(wake);
          signal?.addEventListener("abort", abort, { once: true });
        });
      }));
      return server;
    }

    let server: ReturnType<typeof createAccountServer>;
    let selfMachine: string | null = null;
    let running: { machine: Machine; view: ReturnType<typeof render> } | null = null;
    const hostProjects = vi.fn(async () => [] as Awaited<ReturnType<typeof desktopAccountProjectIdentityDependencies.hostProjects>>);
    const catalogProjects = vi.fn(async () => [] as { workspaceId: string; repoRoot: string }[]);

    function machine(id: string, projects: RegisteredProject[]): Machine {
      return {
        id,
        projects,
        storage: new Map([
          [PROJECTS_STORAGE_KEY, JSON.stringify(projects)],
          [ACTIVE_PROJECT_STORAGE_KEY, projects[0].workspaceId],
          ["ferryx.account.origin", ORIGIN],
        ]),
      };
    }

    /** Starts `target` as the only desktop running: its own storage, machine id and daemon. */
    async function boot(target: Machine) {
      expect(running).toBeNull();
      localStorage.clear();
      for (const [key, value] of target.storage) localStorage.setItem(key, value);
      selfMachine = target.id;
      native.getInitialProject.mockResolvedValue(target.projects[0]);
      let view!: ReturnType<typeof render>;
      await act(async () => { view = render(<App />); });
      running = { machine: target, view };
    }

    function shutdown() {
      if (!running) return;
      running.view.unmount();
      const saved = new Map<string, string>();
      for (let index = 0; index < localStorage.length; index += 1) {
        const key = localStorage.key(index)!;
        saved.set(key, localStorage.getItem(key)!);
      }
      running.machine.storage = saved;
      running = null;
    }

    async function signIn(account: { token: string; accountId: string }) {
      await act(async () => { storeAccountSessionToken(account.token, ORIGIN, account.accountId); });
    }

    function shown(): string[] {
      return screen.queryAllByRole("button", { name: /^Project / }).map((button) => button.textContent!.replace(/^Project /, ""));
    }

    function pairedHostState(): import("./state/remoteHostStore").RemoteHostState {
      return {
        hosts: {
          [PAIRED_HOST_ID]: {
            hostId: PAIRED_HOST_ID, machineId: "m-a", name: "Studio", address: "https://relay.test", transport: "relay",
            authStatus: "paired", online: true, generation: "1", grantScope: "machine",
          },
        },
        activeHostId: null, discovering: false, nativeStatus: "ready", machineFeaturesEnabled: true,
      };
    }

    /** A's alpha and apex as A's daemon lists them to a paired desktop. */
    const HOST_A_PROJECTS = [
      { remoteWorkspaceId: "alpha", repoRoot: "/repo/alpha", gitRoot: "/repo/alpha", gitRemote: REMOTE, gitCommonDir: null, gitBranch: "main", gitHead: "abc" },
      { remoteWorkspaceId: "apex", repoRoot: "/repo/apex", gitRoot: "/repo/apex", gitRemote: null, gitCommonDir: null, gitBranch: "main", gitHead: "def" },
    ] as never;

    function storedProjectIds(target: Machine): string[] {
      return (JSON.parse(target.storage.get(PROJECTS_STORAGE_KEY) ?? "[]") as RegisteredProject[]).map((project) => project.workspaceId);
    }

    const settled = { timeout: 3_000 };

    /** A signs in first, then B: the document holds both machines' projects, A's first. */
    async function syncBothMachines() {
      const a = machine("m-a", [alpha, apex]);
      const b = machine("m-b", [beta, gamma]);
      await boot(a);
      await signIn(ACCOUNT_1);
      await waitFor(() => expect(server.keys(ACCOUNT_1.token)).toEqual(["m-a/alpha", "m-a/apex"]), settled);
      shutdown();
      await boot(b);
      await signIn(ACCOUNT_1);
      await waitFor(() => expect(server.keys(ACCOUNT_1.token)).toEqual(["m-a/alpha", "m-a/apex", "m-b/beta", "m-b/gamma"]), settled);
      shutdown();
      return { a, b };
    }

    let identitySpies: { mockRestore(): void }[] = [];
    const remoteSshProjects = vi.fn<() => Promise<readonly RegisteredProject[]>>();

    beforeEach(() => {
      server = createAccountServer();
      selfMachine = null;
      running = null;
      hostProjects.mockReset().mockResolvedValue([]);
      catalogProjects.mockReset().mockResolvedValue([]);
      remoteSshProjects.mockReset().mockResolvedValue([]);
      identitySpies = [
        vi.spyOn(desktopAccountProjectIdentityDependencies, "remoteStatus").mockImplementation(async () => ({ machineId: selfMachine })),
        vi.spyOn(desktopAccountProjectIdentityDependencies, "hostProjects").mockImplementation(hostProjects),
        vi.spyOn(desktopAccountProjectIdentityDependencies, "catalogProjects").mockImplementation(catalogProjects),
        vi.spyOn(desktopAccountProjectIdentityDependencies, "remoteSshProjects").mockImplementation(remoteSshProjects),
        vi.spyOn(desktopAccountProjectIdentityDependencies, "pairedDesktopWorkspaceId")
          .mockImplementation(async (_hostId, remoteWorkspaceId) => pairedWorkspaceId(remoteWorkspaceId)),
      ];
      const fixtures = new Map([alpha, apex, beta, gamma].map((project) => [project.workspaceId, project]));
      native.registerProject.mockImplementation(async ({ workspaceId, repoPath }: { workspaceId: string; repoPath: string }) =>
        fixtures.get(workspaceId) ?? { workspaceId, repoRoot: repoPath, gitRoot: repoPath });
      native.syncDesktopLocalProjects.mockReset().mockResolvedValue(undefined);
      native.closeProjectSessions.mockReset().mockResolvedValue(undefined);
      native.projectCloseSessionsSupported.mockReset().mockResolvedValue(true);
    });

    afterEach(() => {
      shutdown();
      remoteHostStore.reset();
      vi.unstubAllGlobals();
      for (const spy of identitySpies) spy.mockRestore();
      native.loadSession.mockResolvedValue(null);
    });

    it("the first import keeps every pre-existing local project", async () => {
      const a = machine("m-a", [alpha, apex]);
      await boot(a);
      await signIn(ACCOUNT_1);
      await waitFor(() => expect(server.keys(ACCOUNT_1.token)).toEqual(["m-a/alpha", "m-a/apex"]), settled);
      shutdown();
      const b = machine("m-b", [beta, gamma]);
      await boot(b);
      await waitFor(() => expect(shown()).toEqual(["beta", "gamma"]), settled);
      await signIn(ACCOUNT_1);

      await waitFor(() => expect(server.keys(ACCOUNT_1.token)).toEqual(["m-a/alpha", "m-a/apex", "m-b/beta", "m-b/gamma"]), settled);
      await waitFor(() => expect(shown()).toEqual(["account:m-a/alpha", "account:m-a/apex", "beta", "gamma"]), settled);
      expect(server.state(ACCOUNT_1.token).document?.importedMachines).toEqual(["m-a", "m-b"]);
      expect(native.closeProjectSessions).not.toHaveBeenCalled();
      shutdown();
      expect(storedProjectIds(b)).toEqual(["beta", "gamma"]);
    });

    it("an add on A appears on B", async () => {
      const { a, b } = await syncBothMachines();
      await boot(a);
      await waitFor(() => expect(shown()).toContain("account:m-b/beta"), settled);

      fireEvent.click(screen.getByRole("button", { name: "Add project" }));
      fireEvent.click(screen.getByTestId("project-type-local"));
      fireEvent.change(screen.getByRole("textbox", { name: "Workspace id" }), { target: { value: "delta" } });
      fireEvent.change(screen.getByRole("textbox", { name: "Repository path" }), { target: { value: "/repo/delta" } });
      await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Add Project" })); });

      await waitFor(() => expect(server.keys(ACCOUNT_1.token)).toContain("m-a/delta"), settled);
      await waitFor(() => expect(shown()).toContain("delta"), settled);
      shutdown();
      // This machine's own project also stays in its signed-out list.
      expect(storedProjectIds(a)).toEqual(["alpha", "apex", "delta"]);

      await boot(b);
      await waitFor(() => expect(shown()).toContain("account:m-a/delta"), settled);
      shutdown();
      expect(storedProjectIds(b)).toEqual(["beta", "gamma"]);
    });

    it("a reorder on B appears on A", async () => {
      const { a, b } = await syncBothMachines();
      await boot(b);
      await waitFor(() => expect(shown()).toEqual(["account:m-a/alpha", "account:m-a/apex", "beta", "gamma"]), settled);

      // B's groups: {alpha, gamma} (one remote) headed by gamma, apex, beta. Beta goes first.
      await act(async () => { sidebarProbe.reorder!(["beta", "gamma", "account:m-a/apex"]); });

      await waitFor(() => expect(server.keys(ACCOUNT_1.token)).toEqual(["m-b/beta", "m-a/alpha", "m-b/gamma", "m-a/apex"]), settled);
      shutdown();
      await boot(a);
      await waitFor(() => expect(shown()).toEqual(["account:m-b/beta", "alpha", "account:m-b/gamma", "apex"]), settled);
    });

    it("dragging a group whose other-machine member comes earlier in the document moves the whole group on both machines", async () => {
      const { a, b } = await syncBothMachines();
      await boot(b);
      await waitFor(() => expect(shown()).toEqual(["account:m-a/alpha", "account:m-a/apex", "beta", "gamma"]), settled);

      // The group is headed by B's gamma, but A's alpha holds its place in the document.
      await act(async () => { sidebarProbe.reorder!(["account:m-a/apex", "beta", "gamma"]); });

      await waitFor(() => expect(server.keys(ACCOUNT_1.token)).toEqual(["m-a/apex", "m-b/beta", "m-a/alpha", "m-b/gamma"]), settled);
      await waitFor(() => expect(shown()).toEqual(["account:m-a/apex", "beta", "account:m-a/alpha", "gamma"]), settled);
      shutdown();
      await boot(a);
      await waitFor(() => expect(shown()).toEqual(["apex", "account:m-b/beta", "alpha", "account:m-b/gamma"]), settled);
    });

    it("a remove on A removes on B and is not restored by B's persisted session", async () => {
      const { a, b } = await syncBothMachines();
      await boot(a);
      await waitFor(() => expect(shown()).toContain("account:m-b/beta"), settled);

      fireEvent.click(screen.getByRole("button", { name: "Remove project alpha" }));
      fireEvent.click(await screen.findByRole("button", { name: "Remove Project" }));

      await waitFor(() => expect(server.keys(ACCOUNT_1.token)).toEqual(["m-a/apex", "m-b/beta", "m-b/gamma"]), settled);
      await waitFor(() => expect(shown()).not.toContain("alpha"), settled);
      shutdown();

      // B once opened A's alpha as a paired project, so its saved session still holds it.
      const persisted = {
        version: 2,
        timestamp: Date.now(),
        activeWorkspaceId: PAIRED_ALPHA,
        workspaces: {
          [PAIRED_ALPHA]: {
            activeWorktreePath: pairedAlpha.repoRoot, workspaceId: PAIRED_ALPHA, repoRoot: pairedAlpha.repoRoot,
            target: pairedAlpha.target, remoteWorkspaceId: "alpha",
            worktrees: [{ path: pairedAlpha.repoRoot, branch: "main", head: "HEAD", isMain: true, isLocked: false }],
            terminalSessions: {},
            layout: { splitMode: "none", primaryTabId: null, secondaryTabId: null, activeTabId: null, tabs: [] },
          },
        },
      } as unknown as PersistedWorkspaceSession;
      native.loadSession.mockResolvedValue(persisted);
      // B also kept the paired alpha in its own list; its host is not listed until the inventory loads.
      b.storage.set(PROJECTS_STORAGE_KEY, JSON.stringify([beta, gamma, pairedAlpha]));
      native.registerProject.mockClear();
      await boot(b);
      await waitFor(() => expect(shown()).toEqual(["account:m-a/apex", "beta", "gamma"]), settled);
      await waitFor(() => expect(native.registerProject).toHaveBeenCalled(), settled);
      expect(shown()).toEqual(["account:m-a/apex", "beta", "gamma"]);
      hostProjects.mockResolvedValue(HOST_A_PROJECTS);
      await act(async () => { remoteHostStore.setState(pairedHostState); });
      await waitFor(() => expect(shown()).toEqual([pairedWorkspaceId("apex"), "beta", "gamma"]), settled);
      shutdown();
      expect(storedProjectIds(b)).toEqual(["beta", "gamma", PAIRED_ALPHA]);
      expect(server.keys(ACCOUNT_1.token)).toEqual(["m-a/apex", "m-b/beta", "m-b/gamma"]);
    });

    it("a remove ends the project's sessions on the machine that owns it and keeps its catalog row", async () => {
      const { a } = await syncBothMachines();
      const { unregisterProject } = await import("./lib/tauri");
      await boot(a);
      await waitFor(() => expect(shown()).toContain("account:m-b/beta"), settled);
      vi.mocked(unregisterProject).mockClear();

      fireEvent.click(screen.getByRole("button", { name: "Remove project alpha" }));
      fireEvent.click(await screen.findByRole("button", { name: "Remove Project" }));
      await waitFor(() => expect(native.closeProjectSessions).toHaveBeenCalledWith({ workspaceId: "alpha" }), settled);
      await waitFor(() => expect(server.keys(ACCOUNT_1.token)).toEqual(["m-a/apex", "m-b/beta", "m-b/gamma"]), settled);

      // Another machine removes A's apex and B's beta: A ends only its own project's sessions.
      await act(async () => {
        server.edit(ACCOUNT_1.token, (document) => ({
          ...document,
          projects: document.projects.filter((project) => project.key !== "m-a/apex" && project.key !== "m-b/beta"),
        }));
      });
      await waitFor(() => expect(native.closeProjectSessions).toHaveBeenCalledWith({ workspaceId: "apex" }), settled);
      await waitFor(() => expect(shown()).toEqual(["account:m-b/gamma"]), settled);
      expect(new Set(native.closeProjectSessions.mock.calls.map(([request]) => request.workspaceId))).toEqual(new Set(["alpha", "apex"]));
      expect(unregisterProject).not.toHaveBeenCalled();
      shutdown();
      expect(storedProjectIds(a)).toEqual(["alpha", "apex"]);
    });

    it("a paired project kept before the first sign-in reaches the document once its host is known", async () => {
      hostProjects.mockResolvedValue(HOST_A_PROJECTS);
      const b = machine("m-b", [beta, pairedAlpha]);
      await boot(b);
      await signIn(ACCOUNT_1);

      await waitFor(() => expect(server.state(ACCOUNT_1.token).document?.importedMachines).toEqual(["m-b"]), settled);
      expect(server.keys(ACCOUNT_1.token)).toEqual(["m-b/beta"]);
      await waitFor(() => expect(shown()).toEqual(["beta", PAIRED_ALPHA]), settled);

      await act(async () => { remoteHostStore.setState(pairedHostState); });

      await waitFor(() => expect(server.keys(ACCOUNT_1.token)).toEqual(["m-b/beta", "m-a/alpha"]), settled);
      await waitFor(() => expect(shown()).toEqual(["beta", PAIRED_ALPHA]), settled);
      shutdown();
      expect(storedProjectIds(b)).toEqual(["beta", PAIRED_ALPHA]);
    });

    it("saves the unsent layout edits of a paired project whose machine went offline", async () => {
      hostProjects.mockResolvedValue(HOST_A_PROJECTS);
      const { b } = await syncBothMachines();
      const { requestLayoutSave } = await import("./state/layoutMemories");
      await boot(b);
      await act(async () => { remoteHostStore.setState(pairedHostState); });
      await waitFor(() => expect(shown()).toContain(PAIRED_ALPHA), settled);
      const memory = await layoutMemoryAt(PAIRED_ALPHA);
      setWorkspaceSnapshot(PAIRED_ALPHA, {
        workspaceId: PAIRED_ALPHA, activeWorktreePath: "/repo/alpha", sessions: {},
        layout: createLayoutState([{ id: "mail", kind: "mail", label: "Mail", sessionId: "" }]),
        worktrees: [{ path: "/repo/alpha", head: "", branch: "refs/heads/main", bare: false, detached: false, locked: null, prunable: null }],
      });

      await act(async () => { remoteHostStore.setState((state) => ({ ...state, hosts: {} })); });
      await waitFor(() => expect(shown()).toContain("account:m-a/alpha"), settled);
      expect(shown()).not.toContain(PAIRED_ALPHA);
      act(() => requestLayoutSave(PAIRED_ALPHA));
      await waitFor(() => expect(savedRevision(PAIRED_ALPHA)).toBe(1), settled);
      expect(native.saveSession.mock.lastCall?.[0].workspaces[PAIRED_ALPHA]).toMatchObject({
        repoRoot: "/repo/alpha", remoteWorkspaceId: "alpha", target: { kind: "pairedDaemon", hostId: PAIRED_HOST_ID },
      });
      memory.leave();
      clearWorkspaceSnapshot(PAIRED_ALPHA);
    });

    it("a local ssh:* project whose machine was forgotten during importLocal backfills once when the machine returns and stays removed after delete", async () => {
      const { mergeTailscaleSshHosts, resetSshHostsCache } = await import("./lib/sshHosts");
      const sshAlpha: RegisteredProject = {
        workspaceId: "ssh:studio-alpha",
        repoRoot: "/repo/alpha",
        gitRoot: "/repo/alpha",
        gitRemote: REMOTE,
        target: { kind: "ssh", hostId: "ssh-studio" },
      };
      hostProjects.mockResolvedValue(HOST_A_PROJECTS);
      mergeTailscaleSshHosts([
        { id: "ssh-studio", label: "Studio", hostname: "100.64.0.10", username: "indo", source: "manual", authMethod: "agent" },
      ]);
      try {
        // B signs in while Studio (m-a) is missing from remoteHostStore (unpaired/forgotten):
        // accountProjectKey returns null for sshAlpha, so importLocal skips it without queuing unkeyed.
        const b = machine("m-b", [beta, sshAlpha]);
        await boot(b);
        await act(async () => {
          remoteHostStore.setState((s) => ({ ...s, nativeStatus: "ready", machineFeaturesEnabled: true, hosts: {} }));
        });
        await signIn(ACCOUNT_1);

        await waitFor(() => expect(server.state(ACCOUNT_1.token).document?.importedMachines).toEqual(["m-b"]), settled);
        expect(server.keys(ACCOUNT_1.token)).toEqual(["m-b/beta"]);
        await waitFor(() => expect(shown()).toEqual(["beta", "ssh:studio-alpha"]), settled);

        // Studio re-enrolls/recovers and lists /repo/alpha (and /repo/apex) in its daemon catalog.
        // sshAlpha must backfill once as m-a/alpha instead of disappearing, without auto-importing apex.
        await act(async () => {
          remoteHostStore.setState(() => ({
            ...pairedHostState(),
            hosts: {
              [PAIRED_HOST_ID]: {
                ...pairedHostState().hosts[PAIRED_HOST_ID],
                sshHostId: "ssh-studio",
              },
            },
          }));
        });

        await waitFor(() => expect(server.keys(ACCOUNT_1.token)).toEqual(["m-b/beta", "m-a/alpha"]), settled);
        await waitFor(() => expect(shown()).toEqual(["beta", PAIRED_ALPHA]), settled);

        // Explicit removal on another machine must never be resurrected even if sshAlpha is still in ferryx.projects.
        await act(async () => {
          server.edit(ACCOUNT_1.token, (document) => ({
            ...document,
            projects: document.projects.filter((entry) => entry.key !== "m-a/alpha"),
          }));
        });
        await waitFor(() => expect(shown()).toEqual(["beta"]), settled);
        shutdown();

        b.storage.set(PROJECTS_STORAGE_KEY, JSON.stringify([beta, sshAlpha]));
        await boot(b);
        await act(async () => {
          remoteHostStore.setState(() => ({
            ...pairedHostState(),
            hosts: {
              [PAIRED_HOST_ID]: {
                ...pairedHostState().hosts[PAIRED_HOST_ID],
                sshHostId: "ssh-studio",
              },
            },
          }));
        });
        await waitFor(() => expect(shown()).toEqual(["beta"]), settled);
        expect(server.keys(ACCOUNT_1.token)).toEqual(["m-b/beta"]);
      } finally {
        resetSshHostsCache();
      }
    });

    it("backfills projects persisted in remote_projects.json (dropped from ferryx.projects) when their machine returns, ignores stale rows, and never resurrects deleted ones", async () => {
      const { mergeTailscaleSshHosts, resetSshHostsCache } = await import("./lib/sshHosts");
      const persistedApex: RegisteredProject = {
        workspaceId: "ssh:studio-apex",
        repoRoot: "/repo/apex",
        gitRoot: "/repo/apex",
        target: { kind: "ssh", hostId: "ssh-studio" },
      };
      const staleRemote: RegisteredProject = {
        workspaceId: "ssh:studio-archived",
        repoRoot: "/repo/archived-not-on-host",
        gitRoot: "/repo/archived-not-on-host",
        target: { kind: "ssh", hostId: "ssh-studio" },
      };
      hostProjects.mockResolvedValue(HOST_A_PROJECTS);
      remoteSshProjects.mockResolvedValue([persistedApex, staleRemote]);
      mergeTailscaleSshHosts([
        { id: "ssh-studio", label: "Studio", hostname: "100.64.0.10", username: "indo", source: "manual", authMethod: "agent" },
      ]);
      try {
        // B has only beta in ferryx.projects (apex was previously dropped from ferryx.projects by promotion
        // and exists only in remote_projects.json + Studio's daemon inventory).
        const b = machine("m-b", [beta]);
        await boot(b);
        await act(async () => {
          remoteHostStore.setState((s) => ({ ...s, nativeStatus: "ready", machineFeaturesEnabled: true, hosts: {} }));
        });
        await signIn(ACCOUNT_1);
        await waitFor(() => expect(server.state(ACCOUNT_1.token).document?.importedMachines).toEqual(["m-b"]), settled);
        expect(server.keys(ACCOUNT_1.token)).toEqual(["m-b/beta"]);

        // Studio returns: only persistedApex (present in both remote_projects.json and HOST_A_PROJECTS)
        // backfills; m-a/alpha (not in remote_projects.json) and staleRemote (not in HOST_A_PROJECTS) do not.
        await act(async () => {
          remoteHostStore.setState(() => ({
            ...pairedHostState(),
            hosts: {
              [PAIRED_HOST_ID]: {
                ...pairedHostState().hosts[PAIRED_HOST_ID],
                sshHostId: "ssh-studio",
              },
            },
          }));
        });
        await waitFor(() => expect(server.keys(ACCOUNT_1.token)).toEqual(["m-b/beta", "m-a/apex"]), settled);
        await waitFor(() => expect(shown()).toEqual(["beta", pairedWorkspaceId("apex")]), settled);

        // Removing m-a/apex stays removed across reload even though remote_projects.json still holds it.
        await act(async () => {
          server.edit(ACCOUNT_1.token, (document) => ({
            ...document,
            projects: document.projects.filter((entry) => entry.key !== "m-a/apex"),
          }));
        });
        await waitFor(() => expect(shown()).toEqual(["beta"]), settled);
        shutdown();

        await boot(b);
        await act(async () => {
          remoteHostStore.setState(() => ({
            ...pairedHostState(),
            hosts: {
              [PAIRED_HOST_ID]: {
                ...pairedHostState().hosts[PAIRED_HOST_ID],
                sshHostId: "ssh-studio",
              },
            },
          }));
        });
        await waitFor(() => expect(shown()).toEqual(["beta"]), settled);
        expect(server.keys(ACCOUNT_1.token)).toEqual(["m-b/beta"]);
      } finally {
        resetSshHostsCache();
      }
    });

    it("a pairedDaemon project in ferryx.projects backfills once when its host re-enrolls under a new hostId", async () => {
      hostProjects.mockResolvedValue(HOST_A_PROJECTS);
      const oldHostId = "https://old-relay.test/host/m-a";
      const reenrolledPairedAlpha: RegisteredProject = {
        ...pairedAlpha,
        target: { kind: "pairedDaemon", hostId: oldHostId },
      };
      // Machine B already imported while m-a was forgotten and not in unkeyed.
      const b = machine("m-b", [beta, reenrolledPairedAlpha]);
      server.edit(ACCOUNT_1.token, () => ({
        schemaVersion: 1,
        projects: [{ key: "m-b/beta", machineId: "m-b", workspaceId: "beta", label: "beta" }],
        collapsedKeys: [],
        showWorktrees: null,
        importedMachines: ["m-b"],
      }));
      await boot(b);
      await signIn(ACCOUNT_1);
      await waitFor(() => expect(shown()).toEqual(["beta"]), settled);

      // Studio re-enrolls under PAIRED_HOST_ID (different hostId, same machineId "m-a").
      await act(async () => { remoteHostStore.setState(pairedHostState); });
      await waitFor(() => expect(server.keys(ACCOUNT_1.token)).toEqual(["m-b/beta", "m-a/alpha"]), settled);
      await waitFor(() => expect(shown()).toEqual(["beta", PAIRED_ALPHA]), settled);
    });

    it("signed-out stays local", async () => {
      const a = machine("m-a", [alpha, apex]);
      await boot(a);
      await waitFor(() => expect(native.registerProject).toHaveBeenCalled(), settled);
      expect(shown()).toEqual(["alpha", "apex"]);
      expect(server.requests).toBe(0);
    });

    it("sign-out after sync shows exactly the pre-sync list", async () => {
      const { a } = await syncBothMachines();
      await boot(a);
      await waitFor(() => expect(shown()).toEqual(["alpha", "apex", "account:m-b/beta", "account:m-b/gamma"]), settled);

      await act(async () => { clearStoredAccountSessionToken(); });

      await waitFor(() => expect(shown()).toEqual(["alpha", "apex"]), settled);
      expect(native.closeProjectSessions).not.toHaveBeenCalled();
      shutdown();
      expect(storedProjectIds(a)).toEqual(["alpha", "apex"]);
    });

    it("the published sidebar carries the account's collapsed groups and Show worktrees", async () => {
      const { a } = await syncBothMachines();
      server.edit(ACCOUNT_1.token, (document) => ({ ...document, collapsedKeys: ["m-b/beta"], showWorktrees: true }));
      // Only the desktop shell publishes the sidebar snapshot.
      native.isTauriRuntime.mockReturnValue(true);
      type Published = { collapsedGroupIds: string[]; showWorktrees?: boolean };
      const accountValues = (model: Published) =>
        JSON.stringify(model.collapsedGroupIds) === JSON.stringify(["account:m-b/beta"]) && model.showWorktrees === true;
      // Subscribed before boot: resolves on the publish that carries the account's values.
      let carried!: (model: Published) => void;
      const published = new Promise<Published>((resolve) => { carried = resolve; });
      native.syncDesktopSidebar.mockImplementation(async (model: Published) => {
        if (accountValues(model)) carried(model);
        return 1;
      });
      try {
        await boot(a);
        let bound: ReturnType<typeof setTimeout> | undefined;
        let model: Published | undefined;
        await act(async () => {
          model = await Promise.race([
            published,
            new Promise<never>((_, reject) => { bound = setTimeout(() => reject(new Error("no publish carried the account values")), settled.timeout); }),
          ]).finally(() => clearTimeout(bound));
        });
        expect(model).toMatchObject({ collapsedGroupIds: ["account:m-b/beta"], showWorktrees: true });
      } finally {
        native.syncDesktopSidebar.mockReset().mockResolvedValue(1);
      }
    });

    it("signing in to account 2 imports nothing from account 1", async () => {
      const { a } = await syncBothMachines();
      await boot(a);
      await waitFor(() => expect(shown()).toContain("account:m-b/beta"), settled);
      await act(async () => { clearStoredAccountSessionToken(); });
      await signIn(ACCOUNT_2);

      await waitFor(() => expect(server.keys(ACCOUNT_2.token)).toEqual(["m-a/alpha", "m-a/apex"]), settled);
      await waitFor(() => expect(shown()).toEqual(["alpha", "apex"]), settled);
      expect(server.keys(ACCOUNT_1.token)).toEqual(["m-a/alpha", "m-a/apex", "m-b/beta", "m-b/gamma"]);
      expect(native.closeProjectSessions).not.toHaveBeenCalled();
    });

    it("an add the server refuses ends no sessions", async () => {
      const { a } = await syncBothMachines();
      await boot(a);
      await waitFor(() => expect(shown()).toContain("account:m-b/beta"), settled);
      server.putRefusal = 413;

      fireEvent.click(screen.getByRole("button", { name: "Add project" }));
      fireEvent.click(screen.getByTestId("project-type-local"));
      fireEvent.change(screen.getByRole("textbox", { name: "Workspace id" }), { target: { value: "delta" } });
      fireEvent.change(screen.getByRole("textbox", { name: "Repository path" }), { target: { value: "/repo/delta" } });
      await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Add Project" })); });

      await waitFor(() => expect(JSON.parse(localStorage.getItem(accountSidebarRejectedStorageKey(ACCOUNT_1.accountId)) ?? "[]")).toHaveLength(1), settled);
      expect(server.keys(ACCOUNT_1.token)).toEqual(["m-a/alpha", "m-a/apex", "m-b/beta", "m-b/gamma"]);
      expect(native.closeProjectSessions).not.toHaveBeenCalled();
      shutdown();
      expect(storedProjectIds(a)).toEqual(["alpha", "apex", "delta"]);
    });

    it("an import the server refuses is sent once and the local list stays", async () => {
      vi.useFakeTimers({ shouldAdvanceTime: true });
      try {
        server.putRefusal = 413;
        const a = machine("m-a", [alpha, apex]);
        await boot(a);
        await signIn(ACCOUNT_1);

        await waitFor(() => expect(JSON.parse(localStorage.getItem(accountSidebarRejectedStorageKey(ACCOUNT_1.accountId)) ?? "[]")).toHaveLength(1), settled);
        await waitFor(() => expect(shown()).toEqual(["alpha", "apex"]), settled);
        // Past every reconnect backoff, a resend, however it is scheduled, has reached the server.
        await act(async () => { await vi.advanceTimersByTimeAsync(SIDEBAR_RECONNECT_MAX_MS * 2); });
        expect(server.puts).toHaveLength(1);
        expect(server.state(ACCOUNT_1.token).document).toBeNull();
        expect(native.closeProjectSessions).not.toHaveBeenCalled();
      } finally {
        vi.useRealTimers();
      }
    });

    const UPGRADE_REQUIRED = { code: "DAEMON_UPGRADE_REQUIRED", message: "Malformed request: unknown variant `closeWorkspaceSessions`" };
    function olderDaemon() {
      native.closeProjectSessions.mockRejectedValue(UPGRADE_REQUIRED);
      native.projectCloseSessionsSupported.mockResolvedValue(false);
    }
    function updatedDaemon() {
      native.closeProjectSessions.mockResolvedValue(undefined);
      native.projectCloseSessionsSupported.mockResolvedValue(true);
    }
    const keptSessions = () => JSON.parse(localStorage.getItem("ferryx.account.sessionsKeptOnRemove") ?? "[]");
    const closesOf = (workspaceId: string) => native.closeProjectSessions.mock.calls.filter(([request]) => request.workspaceId === workspaceId).length;

    async function removeProject(workspaceId: string, sessionsKept: "true" | "false") {
      fireEvent.click(screen.getByRole("button", { name: `Remove project ${workspaceId}` }));
      await waitFor(() => expect(screen.getByTestId("remove-project-sessions")).toHaveAttribute("data-sessions-kept", sessionsKept), settled);
      fireEvent.click(screen.getByRole("button", { name: "Remove Project" }));
    }

    it("an older daemon keeps a removed project's sessions, shows the restart notice once and the dialog says so", async () => {
      const { a } = await syncBothMachines();
      await boot(a);
      await waitFor(() => expect(shown()).toContain("account:m-b/beta"), settled);
      olderDaemon();

      await removeProject("alpha", "true");

      const banner = await screen.findByTestId("daemon-connection-banner", {}, settled);
      expect(banner).toHaveTextContent("Restart the background service to apply this change—your running terminals are kept until then.");
      expect(screen.getAllByTestId("daemon-connection-banner")).toHaveLength(1);
      expect(screen.queryByText(/Malformed request/)).toBeNull();
      expect(keptSessions()).toEqual([{ accountId: ACCOUNT_1.accountId, key: "m-a/alpha", workspaceId: "alpha" }]);

      // Once the daemon is updated the dialog asks it again and promises to end the sessions.
      updatedDaemon();
      fireEvent.click(screen.getByRole("button", { name: "Remove project apex" }));
      await waitFor(() => expect(screen.getByTestId("remove-project-sessions")).toHaveAttribute("data-sessions-kept", "false"), settled);
      fireEvent.click(within(screen.getByRole("dialog", { name: "Remove Project" })).getByRole("button", { name: "Cancel" }));

      await act(async () => { fireEvent.click(screen.getByTestId("daemon-connection-retry")); });
      await waitFor(() => expect(screen.queryByTestId("daemon-connection-banner")).toBeNull(), settled);
      expect(closesOf("alpha")).toBe(2);
      expect(keptSessions()).toEqual([]);
    });

    it("Retry after a re-add ends no sessions of the re-added project", async () => {
      const { a } = await syncBothMachines();
      await boot(a);
      await waitFor(() => expect(shown()).toContain("account:m-b/beta"), settled);
      olderDaemon();
      await removeProject("alpha", "true");
      await waitFor(() => expect(keptSessions()).toHaveLength(1), settled);
      await removeProject("apex", "true");
      await waitFor(() => expect(keptSessions()).toHaveLength(2), settled);

      fireEvent.click(screen.getByRole("button", { name: "Add project" }));
      fireEvent.click(screen.getByTestId("project-type-local"));
      fireEvent.change(screen.getByRole("textbox", { name: "Workspace id" }), { target: { value: "alpha" } });
      fireEvent.change(screen.getByRole("textbox", { name: "Repository path" }), { target: { value: "/repo/alpha" } });
      await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Add Project" })); });
      await waitFor(() => expect(server.keys(ACCOUNT_1.token)).toContain("m-a/alpha"), settled);
      expect(keptSessions().map((entry: { key: string }) => entry.key)).toEqual(["m-a/apex"]);

      updatedDaemon();
      await act(async () => { fireEvent.click(screen.getByTestId("daemon-connection-retry")); });
      await waitFor(() => expect(screen.queryByTestId("daemon-connection-banner")).toBeNull(), settled);
      expect(closesOf("alpha")).toBe(1);
      expect(closesOf("apex")).toBe(2);
    });

    it("Retry after a sign-out ends no sessions", async () => {
      const { a } = await syncBothMachines();
      await boot(a);
      await waitFor(() => expect(shown()).toContain("account:m-b/beta"), settled);
      olderDaemon();
      await removeProject("alpha", "true");
      await screen.findByTestId("daemon-connection-retry", {}, settled);
      updatedDaemon();

      await act(async () => { clearStoredAccountSessionToken(); });
      await waitFor(() => expect(shown()).toEqual(["alpha", "apex"]), settled);
      await waitFor(() => expect(screen.queryByTestId("daemon-connection-retry")).toBeNull(), settled);
      expect(keptSessions()).toEqual([]);

      // Signing in again does not bring the notice, or its Retry, back.
      await signIn(ACCOUNT_1);
      await waitFor(() => expect(shown()).toContain("account:m-b/beta"), settled);
      expect(screen.queryByTestId("daemon-connection-retry")).toBeNull();
      expect(closesOf("alpha")).toBe(1);
    });

    it("a first sign-in with the account server unreachable shows the pre-sync list and sends it, not an empty list, to sendDesktopLocalProjects", async () => {
      native.isTauriRuntime.mockReturnValue(true);
      server.offline = true;
      const a = machine("m-a", [alpha, apex]);
      await boot(a);
      await signIn(ACCOUNT_1);

      await waitFor(() => expect(server.requests).toBeGreaterThan(0), settled);
      await waitFor(() => expect(native.syncDesktopLocalProjects).toHaveBeenCalled(), settled);
      expect(shown()).toEqual(["alpha", "apex"]);
      const sent = native.syncDesktopLocalProjects.mock.calls.map(([projects]) => projects);
      expect(sent.every((projects) => projects.length > 0)).toBe(true);
      expect(sent.at(-1)).toEqual([
        { workspaceId: "alpha", repoRoot: "/repo/alpha" },
        { workspaceId: "apex", repoRoot: "/repo/apex" },
      ]);
    });

    it("a secondary window's add appears in the primary", async () => {
      const { a } = await syncBothMachines();
      await boot(a);
      await waitFor(() => expect(shown()).toContain("account:m-b/beta"), settled);
      // The secondary window registered the project with this machine's daemon.
      catalogProjects.mockResolvedValue([{ workspaceId: "side", repoRoot: "/repo/side" }]);
      const secondary = createAccountSidebarSync({
        currentAccount: getStoredAccount, self: "m-a", events: new EventTarget(), locks: null, isPrimaryWindow: () => false,
      });
      try {
        expect(secondary.apply({ type: "addProject", project: { key: "m-a/side", machineId: "m-a", workspaceId: "side", label: "side" } })).toBe(true);
        // Another window's write reaches this one as a `storage` event.
        const prefix = accountSidebarPendingKeyPrefix(ACCOUNT_1.accountId);
        const key = Array.from({ length: localStorage.length }, (_, index) => localStorage.key(index)!).find((candidate) => candidate.startsWith(prefix))!;
        await act(async () => {
          window.dispatchEvent(new StorageEvent("storage", { key, newValue: localStorage.getItem(key) }));
        });

        await waitFor(() => expect(server.keys(ACCOUNT_1.token)).toContain("m-a/side"), settled);
        await waitFor(() => expect(shown()).toContain("side"), settled);
      } finally {
        secondary.dispose();
      }
    });

    it("a paired project known only from the account document spawns a terminal with startup.kind === \"pairedDaemon\"", async () => {
      const { b } = await syncBothMachines();
      hostProjects.mockResolvedValue(HOST_A_PROJECTS);
      await boot(b);
      await act(async () => { remoteHostStore.setState(pairedHostState); });
      await waitFor(() => expect(shown()).toEqual([PAIRED_ALPHA, pairedWorkspaceId("apex"), "beta", "gamma"]), settled);
      expect(JSON.parse(localStorage.getItem(PROJECTS_STORAGE_KEY) ?? "[]").map((project: RegisteredProject) => project.workspaceId))
        .toEqual(["beta", "gamma"]);

      const worktree: Worktree = { path: "/repo/alpha", head: "abc", branch: "refs/heads/main", bare: false, detached: false, locked: null, prunable: null };
      const spawnTerminal = vi.fn(async (_request: Parameters<import("./state/workspaceStore").WorkspaceServices["spawnTerminal"]>[0]) => "paired-backend");
      const services: import("./state/workspaceStore").WorkspaceServices = {
        ensureTerminalEvents: vi.fn(async () => undefined),
        spawnTerminal,
        getTerminalCwd: vi.fn(async () => worktree.path),
        closeTerminal: vi.fn(async () => undefined),
        waitForTerminalExit: vi.fn(async () => undefined),
      };
      const store = renderHook(() => realUseWorkspaceStore({ workspaceId: PAIRED_ALPHA, initialWorktrees: [worktree], services }));
      await act(async () => { await store.result.current.openTab(worktree); });

      expect(spawnTerminal).toHaveBeenCalledTimes(1);
      expect(spawnTerminal.mock.calls[0][0].startup).toEqual({ kind: "pairedDaemon", hostId: PAIRED_HOST_ID, remoteWorkspaceId: "alpha" });
      store.unmount();
    });

    it("the PUT body contains no /-rooted path", async () => {
      await syncBothMachines();
      expect(server.puts.length).toBeGreaterThan(0);
      const strings = (value: unknown): string[] => typeof value === "string"
        ? [value]
        : value && typeof value === "object" ? Object.values(value).flatMap(strings) : [];
      for (const body of server.puts) {
        expect(strings(body).filter((value) => value.startsWith("/"))).toEqual([]);
      }
      expect(server.state(ACCOUNT_1.token).document?.projects.map((project) => project.label)).toEqual(["alpha", "apex", "beta", "gamma"]);
    });

    it("with the account server answering 500, A keeps its cached list and shows the offline status", async () => {
      const { a } = await syncBothMachines();
      // A caches the document with B's projects before the server starts failing.
      await boot(a);
      await waitFor(() => expect(shown()).toEqual(["alpha", "apex", "account:m-b/beta", "account:m-b/gamma"]), settled);
      shutdown();
      server.failStatus = 500;
      const requestsBefore = server.requests;
      await boot(a);

      await waitFor(() => expect(JSON.parse(localStorage.getItem(accountSidebarDocStorageKey(ACCOUNT_1.accountId)) ?? "null")?.status).toBe("offline"), settled);
      expect(server.requests).toBeGreaterThan(requestsBefore);
      await waitFor(() => expect(shown()).toEqual(["alpha", "apex", "account:m-b/beta", "account:m-b/gamma"]), settled);
      await waitFor(() => expect(screen.getByTestId("sidebar-sync-status")).toHaveTextContent("Not synced: account server unreachable"), settled);
    });
  });
});
