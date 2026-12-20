import { JSDOM } from "jsdom";

if (typeof window === "undefined") {
  const dom = new JSDOM("<!DOCTYPE html><html><body></body></html>", { url: "http://localhost:3000" });
  globalThis.window = dom.window as unknown as Window & typeof globalThis;
  globalThis.document = dom.window.document;
  globalThis.navigator = dom.window.navigator;
  globalThis.localStorage = dom.window.localStorage;
  globalThis.HTMLElement = dom.window.HTMLElement;
  globalThis.Element = dom.window.Element;
  globalThis.Node = dom.window.Node;
  globalThis.Event = dom.window.Event;
  globalThis.CustomEvent = dom.window.CustomEvent;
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

const { Profiler } = await import("react");
const { act, cleanup, render, screen, waitFor } = await import("@testing-library/react");
const { afterEach, beforeEach, describe, expect, it, vi } = await import("vitest");
await import("./test/setup");

type NativeTerminalTitlePayload = import("./lib/types").NativeTerminalTitlePayload;
type NativeTerminalAgentStatePayload = import("./lib/types").NativeTerminalAgentStatePayload;
type TerminalSession = import("./lib/types").TerminalSession;
type LayoutState = import("./lib/types").LayoutState;
type WorkspaceStore = ReturnType<typeof import("./state/workspaceStore").useWorkspaceStore>;

/**
 * The real App, its real workspace store and split view: one pane's title or agent-state report
 * re-renders the tab strip that shows it, never WorkspaceApp or the panes beside the reporting one.
 */
const native = vi.hoisted(() => ({
  title: new Set<(payload: import("./lib/types").NativeTerminalTitlePayload) => void>(),
  agentState: new Set<(payload: import("./lib/types").NativeTerminalAgentStatePayload) => void>(),
  registerProject: vi.fn(),
  listWorktrees: vi.fn(),
  loadSession: vi.fn(),
  saveSession: vi.fn(),
}));

const renders = vi.hoisted(() => ({
  workspaceApp: 0,
  paneBySessionId: {} as Record<string, number>,
  store: null as WorkspaceStore | null,
}));

vi.mock("./lib/tauri", async (importOriginal) => ({
  ...await importOriginal<typeof import("./lib/tauri")>(),
  isTauriRuntime: () => false,
  registerProject: native.registerProject,
  listWorktrees: native.listWorktrees,
  loadSession: native.loadSession,
  saveSession: native.saveSession,
  onNativeTerminalTitle: async (handler: (payload: NativeTerminalTitlePayload) => void) => {
    native.title.add(handler);
    return () => native.title.delete(handler);
  },
  onNativeTerminalAgentState: async (handler: (payload: NativeTerminalAgentStatePayload) => void) => {
    native.agentState.add(handler);
    return () => native.agentState.delete(handler);
  },
  onNativeTerminalBell: async () => () => undefined,
  onNativeTerminalFocus: async () => () => undefined,
  discoverAgentProviderSession: async () => null,
  getSupervisorPanel: async () => ({ decisions: [], handling: [], sessions: [], log: [], rules: [], paused: false, setupRequired: true }),
  onSupervisorPanelEvent: async () => () => undefined,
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
  setBadgeCount: async () => ({ supported: false, count: 0 }),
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
  getCurrentWindow: () => ({ isFocused: async () => true, onFocusChanged: async () => () => undefined, startDragging: async () => undefined }),
}));
vi.mock("./components/SettingsDialog", () => ({ SettingsDialog: () => null }));
vi.mock("./components/remoteDesktop/GlobalRemoteDesktopCanvas", () => ({
  GlobalRemoteDesktopCanvas: () => null,
  liveRemoteDesktopSessionCount: () => 0,
}));

vi.mock("./components/TerminalPane", () => ({
  TerminalPane: ({ session }: { session: TerminalSession }) => {
    renders.paneBySessionId[session.id] = (renders.paneBySessionId[session.id] ?? 0) + 1;
    return <div data-testid="terminal-pane" data-session-id={session.id} data-remote-state={session.remoteConnectionState ?? ""} />;
  },
}));

// WorkspaceApp calls the store hook exactly once per render, so the hook counts its renders.
vi.mock("./state/workspaceStore", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./state/workspaceStore")>();
  return {
    ...actual,
    useWorkspaceStore: ((options: Parameters<typeof actual.useWorkspaceStore>[0]) => {
      renders.workspaceApp += 1;
      const store = actual.useWorkspaceStore(options);
      renders.store = store;
      return store;
    }) as typeof actual.useWorkspaceStore,
  };
});

