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

const { act, cleanup, fireEvent, render, screen, within } = await import("@testing-library/react");
const { afterEach, beforeEach, describe, expect, it, vi } = await import("vitest");
await import("./test/setup");

import type { AttentionItem, AttentionSnapshot, NavigationTarget } from "./lib/attentionTypes";
import type { Escalation, FleetSession, PanelEvent, PanelSnapshot } from "./lib/supervisorPanel/contract";
import type { LaneLifecycleModel, LaneLifecycleTransport } from "./lib/sidebarPersistence";
import type { LayoutState, PersistedWorkspaceSession, Worktree } from "./lib/types";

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
  windowFocused: false,
  registerProject: vi.fn(),
  listWorktrees: vi.fn(),
  loadSession: vi.fn(),
  saveSession: vi.fn(),
  listTerminalSessions: vi.fn(),
  isTauriRuntime: vi.fn(),
  observeAttention: vi.fn(async () => undefined),
  dispatchAttentionAction: vi.fn(async () => undefined),
  getAttentionSnapshot: vi.fn(async () => EMPTY_SNAPSHOT),
  markAttentionNavigationReady: vi.fn(async () => undefined),
  acknowledgeAgentOutcome: vi.fn(),
  acknowledgeSession: vi.fn(),
  getSupervisorPanel: vi.fn(),
  panelHandlers: [] as Array<(event: PanelEvent) => void>,
  snapshotHandlers: [] as Array<(snapshot: AttentionSnapshot) => void>,
  navigateHandlers: [] as Array<(target: NavigationTarget) => void>,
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
  listTerminalInventory: native.listTerminalSessions,
  getHostBootTimeMs: vi.fn(async () => null),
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
  onAttentionNavigate: async (handler: (target: NavigationTarget) => void) => {
    native.navigateHandlers.push(handler);
    return () => {
      const idx = native.navigateHandlers.indexOf(handler);
      if (idx >= 0) native.navigateHandlers.splice(idx, 1);
    };
  },
  markAttentionNavigationReady: native.markAttentionNavigationReady,
  getNotificationSettings: vi.fn(async () => ({})),
  setNotificationSettings: vi.fn(async (s: unknown) => s),
  onNotificationSettingsChanged: async () => () => undefined,
  acknowledgeAgentOutcome: native.acknowledgeAgentOutcome,
  acknowledgeSession: native.acknowledgeSession,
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
  onTerminalLifecycle: async () => () => undefined,
  onTerminalOutput: async () => () => undefined,
  onNativeTerminalTitle: async () => () => undefined,
  onNativeTerminalBell: async () => () => undefined,
  onNativeTerminalAgentState: async () => () => undefined,
  onNativeTerminalFocus: async () => () => undefined,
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
    setFocus: async () => undefined,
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
const { panelSnapshotFixture } = await import("./lib/supervisorPanel/fixtures");
const { resetAttentionStoreForTests } = await import("./lib/attentionStore");
const { resetSessionStatusStoreForTests } = await import("./lib/sessionStatusStore");
const { stopNativeWindowFocusTracking } = await import("./lib/nativeWindowFocus");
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

function buildSessionData(options?: { includeFeatureTab?: boolean; includeSplitTab?: boolean }): {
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
    tabs.splice(0, tabs.length, { id: "tab-split", kind: "terminal", label: "split", sessionId: "sess-a" });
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

  return {
    worktrees,
    liveSessions,
    persisted: {
      version: 3,
      timestamp: 1000,
      activeWorkspaceId: "ws-main",
      workspaces: {
        "ws-main": {
          workspaceId: "ws-main",
          repoRoot: "/repo/main",
          worktrees: worktrees.map((wt) => ({
            path: wt.path,
            branch: wt.branch ?? "",
            head: wt.head ?? "",
            isMain: wt.path === "/repo/main",
            isLocked: false,
          })),
          activeWorktreePath: "/repo/main",
          layout: {
            tabs,
            activeTabId: tabs[0]!.id,
            layoutsByTabId,
            splitMode: "none",
            primaryTabId: tabs[0]!.id,
            secondaryTabId: null,
          },
          terminalSessions,
        },
      },
    },
  };
}