const { App } = await import("./App");
const { ACTIVE_PROJECT_STORAGE_KEY, ACTIVITY_MODE_STORAGE_KEY, PROJECTS_STORAGE_KEY, SIDEBAR_OPEN_STORAGE_KEY } = await import("./lib/storageKeys");
const { getWorkspaceRestoreStatus, resetWorkspaceRestore } = await import("./state/workspaceRestore");
const { clearWorkspaceSnapshot } = await import("./state/workspaceSnapshotCache");
const { clearHmrWorkspaceState } = await import("./state/hmrWorkspaceState");
const { resetSessionStatusStoreForTests } = await import("./lib/sessionStatusStore");

const worktree = { path: "/local", branch: "main", head: "abc123", bare: false, detached: false, locked: null, prunable: null };

function session(id: string, backendSessionId: string, agentType?: string): TerminalSession {
  return {
    id,
    ...(agentType ? { agentType } : {}),
    cwd: worktree.path,
    worktreePath: worktree.path,
    worktree: null,
    workspaceId: "local",
    backendSessionId,
    lifecycle: "working",
  };
}

/** One visible tab split into three panes, plus a hidden second tab. */
function splitLayout(): LayoutState {
  return {
    tabs: [
      { id: "tab-split", label: "Split", sessionId: "session-1" },
      { id: "tab-other", label: "Other", sessionId: "session-4" },
    ],
    activeTabId: "tab-split",
    layoutsByTabId: {
      "tab-split": {
        root: {
          type: "split",
          direction: "horizontal",
          ratio: 0.5,
          first: { type: "leaf", leafId: "leaf-1" },
          second: {
            type: "split",
            direction: "vertical",
            ratio: 0.5,
            first: { type: "leaf", leafId: "leaf-2" },
            second: { type: "leaf", leafId: "leaf-3" },
          },
        },
        activeLeafId: "leaf-1",
        expandedLeafId: null,
        sessionIdsByLeafId: { "leaf-1": "session-1", "leaf-2": "session-2", "leaf-3": "session-3" },
      },
      "tab-other": {
        root: { type: "leaf", leafId: "leaf-4" },
        activeLeafId: "leaf-4",
        expandedLeafId: null,
        sessionIdsByLeafId: { "leaf-4": "session-4" },
      },
    },
  };
}

function store(): WorkspaceStore {
  if (!renders.store) throw new Error("workspace store not mounted");
  return renders.store;
}

async function mountSplitApp(overrides: Record<string, Partial<TerminalSession>> = {}) {
  const commits = { count: 0 };
  await act(async () => {
    render(
      <Profiler id="app" onRender={() => { commits.count += 1; }}>
        <App />
      </Profiler>,
    );
  });
  await waitFor(() => {
    expect(native.title.size).toBeGreaterThan(0);
    expect(native.agentState.size).toBeGreaterThan(0);
    expect(getWorkspaceRestoreStatus("local")).toBe("restored");
    expect(store().state.worktrees.map((candidate) => candidate.path)).toContain(worktree.path);
  });
  await act(async () => {
    const current = store().state;
    store().dispatchWorkspaceAction({
      type: "RESTORE_WORKSPACE",
      state: {
        ...current,
        activeWorktreePath: worktree.path,
        layout: splitLayout(),
        sessions: {
          "session-1": { ...session("session-1", "backend-1"), ...overrides["session-1"] },
          "session-2": { ...session("session-2", "backend-2"), ...overrides["session-2"] },
          // Already identified, so the agent report below changes activity only, not the session.
          "session-3": { ...session("session-3", "backend-3", "omo"), ...overrides["session-3"] },
          "session-4": { ...session("session-4", "backend-4"), ...overrides["session-4"] },
        },
      },
    });
  });
  await waitFor(() => {
    expect(screen.getAllByTestId("terminal-pane").map((pane) => pane.dataset.sessionId)).toEqual(
      expect.arrayContaining(["session-1", "session-2", "session-3"]),
    );
  });
  await act(async () => undefined);
  return commits;
}

function resetCounts(commits: { count: number }): void {
  renders.workspaceApp = 0;
  renders.paneBySessionId = {};
  commits.count = 0;
}

/** The split tab's second pane is an SSH pane that has already connected once. */
const REMOTE_PANE: Record<string, Partial<TerminalSession>> = {
  "session-2": { workspaceId: "ssh:remote-host", lifecycle: "running", remoteConnectionState: "connected", remoteGeneration: 0 },
};

/** The split tab's first pane carries the full recovery authority an affirmative exit is fenced on. */
const EXIT_FENCED_PANE: Record<string, Partial<TerminalSession>> = {
  "session-1": { incarnation: "inc-1", daemonEpoch: "epoch-1", recoveryToken: 7, recoveryKey: "key-1" },
};

function pane(sessionId: string): HTMLElement {
  const match = screen.getAllByTestId("terminal-pane").find((candidate) => candidate.dataset.sessionId === sessionId);
  if (!match) throw new Error(`pane ${sessionId} not mounted`);
  return match;
}

function splitTabConnectionState(): string | null {
  const splitTab = screen.getByText("Split").closest('[role="tab"]') as HTMLElement;
  return splitTab.querySelector<HTMLElement>('[data-testid="tab-connection-indicator"]')?.dataset.connectionState ?? null;
}