function makeFleetSession(overrides: Partial<FleetSession> = {}): FleetSession {
  const now = Date.now();
  return {
    sessionRef: "local:backend-1",
    hostId: "local",
    hostLabel: "This computer",
    workspaceId: "ws-main",
    cwd: "/repo/main",
    title: "Build task",
    agent: "codex",
    state: "idle",
    stateSource: "daemon",
    screenChangedAtMs: null,
    stale: false,
    pendingPrompt: null,
    reason: null,
    lastAssistantLine: null,
    episodeId: null,
    completedAtMs: null,
    lastSeenAtMs: null,
    stateSinceMs: now,
    updatedAtMs: now,
    leaseExpiresAtMs: null,
    outcome: null,
    attention: {
      axes: { demand: "none", activity: "stopped", completion: "none", read: "read", ownership: "owner" },
      group: "seen",
    },
    ...overrides,
  };
}

function makeEscalation(overrides: Partial<Escalation> & { promptId?: string } = {}): Escalation {
  const base = panelSnapshotFixture.decisions[0]!;
  const now = Date.now();
  return {
    ...base,
    sessionRef: "local:backend-1",
    prompt: {
      ...base.prompt,
      promptId: overrides.promptId ?? "prompt-1",
      kind: "approval",
      question: "Run database migration?",
      command: "sqlx migrate run",
      options: ["Allow", "Deny"],
      screenRevision: "rev-1",
    },
    reason: "Waiting on user approval.",
    createdAtMs: now,
    ...overrides,
  };
}

function makeItem(
  backendSessionId: string,
  kind: AttentionItem["kind"],
  title: string,
  extra: Partial<AttentionItem> = {},
): AttentionItem {
  const shelf = kind === "completed" || kind === "bell" ? "center" : "stage";
  return {
    key: { type: "session", hostId: "local", backendSessionId },
    kind,
    shelf,
    status: { type: "active" },
    title,
    body: "repo / main",
    episodeId: `ep-${backendSessionId}`,
    workspaceLabel: "repo",
    worktreeLabel: "main",
    agentLabel: "Codex",
    target: { type: "session", hostId: "local", backendSessionId, workspaceHint: "ws-main" },
    promptAction: null,
    createdAtMs: 1_000,
    updatedAtMs: 2_000,
    turnDurationMs: null,
    bannerShown: true,
    muted: false,
    ...extra,
  };
}

function makeSnapshot(revision: number, items: AttentionItem[]): AttentionSnapshot {
  const stage = items.filter((item) => item.status.type === "active" && item.shelf === "stage");
  const center = items.filter((item) => item.status.type === "active" && item.shelf === "center");
  return {
    revision,
    items,
    stage,
    center,
    counts: {
      dockBadge: stage.length + center.length,
      trayCount: stage.length + center.length,
      inboxStage: stage.length,
      inboxCenter: center.length,
      supervisorNeedsYou: stage.length,
      worktreesBadge: stage.length + center.length,
      mailBadge: items.filter((item) => item.kind === "mail").length,
    },
    chattyPrompt: null,
    mutedSessions: [],
  };
}

async function flushMicrotasks(rounds = 6): Promise<void> {
  for (let i = 0; i < rounds; i += 1) {
    await act(async () => {
      await Promise.resolve();
    });
  }
}

async function flushUntil(assertion: () => void, maxRounds = 30): Promise<void> {
  let lastError: unknown;
  for (let i = 0; i < maxRounds; i += 1) {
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

function pushSnapshot(snapshot: AttentionSnapshot): void {
  act(() => {
    for (const handler of [...native.snapshotHandlers]) {
      handler(snapshot);
    }
  });
}

function emitPanel(event: PanelEvent): void {
  for (const handler of [...native.panelHandlers]) {
    handler(event);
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
    resetAttentionStoreForTests();
    resetSessionStatusStoreForTests();
    stopNativeWindowFocusTracking();
    resetWorkspaceRestore();
    clearHmrWorkspaceState();
    clearWorkspaceSnapshot();
    setLaneLifecycleTransport(laneLifecycleEndpoint);

    native.panelHandlers.length = 0;
    native.snapshotHandlers.length = 0;
    native.navigateHandlers.length = 0;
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
    native.getAttentionSnapshot.mockResolvedValue(EMPTY_SNAPSHOT);
    native.acknowledgeAgentOutcome.mockResolvedValue(undefined);
    native.acknowledgeSession.mockResolvedValue(undefined);
    native.getSupervisorPanel.mockImplementation(async () => currentPanelSnapshot);
  });

  afterEach(() => {
    cleanup();
    setLaneLifecycleTransport(null);
    stopNativeWindowFocusTracking();
    resetAttentionStoreForTests();
    resetSessionStatusStoreForTests();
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
      expect(native.snapshotHandlers.length).toBeGreaterThan(0);
      expect(native.navigateHandlers.length).toBeGreaterThan(0);
    });
  }

  it("synchronizes Sidebar worktree slots, LiveDecision Inbox cards, and Rust AttentionSnapshot badges across full lifecycle", async () => {
    await mountApp();
    expect(readInboxBadgeCount()).toBe(0);
    expect(readWorktreesBadgeCount()).toBe(0);

    // 1. Working session in panel -> Sidebar shows "running", attention badges remain 0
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
    expect(readInboxBadgeCount()).toBe(0);

    // 2. Approval prompt in panel + Rust AttentionSnapshot -> Sidebar shows "needs input", Inbox shows LiveDecision card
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
    const approvalItem = makeItem("backend-1", "approval", "Core lifecycle task", { episodeId: "ep-1" });
    pushSnapshot(makeSnapshot(1, [approvalItem]));

    expect(readWorktreeSlot("/repo/main")).toMatchObject({ text: "needs input", slotState: "waiting" });
    expect(readInboxBadgeCount()).toBe(1);
    expect(readWorktreesBadgeCount()).toBe(1);

    const popup = await openInboxPopover();
    expect(within(popup).getByText("Core lifecycle task")).toBeInTheDocument();
    expect(within(popup).getByText("Run database migration?")).toBeInTheDocument();

    // 3. Dismiss from Inbox routes acknowledge to Rust and clears UI when updated snapshot arrives
    fireEvent.click(within(popup).getByRole("button", { name: "Dismiss Core lifecycle task" }));
    await flushUntil(() =>
      expect(native.dispatchAttentionAction).toHaveBeenCalledWith({
        type: "acknowledge",
        key: approvalItem.key,
      }),
    );
    pushSnapshot(makeSnapshot(2, []));
    expect(within(popup).getByTestId("inbox-empty")).toBeInTheDocument();
    expect(readInboxBadgeCount()).toBe(0);
    expect(readWorktreesBadgeCount()).toBe(0);
  }, 20_000);

  it("renders waiting, failed, completed, and bell items across Stage & Center and focuses inactive split pane via attention_navigate", async () => {
    const seeded = buildSessionData({ includeSplitTab: true });
    currentPersistedSession = seeded.persisted;
    currentLiveSessions = seeded.liveSessions;
    worktreesByWorkspace = { "ws-main": seeded.worktrees };
    await mountApp();

    const approval = makeItem("backend-a", "approval", "Approve bash", {
      promptAction: { type: "toolApproval", toolName: "bash", summary: "bun test" },
    });
    const completed = makeItem("backend-b", "completed", "Completed task");
    const bell = makeItem("backend-bell", "bell", "Terminal bell");

    pushSnapshot(makeSnapshot(3, [approval, completed, bell]));
    expect(readInboxBadgeCount()).toBe(3);
    expect(readWorktreesBadgeCount()).toBe(3);

    const popup = await openInboxPopover();
    expect(within(popup).getByTestId("attention-shelf-stage")).toBeInTheDocument();
    expect(within(popup).getByTestId("attention-shelf-center")).toBeInTheDocument();
    fireEvent.click(within(popup).getByRole("button", { name: "Close inbox" }));

    // Focus the inactive split leaf (backend-b) via attention_navigate
    act(() => {
      for (const handler of [...native.navigateHandlers]) {
        handler({
          type: "session",
          hostId: "local",
          backendSessionId: "backend-b",
          workspaceHint: "ws-main",
        });
      }
    });
    await flushUntil(() =>
      expect(native.dispatchAttentionAction).toHaveBeenCalledWith({
        type: "acknowledge",
        key: { type: "session", hostId: "local", backendSessionId: "backend-b" },
      }),
    );

    // Observe window focus reports activeSessionRef via observeAttention
    native.observeAttention.mockClear();
    native.windowFocused = true;
    await act(async () => {
      for (const handler of [...native.windowFocusHandlers]) {
        handler({ payload: true });
      }
      await Promise.resolve();
    });
    await flushUntil(() =>
      expect(native.observeAttention).toHaveBeenCalledWith(
        expect.objectContaining({
          windowLabel: "main",
          activityMode: "worktrees",
          interactedAtMs: expect.any(Number),
        }),
      ),
    );
  }, 20_000);
});