describe("App selective re-rendering on per-pane reports", () => {
  beforeEach(() => {
    native.title.clear();
    native.agentState.clear();
    renders.store = null;
    resetCounts({ count: 0 });
    localStorage.clear();
    resetWorkspaceRestore();
    resetSessionStatusStoreForTests();
    clearWorkspaceSnapshot();
    clearHmrWorkspaceState();
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([{ workspaceId: "local", repoRoot: "/local", gitRoot: "/local" }]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "local");
    localStorage.setItem(ACTIVITY_MODE_STORAGE_KEY, "worktrees");
    localStorage.setItem(SIDEBAR_OPEN_STORAGE_KEY, "true");
    native.registerProject.mockResolvedValue({ workspaceId: "local", repoRoot: "/local", gitRoot: "/local" });
    native.listWorktrees.mockResolvedValue([worktree]);
    native.loadSession.mockResolvedValue(null);
    native.saveSession.mockResolvedValue(undefined);
  });

  afterEach(() => {
    cleanup();
    resetWorkspaceRestore();
    clearWorkspaceSnapshot();
    clearHmrWorkspaceState();
  });

  it("re-renders the reporting pane's tab strip on a title report, not WorkspaceApp or the sibling panes", async () => {
    const commits = await mountSplitApp();
    resetCounts(commits);

    act(() => {
      for (const listener of native.title) listener({ sessionId: "backend-2", title: "⠋ omo: generating code changes" });
    });

    const splitTab = screen.getByText("Split").closest('[role="tab"]') as HTMLElement;
    expect(splitTab.querySelector('[data-status-state="working"]')).not.toBeNull();
    expect(commits.count).toBeGreaterThan(0);
    expect(renders.workspaceApp).toBe(0);
    expect(renders.paneBySessionId["session-1"] ?? 0).toBe(0);
    expect(renders.paneBySessionId["session-3"] ?? 0).toBe(0);
    expect(renders.paneBySessionId["session-4"] ?? 0).toBe(0);
  });

  it("does not re-render WorkspaceApp or the sibling panes on an agent-state report", async () => {
    const commits = await mountSplitApp();
    resetCounts(commits);

    act(() => {
      for (const listener of native.agentState) listener({ sessionId: "backend-3", state: "working", ruleId: "", manifestId: "omo" });
    });

    expect(commits.count).toBeGreaterThan(0);
    expect(renders.workspaceApp).toBe(0);
    expect(renders.paneBySessionId["session-1"] ?? 0).toBe(0);
    expect(renders.paneBySessionId["session-2"] ?? 0).toBe(0);
  });

  it("does not re-render WorkspaceApp on repeated remote status reports while the pane and its tab show the latest one", async () => {
    const commits = await mountSplitApp(REMOTE_PANE);
    resetCounts(commits);

    // The SSH pane sits in the local fixture workspace, where a `reconnecting` or `disconnected`
    // pane would also start local recovery (a real structural change); an SSH workspace never
    // does. The reports here flap between states that only move the transport fields.
    for (let generation = 1; generation <= 10; generation += 1) {
      const state = generation % 2 === 1 ? "connected" : "missing";
      act(() => {
        store().dispatchWorkspaceAction({
          type: "SESSION_REMOTE_STATUS",
          status: {
            sessionId: "backend-2",
            state,
            generation,
            failure: state === "missing" ? { kind: "missing", message: "session not known to the queried daemon" } : null,
            replayGap: null,
          },
        });
      });
      expect(pane("session-2").dataset.remoteState).toBe(state);
      expect(splitTabConnectionState()).toBe(state === "missing" ? "disconnected" : null);
    }

    expect(pane("session-2").dataset.remoteState).toBe("missing");
    expect(splitTabConnectionState()).toBe("disconnected");
    expect(store().activity.getState().sessions["session-2"]?.remoteGeneration).toBe(10);
    expect(commits.count).toBeGreaterThan(0);
    expect(renders.workspaceApp).toBe(0);
  });

  it("re-renders WorkspaceApp when a remote session is confirmed gone", async () => {
    const commits = await mountSplitApp(REMOTE_PANE);
    resetCounts(commits);

    act(() => {
      store().dispatchWorkspaceAction({ type: "REMOTE_SESSION_GONE", sessionId: "session-2", backendSessionId: "backend-2" });
    });

    expect(renders.workspaceApp).toBeGreaterThan(0);
    expect(store().state.sessions["session-2"]?.backendSessionId).not.toBe("backend-2");
  });

  it("re-renders WorkspaceApp when a remote status report confirms the process lost", async () => {
    const commits = await mountSplitApp(REMOTE_PANE);
    resetCounts(commits);

    act(() => {
      store().dispatchWorkspaceAction({
        type: "SESSION_REMOTE_STATUS",
        status: {
          sessionId: "backend-2",
          state: "expired",
          generation: 1,
          failure: { kind: "expired", message: "remote session expired" },
          replayGap: null,
        },
      });
    });

    expect(renders.workspaceApp).toBeGreaterThan(0);
    expect(store().state.sessions["session-2"]?.backendSessionId).not.toBe("backend-2");
  });

  it("re-renders WorkspaceApp on an affirmative exit", async () => {
    const commits = await mountSplitApp(EXIT_FENCED_PANE);
    resetCounts(commits);

    act(() => {
      store().dispatchWorkspaceAction({
        type: "SESSION_AFFIRMATIVE_EXIT",
        sessionId: "session-1",
        backendSessionId: "backend-1",
        incarnation: "inc-1",
        daemonEpoch: "epoch-1",
        token: 7,
        key: "key-1",
        exitCode: 0,
      });
    });

    expect(renders.workspaceApp).toBeGreaterThan(0);
    expect(store().state.sessions["session-1"]?.lifecycle).toBe("exited");
  });
});
